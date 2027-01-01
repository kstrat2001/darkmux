import { describe, it, expect, vi, afterEach } from "vitest";
import { render, screen, waitFor, act } from "@testing-library/react";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { LabRunDetail } from "./LabRunDetail";
import { LAB_POLL_STEADY_MS } from "../../lib/queryKeys";

function renderDetail(dir: string, onBack: () => void = () => {}, onUnresolvable: () => void = () => {}) {
  const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  return render(
    <QueryClientProvider client={queryClient}>
      <LabRunDetail dir={dir} onBack={onBack} onUnresolvable={onUnresolvable} />
    </QueryClientProvider>,
  );
}

afterEach(() => {
  vi.unstubAllGlobals();
  vi.useRealTimers();
});

/**
 * `offset`-aware, like the real `/lab/run/events?offset=` endpoint
 * (`tail_lab_events`, `crates/darkmux-serve/src/lib.rs`): the seeded
 * `events` deliver ONCE (at `offset=0`), and every poll THEREAFTER — the
 * component's own self-rescheduling loop keeps polling on a timer, see
 * `LabRunDetail.tsx`'s own doc — gets an EMPTY `lines` array back, same as
 * a real server that has nothing new past what it already sent. A
 * non-offset-aware mock (returning the same seeded lines on every call)
 * would have the poll loop re-append the same events forever.
 */
function mockFetch(opts: {
  detail?: unknown;
  detailStatus?: number;
  events?: unknown[];
  finished?: boolean;
}) {
  const seeded = opts.events ?? [];
  vi.stubGlobal(
    "fetch",
    vi.fn((url: string) => {
      if (url.startsWith("/lab/run/detail")) {
        return Promise.resolve(
          new Response(JSON.stringify(opts.detail ?? { dir: "d1", reviews: [], scores: null }), {
            status: opts.detailStatus ?? 200,
          }),
        );
      }
      if (url.startsWith("/lab/run/events")) {
        const offset = Number(new URL(url, "http://localhost").searchParams.get("offset") ?? "0");
        const lines = offset === 0 ? seeded : [];
        return Promise.resolve(
          new Response(JSON.stringify({ lines, next_offset: seeded.length, finished: !!opts.finished }), { status: 200 }),
        );
      }
      return Promise.resolve(new Response("not found", { status: 404 }));
    }),
  );
}

