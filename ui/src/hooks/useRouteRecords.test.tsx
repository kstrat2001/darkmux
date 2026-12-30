import { describe, expect, it, vi, beforeEach, afterEach } from "vitest";
import { renderHook, waitFor } from "@testing-library/react";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import type { ReactNode } from "react";
import { useRouteRecords } from "./useRouteRecords";
import type { Route } from "../lib/route";
import type { FlowWindowResult } from "./useFlowWindow";
import { normAll } from "../testing/records";

/**
 * (#1800 P1) The bug this hook exists to remove: `showsEventLog()` is true for
 * `playback` and `session`, and App fed the event log the LIVE rolling window
 * on every route. So a session route rendered "session replay" in the stage
 * while the column beside it listed unrelated live traffic.
 *
 * These assert the routing decision directly, because the failure mode is
 * silent — wrong records render exactly as convincingly as right ones.
 */

const LIVE: FlowWindowResult = {
  settled: true,
  tMax: 0,
  failure: null,
  data: normAll([{ action: "LIVE-RECORD" }]),
};

function wrapper() {
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false, gcTime: 0 } },
  });
  return ({ children }: { children: ReactNode }) => (
    <QueryClientProvider client={client}>{children}</QueryClientProvider>
  );
}

/** Both endpoints answer the `FlowRecordsResponse` envelope (D5, #3035):
 *
 *    GET /flow/<date>        -> { records, count, ... }  (lib.rs flow_handler)
 *    GET /flow-dispatch/<id>  -> { records, count, ... }  (catalog_records_response)
 */
function mockFetch(records: unknown[]) {
  return vi.fn(async () => {
    const body = { records, count: records.length, truncated: false, generated_at_ms: 0 };
    return { ok: true, status: 200, json: async () => body };
  });
}

beforeEach(() => {
  vi.stubGlobal("fetch", mockFetch([{ action: "HISTORICAL-RECORD" }]));
});
afterEach(() => {
  vi.unstubAllGlobals();
});

describe("useRouteRecords", () => {
  it("gives a LIVE route the live window", () => {
    const route: Route = { kind: "fleet" } as Route;
    const { result } = renderHook(() => useRouteRecords(route, LIVE), { wrapper: wrapper() });
    expect(result.current.records).toEqual(LIVE.data);
    expect(result.current.historical).toBe(false);
  });

  // (#2965) A live route's log is the live window, so a failed day read is
  // its error too: without it the log says "no events yet" off a read that
  // never happened.
  it("gives a LIVE route the window's failed read as its error", () => {
    const route: Route = { kind: "fleet" } as Route;
    const failed: FlowWindowResult = { ...LIVE, failure: { status: 500, message: "500 Internal Server Error", today: true, yesterday: false } };
    const { result } = renderHook(() => useRouteRecords(route, failed), { wrapper: wrapper() });
    expect(result.current.error).toEqual({ status: 500, message: "500 Internal Server Error" });
    const { result: healthy } = renderHook(() => useRouteRecords(route, LIVE), { wrapper: wrapper() });
    expect(healthy.current.error).toBeNull();
  });

  it("gives a SESSION route that session's records, never the live window", async () => {
    const route: Route = { kind: "dispatch", dispatchId: "s-1", missionId: null };
    const { result } = renderHook(() => useRouteRecords(route, LIVE), { wrapper: wrapper() });

    await waitFor(() => expect(result.current.loading).toBe(false));

    expect(result.current.historical).toBe(true);
    expect(result.current.records).toEqual([{ action: "HISTORICAL-RECORD", tMs: null }]);
    // The regression that motivated the hook: live records leaking into a
    // historical route's event log.
    expect(result.current.records).not.toEqual(LIVE.data);
  });

  it("gives a PLAYBACK route that day's records, never the live window", async () => {
    const route: Route = { kind: "playback", date: "2026-08-01" };
    const { result } = renderHook(() => useRouteRecords(route, LIVE), { wrapper: wrapper() });

    await waitFor(() => expect(result.current.loading).toBe(false));

    expect(result.current.historical).toBe(true);
    expect(result.current.records).toEqual([{ action: "HISTORICAL-RECORD", tMs: null }]);
    expect(result.current.records).not.toEqual(LIVE.data);
    // Without this a hook fetching `/flow/undefined` and receiving the canned
    // mock would pass identically — right records, wrong reason.
    expect(globalThis.fetch).toHaveBeenCalledWith("/flow/2026-08-01", undefined);
  });

  it("shows EMPTY rather than live records when a historical fetch FAILS", async () => {
    vi.stubGlobal("fetch", vi.fn().mockResolvedValue({ ok: false, status: 500, json: async () => ({}) }));
    const route: Route = { kind: "dispatch", dispatchId: "missing", missionId: null };
    const { result } = renderHook(() => useRouteRecords(route, LIVE), { wrapper: wrapper() });

    await waitFor(() => expect(result.current.loading).toBe(false));

    // Falling back to the live window here would be the original bug wearing
    // an error handler — empty is honest, wrong is not.
    expect(result.current.records).toEqual([]);
    expect(result.current.historical).toBe(true);
  });

  it("reports loading while a historical slice is in flight, so empty is distinguishable", () => {
    const route: Route = { kind: "playback", date: "2026-08-01" };
    const { result } = renderHook(() => useRouteRecords(route, LIVE), { wrapper: wrapper() });
    expect(result.current.loading).toBe(true);
    expect(result.current.records).toEqual([]);
  });
});

