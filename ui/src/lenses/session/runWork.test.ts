import { describe, it, expect } from "vitest";
import { runRegions } from "./sessionRun";
import { applyRecordToMetrics, type GraphIndex, type MetricsMap } from "../mission/graph";
import { flowToRenderModel } from "../../lib/flow";
import { normAll, type RawRecord } from "../../testing/records";

/** What `dispatch.map` and `dispatch.single_shot` write: every item or step
 *  of a task opens its own execution in the task's ONE session. */
const T0 = Date.parse("2026-01-01T00:00:00Z");
const at = (sec: number) => new Date(T0 + sec * 1000).toISOString();
const SID = "m1.task.review";

interface Spec {
  x: string;
  step?: string;
  item?: number;
  sid?: string;
  from: number;
  ok?: boolean;
  /** No terminal yet. */
  open?: boolean;
  tokens?: number;
  /** A dispatch in a session that is not the step's own: its bookends name no
   *  step, only its live records do. */
  unnamed?: boolean;
  /** Its live records: none for one that died before its first turn. */
  live?: boolean;
  exit?: number;
  context?: Record<string, unknown>;
}

function execution({ x, step = "verify", item, sid = SID, from, ok = true, open = false, tokens = 1000, unnamed = false, live = true, exit, context }: Spec): RawRecord[] {
  const base = { session_id: sid, mission_id: "m1", execution_id: x, machine_id: "macbook" };
  const named = unnamed ? {} : { step_id: step };
  const usage = { step_id: step, context, call_kind: "single_shot", purpose: "work", token_source: "provider", prompt_tokens: tokens - 100, completion_tokens: 100 };
  const start = { ...base, ts: at(from), action: "dispatch.start", handle: "code-reviewer", model: "darkmux:m", payload: { ...named, context, ...(item === undefined ? {} : { kind: "dispatch.map", item_index: item }) } };
  const spent = { ...base, ts: at(from + 4), action: "telemetry.tokens", category: "telemetry", source: "tokens", payload: usage };
  const end = ok
    ? { ...base, ts: at(from + 5), action: "dispatch.complete", payload: { ...named, total_turns: 1, wall_ms: 5000 } }
    : { ...base, ts: at(from + 5), action: "dispatch.error", payload: { ...named, total_turns: live ? 1 : 0, wall_ms: 5000, exit_code: exit, error: "reply was not JSON" } };
  return [start, ...(live && !open ? [spent] : []), ...(open ? [] : [end])] as unknown as RawRecord[];
}

/** One draw of a unit step, as `dispatch.unit` runs it: a session of its own,
 *  its unit in every record's context. */
const draw = (n: number, from: number, over: Partial<Spec> = {}): RawRecord[] =>
  execution({ x: `d${n}`, step: "crawl", sid: n === 1 ? "m1.adhoc.crawler.r-u-1" : `m1.adhoc.crawler.r-u-1-d${n}`, from, unnamed: true, context: { source: "app", unit: "u-1", rule: { id: "r" } }, ...over });

const step = (sec: number, action: string, handle = "verify", payload: Record<string, unknown> = {}): RawRecord =>
  ({ ts: at(sec), action, handle, session_id: SID, mission_id: "m1", payload: { kind: "dispatch.map", ...payload } }) as unknown as RawRecord;

/** A map step of five items; `failed` names the ones that failed. */
const mapStep = (failed: number[], end = "step.complete"): RawRecord[] => [
  step(0, "step.start"),
  ...[0, 1, 2, 3, 4].flatMap((i) => execution({ x: `e${i}`, item: i, from: i * 10 + 1, ok: !failed.includes(i) })),
  step(50, end, "verify", end === "step.error" ? { cause: "all 5 item(s) failed" } : {}),
];

const pageAt = (raw: RawRecord[], stepId: string | null, sec: number, sid = SID) =>
  runRegions(flowToRenderModel(normAll(raw)), sid, T0 + sec * 1000, true, null, null, undefined, undefined, null, undefined, null, true, stepId);
