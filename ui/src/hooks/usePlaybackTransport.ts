import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { computeTMax, computeTMin } from "../lib/flow";
import { recordsAsOf, type NormRecord } from "../lib/ingest";
import { isMissionLifecycle, spanOf } from "../lib/lifecycle";
import { runIndex, type RunGroup } from "../lib/runRef";
import { maxOf, minOf } from "../lib/numbers";

/** (#2346) What the transport's `tMin`/`tMax` scope to. `day` (the
 * default) is the pre-existing behavior — the whole loaded day. A
 * `dispatch`/`mission` focus narrows the range to that ONE thing's own
 * span, so the playhead's ceiling is the run's/mission's own end rather
 * than the day's last record — the bug this exists to fix (#2346): the
 * masthead scrubber pinned at the day's own last record while the open
 * run's own wall clock ended hours earlier, two clocks describing two
 * different subjects.
 *
 * `records` carries the focus's OWN fetch (`routeRecords.records` for a
 * dispatch, `missionRecordsQuery.data` for a mission — `App.tsx`'s own
 * doc) — NEVER derived by filtering `dayRecords`. A live daemon's
 * `/flow/<date>` is a CAPPED, TIME-WINDOWED slice (#2346 live-render
 * finding): a long-running dispatch that started hours before the window's
 * current floor has ZERO records inside it, so filtering `dayRecords` by
 * `session_id` silently found nothing and fell back to the whole-day range
 * — reproducing the exact bug this hook exists to fix. The focus's own
 * per-session/per-mission fetch has no such cap. */
export type PlaybackFocus =
  | { kind: "day" }
  | { kind: "dispatch"; sessionId: string; records: NormRecord[] }
  | { kind: "mission"; missionId: string; records: NormRecord[] };

const DAY_FOCUS: PlaybackFocus = { kind: "day" };

/** A stable primitive identity for a focus — used as a `useMemo`/effect key
 * instead of the focus OBJECT's own identity, which a caller (`App.tsx`)
 * has no reason to keep stable across renders (a fresh `{kind:"dispatch",
 * sessionId, records}` literal every render is normal React, not a bug). */
function focusKeyOf(focus: PlaybackFocus): string {
  if (focus.kind === "dispatch") return `dispatch:${focus.sessionId}`;
  if (focus.kind === "mission") return `mission:${focus.missionId}`;
  return "day";
}

/** A cheap signature for the focus's OWN records — length plus the last
 * one's `ts` — used as a THIRD memo key alongside `focusKeyOf` above.
 * `routeRecords.records` is rebuilt (a new array, same content) on every
 * render of its own producer (`useRouteRecords`'s `recordsOf` is not
 * memoized), so keying on the array's REFERENCE would recompute the range
 * on every tick of the transport's own 100ms play loop — the exact waste
 * `focusKeyOf` above already avoids for the id. Length+last-ts is not a
 * cryptographic guarantee, but a session's/mission's own record set only
 * ever APPENDS while it is open, so this changes exactly when the content
 * that matters (the newest bookend) changes, and settles once it does. */
function focusRecordsSignature(focus: PlaybackFocus): string {
  if (focus.kind === "day") return "";
  const recs = focus.records;
  return recs.length ? `${recs.length}:${recs[recs.length - 1].ts}` : "0";
}

/** The focus's own span, from its runs' lifecycles (`lib/lifecycle.ts`'s
 * `spanOf`): a dispatch is its session's runs, first start to last close; a
 * mission is its own lifecycle session, `mission.start` to its close or
 * abort. Where a bookend is missing (a run mid-flight has no close yet; an
 * oddly-shaped record set has no start), the focus's earliest/latest record
 * stands in.
 *
 * `dayRecords` is used ONLY as the fallback range — never to find the
 * focus's own records (see the `PlaybackFocus` doc above for why that was
 * the bug). Falls back to the WHOLE day when the focus's own fetch hasn't
 * landed yet (still loading: `focus.records` is empty) or has nothing
 * matching (a stale/foreign id) — an empty range is worse than a
 * wrong-but-honest one, and the moment the real records arrive this
 * function starts returning the narrow range instead (the preserve-or-snap
 * effect in the hook below is what makes the PLAYHEAD follow that change,
 * not just the range). */
