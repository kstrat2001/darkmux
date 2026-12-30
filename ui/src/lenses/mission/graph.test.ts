import { DEFAULT_POLICY } from "../../lib/lifecycle";
import { describe, expect, it } from "vitest";
import {
  applyFlowRecord,
  buildStepHeaderFields,
  applyRecordToMetrics,
  computeLayout,
  COL_W,
  COL_GAP,
  PHASE_LABEL_W,
  BAND_PAD,
  drawnEdges,
  fmtModel,
  fmtTok,
  foldFlowRecords,
  hasNoMetricsData,
  hhmmss,
  indexGraph,
  isAiKind,
  isUnknownStatus,
  keepPageStatus,
  mergeGraphs,
  missionSpan,
  missionTotals,
  phaseOrderEdges,
  recordInMission,
  seedMetricsFromGraph,
  shownGraph,
  statusFromRecord,
  statusRank,
  stepDisplayMetrics,
  stepDispatchSessions,
  stepForRecord,
  stepLead,
  stepMeterFor,
  stepPhasesAt,
  stepSeat,
  recordsByStep,
  tsToMs,
  withFailedSteps,
  type GraphNode,
  type MetricsMap,
  type MissionGraph,
} from "./graph";
import { byReceiveOrder, isDispatchFamily, type NormRecord } from "../../lib/ingest";
import { norm, type RawRecord } from "../../testing/records";

function rec(over: RawRecord = {}): NormRecord {
  return norm({ ts: "2026-08-19T00:00:00Z", ...over });
}

const PHASE: GraphNode = { id: "p1", label: "Investigate", kind: "phase", status: "complete" as const, depth: 0 };
const TASK_A: GraphNode = {
  id: "a",
  label: "bundle",
  kind: "task",
  status: "complete" as const,
  parentId: "p1",
  depth: 0,
  steps: [{ id: "a-step", label: "Shell", kind: "procedural.shell", status: "complete" as const }],
};
const TASK_B: GraphNode = {
  id: "b",
  label: "probe",
  kind: "task",
  status: "complete" as const,
  parentId: "p1",
  depth: 1,
  steps: [{ id: "b-step", label: "Dispatch", kind: "dispatch.single_shot", status: "complete" as const }],
};

function baseGraph(): MissionGraph {
  return {
    mission_id: "m1",
    mission_status: "active",
    legacy: false,
    generated_at_ms: 0,
    nodes: [PHASE, TASK_A, TASK_B],
    edges: [
      { id: "e1", source: "p1", target: "a", kind: "contains" },
      { id: "e2", source: "p1", target: "b", kind: "contains" },
      { id: "e3", source: "a", target: "b", kind: "depends_on" },
    ],
  };
}

describe("computeLayout", () => {
  it("rebases each phase band to its own first column", () => {
    const deepTask: GraphNode = { ...TASK_B, id: "c", depth: 5, parentId: "p2" };
    const phase2: GraphNode = { id: "p2", label: "Adjudicate", kind: "phase", status: "planned" as const, depth: 1 };
    const layout = computeLayout([PHASE, TASK_A, TASK_B, phase2, deepTask]);
    // phase2's band has one task at raw depth 5 — rebased to column 0
    // (minDepth=5), so its x matches TASK_A's own column-0 x, not a
    // depth-5 offset.
    expect(layout.positions["c"].x).toBe(layout.positions["a"].x);
  });

  it("stacks tasks within a column by taskPitch (grows with step count)", () => {
    const manySteps: GraphNode = {
      ...TASK_A,
      id: "many",
      steps: Array.from({ length: 5 }, (_, i) => ({ id: `s${i}`, label: `s${i}`, kind: "procedural.shell", status: "planned" as const })),
    };
    const sibling: GraphNode = { ...TASK_A, id: "sib" };
    const layout = computeLayout([PHASE, manySteps, sibling]);
    // sib is laid out after manySteps in the same column; its y must clear
    // manySteps's taller pitch.
    expect(layout.positions["sib"].y).toBeGreaterThan(layout.positions["many"].y + 100);
  });

  it("gives every phase a container box sized to its own band", () => {
    const layout = computeLayout([PHASE, TASK_A, TASK_B]);
    expect(layout.boxes["p1"]).toBeDefined();
    expect(layout.boxes["p1"].w).toBeGreaterThan(0);
    expect(layout.boxes["p1"].h).toBeGreaterThan(0);
  });

  // (#2376) The phone layout: `fitView` is width-bound on a portrait pane
  // because the desktop layout spreads a phase's tasks across side-by-side
  // depth columns (TASK_A at depth 0, TASK_B at depth 1 land in DIFFERENT
  // columns below). `narrow: true` stacks them in one column instead,
  // trading that width for height so the fit becomes height-bound and lands
  // at a legible scale on a tall, narrow pane. See `MissionCanvas`'s own
  // `useIsMobile()` call for what decides `narrow` at runtime.
  describe("narrow (phone) layout (#2376)", () => {
    it("stacks a phase's tasks in ONE column instead of side-by-side depth columns", () => {
      const wide = computeLayout([PHASE, TASK_A, TASK_B]);
      // The desktop default: different depths land in different columns.
      expect(wide.positions["a"].x).not.toBe(wide.positions["b"].x);

      const narrow = computeLayout([PHASE, TASK_A, TASK_B], true);
      // Narrow: every task in the phase shares the same column regardless
      // of depth — only the row (y) differs.
      expect(narrow.positions["a"].x).toBe(narrow.positions["b"].x);
      expect(narrow.positions["b"].y).toBeGreaterThan(narrow.positions["a"].y);
    });

    it("trades width for height: the narrow band is narrower AND taller than the desktop band for the same graph", () => {
      const wide = computeLayout([PHASE, TASK_A, TASK_B]);
      const narrow = computeLayout([PHASE, TASK_A, TASK_B], true);
      expect(narrow.boxes["p1"].w).toBeLessThan(wide.boxes["p1"].w);
      expect(narrow.boxes["p1"].h).toBeGreaterThan(wide.boxes["p1"].h);
    });

    it("orders a narrow column by depth even when the graph doesn't list tasks in that order", () => {
      // TASK_B (depth 1) is listed BEFORE TASK_A (depth 0) here — the
      // narrow column must still put A above B (dependency order top to
      // bottom), not graph-array order.
      const narrow = computeLayout([PHASE, TASK_B, TASK_A], true);
      expect(narrow.positions["a"].y).toBeLessThan(narrow.positions["b"].y);
    });

    it("is a no-op for the caller who never passes it — the default stays the desktop layout", () => {
      const explicit = computeLayout([PHASE, TASK_A, TASK_B], false);
      const implicit = computeLayout([PHASE, TASK_A, TASK_B]);
      expect(implicit).toEqual(explicit);
    });
  });
});

// (#2104) The canvas painted step rows past the task card's right edge and
// parked the card one empty column to the right of the phase label.
describe("computeLayout sizes task cards to their content (#2104)", () => {
  const withSteps: GraphNode = {
    ...TASK_A,
    id: "wide",
    steps: Array.from({ length: 3 }, (_, i) => ({ id: `w${i}`, label: "dispatch.unit", kind: "dispatch.internal", status: "complete" as const })),
  };
  const bare: GraphNode = { ...TASK_A, id: "bare", steps: [] };

  it("column zero starts beside the phase label, not a full column to its right", () => {
    const layout = computeLayout([PHASE, bare]);
    expect(layout.positions["bare"].x).toBeLessThan(PHASE_LABEL_W + COL_W);
    expect(layout.positions["bare"].x).toBeGreaterThanOrEqual(PHASE_LABEL_W);
  });

  it("a task with step rows gets a card wide enough for a metric row; a bare task keeps the base width", () => {
    const layout = computeLayout([PHASE, withSteps, bare]);
    expect(layout.widths["bare"]).toBe(COL_W);
    expect(layout.widths["wide"]).toBeGreaterThan(COL_W);
  });

  it("the phase box contains its widest card with padding, and a second column starts past it", () => {
    const deeper: GraphNode = { ...withSteps, id: "deep", depth: (withSteps.depth || 0) + 1 };
    const layout = computeLayout([PHASE, withSteps, deeper]);
    const right = layout.positions["wide"].x + layout.widths["wide"];
    expect(layout.positions["deep"].x).toBeGreaterThanOrEqual(right + COL_GAP);
    expect(layout.boxes["p1"].w).toBeGreaterThanOrEqual(layout.positions["deep"].x + layout.widths["deep"] + BAND_PAD);
  });
});

