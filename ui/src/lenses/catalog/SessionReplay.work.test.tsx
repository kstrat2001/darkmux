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

function show(session: unknown[], mission: unknown[], stepId: string | null) {
  const answer = (url: string) => (url.startsWith("/flow-mission/") ? { records: mission } : url.startsWith("/flow-dispatch/") ? { records: session } : {});
  const fetchMock = vi.fn((url: string) => Promise.resolve(new Response(JSON.stringify(answer(String(url))), { status: 200 })));
  vi.stubGlobal("fetch", fetchMock);
  render(
    <QueryClientProvider client={new QueryClient({ defaultOptions: { queries: { retry: false } } })}>
      <SessionReplay sessionId={SID} missionId="m1" stepId={stepId} />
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
