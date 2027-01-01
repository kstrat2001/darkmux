import type { QueryClient, QueryKey } from "@tanstack/react-query";
import { ingestRecord, type NormRecord } from "./ingest";

/**
 * SSE spike (packet brief: prove the wiring pattern here; the LIVE proof
 * against the flatsat's real `/flow/:date/stream` route is Packet 5's job,
 * not this one). Feeds an `EventSource` into `queryClient.setQueryData` for a
 * flow-tail query, with reconnect-on-visibilitychange — the same shape the
 * legacy viewer's `startLiveTail`/date-rollover handling implements
 * (`viewer.html` around `LIVE_ES`), ported to the Query cache instead of a
 * hand-rolled render call.
 *
 * Deliberately NOT a React hook — a hook wrapper is a lens-packet concern
 * once a real flow-tail component exists to own the effect's lifecycle. This
 * module is the reusable primitive underneath one.
 *
 * (Packet 5) EXTENDED, not rewritten, per the packet brief: `startFlowTail`
 * gained an optional `handlers` param (`FlowTailHandlers`, below) so
 * `hooks/useLiveTail.ts` can drive the live/reconnecting mode-badge honesty
 * legacy's `LIVE_ES.onopen`/`.onerror` implement, plus the #1480 self-heal
 * reconcile-on-reconnect — without either duplicating this module's
 * EventSource lifecycle management or reaching into its private `source`
 * variable. The append/reconnect-on-visibility behavior this spike already
 * proved is UNCHANGED; every existing call site (including `sse.test.ts`)
 * sees no behavior difference from the new, optional 5th parameter.
 */

/** The longest a streamed record waits to be written. A tab may run no
 *  animation frames (hidden, throttled, a headless browser that draws
 *  nothing), and nothing paints there, so a coarse timer is enough. */
const MAX_FLUSH_WAIT_MS = 1_000;

export interface FlowTailHandle {
  close: () => void;
}

/** (Packet 5) Connection-state callbacks — the primitive's own twin of
 * `EventSource.onopen`/`.onerror`, threaded through so a caller can drive
 * the legacy `#modebadge` live/reconnecting honesty (viewer.html's
 * `LIVE_ES.onopen`/`.onerror`, 3609-3625) without reaching into the
 * `EventSource` itself — `useLiveTail` is the one caller today. Both are
 * OPTIONAL and purely additive: a caller that doesn't pass `handlers` (every
 * existing call site, including `sse.test.ts`) sees no behavior change. */
export interface FlowTailHandlers {
  /** Fires on every successful (re)connect, including the FIRST one — a
   * caller that wants the "self-heal on RECONNECT only, not the initial
   * connect" distinction (#1480 part 1) tracks that itself, the same way
   * `LIVE_ES.onopen`'s own `everOpened` flag does. */
  onOpen?: () => void;
  onError?: () => void;
  /** (#2683) Fires on every `message` event the stream delivers, BEFORE the
   * record is parsed — a malformed line still proves the transport is alive,
   * which is the only thing this callback reports. `useLiveTail`'s silence
   * watchdog uses it as one of its two contact signals; nothing else does.
   * Optional and purely additive, same as the two above. */
  onMessage?: () => void;
  /** (#2928) Fires with the data of every `event: live` frame — the live
   *  channel's samples, which ride the same stream as named events so an
   *  older viewer (listening only for `message`) ignores them. Never
   *  appended to the flow-tail cache: a live sample is not a flow record. */
  onLive?: (data: string) => void;
}

/**
 * Open (or reuse) an `EventSource` against `/flow/:date/stream`, appending
 * each parsed record onto the `queryKey`'s cached array via
 * `setQueryData`. Reconnects when the tab becomes visible again after having
 * gone hidden — a backgrounded tab's `EventSource` can silently stop
 * receiving events on some platforms; visibility is the same signal the
 * legacy viewer's date-rollover poll loop already treats as "worth
 * re-checking state over."
 */
export function startFlowTail(
  queryClient: QueryClient,
  queryKey: QueryKey,
  date: string,
  eventSourceFactory: (url: string) => EventSource = (url) => new EventSource(url),
  handlers?: FlowTailHandlers,
): FlowTailHandle {
  let source: EventSource | null = null;
  // Records parsed since the last cache write. Every write re-merges the
  // whole 24h window downstream (`useFlowWindow`), so a burst of records is
  // one write per animation frame, not one per record. A timer stands beside
  // the frame for a tab that runs none; whichever comes first writes, and a
  // tab going hidden writes whatever was waiting.
  let pending: NormRecord[] = [];
  let frame: number | null = null;
  let timer: ReturnType<typeof setTimeout> | null = null;

  const cancelScheduled = () => {
    if (frame !== null) cancelAnimationFrame(frame);
    if (timer !== null) clearTimeout(timer);
    frame = null;
    timer = null;
  };

  const schedule = () => {
    if (timer !== null) return;
    timer = setTimeout(flush, MAX_FLUSH_WAIT_MS);
    frame = requestAnimationFrame(flush);
  };

  const flush = () => {
    cancelScheduled();
    if (!pending.length) return;
    const batch = pending;
    pending = [];
    queryClient.setQueryData<NormRecord[]>(queryKey, (prev) => [...(prev ?? []), ...batch]);
  };

  const appendRecord = (raw: string) => {
    let parsed: unknown;
    try {
      parsed = JSON.parse(raw);
    } catch {
      // A malformed line from the stream is dropped, not thrown — the tail
      // must not die because one record failed to parse.
      return;
    }
    const rec = ingestRecord(parsed);
    if (!rec) return;
    pending.push(rec);
    schedule();
  };

  const open = () => {
    source?.close();
    source = eventSourceFactory(`/flow/${date}/stream`);
    source.onmessage = (event: MessageEvent<string>) => {
      handlers?.onMessage?.();
      appendRecord(event.data);
    };
    source.onopen = () => handlers?.onOpen?.();
    source.onerror = () => handlers?.onError?.();
    // (#2928) `addEventListener` is optional on a test double.
    source.addEventListener?.("live", (event: Event) => {
      handlers?.onLive?.(String((event as MessageEvent<string>).data));
    });
  };

  const onVisibilityChange = () => {
    if (document.visibilityState === "visible") {
      open();
    } else {
      flush();
    }
  };

  open();
  document.addEventListener("visibilitychange", onVisibilityChange);

  return {
    close: () => {
      // What is still waiting for its frame belongs to this tail's day: write
      // it now, so a rollover or an unmount loses nothing.
      flush();
      source?.close();
      source = null;
      document.removeEventListener("visibilitychange", onVisibilityChange);
    },
  };
}