describe("statusRank / keepPageStatus", () => {
  it("ranks planned < running < terminal", () => {
    expect(statusRank("planned")).toBeLessThan(statusRank("running"));
    expect(statusRank("running")).toBeLessThan(statusRank("complete"));
  });

  it("an unknown status wins on ARRIVAL", () => {
    expect(keepPageStatus("running", "some-future-status")).toBe(false);
  });

  it("an unknown status never wins once HELD", () => {
    expect(keepPageStatus("some-future-status", "complete")).toBe(false);
  });

  it("equal rank keeps the page's existing value (the ratchet)", () => {
    expect(keepPageStatus("complete", "error")).toBe(true);
  });

  it("aborted ranks as a real terminal, not planned", () => {
    expect(statusRank("aborted")).toBe(statusRank("complete"));
  });

  it("(#2406) degraded ranks as a real terminal, not unknown", () => {
    // If this ever regressed to unranked, `isUnknownStatus("degraded")`
    // would flip true and a live "phase.complete" flow record would
    // silently overwrite an already-rendered `degraded` phase back to
    // `complete` on the very next SSE tick — see `STATUS_RANK`'s own
    // comment for the full mechanism.
    expect(statusRank("degraded")).toBe(statusRank("complete"));
  });

  it("(#2406) a held degraded status survives an incoming complete record — the live-regression case", () => {
    expect(keepPageStatus("degraded", "complete")).toBe(true);
  });

  it("(#2343) waiting is ranked, not unknown — it is the running point in the lifecycle told honestly", () => {
    // Left out of STATUS_RANK, `isUnknownStatus("waiting")` flips true,
    // `keepPageStatus` returns false in BOTH directions, and the next
    // `"phase.start"` record — emitted at WAVE ADMISSION, the exact
    // instant `waiting` exists to describe — laundered it straight back
    // to `running`. See `STATUS_RANK`'s own comment.
    expect(isUnknownStatus("waiting")).toBe(false);
    expect(statusRank("waiting")).toBe(statusRank("running"));
  });

  it("(#2343) a held waiting status survives an incoming phase-start record", () => {
    expect(keepPageStatus("waiting", "running")).toBe(true);
  });

  it("ranks no word the generated unions lack: the retired `paused` and `closed` are unknown", () => {
    expect(isUnknownStatus("paused")).toBe(true);
    expect(isUnknownStatus("closed")).toBe(true);
  });
});

describe("statusFromRecord / applyFlowRecord", () => {
  it("mission abort resolves to its own aborted terminal, not close", () => {
    expect(statusFromRecord(rec({ action: "mission.abort" }))).toBe("aborted");
  });

  it("advances a node's status on a matching handle", () => {
    const idx = indexGraph(baseGraph());
    const g = applyFlowRecord({ ...baseGraph(), nodes: [{ ...PHASE, status: "planned" as const }, TASK_A, TASK_B] }, rec({ action: "phase.start", handle: "p1" }), idx, "m1");
    expect(g.nodes[0].status).toBe("running");
  });

  it("never regresses a terminal status via a stale/replayed delta", () => {
    const idx = indexGraph(baseGraph());
    const g = applyFlowRecord(baseGraph(), rec({ action: "phase.start", handle: "p1" }), idx, "m1");
    // p1 is already "complete" (rank 2); "running" (rank 1) must not win.
    expect(g.nodes[0].status).toBe("complete");
    expect(g).toBe(applyFlowRecord(g, rec({ action: "phase.start", handle: "p1" }), idx, "m1"));
  });

  it("flips a step ROW inside its owning task, not the task's own status", () => {
    const idx = indexGraph(baseGraph());
    const running = { ...baseGraph(), nodes: [PHASE, { ...TASK_A, status: "running" as const, steps: [{ ...TASK_A.steps![0], status: "planned" as const }] }, TASK_B] };
    const g = applyFlowRecord(running, rec({ action: "step.start", handle: "a-step" }), idx, "m1");
    expect(g.nodes[1].steps![0].status).toBe("running");
    expect(g.nodes[1].status).toBe("running"); // untouched by the step flip
  });

  // A step an operator's signal ended is abandoned, aborted (its `step.error`
  // names the stop), the word the run's row and the daemon's graph give it.
  // It flipped to "error" on the live tail.
  it("a step.error naming an operator's stop flips the row to abandoned, aborted; one naming none to error", () => {
    const idx = indexGraph(baseGraph());
    const running = { ...baseGraph(), nodes: [PHASE, { ...TASK_A, status: "running" as const, steps: [{ ...TASK_A.steps![0], status: "running" as const }] }, TASK_B] };
    const stopped = applyFlowRecord(running, rec({ action: "step.error", handle: "a-step", payload: { cause: "interrupted", stop_reason: "SIGTERM" } }), idx, "m1");
    expect(stopped.nodes[1].steps![0]).toMatchObject({ status: "abandoned", abandonedReason: "aborted" });
    const failed = applyFlowRecord(running, rec({ action: "step.error", handle: "a-step", payload: { cause: "boom" } }), idx, "m1");
    expect(failed.nodes[1].steps![0].status).toBe("error");
    expect(failed.nodes[1].steps![0].abandonedReason).toBeUndefined();
  });

  it("a record stamped for a DIFFERENT mission never flips this mission's status", () => {
    const idx = indexGraph(baseGraph());
    const g = applyFlowRecord({ ...baseGraph(), nodes: [{ ...PHASE, status: "planned" as const }, TASK_A, TASK_B] }, rec({ action: "phase.start", handle: "p1", mission_id: "other-mission" }), idx, "m1");
    expect(g.nodes[0].status).toBe("planned");
  });

  it("a legacy record with no mission_id still flows through (present-is-authoritative, absent falls through)", () => {
    const idx = indexGraph(baseGraph());
    const g = applyFlowRecord({ ...baseGraph(), nodes: [{ ...PHASE, status: "planned" as const }, TASK_A, TASK_B] }, rec({ action: "phase.start", handle: "p1" }), idx, "m1");
    expect(g.nodes[0].status).toBe("running");
  });

  it("returns the SAME reference when nothing changed (no state churn)", () => {
    const idx = indexGraph(baseGraph());
    const g = baseGraph();
    expect(applyFlowRecord(g, rec({ action: "dispatch.turn", handle: "unrelated" }), idx, "m1")).toBe(g);
  });

  it("foldFlowRecords applies a whole record set in order", () => {
    const idx = indexGraph(baseGraph());
    const planned = { ...baseGraph(), nodes: [{ ...PHASE, status: "planned" as const }, TASK_A, TASK_B] };
    const g = foldFlowRecords(
      planned,
      [rec({ action: "phase.start", handle: "p1" }), rec({ action: "phase.complete", handle: "p1" })],
      idx,
      "m1",
    );
    expect(g.nodes[0].status).toBe("complete");
  });
});

// (#2518) A historical flow record must never resurrect a status a FRESH,
// LATER snapshot legitimately regressed — the collision between the page's
// monotonic `keepPageStatus` ratchet and the server's legitimate
// `derive_task_status`/`phase_task_rollup` regressions (a task/phase
// display status genuinely dropping back down between real transitions).
// See `foldFlowRecords`'s own doc for the fix: gate admission into the
// fold by the record's `ts` against the snapshot's own `generated_at_ms`,
// leave `keepPageStatus` itself (the unknown-status asymmetry) untouched.
describe("foldFlowRecords snapshot-recency gate (#2518)", () => {
  const SNAPSHOT_MS = tsToMs("2026-08-19T00:00:00Z");
  function snapshotWithPhase(status: GraphNode["status"]) {
    return { ...baseGraph(), nodes: [{ ...PHASE, status }, TASK_A, TASK_B], generated_at_ms: SNAPSHOT_MS };
  }

  it("a STALE record (older than the snapshot) does not pin a legitimately regressed status", () => {
    const idx = indexGraph(baseGraph());
    // The phase was "running" long enough ago to leave a "phase.start"
    // record, but the snapshot handed to this fold is NEWER than that
    // record and already says "planned" — e.g. #2406's rollup recomputed
    // after the phase's tasks dropped back between real transitions.
    const g = foldFlowRecords(
      snapshotWithPhase("planned"),
      [rec({ ts: "2026-08-18T00:00:00Z", action: "phase.start", handle: "p1" })],
      idx,
      "m1",
    );
    expect(g.nodes[0].status).toBe("planned");
  });

  it("a record at the EXACT snapshot instant is treated as already reflected (boundary is <=)", () => {
    const idx = indexGraph(baseGraph());
    const g = foldFlowRecords(
      snapshotWithPhase("planned"),
      [rec({ ts: "2026-08-19T00:00:00Z", action: "phase.start", handle: "p1" })],
      idx,
      "m1",
    );
    expect(g.nodes[0].status).toBe("planned");
  });

  it("a LIVE record newer than the snapshot still advances status unconditionally (SSE tail ahead of the poll)", () => {
    const idx = indexGraph(baseGraph());
    const g = foldFlowRecords(
      snapshotWithPhase("planned"),
      [rec({ ts: "2026-08-19T00:00:10Z", action: "phase.start", handle: "p1" })],
      idx,
      "m1",
    );
    expect(g.nodes[0].status).toBe("running");
  });

  it("(#2343) a LIVE phase-start record does not launder a snapshot's waiting back to running", () => {
    // The wired path, not `mergeGraphs` (which has no production callers,
    // #2527). `run_step_graph` emits `"phase.start"` when it ADMITS a
    // wave, so a record newer than the snapshot always exists for exactly
    // the phase the server has just derived as `waiting` — before the rank
    // entry this rendered `RUNNING` beside a `"7 waiting"` status note
    // until the next reconcile poll.
    const idx = indexGraph(baseGraph());
    const g = foldFlowRecords(
      snapshotWithPhase("waiting"),
      [rec({ ts: "2026-08-19T00:00:10Z", action: "phase.start", handle: "p1" })],
      idx,
      "m1",
    );
    expect(g.nodes[0].status).toBe("waiting");
  });

  it("with no generated_at_ms on the snapshot, every record folds unfiltered (lenient default, pre-#2518 behavior)", () => {
    const idx = indexGraph(baseGraph());
    // A committed static graph captured before the field existed has none; the wire type
    // always carries it, so the fixture is built without it on purpose.
    const { generated_at_ms: _omitted, ...withoutStamp } = baseGraph();
    const noTimestamp = { ...withoutStamp, nodes: [{ ...PHASE, status: "planned" as const }, TASK_A, TASK_B] } as MissionGraph;
    expect(noTimestamp.generated_at_ms).toBeUndefined();
    const g = foldFlowRecords(noTimestamp, [rec({ ts: "2020-01-01T00:00:00Z", action: "phase.start", handle: "p1" })], idx, "m1");
    expect(g.nodes[0].status).toBe("running");
  });
});

