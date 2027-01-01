import { describe, it, expect, vi, beforeEach, afterEach } from "vitest";
import { renderHook, act } from "@testing-library/react";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import type { ReactNode } from "react";
import { useLiveTail } from "./useLiveTail";
import { queryKeys } from "../lib/queryKeys";
import type { fetchJson } from "../lib/fetcher";

/** A controllable mock `EventSource` — enough surface for `startFlowTail`
 * (`lib/sse.ts`) to drive, PLUS `onopen`/`onerror` simulation this packet's
 * handlers actually exercise (`sse.test.ts`'s own mock only needed
 * `onmessage`/`close`). */
class MockEventSource {
  url: string;
  onmessage: ((event: MessageEvent<string>) => void) | null = null;
  onopen: (() => void) | null = null;
  onerror: (() => void) | null = null;
  closed = false;
  static instances: MockEventSource[] = [];

  constructor(url: string) {
    this.url = url;
    MockEventSource.instances.push(this);
  }

  close() {
    this.closed = true;
  }

  emit(data: string) {
    this.onmessage?.({ data } as MessageEvent<string>);
  }

  open() {
    this.onopen?.();
  }

  error() {
    this.onerror?.();
  }
}

function factory(url: string): EventSource {
  return new MockEventSource(url) as unknown as EventSource;
}

function wrapper(queryClient: QueryClient) {
  return function Wrapper({ children }: { children: ReactNode }) {
    return <QueryClientProvider client={queryClient}>{children}</QueryClientProvider>;
  };
}

/** A `fetchJson`-shaped stub — records every call so tests can assert on
 * the `?since=` reconcile requests without a real network. */
/** `GET /flow/<date>` answers the `FlowRecordsResponse` envelope (D5, #3035). */
const envelope = (records: unknown[]) => ({ records, count: records.length, truncated: false, generated_at_ms: 0 });

function makeFetchImpl(responder: (path: string) => { ok: true; data: unknown } | { ok: false; status: number | null; message: string }) {
  const calls: string[] = [];
  const impl = (async (path: string) => {
    calls.push(path);
    return responder(path);
  }) as typeof fetchJson;
  return { impl, calls };
}