function focusRange(dayRecords: NormRecord[], focus: PlaybackFocus): { tMin: number; tMax: number } {
  if (focus.kind === "day") return { tMin: computeTMin(dayRecords), tMax: computeTMax(dayRecords) };
  const { runs, scoped } = focusRuns(focus);
  if (!scoped.length) return { tMin: computeTMin(dayRecords), tMax: computeTMax(dayRecords) };
  const spans = runs.map(spanOf);
  const starts = spans.flatMap((s) => (s.startMs === null ? [] : [s.startMs]));
  const ends = spans.flatMap((s) => (s.endMs === null ? [] : [s.endMs]));
  return {
    tMin: minOf(starts) ?? computeTMin(scoped),
    tMax: maxOf(ends) ?? computeTMax(scoped),
  };
}

/** The runs a dispatch or mission focus spans, and the records its fallback
 *  range reads. */
function focusRuns(focus: Exclude<PlaybackFocus, { kind: "day" }>): { runs: readonly RunGroup[]; scoped: NormRecord[] } {
  const ix = runIndex(focus.records);
  if (focus.kind === "dispatch") {
    // The focus's records are the page's own: a step's can span sessions. The
    // page opens at its first dispatch, so a session holding only the step's
    // own bookends does not widen it.
    const dispatched = ix.groups.filter((g) => g.attempts.some((a) => a.start !== null));
    const runs = dispatched.length ? dispatched : ix.groups;
    return { runs, scoped: runs.flatMap((g) => g.records) };
  }
  return { runs: ix.groupsOfMission(focus.missionId).filter(isMissionLifecycle), scoped: focus.records.filter((r) => r.mission_id === focus.missionId) };
}

/** (#2071) The playback transport, owned by the app shell rather than the
 * playback lens, so play/pause and the scrubber live in the sticky block
 * under the masthead on EVERY route while a recorded day is loaded — the
 * run-detail and mission lenses replay against the same clock, and a phone
 * scrolled 1,500px into the fleet stage still has the controls in view.
 *
 * `dayRecords` is the loaded day (`null` when nothing is loaded: a live
 * daemon route has nothing to scrub). The playhead resets whenever the day
 * itself changes (its span or size), matching the lens's old `[date]`
 * reset. The tick loop advances `t` by the MEASURED elapsed wall clock
 * since the previous tick times the speed, so the labeled rate holds on a
 * day of any length, and holds when the browser throttles the interval
 * (a background tab runs `setInterval` once a second; a nominal step would
 * then replay at a tenth of the label). */
/** Speed is a REAL multiplier of elapsed time: at `3600` one second of
 * wall clock replays one recorded hour. It used to be a fraction of the
 * day per tick (`PLAY_SPAN_DIVISOR = 120`: any recording, however long,
 * played out in 12 seconds), which made the "1×" label a lie — a 13-hour
 * demo day ran at ~3,900× real time under it (operator: "1× doesn't seem
 * 1×"). Labeled as recorded time per second (`speedLabel`) because a bare
 * multiplier is meaningless to a reader: `1h/s` is. The default is REAL
 * TIME (operator, 2026-09-24): a replay then plays every animation (the
 * token scope easing between 2s heartbeats, events arriving) at the pace a
 * live viewer saw it. The cycle steps UP from there (1s/s → 5s/s → 30s/s →
 * 1m/s → 10m/s → 1h/s) and wraps; 5s/s and 30s/s sit between real time and
 * 1m/s, which on its own "goes direct to hyper mode" (operator). */
const SPEEDS = [1, 5, 30, 60, 600, 3600] as const;
export type Speed = (typeof SPEEDS)[number];
export const DEFAULT_SPEED: Speed = 1;
export const PLAY_TICK_MS = 100;

export function speedLabel(speed: number): string {
  if (speed % 3600 === 0) return `${speed / 3600}h/s`;
  if (speed % 60 === 0) return `${speed / 60}m/s`;
  return `${speed}s/s`;
}