describe("mergeGraphs", () => {
  it("keeps the page's more-advanced status over a lagging disk snapshot", () => {
    const prev: MissionGraph = { ...baseGraph(), nodes: [{ ...PHASE, status: "running" as const }, TASK_A, TASK_B] };
    const fresh: MissionGraph = { ...baseGraph(), nodes: [{ ...PHASE, status: "planned" as const }, TASK_A, TASK_B] };
    const merged = mergeGraphs(prev, fresh);
    expect(merged.nodes[0].status).toBe("running");
  });

  it("also monotone-merges per-STEP status inside a task", () => {
    const prev: MissionGraph = { ...baseGraph(), nodes: [PHASE, { ...TASK_A, steps: [{ ...TASK_A.steps![0], status: "running" as const }] }, TASK_B] };
    const fresh: MissionGraph = { ...baseGraph(), nodes: [PHASE, { ...TASK_A, steps: [{ ...TASK_A.steps![0], status: "planned" as const }] }, TASK_B] };
    const merged = mergeGraphs(prev, fresh);
    expect(merged.nodes[1].steps![0].status).toBe("running");
  });

  it("with no prior graph, the fresh snapshot wins outright", () => {
    const fresh = baseGraph();
    expect(mergeGraphs(null, fresh)).toBe(fresh);
  });
});

describe("indexGraph / recordInMission / stepForRecord", () => {
  it("indexes phase/task/step ids", () => {
    const idx = indexGraph(baseGraph());
    expect(idx.phaseIds.has("p1")).toBe(true);
    expect(idx.taskIds.has("a")).toBe(true);
    expect(idx.stepIds.has("a-step")).toBe(true);
    expect(idx.stepToTask["a-step"]).toBe("a");
  });

  it("recordInMission is authoritative on a present mission_id, even across a handle collision", () => {
    const idx = indexGraph(baseGraph());
    expect(recordInMission(rec({ mission_id: "other", handle: "a-step" }), idx, "m1")).toBe(false);
    expect(recordInMission(rec({ mission_id: "m1", handle: "unrelated" }), idx, "m1")).toBe(true);
  });

  it("recordInMission falls back to proxy matching when mission_id is absent", () => {
    const idx = indexGraph(baseGraph());
    expect(recordInMission(rec({ handle: "a-step" }), idx, "m1")).toBe(true);
    // The session id is an opaque join key: the viewer never reads a step
    // or task out of its spelling.
    expect(recordInMission(rec({ session_id: "task-a" }), idx, "m1")).toBe(false);
    expect(recordInMission(rec({ payload: { step_id: "b-step" } }), idx, "m1")).toBe(true);
    expect(recordInMission(rec({ handle: "nope" }), idx, "m1")).toBe(false);
  });

  it("stepForRecord tries payload.step_id, then handle, in order", () => {
    const idx = indexGraph(baseGraph());
    expect(stepForRecord(rec({ payload: { step_id: "b-step" }, handle: "a-step" }), idx, "m1")).toBe("b-step");
    expect(stepForRecord(rec({ handle: "b-step" }), idx, "m1")).toBe("b-step");
    expect(stepForRecord(rec({ handle: "not-a-step" }), idx, "m1")).toBeNull();
  });

  // (4.0) A step's own session names its step on every record it emits
  // (`payload.step_id`, stamped by the producer from the typed session), so
  // the viewer never peels a step id out of a session-id spelling -- the
  // pre-4.0 `step-<id>` / `step-<id>-<mission>` forms included.
  it("stepForRecord never reads a step out of a session id", () => {
    const idx = indexGraph(baseGraph());
    expect(stepForRecord(rec({ session_id: "step-a-step" }), idx, "m1")).toBeNull();
    expect(stepForRecord(rec({ session_id: "m1.step.a-step", mission_id: "m1" }), idx, "m1")).toBeNull();
    expect(stepForRecord(rec({ session_id: "m1.step.a-step", mission_id: "m1", payload: { step_id: "a-step" } }), idx, "m1")).toBe("a-step");
  });

  it("stepForRecord returns null for a different mission's record", () => {
    const idx = indexGraph(baseGraph());
    expect(stepForRecord(rec({ mission_id: "other", handle: "a-step" }), idx, "m1")).toBeNull();
  });
});

describe("isAiKind", () => {
  it("dispatch.* and the coder-phase kinds are AI-dispatching", () => {
    expect(isAiKind("dispatch.internal")).toBe(true);
    expect(isAiKind("mission.coder")).toBe(true);
    expect(isAiKind("mission.verify")).toBe(true);
  });
  it("procedural kinds are not", () => {
    expect(isAiKind("dispatch.unit")).toBe(true);
    // (#2430) The summary folds step records; it dispatches no model.
    expect(isAiKind("dispatch.summary")).toBe(false);
    expect(isAiKind("procedural.shell")).toBe(false);
    // A funnel kind that no longer exists gets no AI styling from its name.
    expect(isAiKind("review.judge")).toBe(false);
  });
  it("-render and -collect kinds are excluded even under a dispatching prefix (#2310 P2 review finding I4)", () => {
    // flow-action-guard:allow-start — step kinds, not flow actions
    expect(isAiKind("dispatch.map-render")).toBe(false);
    expect(isAiKind("dispatch.map-collect")).toBe(false);
    // flow-action-guard:allow-end
  });
});