const page = (raw: RawRecord[], stepId: string | null = null) => pageAt(raw, stepId, 60);
const tile = (v: ReturnType<typeof page>, label: string) => v.metrics.find((m) => m.label === label)?.value;

describe("the run page of a map step", () => {
  it("one failed item is never hidden by the items that succeeded after it", () => {
    const v = page(mapStep([1]));
    expect(v.header.status).toBe("degraded");
    expect(v.header.pillLabel).toBe("DEGRADED");
  });

  it("its turns, tokens and active time are every item's, the ones its step row shows", () => {
    const raw = mapStep([1]);
    const v = page(raw);
    expect(tile(v, "TURNS")).toBe("5");
    expect(tile(v, "TOKENS IN")).toBe("4.50k");
    expect(tile(v, "TOKENS OUT")).toBe("500");
    expect(tile(v, "ACTIVE TIME")).toBe("0:25");
    const idx: GraphIndex = { nodeIds: new Set(["verify"]), stepToTask: { verify: "review" }, stepIds: new Set(["verify"]), taskIds: new Set(["review"]), phaseIds: new Set() };
    const row = normAll(raw).reduce<MetricsMap>((m, r) => applyRecordToMetrics(m, r, idx, "m1"), {});
    expect(row.verify).toMatchObject({ turnsEnded: 5, tokRun: 5000 });
  });

  it("lists every item with its own outcome and why it failed", () => {
    const v = page(mapStep([1]));
    expect(v.work?.heading).toBe("5 items · 1 failed");
    expect(v.work?.rows.map((r) => [r.label, r.state.status, r.turns, r.tokens])).toEqual([
      ["item 0", "complete", 1, 1000],
      ["item 1", "error", 1, 1000],
      ["item 2", "complete", 1, 1000],
      ["item 3", "complete", 1, 1000],
      ["item 4", "complete", 1, 1000],
    ]);
    expect(v.work?.rows[1].error).toBe("reply was not JSON");
  });

  it("all items good reads complete; all failed reads error, with the step's cause", () => {
    expect(page(mapStep([])).header.status).toBe("complete");
    const v = page(mapStep([0, 1, 2, 3, 4], "step.error"));
    expect(v.header.status).toBe("error");
    expect(v.briefLines.map((l) => l.text)).toContain("all 5 item(s) failed");
  });

  it("a step the operator stopped reads aborted, though its finished items completed", () => {
    const raw = mapStep([]).slice(0, -1);
    const v = page([...raw, step(50, "step.error", "verify", { cause: "stopped", stop_reason: "operator" })]);
    expect(v.header).toMatchObject({ status: "abandoned", abandonReason: "aborted" });
  });

  it("is still running between two items, and until its step ends", () => {
    const soFar = mapStep([]).slice(0, 1 + 3 * 2);
    const v = pageAt(soFar, null, 18);
    expect(v.header.status).toBe("running");
    expect(tile(v, "TURNS")).toBe("2");
  });

  it("an item still in flight reads running beside one that already failed", () => {
    const v = pageAt([step(0, "step.start"), ...execution({ x: "e0", item: 0, from: 1, ok: false }), ...execution({ x: "e1", item: 1, from: 10, open: true })], null, 12);
    expect(v.header.status).toBe("running");
    expect(v.work?.rows.map((r) => r.state.status)).toEqual(["error", "running"]);
  });

  it("a step gone quiet with no ending is abandoned, never complete", () => {
    const v = pageAt(mapStep([]).slice(0, -1), null, 24 * 3600);
    expect(v.header.status).toBe("abandoned");
  });
});

