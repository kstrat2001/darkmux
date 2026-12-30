import { describe, it, expect } from "vitest";
import { pageWallMs, sessionLifecycle, stepLogRecords, stepsWithFailedWork } from "./executions";
import { DEFAULT_POLICY, NO_PRESENCE, toRunState } from "./lifecycle";
import { sessionRun } from "./runRef";
import { buildActivityTimeline } from "../lenses/fleet/timeline";
import { normAll, type RawRecord } from "../testing/records";

const T0 = Date.parse("2026-01-01T00:00:00Z");
const at = (sec: number) => new Date(T0 + sec * 1000).toISOString();

/** One item of a step: its bookends in `sid`, five seconds long. */
const item = (x: string, step: string, index: number | undefined, from: number, ok = true, sid = "m1.task.t"): RawRecord[] =>
  [
    { ts: at(from), action: "dispatch.start", session_id: sid, mission_id: "m1", execution_id: x, machine_uid: "u1", machine_id: "mac", handle: "coder", payload: { step_id: step, item_index: index } },
    { ts: at(from + 5), action: ok ? "dispatch.complete" : "dispatch.error", session_id: sid, mission_id: "m1", execution_id: x, machine_uid: "u1", payload: { step_id: step, total_turns: 1, wall_ms: 5400 } },
  ] as unknown as RawRecord[];

describe("the timeline bar of a session of several executions", () => {
  it("shows the status its own page does, over the whole span", () => {
    const data = normAll([...item("a", "verify", 0, 0), ...item("b", "verify", 1, 10, false), ...item("c", "verify", 2, 20)]);
    const now = T0 + 60_000;
    const tl = buildActivityTimeline(data, new Map(), ["u1"], new Set(), now, now, 60);
    const bars = tl.lanes.flatMap((l) => l.bars);
    expect(bars).toHaveLength(1);
    expect(bars[0].status).toBe("degraded");
    // From the first item's start (a minute into the hour's window), not the last's.
    expect(bars[0].leftPct).toBeCloseTo((59 / 60) * 100, 1);
  });
});

describe("the timeline bar of a stopped execution under an open step", () => {
  const rec = (sec: number, action: string, payload: object = {}, x?: string) => ({ ts: at(sec), action, handle: "verify", session_id: "m1.task.t", mission_id: "m1", machine_uid: "u1", execution_id: x, payload }) as unknown as RawRecord;
  const barOf = (raw: RawRecord[]) => {
    const now = T0 + 60_000;
    const bars = buildActivityTimeline(normAll(raw), new Map(), ["u1"], new Set(), now, now, 60).lanes.flatMap((l) => l.bars);
    expect(bars).toHaveLength(1);
    return [bars[0].status, bars[0].abandonReason];
  };
  const inFlight = item("b", "verify", 1, 10).slice(0, 1);

  it.each([
    ["session.end", {}, "noterminal"],
    ["budget.stop", { reason: "interrupt" }, "aborted"],
    ["mission.abort", {}, "aborted"],
    ["dispatch.error", { step_id: "verify", stop_reason: "interrupt" }, "aborted"],
  ])("%s ends it, alone and in a map", (action, payload, why) => {
    const stop = rec(15, action, payload, action === "dispatch.error" ? "b" : undefined);
    expect(barOf([rec(0, "step.start"), ...inFlight, stop])).toEqual(["abandoned", why]);
    expect(barOf([rec(0, "step.start"), ...item("a", "verify", 0, 1), ...inFlight, stop])).toEqual(["abandoned", why]);
  });

  it("ends with its mission", () => {
    const abort = { ...rec(17, "mission.abort"), session_id: "m1.run" } as RawRecord;
    expect(barOf([rec(0, "step.start"), ...item("a", "verify", 0, 1), ...item("b", "verify", 1, 10), abort])).toEqual(["abandoned", "aborted"]);
  });

  it("a finished item leaves it going until the step ends", () => {
    expect(barOf([rec(0, "step.start"), ...item("a", "verify", 0, 1), ...item("b", "verify", 1, 10)])).toEqual(["running", undefined]);
  });
});

describe("a session's lifecycle at a playhead", () => {
  const bookend = (sec: number, action: string) => ({ ts: at(sec), action, handle: "verify", session_id: "m1.task.t", mission_id: "m1" }) as unknown as RawRecord;
  const at18 = (raw: RawRecord[]) => {
    const t = T0 + 18_000;
    const data = normAll(raw);
    return toRunState(sessionLifecycle(data, sessionRun(data, "m1.task.t", t)!, t, DEFAULT_POLICY, NO_PRESENCE)).status;
  };
  it("does not count an item that has not started yet", () => {
    expect(at18([...item("a", "verify", 0, 0, false), ...item("b", "verify", 1, 10, false), ...item("c", "verify", 2, 20)])).toBe("error");
  });
  it.each(["session.end", "mission.abort"])("does not read its %s early", (action) => {
    const end = { ...bookend(26, action), session_id: action === "session.end" ? "m1.task.t" : "m1.run" } as RawRecord;
    expect(at18([bookend(0, "step.start"), ...item("a", "verify", 0, 0), ...item("b", "verify", 1, 10), end])).toBe("running");
  });
  it("does not read the step's own ending early", () => {
    expect(at18([bookend(0, "step.start"), ...item("a", "verify", 0, 0), ...item("b", "verify", 1, 10), ...item("c", "verify", 2, 20), bookend(26, "step.complete")])).toBe("running");
  });
});