describe("applyRecordToMetrics", () => {
  const idx = indexGraph(baseGraph());

  it("gates live token/turn folding on the step having actually STARTED", () => {
    let m: MetricsMap = {};
    // A telemetry.tokens record arrives before any start bookend. It still
    // updates `lastTs` (this port's liveness signal — see this module's own
    // doc), but must NOT fold into the token accounting: a not-yet-started
    // step must never show a phantom running total.
    m = applyRecordToMetrics(m, rec({ handle: "a-step", action: "telemetry.tokens", payload: { total_tokens: 500 } }), idx, "m1");
    expect(stepDisplayMetrics(m["a-step"]).tokens).toBe(0);
  });

  it("folds a full start -> turn -> token -> complete sequence", () => {
    let m: MetricsMap = {};
    m = applyRecordToMetrics(m, rec({ handle: "a-step", action: "dispatch.start" }), idx, "m1");
    m = applyRecordToMetrics(m, rec({ handle: "a-step", action: "dispatch.turn", payload: { turns_so_far: 3 } }), idx, "m1");
    m = applyRecordToMetrics(m, rec({ handle: "a-step", action: "telemetry.tokens", category: "telemetry", source: "tokens", payload: { total_tokens: 120 } }), idx, "m1");
    m = applyRecordToMetrics(m, rec({ handle: "a-step", action: "dispatch.complete", payload: { total_tokens: 500, total_turns: 3 } }), idx, "m1");
    const d = stepDisplayMetrics(m["a-step"]);
    // (#2902 step 2a, #3067) The usage records' plain sum IS the step's figure;
    // a complete's own total is never read.
    expect(d.tokens).toBe(120);
    expect(d.turns).toBe(3);
  });

  it("a single-shot-shaped step (a complete with total_turns, no dispatch.turn) shows that turn count", () => {
    let m: MetricsMap = {};
    m = applyRecordToMetrics(m, rec({ handle: "a-step", action: "dispatch.start" }), idx, "m1");
    m = applyRecordToMetrics(m, rec({ handle: "a-step", action: "dispatch.complete", payload: { total_turns: 1 } }), idx, "m1");
    expect(stepDisplayMetrics(m["a-step"]).turns).toBe(1);
  });

  it("a step with two executions (3 and 4 turns) shows 7, the way its tokens sum", () => {
    let m: MetricsMap = {};
    for (const turns of [3, 4]) {
      m = applyRecordToMetrics(m, rec({ handle: "a-step", action: "dispatch.start" }), idx, "m1");
      m = applyRecordToMetrics(m, rec({ handle: "a-step", action: "dispatch.complete", payload: { total_turns: turns } }), idx, "m1");
    }
    expect(stepDisplayMetrics(m["a-step"]).turns).toBe(7);
  });

  const usageRec = (total: number, payload: Record<string, unknown> = {}) =>
    rec({ handle: "a-step", action: "telemetry.tokens", category: "telemetry", source: "tokens", payload: { token_source: "provider", total_tokens: total, ...payload } });

  it("a retried step counts both attempts in tokens (usage records) and turns (terminals, a failed attempt's error terminal included)", () => {
    let m: MetricsMap = {};
    m = applyRecordToMetrics(m, rec({ handle: "a-step", action: "dispatch.start" }), idx, "m1");
    m = applyRecordToMetrics(m, usageRec(100), idx, "m1");
    m = applyRecordToMetrics(m, rec({ handle: "a-step", action: "dispatch.error", payload: { total_turns: 2, total_tokens: 7777 } }), idx, "m1");
    m = applyRecordToMetrics(m, rec({ handle: "a-step", action: "dispatch.start" }), idx, "m1");
    m = applyRecordToMetrics(m, usageRec(150), idx, "m1");
    m = applyRecordToMetrics(m, rec({ handle: "a-step", action: "dispatch.complete", payload: { total_turns: 3, total_tokens: 7777 } }), idx, "m1");
    const d = stepDisplayMetrics(m["a-step"]);
    expect(d.turns).toBe(5);
    expect(d.tokens).toBe(250);
  });

  it("a map step's tokens are its usage records once, whatever its per-item and aggregate step results say", () => {
    let m: MetricsMap = {};
    m = applyRecordToMetrics(m, rec({ handle: "a-step", action: "dispatch.start" }), idx, "m1");
    for (const [i, t] of [10, 20, 30].entries()) {
      m = applyRecordToMetrics(m, usageRec(t, { call_kind: "map_item", index: i }), idx, "m1");
      m = applyRecordToMetrics(m, rec({ handle: "a-step", action: "dispatch.complete", payload: { item_index: i, total_turns: 1, total_tokens: t } }), idx, "m1");
      m = applyRecordToMetrics(m, rec({ handle: "a-step", action: "step.result", payload: { kind: "dispatch.map", item_index: i, total_tokens: t } }), idx, "m1");
    }
    m = applyRecordToMetrics(m, rec({ handle: "a-step", action: "step.result", payload: { kind: "dispatch.map", items_in: 3, total_tokens: 60 } }), idx, "m1");
    const d = stepDisplayMetrics(m["a-step"]);
    expect(d.tokens).toBe(60);
    expect(d.turns).toBe(3);
  });

  it("a step result's total is never read for tokens", () => {
    let m: MetricsMap = {};
    m = applyRecordToMetrics(m, rec({ handle: "a-step", action: "dispatch.start" }), idx, "m1");
    m = applyRecordToMetrics(m, rec({ handle: "a-step", action: "step.result", payload: { kind: "k", total_tokens: 700 } }), idx, "m1");
    expect(stepDisplayMetrics(m["a-step"]).tokens).toBe(0);
  });

  it("the utility part of a step's usage is named beside its total", () => {
    let m: MetricsMap = {};
    m = applyRecordToMetrics(m, rec({ handle: "a-step", action: "dispatch.start" }), idx, "m1");
    m = applyRecordToMetrics(m, usageRec(100), idx, "m1");
    m = applyRecordToMetrics(m, usageRec(30, { call_kind: "compaction", purpose: "utility" }), idx, "m1");
    expect(stepDisplayMetrics(m["a-step"])).toMatchObject({ tokens: 130, utility: 30 });
  });

  it("the server's finalized turns and the folded terminals are not added together", () => {
    // The seed and the fold read the same records; the display takes the larger.
    let m = seedMetricsFromGraph({}, { nodes: [{ steps: [{ id: "a-step", turnsFinal: 7, startedTs: "2026-01-01T00:00:00Z" }] }] } as never);
    for (const turns of [3, 4]) {
      m = applyRecordToMetrics(m, rec({ handle: "a-step", action: "dispatch.start" }), idx, "m1");
      m = applyRecordToMetrics(m, rec({ handle: "a-step", action: "dispatch.complete", payload: { total_turns: turns } }), idx, "m1");
    }
    expect(stepDisplayMetrics(m["a-step"]).turns).toBe(7);
  });

  it("a step with no usage record is unmeasured: its complete's total is not read", () => {
    let m: MetricsMap = {};
    m = applyRecordToMetrics(m, rec({ handle: "a-step", action: "dispatch.start" }), idx, "m1");
    m = applyRecordToMetrics(m, rec({ handle: "a-step", action: "dispatch.complete", payload: { total_tokens: 500, total_turns: 3 } }), idx, "m1");
    expect(stepDisplayMetrics(m["a-step"]).tokens).toBe(0);
  });

  // Either dispatch terminal closes the step's span.
  it.each(["dispatch.error", "dispatch.complete"])("a `%s` terminal sets the step's end", (action) => {
    let m: MetricsMap = {};
    m = applyRecordToMetrics(m, rec({ handle: "a-step", action: "dispatch.start" }), idx, "m1");
    m = applyRecordToMetrics(m, rec({ handle: "a-step", action, ts: "2026-08-19T00:00:09Z" }), idx, "m1");
    expect(m["a-step"].endTs).toBe(Date.parse("2026-08-19T00:00:09Z"));
  });

  // A map step holds one execution per item; item 1 finishing is not the
  // step finishing. Only the step's own bookend ends a step that has one.
  it("a bookended step is still running after its first item's dispatch terminal", () => {
    let m: MetricsMap = {};
    const at = (s: number) => `2026-08-19T00:00:0${s}Z`;
    m = applyRecordToMetrics(m, rec({ handle: "a-step", action: "step.start", ts: at(0) }), idx, "m1");
    for (const i of [1, 2, 3]) m = applyRecordToMetrics(m, rec({ handle: "a-step", action: "dispatch.start", ts: at(i) }), idx, "m1");
    m = applyRecordToMetrics(m, rec({ handle: "a-step", action: "dispatch.complete", ts: at(4) }), idx, "m1");
    expect(m["a-step"].endTs).toBe(0);
    m = applyRecordToMetrics(m, rec({ handle: "a-step", action: "step.complete", ts: at(9) }), idx, "m1");
    expect(m["a-step"].endTs).toBe(Date.parse(at(9)));
  });

  it("returns the SAME map reference when a record changes nothing", () => {
    let m: MetricsMap = {};
    m = applyRecordToMetrics(m, rec({ handle: "a-step", action: "dispatch.start" }), idx, "m1");
    const m2 = applyRecordToMetrics(m, rec({ handle: "unrelated-step", action: "dispatch.turn" }), idx, "m1");
    expect(m2).toBe(m);
  });

  it("tool-call count tracks the authoritative tool_calls_so_far when present", () => {
    let m: MetricsMap = {};
    m = applyRecordToMetrics(m, rec({ handle: "a-step", action: "dispatch.start" }), idx, "m1");
    m = applyRecordToMetrics(m, rec({ handle: "a-step", action: "dispatch.tool", payload: { tool_calls_so_far: 7 } }), idx, "m1");
    expect(stepDisplayMetrics(m["a-step"]).tools).toBe(7);
  });

  it("(#1640) a heartbeat record that moves NO counter still advances lastTs, through the REAL fold — not a hand-constructed MetricsMap", () => {
    // `stepMeterFor liveness` (below) proves `stepMeterFor` reads `lastTs`
    // correctly by hand-building a `MetricsMap` with `lastTs` already set —
    // a valid unit test of THAT function, but it never proves this port's
    // OWN `applyRecordToMetrics` (a from-scratch reimplementation of
    // legacy's imperative reducer, per this module's own doc) still
    // advances `lastTs` for a record that touches no other field. That is
    // the exact mechanism #1640 fixed: a heartbeat with no accompanying
    // token/turn/tool/terminal action must still count as "heard from",
    // or a slow-but-alive seat's generating pulse goes dark early.
    let m: MetricsMap = {};
    m = applyRecordToMetrics(m, rec({ handle: "a-step", action: "dispatch.start", ts: "2026-08-19T00:00:00Z" }), idx, "m1");
    const afterStart = m;
    const startLastTs = afterStart["a-step"].lastTs;

    // An action `applyRecordToMetrics` doesn't recognize as tok/turn/tool/
    // complete/stepResult/start/terminal — a pure heartbeat.
    m = applyRecordToMetrics(m, rec({ handle: "a-step", action: "wibble.heartbeat", ts: "2026-08-19T00:05:00Z" }), idx, "m1");

    expect(m, "a changed lastTs must produce a NEW map reference (the no-op guard's own contract)").not.toBe(afterStart);
    expect(m["a-step"].lastTs).toBeGreaterThan(startLastTs);
    expect(m["a-step"].lastTs).toBe(Date.parse("2026-08-19T00:05:00Z"));
    // Genuinely no counter moved — only the liveness signal.
    expect(m["a-step"].tokRun).toBe(afterStart["a-step"].tokRun);
    expect(m["a-step"].turnRun).toBe(afterStart["a-step"].turnRun);
    expect(m["a-step"].toolRun).toBe(afterStart["a-step"].toolRun);
    expect(m["a-step"].startTs).toBe(afterStart["a-step"].startTs);
    expect(m["a-step"].endTs).toBe(afterStart["a-step"].endTs);
  });
});

