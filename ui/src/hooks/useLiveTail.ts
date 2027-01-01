import { useEffect, useState } from "react";
import { useQueryClient, type QueryClient } from "@tanstack/react-query";
import { fetchJson } from "../lib/fetcher";
import { queryKeys, PRESENCE_POLL_MS, LIVE_CONTACT_TIMEOUT_MS } from "../lib/queryKeys";
import { mergeTailRecords, prevDateUTC, todayUTC, LIVE_WINDOW_MS } from "../lib/flow";
import { startFlowTail, type FlowTailHandle } from "../lib/sse";
import { liveStore } from "../lib/liveChannel";
import { ingest, latestByTime, type NormRecord } from "../lib/ingest";

/**
 * The live-tail wiring — the SSE tail, the reconcile backstop, and the
 * date-rollover detection — as ONE hook, mounted once at `App.tsx`'s root
 * (the same App-level scope `useFlowWindow`/`useLiveMachines` already run
 * at). Owns:
 *
 * 1. The SSE tail itself (`lib/sse.ts::startFlowTail`, extended this packet
 *    with the `onOpen`/`onError` handlers this hook drives its status from).
 * 2. The ~20s reconcile backstop (every 4th 5s tick — `RECONCILE_BACKSTOP_MS`
 *    in `queryKeys.ts`, recorded there since Packet 1.5 for this packet to
 *    pick up).
 * 3. UTC date-rollover: closes the old day's stream, invalidates the
 *    `flowDate` queries for the new [prevDate, today] pair (so
 *    `useFlowWindow`'s own `useQueries` refetch fresh content — the
 *    `loadLiveWindow(nd)` half of legacy's rollover handler), and reopens
 *    the tail against the new day.
 *
 * Every record this hook appends (via SSE `onmessage`) or backfills (via
 * reconcile) lands in `queryKeys.flowTail(date)` — a cache slot
 * `useFlowWindow` reads (via `skipToken`, never fetches) and merges into its
 * own two-day window. This hook never touches `flowDate` directly except to
 * INVALIDATE it on rollover; it doesn't own that cache's content, only the
 * tail's.
 *
 * Not gated by `enabled` internally — the caller passes whether the tail
 * should run. `App.tsx` passes `isLiveRoute(route)` for its OWN (fleet-wide)
 * mount, so its copy only runs on a genuinely live route (see `lib/route.ts`'s
 * own doc for why `playback`/`session`/`mission` are excluded there,
 * mirroring legacy's `wantsPlayback` gate on `startLiveTail`).
 * `MissionGraphLens.tsx` (#1868) is a SECOND caller — it mounts its own copy
 * of this exact hook, unconditionally enabled while it's mounted, precisely
 * because the App-level copy is gated OFF for its route; see that
 * component's own doc for why one mounted copy at a time is what actually
 * runs, never two.
 */
/**
 * What the header's badge is allowed to claim. `live` means the daemon has
 * been in CONTACT with this page inside `LIVE_CONTACT_TIMEOUT_MS` — not that
 * records are arriving, and (#2683) no longer merely that `EventSource` has
 * not complained. See the silence watchdog in the ticker below.
 *
 * The deliberate boundary: a stream that goes half-open while the daemon's
 * HTTP still answers keeps reporting `live`, because the reconcile backstop
 * is still pulling current records over that working transport — the page's
 * claim ("what you are looking at is current") remains true, only the push
 * path is degraded. What the watchdog removes is the case where NEITHER
 * transport is answering and the page said `live` anyway.
 */
export type LiveTailStatus = "live" | "reconnecting";

/** `RECONCILE_OVERLAP_MS`. Safety margin the reconcile's `?since=`
 * subtracts from the newest record already held, so a reconnect gap is still
 * caught without re-pulling the whole day. Used when the stream is NOT
 * carrying records: the self-heal after a reconnect, and every backstop poll
 * while the stream is down. */
const RECONCILE_OVERLAP_MS = 30 * 60 * 1000;