describe("the figures of a page of several executions", () => {
  const extra = (x: string, sec: number, over: Record<string, unknown>): RawRecord => ({ ts: at(sec), session_id: SID, mission_id: "m1", execution_id: x, handle: "code-reviewer", ...over }) as unknown as RawRecord;
  const two = (...more: RawRecord[]) => [step(0, "step.start"), ...execution({ x: "a", item: 0, from: 1 }), ...execution({ x: "b", item: 1, from: 20 }), ...more, step(30, "step.complete")];

  it("a session still beating holds a quiet step open between items", () => {
    const quiet = two().slice(0, -1);
    const held = runRegions(flowToRenderModel(normAll(quiet)), SID, T0 + 24 * 3600_000, true, null, null, new Set([SID]), undefined, null, undefined, null, true, null);
    expect(held.header.status).toBe("running");
  });

  it("items in flight at the same time are both running", () => {
    const v = pageAt([step(0, "step.start"), ...execution({ x: "a", item: 0, from: 1, open: true }), ...execution({ x: "b", item: 1, from: 2, open: true })], null, 12);
    expect(v.work?.rows.map((r) => r.state.status)).toEqual(["running", "running"]);
  });

  it("an item cut off and run again is not running", () => {
    const v = pageAt([step(0, "step.start"), ...execution({ x: "a", item: 0, from: 1, open: true }), ...execution({ x: "b", item: 1, from: 2 }), ...execution({ x: "c", item: 0, from: 9 })], null, 16);
    expect(v.work?.rows.map((r) => [r.superseded, r.state.status])).toEqual([[true, "abandoned"], [false, "complete"], [false, "complete"]]);
  });

  it("a command step in the task's session is not an execution", () => {
    const v = page([step(0, "step.start", "render"), step(1, "step.complete", "render", { later_step_planned: true }), ...two().map((r) => ({ ...r, ts: at((Date.parse(String(r.ts)) - T0) / 1000 + 2) }) as RawRecord), step(40, "step.start", "collect"), step(41, "step.complete", "collect")]);
    expect(v.work?.heading).toBe("2 items");
    expect(v.header.status).toBe("complete");
  });

  it("divides its tokens by the time its items ran, not the waits between them", () => {
    // 200 tokens over two 5-second items, 24 seconds apart end to end.
    expect(page(two()).finishedTokRate).toEqual({ average: "20", sub: "avg · wall clock" });
  });

  it("pairs each execution's turns with its own tokens", () => {
    const turn = (x: string, sec: number, tokens: number) => [
      extra(x, sec, { action: "dispatch.turn", payload: { step_id: "verify", turn_seq: 1, generation_ms: 1000 } }),
      extra(x, sec, { action: "telemetry.tokens", category: "telemetry", source: "tokens", payload: { step_id: "verify", call_kind: "turn", purpose: "work", turn_seq: 1, completion_tokens: tokens } }),
    ];
    expect(page(two(...turn("a", 3, 40), ...turn("b", 22, 60))).finishedTokRate?.average).toBe("50");
  });

  it("states no one item's workspace changes as the step's", () => {
    const done = { action: "dispatch.complete", payload: { step_id: "verify", total_turns: 1, workspace_changes: { files_changed: 2 } } };
    const raw = two().map((r) => (r.action === "dispatch.complete" ? ({ ...r, ...done } as unknown as RawRecord) : r));
    expect(page(raw).briefLines.map((l) => l.text).join()).not.toContain("2 files");
    const one = [step(0, "step.start"), ...raw.slice(1, 4), step(30, "step.complete")];
    expect(page(one).briefLines.map((l) => l.text).join()).toContain("2 files");
  });

  it("shows no one item's prompt as the step's", () => {
    const raw = two().map((r) => (r.action === "dispatch.start" ? ({ ...r, payload: { ...(r.payload as object), prompt: "check it" } } as unknown as RawRecord) : r));
    expect(page(raw).disclosures).toEqual([]);
    expect(page([step(0, "step.start"), ...raw.slice(1, 4), step(30, "step.complete")]).disclosures).toHaveLength(1);
  });

  it("lists a model each item recorded as loaded once", () => {
    const load = (x: string, sec: number) => extra(x, sec, { category: "telemetry", source: "lms", action: "telemetry.lms", fields: { event: "load", model: "m", gb: 20 } });
    expect(page(two(load("a", 2), load("b", 21))).modelTrackLines).toEqual(["m · 20GB · primary"]);
  });

  it("times a signal from the first item's start", () => {
    const finding = extra("b", 25, { category: "telemetry", source: "detector", fields: { severity: "warn", kind: "cycle", detail: "repeated" } });
    expect(page(two(finding)).signalGroups[0].signals[0].offsetLabel).toBe("+0:24");
  });

  it("counts the live channel's samples once, for the session's latest item", () => {
    const beat = (sec: number, chars: number) => extra("b", sec, { action: "dispatch.turn.heartbeat", payload: { turn_seq: 1, sampled_at_ms: T0 + sec * 1000, generated_chars: chars, cumulative_chars: chars } });
    const live = { version: 1, bySession: new Map([[SID, normAll([beat(10, 400), beat(12, 1200)])]]), utility: [] };
    const rateOf = (raw: RawRecord[]) =>
      runRegions(flowToRenderModel(normAll(raw)), SID, T0 + 12_000, true, null, live, undefined, undefined, null, undefined, null, true, null).liveTokScope?.tokensPerSec;
    const b = execution({ x: "b", item: 1, from: 9, open: true });
    expect(rateOf(b)).toBeGreaterThan(0);
    expect(rateOf([...execution({ x: "a", item: 0, from: 8, open: true }), ...b])).toBe(rateOf(b));
  });

  it("never borrows its mission's figures while its own items have none yet", () => {
    const other = execution({ x: "z", step: "other", sid: "m1.step.other", from: 1 });
    const v = pageAt([...other, step(0, "step.start"), ...execution({ x: "a", item: 0, from: 8, open: true }), ...execution({ x: "b", item: 1, from: 9, open: true })], null, 12);
    expect(tile(v, "TOKENS IN")).toBe("—");
  });
});