describe("LabRunDetail", () => {
  it("shows the pending state before the detail fetch resolves", () => {
    vi.stubGlobal("fetch", vi.fn(() => new Promise(() => {})));
    renderDetail("d1");
    expect(screen.getByRole("status", { name: /loading run d1/i })).toBeInTheDocument();
    expect(screen.getByText("‹ runs")).toBeInTheDocument();
  });

  it("renders a visible error on a non-2xx detail response", async () => {
    mockFetch({ detailStatus: 500 });
    renderDetail("d1");
    await waitFor(() => expect(screen.getByRole("alert")).toBeInTheDocument());
    expect(screen.getByRole("alert").textContent).toMatch(/500/);
  });

  /**
   * (drill-in packet) `onUnresolvable` — legacy's `drillLabRun` fallback,
   * ported. The CALLER (`RunsBoard`) owns falling back to the run list with
   * a notice (see `viewer-lab.spec.js`'s e2e coverage of that half); this
   * component's own job is narrower and is what this test pins: report the
   * failure exactly ONCE, even though `detailQuery.data` (and so
   * `detailErrored`) stays `true` across every subsequent re-render this
   * component sees before its parent unmounts it.
   */
  it("calls onUnresolvable exactly once when the detail fetch fails", async () => {
    mockFetch({ detailStatus: 400 });
    const onUnresolvable = vi.fn();
    renderDetail("d1", () => {}, onUnresolvable);
    await waitFor(() => expect(onUnresolvable).toHaveBeenCalledTimes(1));
    // A later re-render (the events poll ticking, e.g.) must not re-fire it.
    await act(async () => {
      await new Promise((r) => setTimeout(r, 10));
    });
    expect(onUnresolvable).toHaveBeenCalledTimes(1);
  });

  it("shows a 'not started' pipeline stage and the live badge for a freshly-opened run", async () => {
    mockFetch({});
    renderDetail("d1");
    await waitFor(() => expect(screen.getByText("pipeline")).toBeInTheDocument());
    expect(screen.getByText("not started")).toBeInTheDocument();
    expect(screen.getByText("running")).toBeInTheDocument();
    expect(screen.queryByText(/try it yourself/i)).not.toBeInTheDocument();
    expect(screen.getByText(/no events yet/i)).toBeInTheDocument();
  });

  it("renders 'finished' when the envelope is present", async () => {
    mockFetch({ detail: { dir: "d1", reviews: [{ crew: "reviewer", mode: "auto", confirmed: 2, needs_check: 1, archived: 0 }], scores: null } });
    renderDetail("d1");
    await waitFor(() => expect(screen.getByText("finished")).toBeInTheDocument());
    expect(screen.getByText(/confirmed 2 · needs_check 1 · archived 0/)).toBeInTheDocument();
  });

  it("renders pipeline stages and the event feed from a real events poll", async () => {
    mockFetch({
      events: [{ ts: "2026-01-01T00:00:00Z", action: "step.result", payload: { step_id: "bundle", items_in: 3, items_out: 3 } }],
    });
    renderDetail("d1");
    // "bundle" appears TWICE once the event lands — the pipeline stage name
    // AND the feed row's tag — `getAllByText`, not the singular form.
    await waitFor(() => expect(screen.getAllByText("bundle").length).toBe(2));
    // Same double-appearance as "bundle" — the pipeline stage's meta line
    // AND the feed row's text both say "3 → 3".
    expect(screen.getAllByText("3 → 3").length).toBe(2);
  });

  // Why: #3752. An oversized line moves `next_offset` with nothing to show for it.
  it("reads on past a part with no events in a finished run, and stops at its end", async () => {
    vi.useFakeTimers();
    const asked: number[] = [];
    const parts: Record<number, { lines: unknown[]; next_offset: number }> = {
      0: { lines: [{ ts: "1", action: "step.result", payload: { step_id: "bundle" } }], next_offset: 100 },
      100: { lines: [], next_offset: 9000 },
      9000: { lines: [{ ts: "2", action: "step.result", payload: { step_id: "verify" } }], next_offset: 9100 },
    };
    vi.stubGlobal(
      "fetch",
      vi.fn((url: string) => {
        if (!url.startsWith("/lab/run/events")) {
          return Promise.resolve(new Response(JSON.stringify({ dir: "d1", reviews: [], scores: {} }), { status: 200 }));
        }
        const offset = Number(new URL(url, "http://localhost").searchParams.get("offset"));
        asked.push(offset);
        const part = parts[offset] ?? { lines: [], next_offset: offset };
        return Promise.resolve(new Response(JSON.stringify({ ...part, finished: true }), { status: 200 }));
      }),
    );
    renderDetail("d1");
    for (let i = 0; i < 8; i++) {
      await act(async () => {
        await vi.advanceTimersByTimeAsync(LAB_POLL_STEADY_MS);
      });
    }
    expect(screen.getAllByText("verify").length).toBeGreaterThan(0);
    expect(asked).toEqual([0, 100, 9000, 9100]);
  });

  it("calls onBack when the '‹ runs' link is activated", async () => {
    mockFetch({});
    const onBack = vi.fn();
    renderDetail("d1", onBack);
    await waitFor(() => expect(screen.getByText("pipeline")).toBeInTheDocument());
    screen.getByText("‹ runs").click();
    expect(onBack).toHaveBeenCalledTimes(1);
  });

  it("resets accumulated events when the dir prop changes (a fresh drill-in)", async () => {
    mockFetch({ events: [{ ts: "1", action: "step.result", payload: { step_id: "bundle" } }] });
    const { rerender } = renderDetail("d1");
    // "bundle" appears TWICE once the event lands — once as the pipeline
    // stage name, once as the feed row's tag — `getAllByText` (not the
    // singular form) is the correct query once a real page has more than
    // one legitimate match.
    await waitFor(() => expect(screen.getAllByText("bundle").length).toBeGreaterThan(0));

    mockFetch({ detail: { dir: "d2", reviews: [], scores: null }, events: [] });
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    rerender(
      <QueryClientProvider client={queryClient}>
        <LabRunDetail dir="d2" onBack={() => {}} onUnresolvable={() => {}} />
      </QueryClientProvider>,
    );
    // Wait for the SETTLED render, not just "· d2" (which is ALSO present
    // in the pending state's own stagehdr, so that alone would resolve too
    // early — before the reset-to-empty content has actually painted).
    await waitFor(() => expect(document.querySelector('[data-state="data"]')).not.toBeNull());
    expect(screen.getByText(/· d2/)).toBeInTheDocument();
    expect(screen.getByText("pipeline")).toBeInTheDocument();
    expect(screen.getByText("not started")).toBeInTheDocument();
  });

  /**
   * The merge-gate MUST FIX finding: a raw `fetch` outside `fetchJson`'s
   * discriminated-result contract meant a thrown fetch or a non-2xx
   * response was swallowed by a silent `catch`, rescheduling forever with
   * no state change — a dead daemon rendered byte-identical to an idle
   * live run ("● live", "no events yet."). This is the regression test
   * that would have caught it: after `LAB_POLL_FAILURE_THRESHOLD` (3)
   * CONSECUTIVE poll failures, the badge/header must surface a
   * distinguishable "daemon unreachable" state, then clear it on the next
   * successful poll.
   */
  it("surfaces a daemon-unreachable state after repeated events-poll failures, and clears it on the next success", async () => {
    vi.useFakeTimers();
    let eventsCalls = 0;
    vi.stubGlobal(
      "fetch",
      vi.fn((url: string) => {
        if (url.startsWith("/lab/run/detail")) {
          return Promise.resolve(new Response(JSON.stringify({ dir: "d1", reviews: [], scores: null }), { status: 200 }));
        }
        if (url.startsWith("/lab/run/events")) {
          eventsCalls += 1;
          // First 3 ticks fail (a non-2xx response); the 4th recovers.
          if (eventsCalls <= 3) return Promise.resolve(new Response("boom", { status: 500 }));
          return Promise.resolve(new Response(JSON.stringify({ lines: [], next_offset: 0, finished: false }), { status: 200 }));
        }
        return Promise.resolve(new Response("not found", { status: 404 }));
      }),
    );

    renderDetail("d1");
    await act(async () => {
      await vi.advanceTimersByTimeAsync(0);
    });
    expect(screen.getByText("running")).toBeInTheDocument();

    // Two more failed ticks at the steady cadence — still under threshold.
    await act(async () => {
      await vi.advanceTimersByTimeAsync(LAB_POLL_STEADY_MS);
    });
    await act(async () => {
      await vi.advanceTimersByTimeAsync(LAB_POLL_STEADY_MS);
    });
    expect(eventsCalls).toBe(3);
    expect(screen.getByText(/daemon unreachable — retrying/i)).toBeInTheDocument();
    expect(screen.queryByText("running")).not.toBeInTheDocument();

    // The next tick succeeds — the state clears.
    await act(async () => {
      await vi.advanceTimersByTimeAsync(LAB_POLL_STEADY_MS);
    });
    expect(eventsCalls).toBe(4);
    expect(screen.getByText("running")).toBeInTheDocument();
    expect(screen.queryByText(/daemon unreachable/i)).not.toBeInTheDocument();

    // A run still going is asked again though nothing was new.
    await act(async () => {
      await vi.advanceTimersByTimeAsync(LAB_POLL_STEADY_MS);
    });
    expect(eventsCalls).toBe(5);
  });

  /**
   * Secondary MUST FIX 1 finding: a garbage `lab=` deep link renders the
   * detail error page, but the events poll kept hitting
   * `/lab/run/events` every 3s indefinitely behind it. The poll must stop
   * once the detail fetch is known-bad.
   */
  it("stops polling /lab/run/events once the detail fetch has errored", async () => {
    vi.useFakeTimers();
    let eventsCalls = 0;
    vi.stubGlobal(
      "fetch",
      vi.fn((url: string) => {
        if (url.startsWith("/lab/run/detail")) {
          return Promise.resolve(new Response("boom", { status: 500 }));
        }
        if (url.startsWith("/lab/run/events")) {
          eventsCalls += 1;
          return Promise.resolve(new Response(JSON.stringify({ lines: [], next_offset: 0, finished: false }), { status: 200 }));
        }
        return Promise.resolve(new Response("not found", { status: 404 }));
      }),
    );

    renderDetail("d1");
    await act(async () => {
      await vi.advanceTimersByTimeAsync(0);
    });
    expect(screen.getByRole("alert")).toBeInTheDocument();

    const callsAtError = eventsCalls;
    await act(async () => {
      await vi.advanceTimersByTimeAsync(LAB_POLL_STEADY_MS * 5);
    });
    expect(eventsCalls).toBe(callsAtError);
  });
});