/**
 * (#1801) A static-build playback route (`route.date === null`, forced by
 * `route.ts` under `isStaticBuild()`) reads the committed `.jsonl` named by
 * `darkmux-flow-src` instead of `GET /flow/<date>` — there is no daemon
 * behind the static demo to serve that endpoint at all.
 */
describe("useRouteRecords: a step's page", () => {
  const rec = (action: string, sid: string, x: string, step: string, ts: string) => ({ ts, action, session_id: sid, mission_id: "m1", execution_id: x, payload: { step_id: step } });
  const task = [
    rec("dispatch.start", "m1.task.t", "a", "draft", "2026-08-07T00:00:00Z"),
    rec("dispatch.complete", "m1.task.t", "a", "draft", "2026-08-07T00:00:05Z"),
    rec("dispatch.start", "m1.task.t", "b", "judge", "2026-08-07T00:00:06Z"),
  ];
  const draw = rec("dispatch.start", "adhoc-2", "c", "judge", "2026-08-07T00:00:09Z");
  const answer = (records: unknown[]) => ({ ok: true, status: 200, json: async () => ({ records, count: records.length }) });

  it("lists that step's records alone, each once, from every session of its mission", async () => {
    vi.stubGlobal("fetch", vi.fn(async (url: string) => answer(String(url).startsWith("/flow-mission/") ? [...task, draw] : task)));
    const route: Route = { kind: "dispatch", dispatchId: "m1.task.t", missionId: "m1", stepId: "judge" };
    const { result } = renderHook(() => useRouteRecords(route, LIVE), { wrapper: wrapper() });
    await waitFor(() => expect(result.current.records.map((r) => r.execution_id)).toEqual(["b", "c"]));
  });

  it("with no step, lists the session and never fetches the mission", async () => {
    const fetchMock = vi.fn(async (_url: string) => answer(task));
    vi.stubGlobal("fetch", fetchMock);
    const route: Route = { kind: "dispatch", dispatchId: "m1.task.t", missionId: "m1" };
    const { result } = renderHook(() => useRouteRecords(route, LIVE), { wrapper: wrapper() });
    await waitFor(() => expect(result.current.records).toHaveLength(3));
    expect(fetchMock.mock.calls.some((c) => String(c[0]).startsWith("/flow-mission/"))).toBe(false);
  });
});