describe("the run page and an item that ran again", () => {
  it("a recovered item is not failed and not a second item; its spend counts once each", () => {
    const raw = [
      step(0, "step.start"),
      ...execution({ x: "a", item: 0, from: 1, ok: false }),
      ...execution({ x: "b", item: 1, from: 10 }),
      ...execution({ x: "c", item: 0, from: 20 }),
      step(30, "step.complete"),
    ];
    const v = page(raw);
    expect(v.header.status).toBe("complete");
    expect(v.work?.heading).toBe("2 items · 1 run again");
    expect(v.work?.rows.map((r) => r.superseded)).toEqual([true, false, false]);
    expect(tile(v, "TURNS")).toBe("3");
    expect(tile(v, "TOKENS OUT")).toBe("300");
  });

  it("a whole step run again after it failed is judged by the rerun", () => {
    const first = [step(0, "step.start"), ...execution({ x: "a", item: 0, from: 1, ok: false }), ...execution({ x: "b", item: 1, from: 10, ok: false }), step(20, "step.error", "verify", { cause: "all failed" })];
    // The second run covers one item: the first run's item 1 must not linger.
    const again = [step(30, "step.start"), ...execution({ x: "c", item: 0, from: 31 }), step(40, "step.complete")];
    const v = page([...first, ...again], "verify");
    expect(v.header.status).toBe("complete");
    expect(v.work?.heading).toBe("1 item · 2 run again");
  });

  it("a map item's own retries are calls of its one execution", () => {
    const raw = [step(0, "step.start"), ...execution({ x: "a", item: 0, from: 1 }), ...execution({ x: "b", item: 1, from: 10 }), step(30, "step.complete")];
    raw.splice(2, 0, { ...raw[2], ts: at(3) } as RawRecord);
    const v = page(raw);
    expect(v.work?.heading).toBe("2 items");
    expect(tile(v, "TURNS")).toBe("2");
    expect(tile(v, "TOKENS OUT")).toBe("300");
  });

  it("a session dispatched into twice still shows its latest run alone", () => {
    const start = (x: string, sec: number): RawRecord => ({ ts: at(sec), session_id: "s", execution_id: x, action: "dispatch.start", handle: "coder" }) as RawRecord;
    const end = (x: string, sec: number, ok: boolean): RawRecord => ({ ts: at(sec), session_id: "s", execution_id: x, action: ok ? "dispatch.complete" : "dispatch.error", payload: { total_turns: 2, wall_ms: 5000 } }) as RawRecord;
    const v = pageAt([start("a", 0), end("a", 5, false), start("b", 10), end("b", 15, true)], null, 60, "s");
    expect(v.header.status).toBe("complete");
    expect(v.work).toBeNull();
    expect(tile(v, "TURNS")).toBe("2");
  });
});