describe("useLiveTail", () => {
  beforeEach(() => {
    MockEventSource.instances = [];
    vi.useFakeTimers();
    vi.setSystemTime(new Date("2026-08-09T12:00:00Z"));
  });

  afterEach(() => {
    vi.useRealTimers();
    vi.restoreAllMocks();
  });

  // (#2928) A `live` frame feeds the live overlay and counts as contact; it
  // never lands in the flow-tail cache.
  it("routes a live frame to the live sink, marks contact, and keeps it out of the tail", () => {
    const queryClient = new QueryClient();
    const got: string[] = [];
    const contacts: number[] = [];
    class Named extends MockEventSource {
      listeners = new Map<string, ((e: Event) => void)[]>();
      addEventListener(type: string, fn: (e: Event) => void) {
        this.listeners.set(type, [...(this.listeners.get(type) ?? []), fn]);
      }
    }
    const { unmount } = renderHook(
      () =>
        useLiveTail(true, {
          eventSourceFactory: (url) => new Named(url) as unknown as EventSource,
          tickMs: 5000,
          liveSink: { ingest: (d) => got.push(d) },
          onContact: (ms) => contacts.push(ms),
        }),
      { wrapper: wrapper(queryClient) },
    );
    const es = MockEventSource.instances[0] as Named;
    act(() => {
      for (const fn of es.listeners.get("live") ?? []) fn({ data: '{"v":1,"kind":"model"}' } as MessageEvent<string>);
    });
    expect(got).toEqual(['{"v":1,"kind":"model"}']);
    expect(contacts.length).toBeGreaterThan(0);
    expect(queryClient.getQueryData(queryKeys.flowTail("2026-08-09"))).toBeUndefined();
    unmount();
  });

  it("opens a stream against today's date and appends SSE records into the flowTail cache", () => {
    const queryClient = new QueryClient();
    const { unmount } = renderHook(() => useLiveTail(true, { eventSourceFactory: factory, tickMs: 5000 }), {
      wrapper: wrapper(queryClient),
    });

    expect(MockEventSource.instances).toHaveLength(1);
    expect(MockEventSource.instances[0].url).toBe("/flow/2026-08-09/stream");

    act(() => {
      MockEventSource.instances[0].emit(JSON.stringify({ action: "dispatch.start", ts: "2026-08-09T12:00:01Z", execution_id: "exec-1" }));
      // Appends land once per animation frame (`lib/sse.ts`).
      vi.advanceTimersToNextFrame();
    });

    expect(queryClient.getQueryData(queryKeys.flowTail("2026-08-09"))).toEqual([
      { action: "dispatch.start", ts: "2026-08-09T12:00:01Z", execution_id: "exec-1", tMs: Date.parse("2026-08-09T12:00:01Z") },
    ]);

    unmount();
  });

  it("reports status live on open and reconnecting on error — never silently stays live over a dead stream", () => {
    const queryClient = new QueryClient();
    const { result, unmount } = renderHook(() => useLiveTail(true, { eventSourceFactory: factory, tickMs: 5000 }), {
      wrapper: wrapper(queryClient),
    });

    // (2026-09-06) Default before the stream has ever actually opened is
    // "reconnecting", not an optimistic "live" — a route that boots
    // already-reconnecting (or never manages to open at all) must not
    // falsely claim "live" for even a moment. `onOpen` below is what
    // flips it.
    expect(result.current).toBe("reconnecting");

    act(() => {
      MockEventSource.instances[0].open();
    });
    expect(result.current).toBe("live");

    act(() => {
      MockEventSource.instances[0].error();
    });
    expect(result.current).toBe("reconnecting");

    act(() => {
      MockEventSource.instances[0].open();
    });
    expect(result.current).toBe("live");

    unmount();
  });

  // (#2886 pass 4, finding 5 — "half-open connection race") `onContact`
  // exposes the SAME `markContact()` bookkeeping the watchdog itself reads
  // — every event that counts as contact for the watchdog must also fire
  // this callback with that moment's timestamp, so a caller (the tok/s
  // scope) can tell a genuine stall from a half-open gap the watchdog
  // hasn't noticed yet.
  it("calls onContact with the current time on open and on every message — the same events the watchdog counts", () => {
    const queryClient = new QueryClient();
    const onContact = vi.fn();
    const { unmount } = renderHook(() => useLiveTail(true, { eventSourceFactory: factory, tickMs: 5000, onContact }), {
      wrapper: wrapper(queryClient),
    });

    expect(onContact).not.toHaveBeenCalled();

    act(() => {
      MockEventSource.instances[0].open();
    });
    expect(onContact).toHaveBeenLastCalledWith(Date.now());

    act(() => {
      vi.advanceTimersByTime(2_000);
      MockEventSource.instances[0].emit(JSON.stringify({ action: "dispatch.start", ts: "2026-08-09T12:00:01Z", execution_id: "exec-1" }));
    });
    expect(onContact).toHaveBeenLastCalledWith(Date.now());

    unmount();
  });

  it("does NOT reconcile on the very first connect, but DOES on every reconnect after (#1480 part 1)", async () => {
    const queryClient = new QueryClient();
    const { calls, impl } = makeFetchImpl(() => ({ ok: true, data: envelope([]) }));

    const { unmount } = renderHook(
      () => useLiveTail(true, { eventSourceFactory: factory, fetchImpl: impl, tickMs: 5000 }),
      { wrapper: wrapper(queryClient) },
    );

    await act(async () => {
      MockEventSource.instances[0].open();
      await Promise.resolve();
    });
    expect(calls, "the FIRST open must not trigger a reconcile fetch").toHaveLength(0);

    await act(async () => {
      MockEventSource.instances[0].error();
      MockEventSource.instances[0].open();
      await Promise.resolve();
    });
    // Reconciles both [prevDate, date] — two fetches.
    expect(calls.some((c) => c.includes("/flow/2026-08-09?since="))).toBe(true);
    expect(calls.some((c) => c.includes("/flow/2026-08-08?since="))).toBe(true);

    unmount();
  });

  it("reconciles every 4th tick (~20s at the real 5s cadence) even without any reconnect", async () => {
    const queryClient = new QueryClient();
    const { calls, impl } = makeFetchImpl(() => ({ ok: true, data: envelope([]) }));

    const { unmount } = renderHook(
      () => useLiveTail(true, { eventSourceFactory: factory, fetchImpl: impl, tickMs: 5000 }),
      { wrapper: wrapper(queryClient) },
    );

    // Ticks 1-3: no reconcile yet.
    for (let i = 0; i < 3; i++) {
      await act(async () => {
        await vi.advanceTimersByTimeAsync(5000);
      });
    }
    expect(calls).toHaveLength(0);

    // 4th tick: the backstop fires.
    await act(async () => {
      await vi.advanceTimersByTimeAsync(5000);
    });
    expect(calls.some((c) => c.includes("/flow/2026-08-09?since="))).toBe(true);

    unmount();
  });

  // The backstop's `?since=` overlap: a minute behind the newest record held
  // while the stream is live (the stream already delivers everything; the
  // poll only has to catch what lands at the boundary), 30 minutes only when
  // the stream dropped and a gap may hold records the push path never sent.
  describe("the reconcile overlap", () => {
    const held = { action: "dispatch.start", ts: "2026-08-09T11:59:00Z", execution_id: "exec-held" };
    const sinceOf = (calls: string[], date: string) => {
      const call = calls.find((c) => c.startsWith(`/flow/${date}?since=`));
      return call ? decodeURIComponent(call.split("since=")[1]) : null;
    };
    const seeded = () => {
      const queryClient = new QueryClient();
      queryClient.setQueryData(queryKeys.flowTail("2026-08-09"), [{ ...held, tMs: Date.parse(held.ts) }]);
      return queryClient;
    };

    it("a healthy live stream polls one minute behind the newest record, not thirty", async () => {
      const queryClient = seeded();
      const { calls, impl } = makeFetchImpl(() => ({ ok: true, data: envelope([]) }));
      const { unmount } = renderHook(() => useLiveTail(true, { eventSourceFactory: factory, fetchImpl: impl, tickMs: 5000 }), {
        wrapper: wrapper(queryClient),
      });
      act(() => {
        MockEventSource.instances[0].open();
      });
      await act(async () => {
        await vi.advanceTimersByTimeAsync(5000 * 4);
      });
      expect(sinceOf(calls, "2026-08-09")).toBe("2026-08-09T11:58:00Z");
      unmount();
    });

    // A peer whose clock runs ahead says nothing of when its record was written. Why: #3773.
    it.each([["2026-08-09T14:00:00Z"], ["2026-08-09T12:10:00Z"]])("a record stamped %s, ahead of this clock, never moves the cut", async (ahead) => {
      const queryClient = seeded();
      queryClient.setQueryData(queryKeys.flowTail("2026-08-09"), (prev: unknown[] | undefined) => [
        ...(prev ?? []),
        { action: "dispatch.start", ts: ahead, execution_id: "exec-ahead", tMs: Date.parse(ahead) },
      ]);
      const { calls, impl } = makeFetchImpl(() => ({ ok: true, data: envelope([]) }));
      const { unmount } = renderHook(() => useLiveTail(true, { eventSourceFactory: factory, fetchImpl: impl, tickMs: 5000 }), {
        wrapper: wrapper(queryClient),
      });
      await act(async () => {
        MockEventSource.instances[0].open();
        MockEventSource.instances[0].open();
        await vi.advanceTimersByTimeAsync(0);
      });
      expect(sinceOf(calls, "2026-08-09")).toBe("2026-08-09T11:29:00Z");
      unmount();
    });

    describe("with a peer's record stamped ahead, now past its stamp", () => {
      // This machine's newest is from 11:00; the peer's was written at 10:55 and stamped 11:55. Why: #3773.
      const start = (respond: Parameters<typeof makeFetchImpl>[0]) => {
        vi.setSystemTime(new Date("2026-08-09T11:00:00Z"));
        const queryClient = new QueryClient();
        const at = (ts: string, id: string) => ({ action: "dispatch.start", ts, execution_id: id, tMs: Date.parse(ts) });
        queryClient.setQueryData(queryKeys.flowTail("2026-08-09"), [at("2026-08-09T11:00:00Z", "exec-own"), at("2026-08-09T11:55:00Z", "exec-peer")]);
        const { calls, impl } = makeFetchImpl(respond);
        const hook = renderHook(() => useLiveTail(true, { eventSourceFactory: factory, fetchImpl: impl, tickMs: 5000 }), { wrapper: wrapper(queryClient) });
        act(() => MockEventSource.instances[0].open());
        const reopensAt = async (time: string) => {
          calls.length = 0;
          vi.setSystemTime(new Date(time));
          await act(async () => {
            MockEventSource.instances[0].open();
            await vi.advanceTimersByTimeAsync(0);
          });
          return sinceOf(calls, "2026-08-09");
        };
        return { es: MockEventSource.instances[0], reopensAt, unmount: hook.unmount };
      };
      const answers = () => ({ ok: true as const, data: envelope([]) });
      const fails = () => ({ ok: false as const, status: 503, message: "down" });

      it("the catch-up is measured from when the stream last spoke", async () => {
        const { es, reopensAt, unmount } = start(answers);
        act(() => es.error());
        expect(await reopensAt("2026-08-09T12:00:00Z")).toBe("2026-08-09T10:30:00Z");
        unmount();
      });

      it("a message moves it on", async () => {
        const { es, reopensAt, unmount } = start(answers);
        vi.setSystemTime(new Date("2026-08-09T11:40:00Z"));
        act(() => es.emit(JSON.stringify({ action: "dispatch.start", ts: "2026-08-09T11:02:00Z", execution_id: "exec-2" })));
        act(() => es.error());
        expect(await reopensAt("2026-08-09T12:00:00Z")).toBe("2026-08-09T11:10:00Z");
        unmount();
      });

      it.each([
        ["no answer", fails],
        ["an answer for yesterday only", (path: string) => (path.startsWith("/flow/2026-08-08") ? answers() : fails())],
      ])("a catch-up that got %s leaves the gap to the next one, whatever the stream says since", async (_what, respond) => {
        const { es, reopensAt, unmount } = start(respond);
        act(() => es.error());
        expect(await reopensAt("2026-08-09T12:00:00Z")).toBe("2026-08-09T10:30:00Z");
        act(() => es.emit(JSON.stringify({ action: "dispatch.start", ts: "2026-08-09T12:00:00Z", execution_id: "exec-3" })));
        expect(await reopensAt("2026-08-09T12:05:00Z")).toBe("2026-08-09T10:30:00Z");
        unmount();
      });

      it("a stream that drops again during a catch-up still has a gap", async () => {
        let up = true;
        const { es, reopensAt, unmount } = start(() => (up ? answers() : fails()));
        act(() => es.error());
        vi.setSystemTime(new Date("2026-08-09T12:00:00Z"));
        await act(async () => {
          es.open();
          es.error();
          await vi.advanceTimersByTimeAsync(0);
        });
        up = false;
        await reopensAt("2026-08-09T12:10:00Z");
        await act(async () => {
          es.emit(JSON.stringify({ action: "dispatch.start", ts: "2026-08-09T12:10:00Z", execution_id: "exec-4" }));
          await vi.advanceTimersByTimeAsync(1000);
        });
        expect(await reopensAt("2026-08-09T12:15:00Z")).toBe("2026-08-09T11:30:00Z");
        unmount();
      });

      // `sse.ts` opens a new stream when the tab shows again, and the old one reports no error.
      it("a stream reopened without an error has a gap too", async () => {
        const { es, reopensAt, unmount } = start(fails);
        expect(await reopensAt("2026-08-09T12:00:00Z")).toBe("2026-08-09T10:30:00Z");
        act(() => es.emit(JSON.stringify({ action: "dispatch.start", ts: "2026-08-09T12:00:00Z", execution_id: "exec-5" })));
        expect(await reopensAt("2026-08-09T12:05:00Z")).toBe("2026-08-09T10:30:00Z");
        unmount();
      });

      it("an answer asked for before the drop closes nothing after it", async () => {
        let held: (() => void)[] | null = [];
        const respond = () => (held ? new Promise((done) => held!.push(() => done(answers()))) : fails());
        const { es, reopensAt, unmount } = start(respond as unknown as Parameters<typeof makeFetchImpl>[0]);
        await act(async () => {
          await vi.advanceTimersByTimeAsync(20_000); // the backstop asks for the first of its two days
        });
        const [first] = held!;
        expect(first).toBeDefined();
        act(() => es.error());
        // The second day is asked for and answered later still, after the stream is back and its own catch-up failed.
        vi.setSystemTime(new Date("2026-08-09T12:00:00Z"));
        await act(async () => {
          first();
          await vi.advanceTimersByTimeAsync(0);
        });
        const second = held![1];
        held = null;
        await reopensAt("2026-08-09T12:00:00Z");
        await act(async () => {
          second();
          await vi.advanceTimersByTimeAsync(0);
        });
        act(() => es.emit(JSON.stringify({ action: "dispatch.start", ts: "2026-08-09T12:00:00Z", execution_id: "exec-6" })));
        expect(await reopensAt("2026-08-09T12:05:00Z")).toBe("2026-08-09T10:30:20Z");
        unmount();
      });

      it("one that was answered closes it", async () => {
        const { es, reopensAt, unmount } = start(answers);
        act(() => es.error());
        await reopensAt("2026-08-09T12:00:00Z");
        vi.setSystemTime(new Date("2026-08-09T12:20:00Z"));
        act(() => es.emit(JSON.stringify({ action: "dispatch.start", ts: "2026-08-09T12:20:00Z", execution_id: "exec-7" })));
        await act(async () => {
          await vi.advanceTimersByTimeAsync(1000);
        });
        expect(await reopensAt("2026-08-09T12:25:00Z")).toBe("2026-08-09T11:50:00Z");
        unmount();
      });
    });

    it("the reconcile after a reconnect still reaches back thirty minutes", async () => {
      const queryClient = seeded();
      const { calls, impl } = makeFetchImpl(() => ({ ok: true, data: envelope([]) }));
      const { unmount } = renderHook(() => useLiveTail(true, { eventSourceFactory: factory, fetchImpl: impl, tickMs: 5000 }), {
        wrapper: wrapper(queryClient),
      });
      await act(async () => {
        MockEventSource.instances[0].open();
        MockEventSource.instances[0].error();
        MockEventSource.instances[0].open();
        await Promise.resolve();
      });
      expect(sinceOf(calls, "2026-08-09")).toBe("2026-08-09T11:29:00Z");
      unmount();
    });

    it("a poll while the stream is down reaches back thirty minutes too", async () => {
      const queryClient = seeded();
      const { calls, impl } = makeFetchImpl(() => ({ ok: true, data: envelope([]) }));
      const { unmount } = renderHook(() => useLiveTail(true, { eventSourceFactory: factory, fetchImpl: impl, tickMs: 5000 }), {
        wrapper: wrapper(queryClient),
      });
      // Never opened: the push path is not carrying anything.
      await act(async () => {
        await vi.advanceTimersByTimeAsync(5000 * 4);
      });
      expect(sinceOf(calls, "2026-08-09")).toBe("2026-08-09T11:29:00Z");
      unmount();
    });
  });

  it("merges reconciled records into the flowTail cache, deduped against what's already there", async () => {
    const queryClient = new QueryClient();
    const rec = { action: "dispatch.complete", ts: "2026-08-09T11:59:00Z", execution_id: "exec-1" };
    // The cache holds the record as ingested: its wire fields plus its parsed time.
    const ingested = { ...rec, tMs: Date.parse(rec.ts) };
    const { impl } = makeFetchImpl((path) => (path.startsWith("/flow/2026-08-09?") ? { ok: true, data: envelope([rec]) } : { ok: true, data: envelope([]) }));

    const { unmount } = renderHook(
      () => useLiveTail(true, { eventSourceFactory: factory, fetchImpl: impl, tickMs: 5000 }),
      { wrapper: wrapper(queryClient) },
    );

    await act(async () => {
      await vi.advanceTimersByTimeAsync(5000 * 4);
    });

    expect(queryClient.getQueryData(queryKeys.flowTail("2026-08-09"))).toEqual([ingested]);

    // A second reconcile round with the SAME record must not duplicate it.
    await act(async () => {
      await vi.advanceTimersByTimeAsync(5000 * 4);
    });
    expect(queryClient.getQueryData(queryKeys.flowTail("2026-08-09"))).toEqual([ingested]);

    unmount();
  });

  it("UTC date rollover: closes the old stream, invalidates flowDate for the new day pair, and opens a new stream", async () => {
    const queryClient = new QueryClient();
    const invalidateSpy = vi.spyOn(queryClient, "invalidateQueries");
    const { impl } = makeFetchImpl(() => ({ ok: true, data: envelope([]) }));

    const { unmount } = renderHook(
      () => useLiveTail(true, { eventSourceFactory: factory, fetchImpl: impl, tickMs: 5000 }),
      { wrapper: wrapper(queryClient) },
    );

    expect(MockEventSource.instances).toHaveLength(1);
    expect(MockEventSource.instances[0].url).toBe("/flow/2026-08-09/stream");
    const firstStream = MockEventSource.instances[0];

    // Cross midnight UTC.
    vi.setSystemTime(new Date("2026-08-10T00:00:05Z"));
    await act(async () => {
      await vi.advanceTimersByTimeAsync(5000);
    });

    expect(firstStream.closed, "the old day's stream must be closed on rollover").toBe(true);
    expect(MockEventSource.instances).toHaveLength(2);
    expect(MockEventSource.instances[1].url).toBe("/flow/2026-08-10/stream");
    expect(invalidateSpy).toHaveBeenCalledWith({ queryKey: queryKeys.flowDate("2026-08-10") });
    expect(invalidateSpy).toHaveBeenCalledWith({ queryKey: queryKeys.flowDate("2026-08-09") });

    unmount();
  });

  it("a malformed SSE record is dropped, not thrown, and doesn't touch the cache", () => {
    const queryClient = new QueryClient();
    const { unmount } = renderHook(() => useLiveTail(true, { eventSourceFactory: factory, tickMs: 5000 }), {
      wrapper: wrapper(queryClient),
    });

    expect(() =>
      act(() => {
        MockEventSource.instances[0].emit("{not json");
      }),
    ).not.toThrow();
    expect(queryClient.getQueryData(queryKeys.flowTail("2026-08-09"))).toBeUndefined();

    unmount();
  });

  it("when disabled, never opens a stream or starts the ticker", async () => {
    const queryClient = new QueryClient();
    const { calls, impl } = makeFetchImpl(() => ({ ok: true, data: envelope([]) }));

    const { unmount } = renderHook(
      () => useLiveTail(false, { eventSourceFactory: factory, fetchImpl: impl, tickMs: 5000 }),
      { wrapper: wrapper(queryClient) },
    );

    expect(MockEventSource.instances).toHaveLength(0);

    await act(async () => {
      await vi.advanceTimersByTimeAsync(5000 * 8);
    });
    expect(calls).toHaveLength(0);
    expect(MockEventSource.instances).toHaveLength(0);

    unmount();
  });

  it("without EventSource support (no factory, jsdom has none), never crashes and stays reporting reconnecting — the polling backstop is not a live stream", async () => {
    // (2026-09-06) `canStream` is false here, so `openTail` is never
    // called and `onOpen` never fires — the status must stay pessimistic
    // for the hook's whole life, not just its first render. Before this
    // fix, an optimistic-"live" initial state had no path back to
    // "reconnecting" for a route where streaming is structurally
    // impossible, so it falsely reported "live" forever.
    const queryClient = new QueryClient();
    expect(typeof globalThis.EventSource).toBe("undefined");

    const { result, unmount } = renderHook(() => useLiveTail(true, { tickMs: 5000 }), {
      wrapper: wrapper(queryClient),
    });

    expect(result.current).toBe("reconnecting");
    expect(MockEventSource.instances).toHaveLength(0);

    unmount();
  });

  // ── (#2683) The silence watchdog ────────────────────────────────────────
  //
  // `EventSource` only reports a drop it NOTICES. A half-open TCP connection
  // — the host slept, the path went away without an RST — delivers no `error`
  // event ever, so every test above this block passes while the hook happily
  // claims `live` over a connection that will never deliver another byte.
  //
  // The trap in fixing it is the INVERTED case: a healthy fleet that nobody
  // is dispatching to emits no records for hours, and a watchdog keyed on
  // "records arrived" would repaint the header on every quiet afternoon. So
  // the signal is CONTACT — the daemon answered, over either transport — and
  // both directions are pinned below.

  it("goes reconnecting when a stream that never errors stops delivering AND the daemon stops answering", async () => {
    const queryClient = new QueryClient();
    // Every reconcile fails: this is a daemon that is simply gone. Note it
    // fails the way `fetchJson` really fails — a resolved `ok:false`, not a
    // rejection (see `lib/fetcher.ts`).
    const { impl } = makeFetchImpl(() => ({ ok: false, status: null, message: "network error" }));

    const { result, unmount } = renderHook(
      () => useLiveTail(true, { eventSourceFactory: factory, fetchImpl: impl, tickMs: 5000 }),
      { wrapper: wrapper(queryClient) },
    );

    act(() => {
      MockEventSource.instances[0].open();
    });
    expect(result.current).toBe("live");

    // 40s — two whole reconcile windows — with no message and no successful
    // fetch. The EventSource is never told to error, and never does.
    await act(async () => {
      await vi.advanceTimersByTimeAsync(40_000);
    });

    expect(result.current, "a silent connection must stop being called live").toBe("reconnecting");
    // …and `reconnecting` is made TRUE rather than merely said: a half-open
    // EventSource never retries on its own, so the watchdog tears it down
    // and opens a real replacement.
    expect(MockEventSource.instances[0].closed).toBe(true);
    expect(MockEventSource.instances).toHaveLength(2);
    expect(MockEventSource.instances[1].url).toBe("/flow/2026-08-09/stream");

    // The replacement connecting is what flips it back.
    act(() => {
      MockEventSource.instances[1].open();
    });
    expect(result.current).toBe("live");

    unmount();
  });

  it("stays live on a healthy but IDLE connection — no records is normal, not a failure (the inverted case)", async () => {
    const queryClient = new QueryClient();
    // Reconciles succeed and return NOTHING, which is exactly what a quiet
    // fleet looks like all day.
    const { impl } = makeFetchImpl(() => ({ ok: true, data: envelope([]) }));

    const { result, unmount } = renderHook(
      () => useLiveTail(true, { eventSourceFactory: factory, fetchImpl: impl, tickMs: 5000 }),
      { wrapper: wrapper(queryClient) },
    );

    act(() => {
      MockEventSource.instances[0].open();
    });
    expect(result.current).toBe("live");

    // Three times the watchdog window, with not one record in it.
    await act(async () => {
      await vi.advanceTimersByTimeAsync(120_000);
    });

    expect(result.current, "an idle fleet is not a dead daemon").toBe("live");
    expect(MockEventSource.instances, "and nothing was torn down and reopened").toHaveLength(1);

    unmount();
  });

  it("SSE traffic alone keeps it live — the stream answering IS contact, even with the backstop failing", async () => {
    const queryClient = new QueryClient();
    const { impl } = makeFetchImpl(() => ({ ok: false, status: 500, message: "500 Internal Server Error" }));

    const { result, unmount } = renderHook(
      () => useLiveTail(true, { eventSourceFactory: factory, fetchImpl: impl, tickMs: 5000 }),
      { wrapper: wrapper(queryClient) },
    );

    act(() => {
      MockEventSource.instances[0].open();
    });

    // 30s of silence — inside the window — then one record, then 30s more.
    // Neither gap alone reaches the timeout, so the status never flips.
    await act(async () => {
      await vi.advanceTimersByTimeAsync(30_000);
    });
    act(() => {
      MockEventSource.instances[0].emit(JSON.stringify({ action: "dispatch.start", ts: "2026-08-09T12:00:30Z" }));
    });
    await act(async () => {
      await vi.advanceTimersByTimeAsync(30_000);
    });

    expect(result.current).toBe("live");
    expect(MockEventSource.instances).toHaveLength(1);

    unmount();
  });

  it("unmount tears down the EventSource and clears the ticker (no further reconcile fetches)", async () => {
    const queryClient = new QueryClient();
    const { calls, impl } = makeFetchImpl(() => ({ ok: true, data: envelope([]) }));

    const { unmount } = renderHook(
      () => useLiveTail(true, { eventSourceFactory: factory, fetchImpl: impl, tickMs: 5000 }),
      { wrapper: wrapper(queryClient) },
    );
    const stream = MockEventSource.instances[0];

    unmount();
    expect(stream.closed).toBe(true);

    await act(async () => {
      await vi.advanceTimersByTimeAsync(5000 * 8);
    });
    expect(calls, "no reconcile fetch should fire after unmount").toHaveLength(0);
  });
});