describe("seedMetricsFromGraph", () => {
  it("seeds finalized totals and takes the max against a live value already climbing", () => {
    const g: MissionGraph = { ...baseGraph(), nodes: [PHASE, { ...TASK_A, steps: [{ ...TASK_A.steps![0], tokensFinal: 900, turnsFinal: 4 }] }, TASK_B] };
    let m: MetricsMap = { "a-step": { tokRun: 950, tokFinal: 0, tokUtilityRun: 0, tokUtilityFinal: 0, turnRun: 0, turnFinal: 0, turnsEnded: 0, toolRun: 0, toolFinal: 0, startTs: 0, endTs: 0, lastTs: 0 } };
    m = seedMetricsFromGraph(m, g);
    expect(m["a-step"].tokFinal).toBe(900);
    // The live running sum is untouched, and `stepDisplayMetrics` takes the
    // larger of it and the server's total (both sum the same usage records,
    // so they are never added).
    expect(stepDisplayMetrics(m["a-step"]).tokens).toBe(950);
  });

  it("is a no-op (same reference) when nothing in the graph has any backfill data", () => {
    const m: MetricsMap = {};
    expect(seedMetricsFromGraph(m, baseGraph())).toBe(m);
  });
});

describe("hasNoMetricsData", () => {
  it("returns true for exactly one of the 16 falsy/truthy combinations: all four falsy", () => {
    // Bit i selects the truthy sample for field i; the expression
    // `!tf && !nf && !cf && !st` is true only when every operand is falsy.
    const TRUTHY = { tokensFinal: 123, turnsFinal: 7, toolsFinal: 3, startedMs: 1_700_000_000_000 };
    for (let bits = 0; bits < 16; bits++) {
      const m = {
        tokensFinal: bits & 1 ? TRUTHY.tokensFinal : 0,
        turnsFinal: bits & 2 ? TRUTHY.turnsFinal : 0,
        toolsFinal: bits & 4 ? TRUTHY.toolsFinal : 0,
        startedMs: bits & 8 ? TRUTHY.startedMs : 0,
      };
      expect(hasNoMetricsData(m)).toBe(bits === 0);
    }
  });
});

describe("missionTotals", () => {
  it("sums every step's own figure (no local/cloud/unknown split)", () => {
    const m: MetricsMap = {
      a: { tokRun: 0, tokFinal: 100, tokUtilityRun: 0, tokUtilityFinal: 0, turnRun: 0, turnFinal: 1, turnsEnded: 0, toolRun: 0, toolFinal: 0, startTs: 0, endTs: 0, lastTs: 0 },
      b: { tokRun: 0, tokFinal: 50, tokUtilityRun: 0, tokUtilityFinal: 0, turnRun: 0, turnFinal: 1, turnsEnded: 0, toolRun: 0, toolFinal: 0, startTs: 0, endTs: 0, lastTs: 0 },
      c: { tokRun: 0, tokFinal: 30, tokUtilityRun: 0, tokUtilityFinal: 0, turnRun: 0, turnFinal: 1, turnsEnded: 0, toolRun: 0, toolFinal: 0, startTs: 0, endTs: 0, lastTs: 0 },
    };
    const tot = missionTotals(m);
    expect(tot).toEqual({ total: 180, turns: 3 });
  });
});

describe("formatting helpers", () => {
  it("fmtTok compacts large numbers", () => {
    expect(fmtTok(0)).toBe("0");
    expect(fmtTok(999)).toBe("999");
    expect(fmtTok(1500)).toBe("1.5k");
    expect(fmtTok(15000)).toBe("15k");
    // (#2919) Uppercase, the same letter as every other count in the app;
    // the lowercase `m` was a mission-graph.html inheritance no golden pins.
    expect(fmtTok(2_500_000)).toBe("2.5M");
  });

  it("(#2919) fmtTok hands the thousands arm over where its zero decimals would round to 1000k", () => {
    expect(fmtTok(999_499)).toBe("999k");
    expect(fmtTok(999_500)).toBe("1.0M"); // never "1000k"
    expect(fmtTok(999_999)).toBe("1.0M");
    expect(fmtTok(1_000_000)).toBe("1.0M");
    // The one-decimal step at 10k is a width edge, not a unit change:
    // 9,999 prints "10.0k", 10,000 prints "10k".
    expect(fmtTok(9_949)).toBe("9.9k");
    expect(fmtTok(9_999)).toBe("10.0k");
    expect(fmtTok(10_000)).toBe("10k");
  });

  it("fmtModel strips the darkmux namespace and any leading vendor path", () => {
    expect(fmtModel("darkmux:qwen/qwen3.6-27b")).toBe("qwen3.6-27b");
    expect(fmtModel("plain-model")).toBe("plain-model");
    expect(fmtModel(undefined)).toBe("");
  });

  it("tsToMs detects seconds vs milliseconds epochs", () => {
    expect(tsToMs(1_700_000_000)).toBe(1_700_000_000_000); // seconds -> ms
    expect(tsToMs(1_700_000_000_000)).toBe(1_700_000_000_000); // already ms
    expect(tsToMs("2026-08-19T00:00:00Z")).toBe(Date.parse("2026-08-19T00:00:00Z"));
    expect(tsToMs(undefined)).toBe(0);
    expect(tsToMs("not a date")).toBe(0);
  });

  it("hhmmss renders a local HH:MM:SS clock, empty for an unparseable ts", () => {
    expect(hhmmss("not a date")).toBe("");
    expect(hhmmss(Date.now())).toMatch(/^\d{2}:\d{2}:\d{2}$/);
  });

  it("stepLead falls back label -> kind -> 'step'; stepSeat pulls the colon suffix", () => {
    expect(stepLead({ id: "s", label: "", kind: "dispatch.unit", status: "planned" as const })).toBe("dispatch.unit");
    expect(stepSeat("dispatch.unit:seat-1")).toBe("seat-1");
    expect(stepSeat("dispatch.summary")).toBe("");
  });
});

// (#2269) A finished step's row showed no time at all — the meter's timer
// exists only while generating — so a task's step list read as a set of
// token counts with no idea which step took the hour.
describe("stepMeterFor wall time (#2269)", () => {
  const T0 = 1_756_900_000_000;
  const base = { tokRun: 0, tokFinal: 10, tokUtilityRun: 0, tokUtilityFinal: 0, turnRun: 0, turnFinal: 1, turnsEnded: 0, toolRun: 0, toolFinal: 0 };
  it("a completed step carries its wall time (end − start) and is not generating", () => {
    const step = { id: "s", label: "u-0001", kind: "dispatch.internal", status: "complete" as const };
    const m = { ...base, startTs: T0, endTs: T0 + 335_000, lastTs: T0 + 335_000 };
    const meter = stepMeterFor(step, { s: m }, T0 + 900_000);
    expect(meter.generating).toBe(false);
    expect(meter.elapsedMs).toBe(0);
    expect(meter.wallMs).toBe(335_000);
  });
  it("a running step's wall time is start → now, the same number the pulse shows", () => {
    const step = { id: "s", label: "u-0002", kind: "dispatch.internal", status: "running" as const };
    const m = { ...base, startTs: T0, endTs: 0, lastTs: T0 + 40_000 };
    const meter = stepMeterFor(step, { s: m }, T0 + 45_000, new Map([["s", "open"]]));
    expect(meter.generating).toBe(true);
    expect(meter.wallMs).toBe(45_000);
    expect(meter.elapsedMs).toBe(45_000);
  });
  it("falls back to the node's own timestamps when the metrics stream has none", () => {
    const step = { id: "s", label: "u-0003", kind: "dispatch.internal", status: "complete" as const, startedTs: T0, completedTs: T0 + 120_000 };
    expect(stepMeterFor(step, {}, T0 + 500_000).wallMs).toBe(120_000);
  });
  it("a step that never started has no wall time", () => {
    const step = { id: "s", label: "u-0004", kind: "dispatch.internal", status: "planned" as const };
    expect(stepMeterFor(step, {}, T0).wallMs).toBe(0);
  });
});