describe("the run page of steps that share a task's session", () => {
  const raw = [
    step(0, "step.start", "draft"),
    ...execution({ x: "d", step: "draft", from: 1, ok: false }),
    step(8, "step.error", "draft", { cause: "draft failed", later_step_planned: true }),
    step(9, "step.start", "judge"),
    ...execution({ x: "j", step: "judge", from: 10 }),
    step(20, "step.complete", "judge"),
  ];

  it("opened from a step, shows that step alone", () => {
    const draft = page(raw, "draft");
    expect(draft.header.status).toBe("error");
    expect(tile(draft, "TURNS")).toBe("1");
    expect(draft.work).toBeNull();
    expect(page(raw, "judge").header.status).toBe("complete");
  });

  it("opened with no step, a failed step is not hidden by the one after it", () => {
    const v = page(raw);
    expect(v.header.status).toBe("degraded");
    expect(v.header.role).toBe("DRAFT + JUDGE");
    expect(v.work?.heading).toBe("2 steps · 1 failed");
    expect(v.work?.rows.map((r) => r.label)).toEqual(["draft", "judge"]);
  });

  it("a step no execution names falls back to the session", () => {
    expect(page(raw, "nope").work?.heading).toBe("2 steps · 1 failed");
  });
});

describe("the run page of a step whose draws have sessions of their own", () => {
  const D1 = "m1.adhoc.crawler.r-u-1";

  it("keeps two draws' flags on the same turn number apart", () => {
    const flag = (x: string, sid: string, sec: number) =>
      ({ ts: at(sec), session_id: sid, mission_id: "m1", execution_id: x, handle: "crawler", action: "dispatch.checkpoint", payload: { step_id: "crawl", turn_seq: 2, checkpoint: 1, verdict: "conclude" } }) as unknown as RawRecord;
    const v = pageAt([...draw(1, 1), flag("d1", D1, 3), ...draw(2, 10), flag("d2", `${D1}-d2`, 12)], "crawl", 60, D1);
    expect(v.signalGroups.find((g) => g.kind === "repetition")?.count).toBe(2);
  });

  it("covers every draw, each its own row", () => {
    const v = pageAt([step(0, "step.start", "crawl"), ...draw(1, 1), ...draw(2, 10), ...draw(3, 20, { ok: false }), step(26, "step.error", "crawl", { cause: "unit u-1 ended `error` on draw 3 of 3" })], "crawl", 60, D1);
    expect(v.work?.heading).toBe("3 executions · 1 failed");
    expect(v.header.status).toBe("error");
    expect(tile(v, "TURNS")).toBe("3");
  });

  it("lists a draw that failed before its first turn, which no record ties to the step", () => {
    const v = pageAt([step(0, "step.start", "crawl"), ...draw(1, 1), ...draw(2, 10, { ok: false, live: false })], "crawl", 16, D1);
    expect(v.work?.rows.map((r) => r.state.status)).toEqual(["complete", "error"]);
  });

  it("never takes in another unit's draw, nor one two steps could own", () => {
    const u2 = { source: "app", unit: "u-2", rule: { id: "r" } };
    const other = draw(9, 5, { sid: "m1.adhoc.crawler.r-u-2", live: false, context: u2 });
    expect(pageAt([...draw(1, 1), ...draw(2, 10), ...other], "crawl", 60, D1).work?.rows).toHaveLength(2);
    const shared = draw(8, 0, { step: "recheck", sid: "m1.adhoc.other" });
    const lost = draw(7, 40, { sid: "m1.adhoc.lost", ok: false, live: false });
    expect(pageAt([...shared, ...draw(1, 1), ...draw(2, 10), ...lost], "crawl", 60, D1).work?.rows).toHaveLength(2);
  });

  it("a unit launched again keeps its sessions: every draw is listed in the order it ran", () => {
    const again = [...draw(1, 30, { x: "r1" }), ...draw(2, 40, { x: "r2" })];
    const v = pageAt([step(0, "step.start", "crawl"), ...draw(1, 1), ...draw(2, 10, { ok: false }), step(16, "step.error", "crawl", { cause: "draw 2 failed" }), step(29, "step.start", "crawl"), ...again, step(46, "step.complete", "crawl")], "crawl", 60, D1);
    expect(v.work?.rows.map((r) => [r.key, r.superseded])).toEqual([[`${D1}:0`, true], [`${D1}-d2:0`, true], [`${D1}:1`, false], [`${D1}-d2:1`, false]]);
    expect(v.header.status).toBe("complete");
  });

  it("a peer's second try after a failure is that execution run again", () => {
    const raw = [
      step(0, "step.start", "code"),
      ...execution({ x: "p1", step: "code", sid: "m1.step.code", from: 1, ok: false }),
      ...execution({ x: "p2", step: "code", sid: "peer-2", from: 10, unnamed: true }),
      step(20, "step.complete", "code"),
    ];
    const v = pageAt(raw, "code", 60, "m1.step.code");
    expect(v.header.status).toBe("complete");
    expect(v.work?.heading).toBe("1 execution · 1 run again");
  });
});