describe("useRouteRecords — the static-demo flow-src route (#1801)", () => {
  function injectMeta(name: string, content: string) {
    const el = document.createElement("meta");
    el.setAttribute("name", name);
    el.setAttribute("content", content);
    document.head.appendChild(el);
  }

  afterEach(() => {
    document.head.querySelectorAll('meta[name^="darkmux-"]').forEach((el) => el.remove());
  });

  function mockStaticSrc(text: string) {
    return vi.fn(async (url: string) => {
      if (String(url) === "./demo-flow.jsonl") {
        return { ok: true, status: 200, text: async () => text };
      }
      throw new Error(`unexpected fetch in static test: ${url}`);
    });
  }

  it("reads records from the flow-src file, never GET /flow/<date>", async () => {
    injectMeta("darkmux-flow-src", "./demo-flow.jsonl");
    vi.stubGlobal("fetch", mockStaticSrc('{"ts":"2026-08-07T00:00:00Z","action":"dispatch.start","execution_id":"exec-1"}\n'));
    const route: Route = { kind: "playback", date: null };

    const { result } = renderHook(() => useRouteRecords(route, LIVE), { wrapper: wrapper() });
    await waitFor(() => expect(result.current.loading).toBe(false));

    expect(result.current.historical).toBe(true);
    expect(result.current.records).toEqual([{ ts: "2026-08-07T00:00:00Z", action: "dispatch.start", execution_id: "exec-1", tMs: Date.parse("2026-08-07T00:00:00Z") }]);
    // The regression this test guards: falling through to `/flow/<date>`
    // (or `/flow/null`) instead of the static source.
    const calls = (globalThis.fetch as unknown as { mock: { calls: unknown[][] } }).mock.calls.map((c) => String(c[0]));
    expect(calls.some((u) => u.startsWith("/flow/"))).toBe(false);
  });

  it("(#2065) slices ONE session out of the flow-src file on a dispatch route, never GET /flow-dispatch/<id>", async () => {
    injectMeta("darkmux-flow-src", "./demo-flow.jsonl");
    vi.stubGlobal(
      "fetch",
      mockStaticSrc(
        [
          { ts: "2026-08-07T00:00:00Z", action: "dispatch.start", session_id: "s1" },
          { ts: "2026-08-07T00:00:01Z", action: "dispatch.start", session_id: "s2" },
          { ts: "2026-08-07T00:00:02Z", action: "dispatch.complete", session_id: "s1" },
        ]
          .map((r) => JSON.stringify(r))
          .join("\n") + "\n",
      ),
    );
    const route: Route = { kind: "dispatch", dispatchId: "s1", missionId: null };

    const { result } = renderHook(() => useRouteRecords(route, LIVE), { wrapper: wrapper() });
    await waitFor(() => expect(result.current.loading).toBe(false));

    expect(result.current.historical).toBe(true);
    expect(result.current.error).toBeNull();
    expect(result.current.records.map((r) => [r.session_id, r.action])).toEqual([
      ["s1", "dispatch.start"],
      ["s1", "dispatch.complete"],
    ]);
    const calls = (globalThis.fetch as unknown as { mock: { calls: unknown[][] } }).mock.calls.map((c) => String(c[0]));
    expect(calls.some((u) => u.startsWith("/flow-dispatch/"))).toBe(false);
  });

  it("is EMPTY, not the live window, when the static source is unreachable", async () => {
    injectMeta("darkmux-flow-src", "./demo-flow.jsonl");
    vi.stubGlobal(
      "fetch",
      vi.fn(async () => ({ ok: false, status: 404, text: async () => "" })),
    );
    const route: Route = { kind: "playback", date: null };

    const { result } = renderHook(() => useRouteRecords(route, LIVE), { wrapper: wrapper() });
    await waitFor(() => expect(result.current.loading).toBe(false));

    expect(result.current.records).toEqual([]);
    expect(result.current.historical).toBe(true);
    expect(result.current.records).not.toEqual(LIVE.data);
  });

  // Inverted case: the SAME playback route shape, without the meta, must
  // keep hitting /flow/<date> exactly as it always has — a gate that fires
  // whenever `route.kind==="playback"` (rather than only under
  // `isStaticBuild()`) would make this regress silently.
  it("without the meta, a dated playback route still hits GET /flow/<date> as before", async () => {
    const route: Route = { kind: "playback", date: "2026-08-01" };
    const { result } = renderHook(() => useRouteRecords(route, LIVE), { wrapper: wrapper() });

    await waitFor(() => expect(result.current.loading).toBe(false));

    expect(result.current.records).toEqual([{ action: "HISTORICAL-RECORD", tMs: null }]);
    expect(globalThis.fetch).toHaveBeenCalledWith("/flow/2026-08-01", undefined);
  });
});