// (#3195) A step admitted with its wave but queued for its endpoint's call
// slot: the scheduler writes `step.queue.wait` when it is queued and
// `step.queue.resume` when it takes the slot. It reads waiting until then,
// and its work timer starts at the resume, not at its `step.start`.
describe("a step queued for its call slot (#3195)", () => {
  const T0 = Date.parse("2026-08-19T00:00:00Z");
  const iso = (ms: number) => new Date(ms).toISOString();
  const at = (action: string, ms: number) => rec({ action, ts: iso(ms), handle: "b-step", session_id: "task-b", mission_id: "m1" });
  const planned = (): MissionGraph => {
    const g = baseGraph();
    return { ...g, nodes: g.nodes.map((n) => (n.id === "b" ? { ...n, steps: [{ ...n.steps![0], status: "planned" as const }] } : n)) };
  };
  const stepStatus = (g: MissionGraph) => g.nodes.find((n) => n.id === "b")!.steps![0].status;
  const fold = (records: NormRecord[]) => foldFlowRecords(planned(), records, indexGraph(planned()), "m1");
  const queued = [at("step.start", T0), at("step.queue.wait", T0)];
  const resumed = [...queued, at("step.queue.resume", T0 + 600_000), at("dispatch.start", T0 + 601_000)];

  it("reads waiting from its wait until it takes the slot, then running, then its terminal", () => {
    expect(stepStatus(fold(queued))).toBe("waiting");
    expect(stepStatus(fold(resumed))).toBe("running");
    expect(stepStatus(fold([...resumed, at("step.complete", T0 + 660_000)]))).toBe("complete");
  });

  // The server's snapshot of a step admitted but not yet dispatching:
  // `running` by the scheduler's word, marked `waiting`.
  type WireGraph = Parameters<typeof shownGraph>[0];
  const wire = (waiting: boolean): WireGraph => {
    const g = planned();
    const step = { id: "b-step", label: "Dispatch", kind: "dispatch.single_shot", status: "running" as const, waiting };
    // The fixture's other rows carry no `waiting`, so they are wire rows too.
    return { ...g, generated_at_ms: T0 + 1_000, nodes: g.nodes.map((n) => (n.id === "b" ? { ...n, steps: [step] } : n)) } as WireGraph;
  };
  const wireWaiting = () => wire(true);

  it("a step the server marks waiting reads waiting; the server's word stands for the rest", () => {
    const shown = shownGraph(wireWaiting());
    expect(stepStatus(shown)).toBe("waiting");
    expect(shown.nodes.find((n) => n.id === "a")!.steps![0].status).toBe("complete");
    // A server that marks nothing (older than #3195) reads as it did.
    const unmarked = wire(false);
    expect(shownGraph(unmarked)).toBe(unmarked);
    expect(stepStatus(shownGraph(unmarked))).toBe("running");
  });

  it("a page loaded during the wait (the snapshot says waiting) reads running at the step's resume", () => {
    const snap = shownGraph(wireWaiting());
    const folded = foldFlowRecords(snap, resumed, indexGraph(snap), "m1");
    expect(stepStatus(folded)).toBe("running");
  });

  it("a wait never reopens a step that already ended", () => {
    expect(stepStatus(fold([at("step.start", T0), at("step.complete", T0 + 1_000), at("step.queue.wait", T0 + 2_000)]))).toBe("complete");
  });

  const meter = (records: NormRecord[], status: "waiting" | "running", now: number) => {
    const idx = indexGraph(planned());
    const metrics = records.reduce<MetricsMap>((m, r) => applyRecordToMetrics(m, r, idx, "m1"), {});
    const step = { id: "b-step", label: "Dispatch", kind: "dispatch.single_shot", status };
    return stepMeterFor(step, metrics, now, new Map([["b-step", "open"]]));
  };

  it("a waiting step has no start of its own until it takes the slot", () => {
    const idx = indexGraph(planned());
    const fold = (records: NormRecord[]) => records.reduce<MetricsMap>((m, r) => applyRecordToMetrics(m, r, idx, "m1"), {});
    expect(fold(queued)["b-step"].startTs).toBe(0);
    expect(fold(resumed)["b-step"].startTs).toBe(T0 + 600_000);
  });

  it("the mission's span still counts from its first step's admission, waits included", () => {
    // Every step waited (a local wave loading its model): the mission
    // header shows the whole, from the admission, not from the first work.
    const idx = indexGraph(planned());
    const metrics = resumed.reduce<MetricsMap>((m, r) => applyRecordToMetrics(m, r, idx, "m1"), {});
    expect(missionSpan(metrics).start).toBe(T0);
  });

  it("a waiting step shows no work timer, however long it has waited", () => {
    const m = meter(queued, "waiting", T0 + 600_000);
    expect(m.generating).toBe(false);
    expect(m.elapsedMs).toBe(0);
    expect(m.wallMs).toBe(0);
  });

  it("the meter says a waiting step waits", () => {
    expect(meter(queued, "waiting", T0 + 600_000).waiting).toBe(true);
    expect(meter(resumed, "running", T0 + 660_000).waiting).toBe(false);
  });

  it("a step whose records name no wait still counts from its true start, the snapshot's", () => {
    // A step whose wait no record names (its start record is its admission)
    // but whose snapshot carries the instant its dispatch began.
    const idx = indexGraph(planned());
    const metrics = [at("step.start", T0)].reduce<MetricsMap>((m, r) => applyRecordToMetrics(m, r, idx, "m1"), {});
    const step = { id: "b-step", label: "Dispatch", kind: "dispatch.single_shot", status: "running" as const, startedTs: (T0 + 600_000) / 1000 };
    const seeded = seedMetricsFromGraph(metrics, { nodes: [{ ...TASK_B, steps: [step] }] });
    expect(stepMeterFor(step, seeded, T0 + 660_000, new Map([["b-step", "open"]])).elapsedMs).toBe(60_000);
  });

  it("once it takes the slot, its timer counts from then, not from its admission", () => {
    const m = meter(resumed, "running", T0 + 660_000);
    expect(m.generating).toBe(true);
    expect(m.elapsedMs).toBe(60_000);
  });
});

// The meter is a projection of the step's run lifecycle (`stepPhasesAt`),
// the rule every surface judges a run by, fed the records the graph
// attributes to the step.
describe("stepMeterFor liveness", () => {
  const step = { id: "a-step", label: "Shell", kind: "dispatch.internal", status: "running" as const };
  const T0 = Date.parse("2026-08-19T00:00:00Z");
  const iso = (ms: number) => new Date(ms).toISOString();
  const meterAt = (raw: RawRecord[], now: number) => {
    const byStep = recordsByStep(raw.map((r) => rec({ handle: "a-step", session_id: "task-a", ...r })), indexGraph(baseGraph()), "m1");
    return stepMeterFor(step, {}, now, stepPhasesAt(byStep, now, DEFAULT_POLICY));
  };

  it("shows a generating pulse while the last signal is within the liveness window", () => {
    expect(meterAt([{ action: "dispatch.start", ts: iso(T0) }, { action: "dispatch.turn", ts: iso(T0 + 4_000) }], T0 + 5_000).generating).toBe(true);
  });

  it("stops claiming 'generating' once the last signal is older than the liveness window (a hard-killed dispatch)", () => {
    expect(meterAt([{ action: "dispatch.start", ts: iso(T0) }], T0 + DEFAULT_POLICY.staleAfterMs + 1_000).generating).toBe(false);
  });

  it("keeps generating through an announced budget wait, as the run page does", () => {
    const records = [{ action: "dispatch.start", ts: iso(T0) }, { action: "budget.wait", ts: iso(T0 + 1_000), payload: { wait_ms: 1800000 } }];
    expect(meterAt(records, T0 + 25 * 60_000).generating).toBe(true);
  });

  it("is not generating once its run closed, whatever the node status says", () => {
    const records = [{ action: "dispatch.start", ts: iso(T0) }, { action: "dispatch.complete", ts: iso(T0 + 2_000) }];
    expect(meterAt(records, T0 + 3_000).generating).toBe(false);
  });

  it("stays generating while any of its concurrent items is still working, whatever another item's terminal says", () => {
    // A step fanning out items (`dispatch.map`, review's seats and draws):
    // each item's dispatch runs on its own session, all attributed to the
    // step. Item 1 finishing is not the step finishing while item 2 works.
    const s = (sec: number) => iso(T0 + sec * 1000);
    const records = [
      { action: "step.start", ts: s(0), session_id: "task-a" },
      { action: "dispatch.start", ts: s(1), session_id: "item-1" },
      { action: "dispatch.start", ts: s(2), session_id: "item-2" },
      { action: "dispatch.complete", ts: s(10), session_id: "item-1" },
      { action: "dispatch.turn", ts: s(20), session_id: "item-2" },
    ];
    expect(meterAt(records, T0 + 30_000).generating).toBe(true);
  });

  it("is closed once its own step terminal lands, even while an item's session lacks its terminal", () => {
    const s = (sec: number) => iso(T0 + sec * 1000);
    const records = [
      { action: "step.start", ts: s(0), session_id: "task-a" },
      { action: "dispatch.start", ts: s(1), session_id: "item-1" },
      { action: "dispatch.turn", ts: s(5), session_id: "item-1" },
      { action: "step.complete", ts: s(10), session_id: "task-a" },
    ];
    expect(meterAt(records, T0 + 20_000).generating).toBe(false);
    const byStep = recordsByStep(records.map((r) => rec({ handle: "a-step", ...r })), indexGraph(baseGraph()), "m1");
    expect(stepPhasesAt(byStep, T0 + 20_000, DEFAULT_POLICY).get("a-step")).toBe("closed");
  });

  it("before its step terminal lands, an item in flight keeps it generating", () => {
    const s = (sec: number) => iso(T0 + sec * 1000);
    const records = [
      { action: "step.start", ts: s(0), session_id: "task-a" },
      { action: "dispatch.start", ts: s(1), session_id: "item-1" },
      { action: "dispatch.turn", ts: s(5), session_id: "item-1" },
      { action: "step.complete", ts: s(40), session_id: "task-a" },
    ];
    expect(meterAt(records, T0 + 20_000).generating).toBe(true);
  });

  it("is not generating with no records of its own", () => {
    expect(meterAt([], T0).generating).toBe(false);
  });
});