/** The backstop's overlap while the stream is live. The stream already
 * delivers every line the daemon appends, so the poll only has to catch a
 * record that lands at the edge of the newest one held. The 30-minute margin
 * on every 20s poll re-downloaded about 660 KB of records a healthy stream
 * had already delivered. */
const LIVE_RECONCILE_OVERLAP_MS = 60 * 1000;

/** Injectable seams for testing — `eventSourceFactory`/`fetchImpl`/`tickMs`
 * are never passed in production (`App.tsx` calls `useLiveTail(enabled)`
 * with no second arg for those three), matching `lib/sse.ts`'s own
 * factory-injection precedent. `onContact` is the one exception: `App.tsx`
 * DOES pass it in production — see its own doc. */
export interface UseLiveTailDeps {
  eventSourceFactory?: (url: string) => EventSource;
  fetchImpl?: typeof fetchJson;
  /** Overrides the 5s ticker (`PRESENCE_POLL_MS`) — tests use this to avoid
   * waiting on real wall-clock intervals. */
  tickMs?: number;
  /** (#2886 pass 4, "half-open connection race") Invoked with `Date.now()`
   * every time this hook records CONTACT with the daemon — the exact same
   * events that drive `markContact()` below and the silence watchdog's own
   * `lastContactMs`. Exposing it this way, rather than changing this hook's
   * return value from a bare `LiveTailStatus` to a richer object, keeps
   * every existing `LiveTailStatus` consumer (`Masthead`, `MachineDrawer`,
   * `PhoneDrawer`, `machineStatsContent`) untouched — only `App.tsx` (the
   * one caller) reads the extra signal, by writing it into a ref rather
   * than `useState`, so a message every ~2s never forces a re-render on its
   * own; see `App.tsx`'s own doc. */
  onContact?: (ms: number) => void;
  /** (#2928) Test seam: where live samples go. Production uses the page's
   *  one `liveStore`. */
  liveSink?: { ingest: (data: string) => unknown };
}

/** `nd!==LIVE_ES_DATE`'s reload half —
 * `loadLiveWindow(nd)`'s effect achieved here by INVALIDATING the two
 * `flowDate` queries `useFlowWindow` owns, rather than fetching here too and
 * risking a second, differently-shaped write into a cache slot this hook
 * doesn't own. */
function reloadWindowForNewDay(queryClient: QueryClient, newToday: string): void {
  queryClient.invalidateQueries({ queryKey: queryKeys.flowDate(newToday) });
  queryClient.invalidateQueries({ queryKey: queryKeys.flowDate(prevDateUTC(newToday)) });
}

/** Where a day's catch-up starts. A record stamped ahead (a peer's clock) says nothing of when it was written, even
 * once its stamp has passed, so never later than `heardMs`. Why: #3773. */
function catchUpFrom(held: NormRecord[], cutMs: number, heardMs: number, overlapMs: number): number {
  const notAhead = held.filter((r) => r.tMs !== null && r.tMs <= Date.now());
  const newest = latestByTime(notAhead)?.tMs ?? 0;
  return newest ? Math.max(cutMs, Math.min(newest, heardMs) - overlapMs) : cutMs;
}

/** `reconcileLiveWindow()`. Fetches
 * `/flow/<d>?since=<newest held - overlap>` for `[prevDate(date), date]`
 * and merges anything new into that day's `flowTail` cache slot, deduped +
 * windowed via `mergeTailRecords` (this hook's `SEEN_KEYS` analog). */