/** Every way an execution's session records an end that is not its own result. */
const STOPS: readonly (readonly [string, Record<string, unknown>, string])[] = [
  ["session.end", {}, "noterminal"],
  ["budget.stop", { reason: "interrupt" }, "aborted"],
  ["budget.stop", {}, "noterminal"],
  ["mission.abort", {}, "aborted"],
  ["dispatch.error", { stop_reason: "interrupt" }, "aborted"],
];

describe("an execution that was stopped under a step still open", () => {
  const stop = (sec: number, action: string, payload: object, x: string): RawRecord =>
    ({ ts: at(sec), action, session_id: SID, mission_id: "m1", ...(action.startsWith("dispatch.") ? { execution_id: x } : {}), payload }) as unknown as RawRecord;

  it.each(STOPS)("%s %j reads abandoned (%s), for one step and for a map, as its row does", (action, payload, abandonReason) => {
    const one = pageAt([step(0, "step.start"), ...execution({ x: "a", from: 1, open: true }), stop(9, action, payload, "a")], "verify", 12);
    expect(one.header).toMatchObject({ status: "abandoned", abandonReason });
    const map = pageAt([step(0, "step.start"), ...execution({ x: "a", item: 0, from: 1 }), ...execution({ x: "b", item: 1, from: 7, open: true }), stop(9, action, payload, "b")], "verify", 12);
    expect(map.header).toMatchObject({ status: "abandoned", abandonReason });
    expect(map.work?.rows[1].state).toMatchObject({ status: "abandoned", abandonReason });
  });

  it("a failed item does not end the step, alone or beside one that went well", () => {
    const bad = execution({ x: "b", item: 1, from: 7, ok: false });
    expect(pageAt([step(0, "step.start"), ...bad], "verify", 16).header.status).toBe("running");
    expect(pageAt([step(0, "step.start"), ...execution({ x: "a", item: 0, from: 1 }), ...bad], "verify", 16).header.status).toBe("running");
  });

  it.each(STOPS)("%s %j in the second its step started stops it too (%s)", (action, payload, abandonReason) => {
    const raw = [step(1, "step.start"), ...execution({ x: "a", from: 1, open: true }), stop(1, action, payload, "a")];
    expect(pageAt(raw, "verify", 3).header).toMatchObject({ status: "abandoned", abandonReason });
  });

  it("one held by a long budget wait is still in flight", () => {
    const wait = stop(2, "budget.wait", { wait_ms: 7_200_000 }, "a");
    expect(pageAt([step(0, "step.start"), ...execution({ x: "a", from: 1, open: true }), wait], "verify", 3600).header.status).toBe("running");
  });

  it("a step started again after the stop is running again", () => {
    const killed = [step(0, "step.start"), ...execution({ x: "a", item: 0, from: 1 }), ...execution({ x: "b", item: 1, from: 7, open: true }), stop(9, "session.end", {}, "b")];
    // Started again long after the stop: its own start is the newest sign of life.
    expect(pageAt([...killed, step(9000, "step.start")], "verify", 9002).header.status).toBe("running");
    const again = [...killed, step(20, "step.start"), ...execution({ x: "c", item: 0, from: 21, open: true })];
    const v = pageAt(again, "verify", 23);
    expect(v.header.status).toBe("running");
    expect(v.work?.rows.map((r) => r.superseded)).toEqual([true, true, false]);
  });
});