export interface PlaybackTransport {
  /** A day is loaded and non-empty: the transport renders and the lenses
   * scope to `t`. */
  active: boolean;
  /** The playhead has been moved (scrub, rewind, play) since the day
   * loaded. Until then `t` is pinned at the day's end and NOTHING is cut:
   * a session or mission that ran past the loaded day's last record (a
   * run crossing midnight) must render whole by default, exactly as it
   * did before the transport existed. Lenses scope to `t` only while this
   * is true. */
  scrubbed: boolean;
  t: number;
  /** (#2961) The monotonic time (`performance.now()`) `t` was computed at:
   *  the play tick that last advanced it, or the seek/start that set it. An
   *  animation that extrapolates the playhead between ticks anchors here,
   *  never at whenever its own render happened to land. */
  tickWallMs: number;
  tMin: number;
  tMax: number;
  playing: boolean;
  speed: Speed;
  visibleCount: number;
  totalCount: number;
  scrub: (t: number) => void;
  rewind: () => void;
  togglePlay: () => void;
  cycleSpeed: () => void;
  /** (Playback parity, Change B) Increments exactly once per SEEK — a
   * scrub, a rewind, or pressing play again after running off the end
   * (which restarts `t` at `tMin`, the same discrete jump). The 100ms play
   * tick that ADVANCES `t` during ordinary playback never touches this.
   * `App.tsx` provides it through `SeekSignalContext`; `useCountUp` and
   * `useArrivalKeys` are its consumers — see that context's own doc for
   * why this is the ONE signal that suppresses animation, rather than a
   * per-caller `liveMode` gate. */
  seekGen: number;
}