async function reconcile(
  queryClient: QueryClient,
  date: string,
  fetchImpl: typeof fetchJson,
  overlapMs: number,
  heardMs: number,
): Promise<{ contacted: boolean; complete: boolean }> {
  // (#2683) Returns whether the daemon ANSWERED — at least one of the two
  // days' reads came back `ok`. Deliberately not "did records arrive": an
  // idle fleet reconciles successfully with an empty body all day long, and
  // conflating the two is exactly the watchdog misfire this function's one
  // caller has to avoid. A thrown fetch or a non-2xx is no contact.
  let answered = 0;
  const cutMs = Date.now() - LIVE_WINDOW_MS;
  for (const d of [prevDateUTC(date), date]) {
    const tailKey = queryKeys.flowTail(d);
    const dayKey = queryKeys.flowDate(d);
    const existingTail = queryClient.getQueryData<NormRecord[]>(tailKey) ?? [];
    const dayResult = queryClient.getQueryData<{ ok: boolean; data?: unknown }>(dayKey);
    const existingDay = dayResult && dayResult.ok ? ingest(dayResult.data) : [];
    const sinceMs = catchUpFrom([...existingDay, ...existingTail], cutMs, heardMs, overlapMs);
    const sinceIso = new Date(sinceMs).toISOString().replace(/\.\d+Z$/, "Z");
    let res;
    try {
      res = await fetchImpl<unknown>(`/flow/${d}?since=${encodeURIComponent(sinceIso)}`);
    } catch {
      continue; // transient — the next tick retries, same as legacy's try/catch-per-day
    }
    if (!res.ok) continue;
    answered += 1;
    const recs = ingest(res.data);
    if (!recs.length) continue;
    queryClient.setQueryData<NormRecord[]>(tailKey, (prev) => mergeTailRecords(prev ?? [], recs, cutMs));
  }
  return { contacted: answered > 0, complete: answered === 2 };
}