describe("drawnEdges / phaseOrderEdges", () => {
  it("drops contains edges (drawn by phase-container enclosure) and synthesizes phase-order edges", () => {
    const g = baseGraph();
    const drawn = drawnEdges(g.edges, g.nodes);
    expect(drawn.some((e) => e.kind === "contains")).toBe(false);
    expect(drawn.some((e) => e.kind === "depends_on")).toBe(true);
  });

  it("produces zero phase-order edges for a single-phase mission", () => {
    expect(phaseOrderEdges([PHASE])).toHaveLength(0);
  });

  it("produces N-1 consecutive phase-order edges for N phases, ordered by depth", () => {
    const p2: GraphNode = { id: "p2", label: "Adjudicate", kind: "phase", status: "planned" as const, depth: 1 };
    const p3: GraphNode = { id: "p3", label: "Report", kind: "phase", status: "planned" as const, depth: 2 };
    const edges = phaseOrderEdges([p3, PHASE, p2]);
    expect(edges.map((e) => [e.source, e.target])).toEqual([
      ["p1", "p2"],
      ["p2", "p3"],
    ]);
  });
});

// (#3017) Cross-machine order is the hub's receive order, never a writer's own
// clock. darkbook's clock runs 10 minutes slow: its live retry carries EARLIER
// timestamps than the failed attempt on the studio, but the hub received it
// later (a higher `hub_id`).
describe("a slow-clock peer's retry (#3017)", () => {
  const M = "m1";
  const studio = (ts: string, action: string, hub: string) =>
    rec({ ts, hub_id: hub, machine_id: "studio", session_id: "sS", action, payload: { step_id: "s1" } });
  const darkbook = (ts: string, action: string, hub: string) =>
    rec({ ts, hub_id: hub, machine_id: "darkbook", session_id: "sD", action, payload: { step_id: "s1" } });
  const records = () => [
    studio("2026-08-19T10:00:00Z", "dispatch.start", "1000-0"),
    studio("2026-08-19T10:00:05Z", "dispatch.error", "1001-0"),
    darkbook("2026-08-19T09:50:30Z", "dispatch.start", "1002-0"),
    darkbook("2026-08-19T09:51:00Z", "dispatch.turn", "1003-0"),
  ];

  it("the live retry is the step's session, not the failed attempt the studio's clock favors", () => {
    expect(stepDispatchSessions(records(), M).s1).toBe("sD");
  });

  it("without hub ids the same records fall back to each record's own time", () => {
    const bare = records().map((r) => rec({ ...r, hub_id: undefined, hub: undefined, payload: r.payload }));
    expect(stepDispatchSessions(bare, M).s1).toBe("sS");
  });

  it("the step shows the retry running, not a ~9.5 minute span stitched across two clocks", () => {
    const g = baseGraph();
    const idx = indexGraph({ ...g });
    let m: MetricsMap = {};
    for (const r of [...records()].sort(byReceiveOrder)) {
      m = applyRecordToMetrics(m, { ...r, handle: "a-step", payload: {} } as NormRecord, idx, M);
    }
    const s = m["a-step"];
    expect(s.endTs, "the retry has not ended").toBe(0);
    expect(s.startTs).toBe(Date.parse("2026-08-19T09:50:30Z"));
  });
});

// (#3017 review) /flow-mission mixes hub-stamped records with this machine's
// unstamped day-file ones. Every record has ONE receive key (its hub id, else
// its own time), so the order stays total and a step still folds start-first.
describe("a window mixing stamped and unstamped records (#3017)", () => {
  const M = "m1";
  const idx = indexGraph(baseGraph());
  const fold = (rs: NormRecord[]) => {
    let m: MetricsMap = {};
    for (const r of [...rs].sort(byReceiveOrder)) m = applyRecordToMetrics(m, r, idx, M);
    return m["a-step"];
  };

  it("an unstamped start older than a stamped turn still folds first, so the turns count", () => {
    const start = rec({ ts: "2026-08-19T10:00:00Z", handle: "a-step", action: "dispatch.start" });
    const turns = [1, 2, 3].map((n) =>
      rec({ ts: `2026-08-19T10:3${n}:00Z`, hub_id: `${Date.parse("2026-08-19T10:30:00Z") + n * 1000}-0`, handle: "a-step", action: "dispatch.turn", payload: { turns_so_far: n } }),
    );
    expect(fold([...turns, start]).turnRun).toBe(3);
  });

  it("a stamped live retry after an UNSTAMPED failed attempt is still recognized as the retry", () => {
    const failed = [
      rec({ ts: "2026-08-19T10:00:00Z", handle: "a-step", action: "dispatch.start" }),
      rec({ ts: "2026-08-19T10:00:05Z", handle: "a-step", action: "dispatch.error" }),
    ];
    // darkbook's clock is 10 minutes slow; the hub received this AFTER the failure.
    const retry = rec({ ts: "2026-08-19T09:50:30Z", hub_id: `${Date.parse("2026-08-19T10:01:00Z")}-0`, handle: "a-step", action: "dispatch.start" });
    const s = fold([retry, ...failed]);
    expect(s.endTs, "the retry has not ended").toBe(0);
    expect(s.startTs).toBe(Date.parse("2026-08-19T09:50:30Z"));
  });

  it("an older step whose dispatches ran one after another keeps its whole span", () => {
    const s = fold([
      rec({ ts: "2026-08-19T10:00:00Z", handle: "a-step", action: "dispatch.start" }),
      rec({ ts: "2026-08-19T10:00:10Z", handle: "a-step", action: "dispatch.complete" }),
      rec({ ts: "2026-08-19T10:00:20Z", handle: "a-step", action: "dispatch.start" }),
      rec({ ts: "2026-08-19T10:00:40Z", handle: "a-step", action: "dispatch.complete" }),
    ]);
    expect(s.startTs).toBe(Date.parse("2026-08-19T10:00:00Z"));
    expect(s.endTs).toBe(Date.parse("2026-08-19T10:00:40Z"));
  });
});

describe("isDispatchFamily (#2223): the evidence stepDispatchSessions keys on", () => {
  const actionOf = (action: string) => rec({ action }).action;
  it("admits dispatch work, known or not, and refuses bookkeeping/telemetry", () => {
    for (const yes of ["dispatch.start", "dispatch.complete", "dispatch.turn", "dispatch.tool", "dispatch.cycle.suspected"]) {
      expect(isDispatchFamily(actionOf(yes))).toBe(true);
    }
    for (const no of ["step.start", "step.result", "mission.start", "phase.start", "telemetry.tokens", "dispatched", "compaction"]) {
      expect(isDispatchFamily(actionOf(no))).toBe(false);
    }
    expect(isDispatchFamily(undefined)).toBe(false);
  });
});