describe("a step that never recorded its own ending", () => {
  const two = [step(0, "step.start"), ...execution({ x: "a", item: 0, from: 1 }), ...execution({ x: "b", item: 1, from: 7 })];
  const ofMission = (sec: number, action: string, payload: object = {}) => ({ ts: at(sec), action, handle: "m1", session_id: "m1.run", mission_id: "m1", payload }) as unknown as RawRecord;
  const gone = (sec: number, sid = SID) => ({ ts: at(sec), action: "session.end", session_id: sid }) as unknown as RawRecord;
  const noterminal = { status: "abandoned", abandonReason: "noterminal" };
  const aborted = { status: "abandoned", abandonReason: "aborted" };

  it.each([
    ["mission.close", {}, noterminal],
    ["run.complete", {}, noterminal],
    ["run.error", { exit_code: 1 }, noterminal],
    ["run.error", { stop_reason: "interrupt" }, aborted],
    ["mission.abort", {}, aborted],
  ])("ends with its mission's %s %j, on the step's page and the session's", (action, payload, state) => {
    const going = [ofMission(0, "mission.start"), ...two];
    expect(pageAt(going, "verify", 16).header.status).toBe("running");
    const raw = [...going, ofMission(14, action, payload)];
    expect(pageAt(raw, "verify", 16).header).toMatchObject(state);
    expect(pageAt(raw, null, 16).header).toMatchObject(state);
  });

  it("keeps the first word its mission said on how it ended", () => {
    expect(pageAt([...two, ofMission(14, "mission.abort"), ofMission(15, "run.error", { exit_code: 1 })], "verify", 16).header).toMatchObject(aborted);
  });

  it("ends with its mission though an item recorded no ending", () => {
    const lost = execution({ x: "c", item: 2, from: 13, open: true });
    expect(pageAt([...two, ...lost, ofMission(14, "mission.abort")], "verify", 16).header).toMatchObject(aborted);
  });

  it("keeps the ending it did record, whatever its mission did after", () => {
    expect(pageAt([...two, step(13, "step.complete"), ofMission(14, "mission.abort")], "verify", 16).header.status).toBe("complete");
    expect(pageAt([...two, step(13, "step.error"), ofMission(14, "mission.abort")], "verify", 16).header.status).toBe("error");
  });

  it("ends with its session, once that is the last word of the item it ran last", () => {
    expect(pageAt(two, "verify", 16).header.status).toBe("running");
    expect(pageAt([...two, gone(14)], "verify", 16).header).toMatchObject(noterminal);
  });

  it("is judged by whichever came first, its session's end or its mission's", () => {
    expect(pageAt([...two, gone(14), ofMission(15, "mission.abort")], "verify", 16).header).toMatchObject(noterminal);
  });

  it("is not ended by the session of a draw that another followed", () => {
    const raw = [step(0, "step.start", "crawl"), ...draw(1, 1), ...draw(2, 10), gone(16, "m1.adhoc.crawler.r-u-1")];
    expect(pageAt(raw, "crawl", 18, "m1.adhoc.crawler.r-u-1-d2").header.status).toBe("running");
  });

  it("goes on in a mission launched again", () => {
    expect(pageAt([...two, ofMission(14, "mission.abort"), ofMission(20, "mission.start"), step(21, "step.start")], "verify", 22).header.status).toBe("running");
  });
});