describe("the measured duration of a run page", () => {
  const wall = (raw: RawRecord[], step: string | null) => {
    const data = normAll(raw);
    return pageWallMs(data, sessionRun(data, "m1.task.t", Infinity)!, step);
  };
  it("is the one execution's own, and none over several", () => {
    expect(wall(item("a", "draft", undefined, 0), null)).toBe(5400);
    const two = [...item("a", "draft", undefined, 0), ...item("b", "judge", undefined, 10)];
    expect(wall(two, null)).toBeNull();
    expect(wall(two, "draft")).toBe(5400);
  });
});

describe("a step page's event log", () => {
  const host = { ts: at(3), action: "machine.telemetry", machine_uid: "u1" } as unknown as RawRecord;
  const lifecycle = { ts: at(0), action: "mission.start", mission_id: "m1" } as unknown as RawRecord;
  const bookend = (sec: number, action: string, step: string) => ({ ts: at(sec), action, handle: step, session_id: "m1.task.t", mission_id: "m1" }) as unknown as RawRecord;
  // The next step's start lands in the attempt before it: it names its own step.
  const data = normAll([lifecycle, host, ...item("a", "draft", undefined, 0), bookend(8, "step.start", "judge"), bookend(8, "step.start", "render"), ...item("b", "judge", undefined, 10), ...item("c", "judge", undefined, 20, true, "adhoc-2")]);

  it("lists that step's records from every session, with the host samples", () => {
    const log = stepLogRecords(data, "m1", "judge")!;
    expect(log.map((r) => r.execution_id ?? r.action)).toEqual(["machine.telemetry", "step.start", "b", "b", "c", "c"]);
    expect(stepLogRecords(data, "m1", "draft")!.map((r) => r.execution_id ?? r.action)).toEqual(["machine.telemetry", "a", "a"]);
  });

  it("leaves out another mission's records of a reused session and step name", () => {
    const other = [bookend(40, "step.start", "judge")].map((r) => ({ ...r, mission_id: "m2" }) as RawRecord);
    expect(stepLogRecords([...data, ...normAll(other)], "m1", "judge")).toHaveLength(6);
  });

  it("is null for a step no execution names", () => {
    expect(stepLogRecords(data, "m1", "nope")).toBeNull();
  });
});

describe("the steps a mission's graph shows failed work in", () => {
  const bookend = (sec: number, action: string, step: string) => ({ ts: at(sec), action, handle: step, session_id: "m1.task.t", mission_id: "m1" }) as unknown as RawRecord;
  const map = (step: string, oks: boolean[], end: string | null) => [
    bookend(0, "step.start", step),
    ...oks.flatMap((ok, i) => item(`${step}${i}`, step, i, 1 + i * 6, ok)),
    ...(end ? [bookend(30, end, step)] : []),
  ];
  const failedIn = (raw: RawRecord[]) => [...stepsWithFailedWork(normAll(raw), "m1")];

  it("are the ones that completed though some or all of their work failed, as their own page reads them", () => {
    expect(failedIn(map("some", [true, false, true], "step.complete"))).toEqual([["some", "degraded"]]);
    expect(failedIn(map("only", [false], "step.complete"))).toEqual([["only", "error"]]);
    expect(failedIn(map("none", [true, true], "step.complete"))).toEqual([]);
    expect(failedIn(map("going", [true, false], null))).toEqual([]);
  });

  it("leave out one whose failed item recovered, and another mission's", () => {
    expect(failedIn([...map("again", [false], null), ...item("x", "again", 0, 12), bookend(30, "step.complete", "again")])).toEqual([]);
    expect(failedIn(map("some", [true, false], "step.complete").map((r) => ({ ...r, mission_id: "m2" }) as RawRecord))).toEqual([]);
  });

  it("do not take a step running beside one for its own second run", () => {
    const beside = [bookend(0, "step.start", "a"), ...item("a0", "a", 0, 1), bookend(8, "step.start", "b"), ...item("a1", "a", 1, 10, false), bookend(20, "step.complete", "a")];
    expect(failedIn(beside)).toEqual([["a", "degraded"]]);
  });

  it("are found in one pass over the steps' records, not one per step", () => {
    const steps = Array.from({ length: 60 }, (_, i) => `s${i}`);
    const data = normAll(steps.flatMap((s) => map(s, [true, false], "step.complete")));
    let reads = 0;
    for (const r of data.filter((r) => String(r.action).startsWith("step."))) {
      const handle = r.handle;
      Object.defineProperty(r, "handle", { get: () => (reads++, handle) });
    }
    expect(stepsWithFailedWork(data, "m1").size).toBe(60);
    expect(reads).toBeLessThan(steps.length * 2 * 5);
  });

  it("include one whose failed draw names its step on its live records alone", () => {
    const raw = [bookend(0, "step.start", "crawl"), ...item("d1", "crawl", undefined, 1, true, "adhoc-1"), ...item("d2", "crawl", undefined, 10, false, "adhoc-2"), bookend(20, "step.complete", "crawl")];
    // What a draw in a session of its own records: its bookends name no step.
    const draws = raw.flatMap((r) => {
      if (!String(r.action).startsWith("dispatch.")) return [r];
      const bare = { ...r, payload: { ...(r.payload as object), step_id: undefined } } as unknown as RawRecord;
      return r.action === "dispatch.start" ? [bare, { ...r, action: "dispatch.turn", payload: { step_id: "crawl", turn_seq: 1 } } as unknown as RawRecord] : [bare];
    });
    expect(failedIn(draws)).toEqual([["crawl", "degraded"]]);
  });
});