export function useLiveTail(enabled: boolean, deps: UseLiveTailDeps = {}): LiveTailStatus {
  const queryClient = useQueryClient();
  // (2026-09-06, live review) Optimistic "live" before the stream has ever
  // actually opened was a false claim in two shapes: a fresh mount reports
  // "live" for the split second before the first `onOpen`, AND — the worse
  // case — when `canStream` is false (no `EventSource`, no test factory)
  // `openTail` is never called at all, so `onOpen` never fires and the
  // status would stay "live" forever even though the polling backstop
  // below is not a live stream. Starting pessimistic and only flipping to
  // "live" on a real `onOpen` fixes both: a route where streaming is
  // impossible now correctly reports "reconnecting" for its whole life.
  const [status, setStatus] = useState<LiveTailStatus>("reconnecting");
  const { eventSourceFactory, fetchImpl, tickMs, onContact, liveSink } = deps;

  useEffect(() => {
    if (!enabled) return;
    // `typeof EventSource==="undefined"` guard.
    // jsdom (this app's unit-test environment) has no `EventSource` global;
    // a test-injected `eventSourceFactory` bypasses the check, same as
    // `sse.test.ts`'s own MockEventSource pattern.
    const canStream = typeof EventSource !== "undefined" || !!eventSourceFactory;
    const doFetch = fetchImpl ?? fetchJson;

    let cancelled = false;
    let tailDate = todayUTC();
    let handle: FlowTailHandle | null = null;
    // (#2683) The silence watchdog's two pieces of state.
    //
    // `liveNow` mirrors `status` inside the effect so the ticker can read it
    // without a ref and without re-running this effect on every flip — every
    // `setStatus` in this hook happens here, so the two cannot diverge.
    //
    // `lastContactMs` is the last moment the DAEMON answered this page, by
    // either transport: an SSE message, an SSE (re)connect, or a reconcile
    // fetch that came back `ok`. It is NOT "the last record we received" —
    // that is the distinction between dead and idle, and getting it wrong in
    // the other direction (a watchdog that fires on a quiet fleet) would be
    // worse than the bug it fixes, since silence is the NORMAL state of a
    // machine nobody is dispatching to.
    let liveNow = false;
    let lastContactMs = Date.now();
    const markContact = () => {
      lastContactMs = Date.now();
      onContact?.(lastContactMs);
    };
    // Nothing before `heardMs` is missing here; the stream moves it only while no gap is open. Why: #3773.
    let heardMs = Date.now();
    let gapOpen = false;
    let opens = 0;
    const markHeard = () => {
      markContact();
      if (!gapOpen) heardMs = lastContactMs;
    };
    const runReconcile = (date: string, overlapMs: number) => {
      const [askedMs, askedIn] = [Date.now(), opens];
      void reconcile(queryClient, date, doFetch, overlapMs, heardMs).then(({ contacted, complete }) => {
        if (cancelled) return;
        if (contacted) markContact();
        if (!complete) return;
        heardMs = askedMs;
        // Only an answer asked for on the stream now open reaches past its start.
        if (askedIn === opens) gapOpen = false;
      });
    };

    const openTail = (date: string) => {
      handle = startFlowTail(queryClient, queryKeys.flowTail(date), date, eventSourceFactory, {
        onOpen: () => {
          if (cancelled) return;
          setStatus("live");
          liveNow = true;
          markContact();
          // (#1480 part 1) Self-heal on RECONNECT (not the initial connect)
          // — a reconnected EventSource tails from NOW, silently dropping
          // whatever was emitted during the gap. Reconcile pulls it back in.
          // A reopened tab reports no error for the stream it replaces. Why: #3773.
          opens += 1;
          if (opens === 1) return;
          gapOpen = true;
          runReconcile(date, RECONCILE_OVERLAP_MS);
        },
        onError: () => {
          if (cancelled) return;
          // (#1480 part 2) A drop is visible — never silently keep showing
          // stale "live" state over a dead stream.
          setStatus("reconnecting");
          liveNow = false;
        },
        // A message — even one that fails to parse — proves the stream is
        // carrying bytes right now.
        onMessage: () => {
          if (cancelled) return;
          markHeard();
        },
        // (#2928) A live sample proves contact too, and feeds the live
        // overlay (`lib/liveChannel.ts`) — never the flow-tail cache.
        onLive: (data) => {
          if (cancelled) return;
          markHeard();
          (liveSink ?? liveStore).ingest(data);
        },
      });
    };

    if (canStream) openTail(tailDate);

    let tick = 0;
    const timer = setInterval(() => {
      const nd = todayUTC();
      if (nd !== tailDate) {
        handle?.close();
        tailDate = nd;
        reloadWindowForNewDay(queryClient, nd);
        if (canStream) openTail(nd);
      }
      tick += 1;
      if (tick % 4 === 0) runReconcile(tailDate, liveNow ? LIVE_RECONCILE_OVERLAP_MS : RECONCILE_OVERLAP_MS);
      // (#2683) The silence watchdog. `EventSource` only reports a drop it
      // NOTICES: a half-open TCP connection (the host slept, the path went
      // away without an RST) delivers no `error` event at all, so `onError`
      // above never fires and the header goes on claiming `live` over a
      // connection that will never deliver another byte. Nothing else in
      // this hook could catch that — the reconcile backstop keeps the DATA
      // roughly current when it can still reach the daemon, but it never
      // touched the status.
      //
      // Only fires while we currently claim `live`: once the status is
      // already `reconnecting`, the EventSource's own retry loop owns the
      // reconnect and forcing a second one on top of it would fight it.
      if (liveNow && Date.now() - lastContactMs >= LIVE_CONTACT_TIMEOUT_MS) {
        setStatus("reconnecting");
        liveNow = false;
        // Say it and MEAN it: `reconnecting` is a false label of its own if
        // nothing is actually reconnecting, and a half-open EventSource
        // never retries on its own. Tear it down and open a fresh one — a
        // real attempt, whose `onOpen` flips the status back and whose
        // #1480 self-heal reconcile backfills whatever the gap swallowed.
        if (canStream) {
          handle?.close();
          openTail(tailDate);
        }
      }
    }, tickMs ?? PRESENCE_POLL_MS);

    return () => {
      cancelled = true;
      clearInterval(timer);
      handle?.close();
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps -- eventSourceFactory/fetchImpl/tickMs are test-only seams, stable (undefined) in production; onContact IS passed in production but App.tsx gives it a stable (useCallback) identity, so omitting it here costs nothing and avoids tearing this effect down on every App render.
  }, [enabled, queryClient, eventSourceFactory, fetchImpl, tickMs]);

  return status;
}