describe("stepDispatchSessions (#2223) — the step drill-in's route to the dispatch detail view", () => {
  const M = "m1";

  it("maps a generic-launch step: its own step session IS the real dispatch", () => {
    // The regression the adversarial review caught: a `dispatch.internal`
    // step dispatches under its own step session. A filter on the session
    // id's spelling would make the drill-in inert on every generic
    // `mission launch <config>` mission; dispatch evidence is the key.
    const map = stepDispatchSessions(
      [
        rec({ session_id: "m1.step.s1", action: "dispatch.start", payload: { step_id: "s1" } }),
        rec({ session_id: "m1.step.s1", action: "dispatch.complete", payload: { step_id: "s1" } }),
      ],
      M,
    );
    expect(map.s1).toBe("m1.step.s1");
  });

  it("maps a crew-of-one step through its pinned crew-dispatch session", () => {
    const map = stepDispatchSessions(
      [
        rec({ session_id: "crew-dispatch-coder-1788254029192466-0", action: "dispatch.start", payload: { step_id: "s1" } }),
        rec({ session_id: "crew-dispatch-coder-1788254029192466-0", action: "dispatch.complete", payload: { step_id: "s1" } }),
      ],
      M,
    );
    expect(map.s1).toBe("crew-dispatch-coder-1788254029192466-0");
  });

  it("leaves a step with only NON-dispatch records unmapped — dispatch EVIDENCE is the discriminator", () => {
    // A procedural step: real records, real session, step_id stamped — but
    // nothing attests model-dispatch work, so the caller keeps #2189's
    // scoping rather than routing to a detail view with no dispatch in it.
    const map = stepDispatchSessions(
      [
        rec({ session_id: "step-s1", action: "step.start", payload: { step_id: "s1" } }),
        rec({ session_id: "step-s1", action: "step.result", payload: { step_id: "s1" } }),
        rec({ session_id: "step-s1", action: "telemetry.tokens", payload: { step_id: "s1" } }),
      ],
      M,
    );
    expect(map).toEqual({});
  });

  it("picks the LATEST attempt on a retried step, not the loudest — a looped-then-killed attempt out-emits the successful retry", () => {
    // The failure emits many turn records EARLY; the retry emits few, LATE.
    // Frequency picks the failure; recency picks the step's current state.
    const early = (n: number) => `2026-08-19T00:00:0${n}Z`;
    const map = stepDispatchSessions(
      [
        rec({ ts: early(1), session_id: "crew-dispatch-looped-0", action: "dispatch.turn", payload: { step_id: "s1" } }),
        rec({ ts: early(2), session_id: "crew-dispatch-looped-0", action: "dispatch.turn", payload: { step_id: "s1" } }),
        rec({ ts: early(3), session_id: "crew-dispatch-looped-0", action: "dispatch.turn", payload: { step_id: "s1" } }),
        rec({ ts: early(4), session_id: "crew-dispatch-looped-0", action: "dispatch.error", payload: { step_id: "s1" } }),
        rec({ ts: "2026-08-19T00:01:00Z", session_id: "crew-dispatch-retry-0", action: "dispatch.start", payload: { step_id: "s1" } }),
        rec({ ts: "2026-08-19T00:01:05Z", session_id: "crew-dispatch-retry-0", action: "dispatch.complete", payload: { step_id: "s1" } }),
      ],
      M,
    );
    expect(map.s1).toBe("crew-dispatch-retry-0");
  });

  it("prefers records tagged with THIS mission over null-mission records, so a day-file leak cannot outrank ours", () => {
    // Foreign records reaching this function are null-mission by
    // construction (recordInMission excludes a DIFFERENT mission_id, and
    // its last-resort step-id match admits only untagged records). Ours,
    // when tagged, must win regardless of recency or volume.
    const map = stepDispatchSessions(
      [
        rec({ ts: "2026-08-19T09:00:00Z", session_id: "crawl-foreign-1", action: "dispatch.start", payload: { step_id: "s1" } }),
        rec({ ts: "2026-08-19T09:00:01Z", session_id: "crawl-foreign-1", action: "dispatch.turn", payload: { step_id: "s1" } }),
        rec({ ts: "2026-08-19T08:00:00Z", mission_id: M, session_id: "crew-dispatch-ours-0", action: "dispatch.start", payload: { step_id: "s1" } }),
      ],
      M,
    );
    expect(map.s1).toBe("crew-dispatch-ours-0");
  });

  it("excludes records positively tagged with a DIFFERENT mission (defense in depth under recordInMission)", () => {
    const map = stepDispatchSessions(
      [rec({ mission_id: "other", session_id: "crew-dispatch-x-0", action: "dispatch.start", payload: { step_id: "s1" } })],
      M,
    );
    expect(map).toEqual({});
  });

  it("keeps steps independent — one step's dispatch never leaks onto another", () => {
    const map = stepDispatchSessions(
      [
        rec({ session_id: "crew-dispatch-a-0", action: "dispatch.start", payload: { step_id: "s1" } }),
        rec({ session_id: "crew-dispatch-b-0", action: "dispatch.start", payload: { step_id: "s2" } }),
      ],
      M,
    );
    expect(map).toEqual({ s1: "crew-dispatch-a-0", s2: "crew-dispatch-b-0" });
  });
});

describe("buildStepHeaderFields reads the newest record first", () => {
  it("an untimed record's value is used only when no timed record carries one", () => {
    const step = { id: "s", label: "s", kind: "dispatch.unit", status: "running" as const };
    const recs = [
      rec({ ts: "2026-08-19T00:00:01Z", payload: { rule: "OLD" } }),
      rec({ ts: "not-a-time", payload: { rule: "BAD" } }),
      rec({ ts: "2026-08-19T00:00:02Z", payload: { rule: "NEW" } }),
    ];
    const rule = (rs: NormRecord[]) => buildStepHeaderFields(step, {}, 0, rs).find((f) => f.key === "rule")?.value;
    expect(rule(recs)).toBe("NEW");
    expect(rule([recs[1]])).toBe("BAD");
  });
});

describe("withFailedSteps", () => {
  const DEGRADED = new Map([["a-step", "degraded" as const]]);
  const ok: GraphNode = { ...TASK_A, id: "ok", steps: [{ id: "ok-step", label: "Shell", kind: "procedural.shell", status: "complete" }] };
  const graphOf = (...nodes: GraphNode[]): MissionGraph => ({ mission_id: "m", mission_status: "finalized", nodes, edges: [] }) as unknown as MissionGraph;
  const statuses = (g: MissionGraph) => g.nodes.map((n) => [n.id, n.status, ...(n.steps ?? []).map((s) => s.status)]);

  it("marks the step, its task and its phase, and counts the phase's tasks", () => {
    const g = withFailedSteps(graphOf(PHASE, TASK_A, ok), DEGRADED);
    expect(statuses(g)).toEqual([["p1", "degraded"], ["a", "degraded", "degraded"], ["ok", "complete", "complete"]]);
    expect(g.nodes[0].statusNote).toBe("1 complete · 1 degraded");
  });

  it("gives a phase of one uniform outcome no count, and keeps the counts the server gave", () => {
    expect(withFailedSteps(graphOf(PHASE, TASK_A), DEGRADED).nodes[0].statusNote).toBeUndefined();
    const mixed: GraphNode = { ...PHASE, status: "degraded", statusNote: "1 complete · 1 errored" };
    expect(withFailedSteps(graphOf(mixed, TASK_A), DEGRADED).nodes[0]).toBe(mixed);
  });

  it("marks one whose every execution failed as an error, with its task, and rolls its phase up as the server does", () => {
    const error = new Map([["a-step", "error" as const]]);
    const g = withFailedSteps(graphOf(PHASE, TASK_A, ok), error);
    expect(statuses(g)).toEqual([["p1", "degraded"], ["a", "error", "error"], ["ok", "complete", "complete"]]);
    expect(g.nodes[0].statusNote).toBe("1 complete · 1 errored");
    const alone = withFailedSteps(graphOf(PHASE, TASK_A), error).nodes[0];
    expect([alone.status, alone.statusNote]).toEqual(["error", undefined]);
    const both = withFailedSteps(graphOf(PHASE, TASK_A, ok), new Map([...error, ["ok-step", "degraded" as const]])).nodes[0];
    expect([both.status, both.statusNote]).toEqual(["degraded", "1 degraded · 1 errored"]);
  });

  it("a task with one step of each is an error", () => {
    const two: GraphNode = { ...TASK_A, steps: [TASK_A.steps![0], { ...TASK_A.steps![0], id: "a-2" }] };
    expect(statuses(withFailedSteps(graphOf(PHASE, two), new Map([["a-step", "error" as const], ["a-2", "degraded" as const]])))[1]).toEqual(["a", "error", "error", "degraded"]);
  });

  it("never overrides a status other than complete, and changes nothing with no failed step", () => {
    const failed: GraphNode = { ...TASK_A, status: "error", steps: [{ ...TASK_A.steps![0], status: "error" }] };
    expect(statuses(withFailedSteps(graphOf({ ...PHASE, status: "running" }, failed), DEGRADED))).toEqual([["p1", "running"], ["a", "error", "error"]]);
    const g = graphOf(PHASE, TASK_A);
    expect(withFailedSteps(g, new Map())).toBe(g);
  });

  it("leaves a task still running a later step, and another phase, as they are", () => {
    const going: GraphNode = { ...TASK_A, status: "running", steps: [TASK_A.steps![0], { id: "a-2", label: "Shell", kind: "procedural.shell", status: "running" }] };
    const p2: GraphNode = { ...PHASE, id: "p2" };
    const other: GraphNode = { ...ok, parentId: "p2" };
    expect(statuses(withFailedSteps(graphOf({ ...PHASE, status: "running" }, going, p2, other), DEGRADED))).toEqual([
      ["p1", "running"],
      ["a", "running", "degraded", "running"],
      ["p2", "complete"],
      ["ok", "complete", "complete"],
    ]);
    expect(statuses(withFailedSteps(graphOf(PHASE, TASK_A, p2, other), DEGRADED))[2]).toEqual(["p2", "complete"]);
  });
});