describe("a step's ending over its execution's", () => {
  // The shape of a real coder step: the dispatch in its phase's session, its
  // step's bookends in the task's.
  const coder = (end: Partial<Spec>, cause: string) => [step(0, "step.start", "build"), ...execution({ x: "k", step: "build", sid: "m1.phase.build", from: 1, unnamed: true, ok: false, ...end }), step(7, "step.error", "build", { cause })];

  const turn = (sec: number) => ({ ts: at(sec), action: "dispatch.turn", session_id: "m1.phase.build", mission_id: "m1", execution_id: "k", payload: { step_id: "build", turn_seq: 1 } }) as unknown as RawRecord;
  const coderPage = (end: Partial<Spec>, cause: string) => pageAt(coder(end, cause), "build", 60, "m1.phase.build");
  const howItEnded = (v: ReturnType<typeof page>) => v.metrics.find((m) => m.label === "ACTIVE TIME")?.sub;

  it("keeps how the dispatch itself failed", () => {
    expect(howItEnded(coderPage({ exit: 1 }, "coder dispatch exited 1"))).toBe("errored (exit 1)");
    expect(howItEnded(coderPage({ exit: 137 }, "timed out"))).toBe("killed (exit 137)");
  });

  it("is the step's error when the dispatch itself went well, on the dispatch's own figures", () => {
    const v = coderPage({ ok: true }, "gate failed");
    expect(v.header.status).toBe("error");
    expect(howItEnded(v)).toBe("errored");
    // The dispatch's own five seconds, not the step's seven.
    expect(tile(v, "ACTIVE TIME")).toBe("0:05");
  });

  it("is the operator's stop when the step says so, whatever its dispatch exited with", () => {
    const raw = [...coder({ exit: 1 }, "stopped").slice(0, -1), step(7, "step.error", "build", { cause: "stopped", stop_reason: "operator" })];
    expect(pageAt(raw, "build", 60, "m1.phase.build").header).toMatchObject({ status: "abandoned", abandonReason: "aborted" });
  });

  it("keeps what the dispatch's own terminal says: its endpoint, and a clock that ran backwards", () => {
    const remote = coder({ exit: 1 }, "x").map((r) => (r.action === "dispatch.error" ? ({ ...r, payload: { ...(r.payload as object), endpoint: "api.example" } } as unknown as RawRecord) : r));
    expect(pageAt(remote, "build", 60, "m1.phase.build").briefLines.map((l) => l.text).join()).toContain("api.example");
    const skewed = coder({ exit: 1 }, "x").map((r) => (r.action === "dispatch.error" ? ({ ...r, ts: at(0) } as RawRecord) : r));
    expect(JSON.stringify(pageAt(skewed, "build", 60, "m1.phase.build").signalGroups)).toContain("skew");
  });

  it("is an error for a dispatch that left no terminal", () => {
    expect(pageAt([...coder({ open: true }, "lost it"), turn(3)], "build", 60, "m1.phase.build").header.status).toBe("error");
  });

  it("a completed step is not abandoned by a dispatch that recorded no terminal", () => {
    const lost = execution({ x: "b", item: 1, from: 7, open: true });
    const pageOf = (first: Partial<Spec>, end = "step.complete") => pageAt([step(0, "step.start"), ...execution({ x: "a", item: 0, from: 1, ...first }), ...lost, step(20, end, "verify", { later_step_planned: true })], "verify", 24 * 3600).header.status;
    expect(pageOf({})).toBe("complete");
    expect(pageOf({ ok: false })).toBe("degraded");
    const gone = { ts: at(9), action: "session.end", session_id: "m1.phase.build", mission_id: "m1" } as unknown as RawRecord;
    const solo = [step(0, "step.start", "build"), ...execution({ x: "k", step: "build", sid: "m1.phase.build", from: 1, unnamed: true, open: true }), turn(6), gone, step(12, "step.complete", "build")];
    expect(pageAt(solo, "build", 60, "m1.phase.build").header.status).toBe("complete");
  });
});