/**
 * A session drill-in that never refetches (the state before this block
 * existed). The operator's report was "the run lens is stuck — clock frozen,
 * no events — but fleet is still moving", and the two halves of that sentence
 * are one bug: the session query fetched once, so nothing derived from those
 * records could advance, while fleet read the polled live window.
 *
 * `historical` is asserted alongside the refetch because they must agree. A
 * running session presented as a replay is the same lie in the other
 * direction.
 */
function mockFetchLive(opts: { liveIds: string[]; records: () => unknown[] }) {
  return vi.fn(async (url: string) => {
    const u = String(url);
    if (u.startsWith("/fleet/dispatches/live")) {
      return {
        ok: true,
        status: 200,
        json: async () => ({ dispatches: opts.liveIds.map((id) => ({ session_id: id })) }),
      };
    }
    const recs = opts.records();
    const body = { records: recs, count: recs.length, truncated: false, generated_at_ms: 0 };
    return { ok: true, status: 200, json: async () => body };
  });
}

describe("useRouteRecords — a session that is still running", () => {
  it("is not historical while presence still reports it live", async () => {
    vi.stubGlobal("fetch", mockFetchLive({ liveIds: ["s-live"], records: () => [{ action: "a" }] }));
    const route: Route = { kind: "dispatch", dispatchId: "s-live", missionId: null };
    const { result } = renderHook(() => useRouteRecords(route, LIVE), { wrapper: wrapper() });

    await waitFor(() => expect(result.current.historical).toBe(false));
    // Still that session's OWN records — liveness must not silently swap in
    // the live window, which is the regression the block above guards.
    expect(result.current.records).toEqual([{ action: "a", tMs: null }]);
  });

  it("stays historical when presence does not list it", async () => {
    vi.stubGlobal("fetch", mockFetchLive({ liveIds: ["someone-else"], records: () => [{ action: "a" }] }));
    const route: Route = { kind: "dispatch", dispatchId: "s-done", missionId: null };
    const { result } = renderHook(() => useRouteRecords(route, LIVE), { wrapper: wrapper() });

    await waitFor(() => expect(result.current.loading).toBe(false));
    expect(result.current.historical).toBe(true);
  });

  it("picks up events that arrive after the first fetch — the freeze itself", async () => {
    let batch = [{ action: "turn-1" }];
    vi.stubGlobal("fetch", mockFetchLive({ liveIds: ["s-live"], records: () => batch }));

    const route: Route = { kind: "dispatch", dispatchId: "s-live", missionId: null };
    const { result } = renderHook(() => useRouteRecords(route, LIVE), { wrapper: wrapper() });

    await waitFor(() => expect(result.current.records).toEqual([{ action: "turn-1", tMs: null }]));

    // The dispatch keeps working and emits another turn.
    batch = [{ action: "turn-1" }, { action: "turn-2" }];

    await waitFor(() => expect(result.current.records).toHaveLength(2), { timeout: 15_000 });
    expect(result.current.records).toEqual([{ action: "turn-1", tMs: null }, { action: "turn-2", tMs: null }]);
  }, 20_000);
});