export function usePlaybackTransport(dayRecords: NormRecord[] | null, focus: PlaybackFocus = DAY_FOCUS): PlaybackTransport {
  const records = dayRecords && dayRecords.length ? dayRecords : null;
  const focusKey = focusKeyOf(focus);
  const focusRecordsSig = focusRecordsSignature(focus);
  // The day's identity for the reset below, computed over the WHOLE day —
  // deliberately independent of `focus`: a different file, date, or a
  // re-fetched window changes at least one of these, and that is what
  // warrants starting the transport over from scratch. A focus change alone
  // (opening a different dispatch on the SAME day, or that dispatch's own
  // records finally arriving) is handled by the separate preserve-or-snap
  // effect further down, not this one.
  const dayIdentity = records ? `${computeTMin(records)}:${computeTMax(records)}:${records.length}` : "";
  const range = useMemo(
    () => (records ? focusRange(records, focus) : { tMin: 0, tMax: 0 }),
    // Keyed on `focusKey` + `focusRecordsSig` (both primitives), not `focus`
    // (an object literal a caller has no reason to keep referentially
    // stable across renders, and whose OWN `.records` array is rebuilt
    // every render by its producer — `App.tsx`'s doc on `dispatchFocusRecords`)
    // — recomputing this on every render would re-derive the range on every
    // 100ms playback tick, which only ever changes `t`, never the range.
    // `focusRecordsSig` is what makes this recompute the moment the focus's
    // own fetch lands (#2346): the id doesn't change when a session's
    // records go from "still loading" to "here", but the signature does.
    // eslint-disable-next-line react-hooks/exhaustive-deps
    [records, focusKey, focusRecordsSig],
  );
  const tMax = range.tMax;
  const tMin = range.tMin;

  const [t, setT] = useState<number | null>(null);
  const [playing, setPlaying] = useState(false);
  const [tickWallMs, setTickWallMs] = useState(() => performance.now());
  const [speed, setSpeed] = useState<Speed>(DEFAULT_SPEED);
  useEffect(() => {
    setT(null);
    setPlaying(false);
    setSpeed(DEFAULT_SPEED);
  }, [dayIdentity]);

  const playheadT = t ?? tMax;

  // (#2346) A RANGE change on the SAME day preserves the ABSOLUTE playhead
  // when it still falls inside the new range, and otherwise snaps to the
  // new range's own end — the same "pinned at end until scrubbed" default a
  // fresh focus gets. Two distinct events both count as a range change, and
  // this effect must catch BOTH:
  //
  //   1. A focus SWITCH (opening a different dispatch/mission, or leaving
  //      one for the day view) — `focusKey` changes.
  //   2. The CURRENT focus's own records arriving LATE (mount fetches the
  //      session; `focus.records` starts empty, so `focusRange` falls back
  //      to the day's range; the fetch lands and the range narrows to the
  //      run's own span) — `focusKey` is UNCHANGED across this, only
  //      `tMin`/`tMax` move. Keying this effect on `[focusKey, tMin, tMax]`
  //      (not `[focusKey]` alone) is what makes case 2 land the same snap
  //      case 1 gets — the live-render finding this redesign fixes: the day
  //      window was capped and time-windowed, so the run's own records were
  //      never IN `dayRecords`, and the transport had to wait on the
  //      dispatch's own fetch before it could compute the real range at
  //      all.
  //
  // `prevRef` carries the PRIOR render's resolved values (written by the
  // unconditional effect below, which always runs after this one within a
  // commit) so this effect compares against the playhead as it stood the
  // instant before the range changed, not the value this same render
  // already recomputed against the NEW tMax.
  //
  // (#2347 review, MUST FIX) `prev.playheadT` alone (the RESOLVED playhead,
  // `t ?? tMax`) cannot tell "at rest, pinned at the end" from "scrubbed to
  // exactly the end" — both read the same absolute number. That ambiguity
  // broke two real cases the SAME way: (a) the same focus's own tMax
  // GROWING while at rest (a live run without a terminal yet gets its
  // `dispatch complete` appended by the #2011 grace-window poll in
  // `useRouteRecords.ts`) — the old playhead (the OLD tMax) is still inside
  // the new, bigger range and below the new tMax, so the in-range branch
  // preserved it as a literal number instead of following the new end, and
  // the transport flipped to scrubbed and froze; (b) leaving an at-rest
  // dispatch view for the day view — the run's own end sits well inside the
  // day's much wider range, so the same in-range branch fired and left the
  // day view scrubbed at the run's own (much earlier) end, cutting the
  // fleet hero, the runs board, and the event log to that instant.
  //
  // `atRest` (`t === null` at the time `prevRef` was captured) resolves the
  // ambiguity directly: it is TRUE exactly when nothing has been scrubbed
  // yet, independent of what number the resolved playhead happened to read.
  // When the prior render was at rest, ANY range change (grow, shrink,
  // focus switch) keeps it at rest — `setT(null)`, which re-pins to
  // whatever `tMax` resolves to THIS render — before the in-range check
  // ever runs. Only a GENUINELY scrubbed prior position (`atRest: false`)
  // goes through the preserve-or-snap-by-value logic below.
  //
  // Guarded on `prev.dayIdentity === dayIdentity`: when the day ALSO
  // changed in this render, the reset effect above owns it — this one
  // no-ops rather than fighting it over which `setT` wins.
  const prevRef = useRef<{ dayIdentity: string; focusKey: string; playheadT: number; atRest: boolean } | null>(null);
  useEffect(() => {
    const prev = prevRef.current;
    if (prev && prev.dayIdentity === dayIdentity) {
      if (prev.atRest) {
        setT(null);
      } else if (prev.playheadT >= tMin && prev.playheadT <= tMax) {
        setT(prev.playheadT >= tMax ? null : prev.playheadT);
      } else {
        setT(null);
      }
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [focusKey, tMin, tMax]);
  useEffect(() => {
    prevRef.current = { dayIdentity, focusKey, playheadT, atRest: t === null };
  });

  // Keyed on the day (`dayIdentity`), not on the records array: a daemon
  // playback route rebuilds that array per render, and an effect keyed on it
  // would clear and restart the interval on every render. The step is
  // recorded time per tick, so a day of any length plays at the labeled
  // rate rather than in a fixed number of ticks.
  // `lastTick` survives an effect restart (a speed change re-arms the
  // interval), so the partial tick in flight at that moment is not lost —
  // it lands on the next tick at the new speed.
  const lastTick = useRef<number | null>(null);
  useEffect(() => {
    if (!playing || !dayIdentity) {
      lastTick.current = null;
      return;
    }
    if (lastTick.current === null) {
      lastTick.current = performance.now();
      setTickWallMs(lastTick.current);
    }
    const id = setInterval(() => {
      const now = performance.now();
      const dt = now - (lastTick.current ?? now);
      lastTick.current = now;
      const step = dt * speed; // recorded ms this tick
      setT((prev) => Math.min((prev ?? tMax) + step, tMax));
      setTickWallMs(now);
    }, PLAY_TICK_MS);
    return () => clearInterval(id);
  }, [playing, dayIdentity, tMin, tMax, speed]);
  useEffect(() => {
    if (playing && playheadT >= tMax) setPlaying(false);
  }, [playing, playheadT, tMax]);

  // (#2346) Clamped to the focus's own range: the range input's own drag
  // math already stays in bounds (0..100% of `[tMin, tMax]`), but `scrub`
  // is a public part of the transport's API — a direct call (a test, a
  // future caller) must not be able to punch the playhead outside the
  // focus it belongs to.
  // (Playback parity, Change B) `seekGen` bumps on every SEEK — see the
  // interface field's own doc. A plain counter, not a boolean: a consumer
  // needs to tell "a seek happened since MY last render" from its own ref,
  // and a boolean would need resetting by someone, which just moves the
  // bookkeeping rather than removing it.
  const [seekGen, setSeekGen] = useState(0);
  const bumpSeek = useCallback(() => setSeekGen((g) => g + 1), []);
  const scrub = useCallback(
    (next: number) => {
      bumpSeek();
      setTickWallMs(performance.now());
      setT(Math.min(tMax, Math.max(tMin, next)));
    },
    [tMin, tMax, bumpSeek],
  );
  const rewind = useCallback(() => {
    bumpSeek();
    setTickWallMs(performance.now());
    setT(tMin);
  }, [tMin, bumpSeek]);
  const togglePlay = useCallback(() => {
    // (#2961) Both branches stamp `tickWallMs` in the same batch as the
    // change of `playing`, so no committed render pairs the new rate with a
    // stale stamp (an animation extrapolating the playhead would jump by the
    // pause length times the speed).
    const now = performance.now();
    if (playing) {
      // Pausing lands the partial tick in flight (the time since the last
      // tick, at the current speed) in `t`, so the paused playhead is what
      // an animation had already extrapolated to, not up to a tick behind it.
      const since = lastTick.current !== null ? Math.max(0, now - lastTick.current) : 0;
      if (since > 0) setT((prev) => Math.min((prev ?? tMax) + since * speed, tMax));
      lastTick.current = null;
      setTickWallMs(now);
      setPlaying(false);
      return;
    }
    // Pressing play at the end starts over, same as the lens did. Two plain
    // setters, not a setter inside another's updater (updaters must stay
    // pure; React may invoke them twice). Restarting at `tMin` is the same
    // discrete jump `rewind` makes, so it counts as a seek too.
    if (playheadT >= tMax) {
      bumpSeek();
      setT(tMin);
    }
    lastTick.current = now;
    setTickWallMs(now);
    setPlaying(true);
  }, [playing, playheadT, tMin, tMax, speed, bumpSeek]);
  const cycleSpeed = useCallback(() => setSpeed((s) => SPEEDS[(SPEEDS.indexOf(s) + 1) % SPEEDS.length]), []);

  const visibleCount = useMemo(() => (records ? recordsAsOf(records, playheadT).length : 0), [records, playheadT]);

  return {
    active: records !== null,
    scrubbed: t !== null,
    t: playheadT,
    tickWallMs,
    tMin,
    tMax,
    playing,
    speed,
    visibleCount,
    totalCount: records ? records.length : 0,
    scrub,
    rewind,
    togglePlay,
    cycleSpeed,
    seekGen,
  };
}
