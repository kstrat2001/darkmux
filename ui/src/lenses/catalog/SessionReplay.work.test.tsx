import { describe, it, expect, vi, afterEach } from "vitest";
import { render, waitFor } from "@testing-library/react";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { SessionReplay } from "./SessionReplay";

vi.mock("../../components/TokenScope", () => ({ TokenScope: () => null }));
afterEach(() => vi.unstubAllGlobals());

const SID = "m1.task.review";
const T0 = Date.parse("2026-01-01T00:00:00Z");
const at = (sec: number) => new Date(T0 + sec * 1000).toISOString();

const item = (i: number, ok: boolean, sid = SID) => {
  const base = { session_id: sid, mission_id: "m1", execution_id: `e${i}` };
  return [
    { ...base, ts: at(i * 10), action: "dispatch.start", handle: "code-reviewer", payload: { step_id: "verify", item_index: i } },
    { ...base, ts: at(i * 10 + 4), action: "telemetry.tokens", category: "telemetry", source: "tokens", payload: { step_id: "verify", call_kind: "single_shot", purpose: "work", prompt_tokens: 900, completion_tokens: 100 } },
    { ...base, ts: at(i * 10 + 5), action: ok ? "dispatch.complete" : "dispatch.error", payload: { step_id: "verify", total_turns: 1, wall_ms: 5000, ...(ok ? {} : { error: "reply was not JSON" }) } },
  ];
};

interface At {
  sid?: string;
  /** Seconds into the mission; unset at the live edge. */
  sec?: number;
}

function show(session: unknown[], mission: unknown[], stepId: string | null, { sid = SID, sec }: At = {}) {
  const answer = (url: string) => (url.startsWith("/flow-mission/") ? { records: mission } : url.startsWith("/flow-dispatch/") ? { records: session } : {});
  const fetchMock = vi.fn((url: string) => Promise.resolve(new Response(JSON.stringify(answer(String(url))), { status: 200 })));
  vi.stubGlobal("fetch", fetchMock);
  render(
    <QueryClientProvider client={new QueryClient({ defaultOptions: { queries: { retry: false } } })}>
      <SessionReplay sessionId={sid} missionId="m1" stepId={stepId} playhead={sec === undefined ? null : T0 + sec * 1000} />
    </QueryClientProvider>,
  );
  return fetchMock;
}

const rowsOf = () => [...document.querySelectorAll(".execrow")].map((r) => [r.querySelector(".execrow__name")?.textContent, r.getAttribute("data-status")]);
const turns = () => [...document.querySelectorAll(".met")].find((c) => c.querySelector(".ml")?.textContent === "TURNS")?.querySelector(".mv")?.textContent;

describe("SessionReplay: a page of several executions", () => {
  it("shows the failed item, why, and the degraded status over a later success", async () => {
    const records = [...item(0, true), ...item(1, false), ...item(2, true)];
    show(records, records, null);
    await waitFor(() => expect(rowsOf()).toEqual([["item 0", "complete"], ["item 1", "error"], ["item 2", "complete"]]));
    expect(document.querySelector(".session-run__head .wstatus, .session-run .wstatus")?.textContent).toMatch(/degraded/i);
    expect(document.querySelector(".execrow__error")?.textContent).toBe("reply was not JSON");
  });

  it("opened from a step, covers the executions other sessions hold, each once", async () => {
    // The mission fetch names the step on a step session's records and the
    // session fetch does not: a record in both must still count once.
    const mine = item(0, true);
    const own = mine.map((r) => ({ ...r, payload: { ...r.payload, step_id: undefined } }));
    const fetchMock = show(own, [...mine, ...item(1, true, "adhoc-2")], "verify");
    await waitFor(() => expect(rowsOf()).toHaveLength(2));
    expect(turns()).toBe("2");
    expect(fetchMock.mock.calls.some((c) => String(c[0]).startsWith("/flow-mission/"))).toBe(true);
  });

  it("folds the finished rows of a long list, never one that failed", async () => {
    const records = Array.from({ length: 30 }, (_, i) => item(i, i !== 7)).flat();
    show(records, records, null);
    await waitFor(() => expect(rowsOf()).toHaveLength(30));
    const folded = document.querySelector("details .execs--folded")!;
    expect(folded.querySelectorAll(".execrow")).toHaveLength(29);
    expect(folded.closest("details")!.open).toBe(false);
    expect(document.querySelector('.track .execrow[data-status="error"]')?.textContent).toContain("item 7");
  });

  it("shows no list on a page of one execution", async () => {
    show(item(0, true), item(0, true), null);
    await waitFor(() => expect(turns()).toBe("1"));
    expect(rowsOf()).toEqual([]);
  });
});

describe("SessionReplay: a step's page at a playhead", () => {
  const bookend = (sec: number, action: string, handle: string) => ({ ts: at(sec), action, handle, session_id: SID, mission_id: "m1", payload: { kind: "dispatch.unit" } });
  /** A unit step's draws, five seconds each: only their live records name the step. */
  const draw = (n: number, from: number) => {
    const base = { session_id: `m1.adhoc.crawler.r-u-1-d${n}`, mission_id: "m1", execution_id: `d${n}` };
    const context = { unit: "u-1" };
    return [
      { ...base, ts: at(from), action: "dispatch.start", handle: "crawler", payload: { context } },
      { ...base, ts: at(from + 1), action: "telemetry.tokens", category: "telemetry", source: "tokens", payload: { step_id: "crawl", context, call_kind: "turn", purpose: "work", turn_seq: 1, prompt_tokens: 900, completion_tokens: 100 } },
      { ...base, ts: at(from + 5), action: "dispatch.complete", payload: { total_turns: 1, wall_ms: 5000 } },
    ];
  };
  const mission = [{ ts: at(0), action: "mission.start", mission_id: "m1", session_id: "m1.run" }, bookend(10, "step.start", "crawl"), ...draw(1, 11), ...draw(2, 20), bookend(26, "step.complete", "crawl")];
  const LATEST = "m1.adhoc.crawler.r-u-1-d2";
  const showAt = (sec: number) => show(draw(2, 20), mission, "crawl", { sid: LATEST, sec });
  const pill = () => document.querySelector(".session-run .wstatus")?.textContent;
  const head = () => document.querySelector(".session-run__meta")?.textContent;

  it("before its first draw, says it has not started", async () => {
    const fetchMock = showAt(5);
    await waitFor(() => expect(fetchMock.mock.calls.some((c) => String(c[0]).startsWith("/flow-mission/"))).toBe(true));
    await waitFor(() => expect(document.querySelector('[data-state="before-start"]')?.textContent).toContain("has not started yet at this point of the day"));
    expect(document.querySelector(".session-run")).toBeNull();
  });

  it("while its first draw runs, shows that draw, though it was opened from the last", async () => {
    showAt(13);
    await waitFor(() => expect(head()).toContain("r-u-1-d1"));
    expect(pill()).toMatch(/running/i);
    expect(rowsOf()).toEqual([]);
  });

  it("between two draws, is still running and shows the one that finished", async () => {
    showAt(18);
    await waitFor(() => expect(head()).toContain("r-u-1-d1"));
    expect(pill()).toMatch(/running/i);
    expect(turns()).toBe("1");
  });

  it("once the draw it was opened from starts, is headed by it", async () => {
    showAt(22);
    await waitFor(() => expect(rowsOf()).toEqual([["execution 1", "complete"], ["execution 2", "running"]]));
    expect(head()).toContain(LATEST);
  });

  it("stays headed by the draw it was opened from when a later one starts", async () => {
    show(draw(1, 11), mission, "crawl", { sid: "m1.adhoc.crawler.r-u-1-d1", sec: 22 });
    await waitFor(() => expect(rowsOf()).toHaveLength(2));
    expect(head()).toContain("r-u-1-d1");
  });

  it("live between two draws, its pulse beats: the step is going, though the draw it was opened from ended", async () => {
    vi.useFakeTimers({ now: T0 + 18_000, toFake: ["Date"] });
    try {
      show(draw(1, 11), mission.filter((r) => Date.parse(r.ts) <= Date.now()), "crawl", { sid: "m1.adhoc.crawler.r-u-1-d1" });
      await vi.waitFor(() => expect(pill()).toMatch(/running/i));
      expect(document.querySelector(".session-run .wstatus")?.getAttribute("data-live")).toBe("beating");
    } finally {
      vi.useRealTimers();
    }
  });

  it("in a session it shares, shows no other step as its own", async () => {
    const shared = [...item(0, false).map((r) => ({ ...r, payload: { ...r.payload, step_id: "draft", item_index: undefined } })), ...item(2, true)];
    show(shared, shared, "verify", { sec: 8 });
    await waitFor(() => expect(document.querySelector('[data-state="before-start"]')).not.toBeNull());
  });
});

describe("SessionReplay: a live run whose records are dated ahead of this clock", () => {
  // A peer with a fast clock, or a phone with a slow one.
  const showAhead = async (secAhead: number, stepId: string | null) => {
    vi.useFakeTimers({ now: T0 - secAhead * 1000, toFake: ["Date"] });
    try {
      const going = item(0, true).slice(0, 2);
      show(going, going, stepId);
      await vi.waitFor(() => expect(document.querySelector(".session-run .wstatus, [data-state='before-start']")).not.toBeNull());
      return document.querySelector(".session-run .wstatus")?.textContent ?? document.body.textContent;
    } finally {
      vi.useRealTimers();
    }
  };

  it.each([[2, null], [2, "verify"], [60, null], [60, "verify"]])("by %i seconds, step %s: is running, not still to start", async (secAhead, stepId) => {
    expect(await showAhead(secAhead, stepId)).toMatch(/^running/i);
  });
});
