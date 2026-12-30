import { describe, it, expect, vi, afterEach } from "vitest";
import { renderHook, act } from "@testing-library/react";
import { usePlaybackTransport, speedLabel, DEFAULT_SPEED, PLAY_TICK_MS } from "./usePlaybackTransport";
import { playbackClockOf } from "../lib/pageClockRate";
import { pageNowOf } from "../lib/restHand";
import type { NormRecord } from "../lib/ingest";
import { norm, normAll } from "../testing/records";

/** Cycle to 1h/s. The default is real time, so a test that plays a
 *  recorded hour to its end picks the fast speed explicitly. */
function toHourPerSecond(result: { current: { speed: number; cycleSpeed: () => void } }) {
  for (let i = 0; i < 6 && result.current.speed !== 3600; i++) act(() => result.current.cycleSpeed());
  expect(result.current.speed).toBe(3600);
}

const DAY = normAll([
  { ts: "2026-08-07T00:00:00.000Z", action: "dispatch.start" },
  { ts: "2026-08-07T00:30:00.000Z", action: "dispatch.reasoning" },
  { ts: "2026-08-07T01:00:00.000Z", action: "dispatch.complete" },
]);

// (#2346) A day holding two dispatches and one mission, so a focus can be
// scoped to something narrower than the whole day: `sA` runs 08:00–08:30,
// `sB` runs 09:00–20:43 (the day's own last record — the shape of the bug
// report: a run that ends hours before the day's last record), and `mA`
// spans 07:00–07:20 with no dispatches of its own.
const MIXED_DAY = normAll([
  { ts: "2026-08-07T07:00:00.000Z", action: "mission.start", mission_id: "mA" },
  { ts: "2026-08-07T07:20:00.000Z", action: "mission.close", mission_id: "mA" },
  { ts: "2026-08-07T08:00:00.000Z", action: "dispatch.start", session_id: "sA" },
  { ts: "2026-08-07T08:15:00.000Z", action: "dispatch.reasoning", session_id: "sA" },
  { ts: "2026-08-07T08:30:00.000Z", action: "dispatch.complete", session_id: "sA" },
  { ts: "2026-08-07T09:00:00.000Z", action: "dispatch.start", session_id: "sB" },
  { ts: "2026-08-07T20:43:00.000Z", action: "dispatch.complete", session_id: "sB" },
]);

/** (#2071) The app-shell-owned transport. */
describe("usePlaybackTransport", () => {
  afterEach(() => {
    vi.useRealTimers();
  });

  it("is inactive with no day, and pinned at the day's end once one loads", () => {
    const { result, rerender } = renderHook(({ d }) => usePlaybackTransport(d), { initialProps: { d: null as NormRecord[] | null } });
    expect(result.current.active).toBe(false);
    rerender({ d: DAY });
    expect(result.current.active).toBe(true);
    expect(result.current.scrubbed).toBe(false); // at rest: nothing is cut
    expect(result.current.t).toBe(Date.parse("2026-08-07T01:00:00.000Z"));
    expect(result.current.visibleCount).toBe(3);
    act(() => result.current.rewind());
    expect(result.current.scrubbed).toBe(true);
  });

  it("scrub and rewind move the playhead; visibleCount follows it", () => {
    const { result } = renderHook(() => usePlaybackTransport(DAY));
    act(() => result.current.scrub(Date.parse("2026-08-07T00:30:00.000Z")));
    expect(result.current.visibleCount).toBe(2);
    act(() => result.current.rewind());
    expect(result.current.t).toBe(Date.parse("2026-08-07T00:00:00.000Z"));
    expect(result.current.visibleCount).toBe(1);
  });

  it("play from the end starts over, advances on the tick, and stops at the end", () => {
    vi.useFakeTimers();
    const { result } = renderHook(() => usePlaybackTransport(DAY));
    toHourPerSecond(result);
    act(() => result.current.togglePlay());
    expect(result.current.playing).toBe(true);
    expect(result.current.t).toBe(result.current.tMin);
    act(() => {
      vi.advanceTimersByTime(500); // half a real second = half a recorded hour at 1h/s; the day is one hour
    });
    expect(result.current.t).toBeGreaterThan(result.current.tMin);
    expect(result.current.t).toBeLessThan(result.current.tMax);
    act(() => {
      vi.advanceTimersByTime(60_000);
    });
    expect(result.current.t).toBe(result.current.tMax);
    expect(result.current.playing).toBe(false);
  });

  it("defaults to REAL TIME: one real second replays one recorded second, so animations play as a live viewer saw them", () => {
    vi.useFakeTimers();
    const { result } = renderHook(() => usePlaybackTransport(DAY));
    expect(result.current.speed).toBe(1);
    expect(speedLabel(result.current.speed)).toBe("1s/s");
    act(() => result.current.togglePlay());
    act(() => {
      vi.advanceTimersByTime(1000);
    });
    expect(result.current.t - result.current.tMin).toBe(1000);
    // The cycle steps UP from real time and wraps back to it. 5s/s and 30s/s
    // sit between real time and 1m/s (operator: going straight from 1x to
    // 60x "goes direct to hyper mode").
    const seen: number[] = [];
    for (let i = 0; i < 6; i++) {
      act(() => result.current.cycleSpeed());
      seen.push(result.current.speed);
    }
    expect(seen).toEqual([5, 30, 60, 600, 3600, 1]);
    expect([5, 30].map(speedLabel)).toEqual(["5s/s", "30s/s"]);
  });

  // (#2961 review, M1) An animation extrapolating the playhead between ticks
  // anchors on the moment the transport COMPUTED `t`, not on when a render
  // landed: `tickWallMs` is that moment.
  it("tickWallMs is the monotonic time each tick computed t at, and a seek's own time", () => {
    vi.useFakeTimers();
    const { result } = renderHook(() => usePlaybackTransport(DAY));
    act(() => result.current.togglePlay());
    for (let i = 0; i < 3; i++) {
      act(() => {
        vi.advanceTimersByTime(100);
      });
      // This tick computed t at this very moment (the fake clock stands
      // still between the interval firing and this read).
      expect(result.current.t - result.current.tMin).toBe(100 * (i + 1));
      expect(result.current.tickWallMs).toBe(performance.now());
    }
    const before = result.current.tickWallMs;
    act(() => {
      vi.advanceTimersByTime(40); // between ticks: t and its time stay put
    });
    expect(result.current.tickWallMs).toBe(before);
    act(() => result.current.scrub(result.current.tMin + 5));
    expect(result.current.tickWallMs).toBe(performance.now());
    act(() => {
      vi.advanceTimersByTime(250);
    });
    act(() => result.current.rewind());
    expect(result.current.tickWallMs).toBe(performance.now());
  });

  // (#2961 second review, C1) No committed render may carry a clock that
  // predicts the page ahead of `t`: play must stamp in the same batch that
  // sets `playing`, or one render pairs rate = speed with the stamp from
  // before the pause, and an animation extrapolating from it jumps ahead by
  // the pause length times the speed.
  it("every render's clock is at most one tick ahead of t, across scrub, play, pause and resume", () => {
    vi.useFakeTimers();
    const leads: { lead: number; speed: number }[] = [];
    const { result } = renderHook(() => {
      const tr = usePlaybackTransport(DAY);
      const clock = playbackClockOf(tr, tr.t);
      if (clock) leads.push({ lead: pageNowOf(clock, performance.now(), 0) - tr.t, speed: tr.speed });
      return tr;
    });
    act(() => result.current.cycleSpeed()); // 5s/s
    expect(result.current.speed).toBe(5);
    act(() => result.current.scrub(result.current.tMin + 5));
    act(() => result.current.togglePlay());
    act(() => {
      vi.advanceTimersByTime(300);
    });
    act(() => result.current.togglePlay()); // pause
    act(() => {
      vi.advanceTimersByTime(5_000);
    });
    act(() => result.current.togglePlay()); // resume
    act(() => {
      vi.advanceTimersByTime(300);
    });
    expect(leads.length).toBeGreaterThan(5);
    for (const { lead, speed } of leads) expect(lead).toBeLessThanOrEqual(PLAY_TICK_MS * speed + 1e-6);
  });

  // (#2961 second review, C2) Pausing mid-tick keeps what was on screen: the
  // partial tick lands in `t`, so the paused playhead equals the page time an
  // animation had already extrapolated to.
  it("pausing mid-tick at 60x folds the partial tick into t, so the paused playhead is what was on screen", () => {
    vi.useFakeTimers();
    const { result } = renderHook(() => usePlaybackTransport(DAY));
    for (let i = 0; i < 3; i++) act(() => result.current.cycleSpeed());
    expect(result.current.speed).toBe(60);
    act(() => result.current.rewind());
    act(() => result.current.togglePlay());
    act(() => {
      vi.advanceTimersByTime(290); // two ticks, then 90 ms into the third
    });
    const onScreen = pageNowOf(playbackClockOf(result.current, result.current.t)!, performance.now(), 0);
    expect(onScreen - result.current.t).toBeCloseTo(90 * 60, 6);
    act(() => result.current.togglePlay()); // pause
    expect(result.current.playing).toBe(false);
    expect(result.current.t).toBeCloseTo(onScreen, 6);
    act(() => {
      vi.advanceTimersByTime(5_000);
    });
    expect(pageNowOf(playbackClockOf(result.current, result.current.t)!, performance.now(), 0)).toBeCloseTo(onScreen, 6);
  });

  it("speed is a real multiplier: at 1h/s one real second replays one recorded hour, at 1m/s one minute", () => {
    vi.useFakeTimers();
    const threeHours = normAll([
      { ts: "2026-08-07T00:00:00.000Z", action: "dispatch.start" },
      { ts: "2026-08-07T03:00:00.000Z", action: "dispatch.complete" },
    ]);
    const { result } = renderHook(() => usePlaybackTransport(threeHours));
    toHourPerSecond(result);
    act(() => result.current.togglePlay());
    act(() => {
      vi.advanceTimersByTime(1000);
    });
    expect(result.current.t - result.current.tMin).toBe(3600_000);
    // The step is MEASURED: a throttled interval (one late tick standing in
    // for ten) still replays the labeled amount of recorded time.
    act(() => result.current.rewind());
    act(() => result.current.cycleSpeed()); // 1h/s -> wraps to 1s/s
    expect(result.current.speed).toBe(1);
    act(() => result.current.cycleSpeed()); // 1s/s -> 5s/s
    act(() => result.current.cycleSpeed()); // 5s/s -> 30s/s
    act(() => result.current.cycleSpeed()); // 30s/s -> 1m/s
    expect(result.current.speed).toBe(60);
    act(() => {
      vi.advanceTimersByTime(1000);
    });
    expect(result.current.t - result.current.tMin).toBe(60_000);
  });

  it("a different day resets the playhead, playing state, and speed", () => {
    const { result, rerender } = renderHook(({ d }) => usePlaybackTransport(d), { initialProps: { d: DAY } });
    act(() => {
      result.current.rewind();
      result.current.cycleSpeed();
    });
    expect(result.current.speed).toBe(5);
    const other = normAll([{ ts: "2026-08-09T00:00:00.000Z", action: "dispatch.start" }, { ts: "2026-08-09T02:00:00.000Z", action: "dispatch.complete" }]);
    rerender({ d: other });
    expect(result.current.t).toBe(Date.parse("2026-08-09T02:00:00.000Z"));
    expect(result.current.speed).toBe(DEFAULT_SPEED);
    expect(result.current.playing).toBe(false);
  });

  // (#2346) The masthead scrubber spans the whole day even when a run or
  // mission is open, so the playhead ends at the day's last record while
  // the open run ended hours earlier — two clocks, two different subjects.
  // A FOCUS narrows tMin/tMax to the open thing's own span. Redesigned
  // after a live-render finding: the focus carries its OWN records (a
  // dispatch/mission's own separate fetch) rather than being derived by
  // filtering the day — see the DISJOINT describe block further down for
  // why that distinction is load-bearing, not cosmetic.
  const sARecords = MIXED_DAY.filter((r) => r.session_id === "sA");
  const sBRecords = MIXED_DAY.filter((r) => r.session_id === "sB");
  const mARecords = MIXED_DAY.filter((r) => r.mission_id === "mA");

  describe("focus (#2346)", () => {
    it("day focus (the default) spans the whole day, same as passing no focus at all", () => {
      const withDefault = renderHook(() => usePlaybackTransport(MIXED_DAY));
      const withExplicit = renderHook(() => usePlaybackTransport(MIXED_DAY, { kind: "day" }));
      expect(withDefault.result.current.tMin).toBe(Date.parse("2026-08-07T07:00:00.000Z"));
      expect(withDefault.result.current.tMax).toBe(Date.parse("2026-08-07T20:43:00.000Z"));
      expect(withExplicit.result.current.tMin).toBe(withDefault.result.current.tMin);
      expect(withExplicit.result.current.tMax).toBe(withDefault.result.current.tMax);
    });

    it("dispatch focus spans that session's own start to its own end, not the day's", () => {
      const { result } = renderHook(() => usePlaybackTransport(MIXED_DAY, { kind: "dispatch", sessionId: "sA", records: sARecords }));
      expect(result.current.tMin).toBe(Date.parse("2026-08-07T08:00:00.000Z"));
      expect(result.current.tMax).toBe(Date.parse("2026-08-07T08:30:00.000Z"));
    });

    it("a step's page spans every session its records name", () => {
      const { result } = renderHook(() => usePlaybackTransport(MIXED_DAY, { kind: "dispatch", sessionId: "sA", records: [...sARecords, ...sBRecords] }));
      expect(result.current.tMin).toBe(Date.parse("2026-08-07T08:00:00.000Z"));
      expect(result.current.tMax).toBe(Date.parse("2026-08-07T20:43:00.000Z"));
    });

    it("a step's page opens at its first dispatch, not at the step's own start in the task's session", () => {
      const start = norm({ ts: "2026-08-07T07:59:30.000Z", action: "step.start", handle: "crawl", session_id: "m1.task.t", mission_id: "m1" });
      const { result } = renderHook(() => usePlaybackTransport(MIXED_DAY, { kind: "dispatch", sessionId: "sA", records: [start, ...sARecords] }));
      expect(result.current.tMin).toBe(Date.parse("2026-08-07T08:00:00.000Z"));
    });

    it("a run whose own start is not in its records spans the records it has, not the day", () => {
      const { result } = renderHook(() => usePlaybackTransport(MIXED_DAY, { kind: "dispatch", sessionId: "sA", records: sARecords.slice(1) }));
      expect(result.current.tMin).toBe(Date.parse("2026-08-07T08:15:00.000Z"));
      expect(result.current.tMax).toBe(Date.parse("2026-08-07T08:30:00.000Z"));
    });

    it("a later-ending dispatch (the bug report's own shape) ends its OWN wall clock, not the day's 20:43", () => {
      const { result } = renderHook(() => usePlaybackTransport(MIXED_DAY, { kind: "dispatch", sessionId: "sB", records: sBRecords }));
      expect(result.current.tMin).toBe(Date.parse("2026-08-07T09:00:00.000Z"));
      expect(result.current.tMax).toBe(Date.parse("2026-08-07T20:43:00.000Z"));
    });

    it("mission focus spans mission start to mission close, not the day's", () => {
      const { result } = renderHook(() => usePlaybackTransport(MIXED_DAY, { kind: "mission", missionId: "mA", records: mARecords }));
      expect(result.current.tMin).toBe(Date.parse("2026-08-07T07:00:00.000Z"));
      expect(result.current.tMax).toBe(Date.parse("2026-08-07T07:20:00.000Z"));
    });

    it("rewind lands on the focus's own tMin, for a dispatch focus", () => {
      const { result } = renderHook(() => usePlaybackTransport(MIXED_DAY, { kind: "dispatch", sessionId: "sA", records: sARecords }));
      act(() => result.current.rewind());
      expect(result.current.t).toBe(Date.parse("2026-08-07T08:00:00.000Z"));
    });

    it("scrubbing past the focus's range clamps to it, not the day's", () => {
      const { result } = renderHook(() => usePlaybackTransport(MIXED_DAY, { kind: "dispatch", sessionId: "sA", records: sARecords }));
      act(() => result.current.scrub(Date.parse("2026-08-07T20:00:00.000Z"))); // well past sA's own 08:30 end
      expect(result.current.t).toBe(Date.parse("2026-08-07T08:30:00.000Z"));
      act(() => result.current.scrub(Date.parse("2026-08-07T00:00:00.000Z"))); // before sA's own 08:00 start
      expect(result.current.t).toBe(Date.parse("2026-08-07T08:00:00.000Z"));
    });

    it("at rest a dispatch focus is pinned at ITS OWN end, not the day's 20:43", () => {
      const { result } = renderHook(() => usePlaybackTransport(MIXED_DAY, { kind: "dispatch", sessionId: "sA", records: sARecords }));
      expect(result.current.scrubbed).toBe(false);
      expect(result.current.t).toBe(Date.parse("2026-08-07T08:30:00.000Z"));
    });

    it("switching focus on the SAME day keeps the absolute playhead when it still falls in the new range", () => {
      const { result, rerender } = renderHook(({ focus }) => usePlaybackTransport(MIXED_DAY, focus), {
        initialProps: { focus: { kind: "dispatch" as const, sessionId: "sB", records: sBRecords } },
      });
      act(() => result.current.scrub(Date.parse("2026-08-07T10:00:00.000Z"))); // inside sB's 09:00-20:43 span
      // Switch focus to the whole day — 10:00 still falls inside the day's span.
      rerender({ focus: { kind: "day" } as unknown as { kind: "dispatch"; sessionId: string; records: NormRecord[] } });
      expect(result.current.t).toBe(Date.parse("2026-08-07T10:00:00.000Z"));
    });

    it("switching focus on the SAME day snaps to the new range's end when the old playhead falls outside it", () => {
      const { result, rerender } = renderHook(({ focus }) => usePlaybackTransport(MIXED_DAY, focus), {
        initialProps: { focus: { kind: "dispatch" as const, sessionId: "sB", records: sBRecords } },
      });
      act(() => result.current.scrub(Date.parse("2026-08-07T15:00:00.000Z"))); // inside sB, outside sA
      rerender({ focus: { kind: "dispatch", sessionId: "sA", records: sARecords } });
      // 15:00 is outside sA's 08:00-08:30 span, so the playhead snaps to sA's
      // own end — the same "pinned at end until scrubbed" default a fresh
      // focus gets, not a stale absolute time from the old one.
      expect(result.current.t).toBe(Date.parse("2026-08-07T08:30:00.000Z"));
      expect(result.current.scrubbed).toBe(false);
    });

    it("a genuine day change (not just a focus change) still does the full reset, even mid-focus", () => {
      const { result, rerender } = renderHook(({ d, focus }) => usePlaybackTransport(d, focus), {
        initialProps: { d: MIXED_DAY, focus: { kind: "dispatch" as const, sessionId: "sA", records: sARecords } },
      });
      act(() => {
        result.current.rewind();
        result.current.cycleSpeed();
      });
      expect(result.current.speed).toBe(5);
      const otherDaySc = normAll([
        { ts: "2026-08-09T00:00:00.000Z", action: "dispatch.start", session_id: "sC" },
        { ts: "2026-08-09T02:00:00.000Z", action: "dispatch.complete", session_id: "sC" },
      ]);
      rerender({ d: otherDaySc, focus: { kind: "dispatch", sessionId: "sC", records: otherDaySc } });
      expect(result.current.tMin).toBe(Date.parse("2026-08-09T00:00:00.000Z"));
      expect(result.current.tMax).toBe(Date.parse("2026-08-09T02:00:00.000Z"));
      expect(result.current.t).toBe(Date.parse("2026-08-09T02:00:00.000Z"));
      expect(result.current.speed).toBe(DEFAULT_SPEED);
      expect(result.current.playing).toBe(false);
    });
  });

  // (#2346, redesign after a live-render finding) A REAL daemon's
  // `/flow/<date>` is a CAPPED, TIME-WINDOWED slice — the operator's own
  // run started 00:11:48Z, but the loaded window's floor had drifted to
  // 02:43Z by the time it was inspected, so the run's records were NEVER in
  // `dayRecords` at all. The first cut of this fix derived the focus range
  // by filtering `dayRecords` — every fixture above happens to contain its
  // session, so that version passed every one of the tests above and still
  // reproduced the bug live. These fixtures deliberately put the focus's
  // own records OUTSIDE the day window, matching that shape.
  describe("focus records disjoint from dayRecords (#2346 redesign — the live-render finding)", () => {
    const DAY_WINDOW = normAll([
      { ts: "2026-09-04T02:43:00.000Z", action: "dispatch.start", session_id: "unrelated" },
      { ts: "2026-09-04T04:48:00.000Z", action: "dispatch.complete", session_id: "unrelated" },
    ]);
    // The operator's own run (#2346 evidence): `dispatch.start`/
    // `dispatch.complete`, wholly before the day window's own floor above.
    const RUN_RECORDS = normAll([
      { ts: "2026-09-04T00:11:48.000Z", action: "dispatch.start", session_id: "s-narrow" },
      { ts: "2026-09-04T02:06:37.000Z", action: "dispatch.complete", session_id: "s-narrow", payload: { wall_ms: 6_888_067 } },
    ]);

    it("resolves to the run's OWN span even though none of its records are in dayRecords", () => {
      const { result } = renderHook(() =>
        usePlaybackTransport(DAY_WINDOW, { kind: "dispatch", sessionId: "s-narrow", records: RUN_RECORDS }),
      );
      expect(result.current.tMin).toBe(Date.parse("2026-09-04T00:11:48.000Z"));
      expect(result.current.tMax).toBe(Date.parse("2026-09-04T02:06:37.000Z"));
      expect(result.current.scrubbed).toBe(false);
      expect(result.current.t).toBe(result.current.tMax);
    });

    it("falls back to the day's own range while the focus's records are still loading, then SNAPS to the run's own span the moment they arrive", () => {
      const { result, rerender } = renderHook(
        ({ records }: { records: NormRecord[] }) => usePlaybackTransport(DAY_WINDOW, { kind: "dispatch", sessionId: "s-narrow", records }),
        { initialProps: { records: normAll([]) } },
      );
      // Still loading (the session fetch hasn't landed yet): the day's own
      // window is the only thing this can report, per the redesign's own
      // "day range or stay inactive" rule for an empty focus.
      expect(result.current.tMin).toBe(Date.parse("2026-09-04T02:43:00.000Z"));
      expect(result.current.tMax).toBe(Date.parse("2026-09-04T04:48:00.000Z"));
      expect(result.current.scrubbed).toBe(false);

      rerender({ records: RUN_RECORDS });

      // The run's own records have arrived: the range narrows...
      expect(result.current.tMin).toBe(Date.parse("2026-09-04T00:11:48.000Z"));
      expect(result.current.tMax).toBe(Date.parse("2026-09-04T02:06:37.000Z"));
      // ...and the PLAYHEAD follows — pinned at the run's own end, not left
      // behind at the day-fallback's old tMax (which is now well OUTSIDE
      // the new range). This is the preserve-or-snap effect treating
      // "focus records arrived" as a range change, not only an id change —
      // the id (`s-narrow`) never changed across this rerender.
      expect(result.current.scrubbed).toBe(false);
      expect(result.current.t).toBe(Date.parse("2026-09-04T02:06:37.000Z"));
    });

    it("a scrubbed position taken while the range was the day-fallback snaps once the real (disjoint) range arrives", () => {
      const { result, rerender } = renderHook(
        ({ records }: { records: NormRecord[] }) => usePlaybackTransport(DAY_WINDOW, { kind: "dispatch", sessionId: "s-narrow", records }),
        { initialProps: { records: normAll([]) } },
      );
      act(() => result.current.scrub(Date.parse("2026-09-04T03:00:00.000Z"))); // inside the day-fallback window
      expect(result.current.scrubbed).toBe(true);
      rerender({ records: RUN_RECORDS });
      // 03:00Z falls outside the run's real 00:11:48Z-02:06:37Z span, so the
      // playhead snaps to the new range's own end rather than keeping a
      // now-meaningless absolute scrub position.
      expect(result.current.t).toBe(Date.parse("2026-09-04T02:06:37.000Z"));
      expect(result.current.scrubbed).toBe(false);
    });
  });

  // (#2347 review, MUST FIX) The preserve-or-snap effect compared
  // `prev.playheadT` (the RESOLVED playhead, `t ?? tMax`) alone, which
  // cannot tell "at rest, pinned at the end" from "scrubbed to exactly the
  // end" — both read the same absolute number. Two proven failures follow
  // from that ambiguity, both fixed by also carrying `atRest` (`t === null`)
  // in `prevRef` and short-circuiting to `setT(null)` whenever the PRIOR
  // render was at rest, before the in-range check ever runs.
  describe("preserve-or-snap must not freeze an at-rest playhead (#2347 MUST FIX)", () => {
    it("(a) the SAME focus's own tMax growing while at rest follows the new end, never freezes scrubbed at the old one", () => {
      // Mirrors the reviewer's exact probe: a live run with no terminal yet
      // (tMax = its last telemetry record), at rest. A poll appends
      // `dispatch complete` (#2011's grace-window poll in
      // `useRouteRecords.ts`) — same focus id, only the records (and so the
      // range) change.
      const start = norm({ ts: "2026-09-04T00:11:48.000Z", action: "dispatch.start", session_id: "s-narrow" });
      const reasoning = norm({ ts: "2026-09-04T01:00:00.000Z", action: "dispatch.reasoning", session_id: "s-narrow" });
      const complete = norm({ ts: "2026-09-04T02:06:37.000Z", action: "dispatch.complete", session_id: "s-narrow" });
      const { result, rerender } = renderHook(
        ({ records }: { records: NormRecord[] }) => usePlaybackTransport(MIXED_DAY, { kind: "dispatch", sessionId: "s-narrow", records }),
        { initialProps: { records: [start, reasoning] } },
      );
      expect(result.current.scrubbed).toBe(false);
      expect(result.current.t).toBe(Date.parse("2026-09-04T01:00:00.000Z"));

      rerender({ records: [start, reasoning, complete] });

      // Still at rest, now pinned at the NEW (grown) end — not frozen,
      // scrubbed, at the old one.
      expect(result.current.scrubbed).toBe(false);
      expect(result.current.t).toBe(Date.parse("2026-09-04T02:06:37.000Z"));
    });

    it("(b) leaving an at-rest dispatch focus for the day focus is NOT left scrubbed at the run's own end", () => {
      // The reviewer's second proven failure, at the hook level: sA's own
      // end (08:30) falls WELL INSIDE the day's own range (07:00-20:43) —
      // and is not equal to the day's own tMax — so the OLD in-range
      // "preserve the absolute value" branch fires and wrongly leaves the
      // day view scrubbed at 08:30 instead of pinned at the day's own end.
      // This is the general form of (a): "at rest" must survive ANY range
      // change (grow, shrink, or a focus switch to something wider), not
      // just the specific growing-tMax shape (a) exercises.
      const { result, rerender } = renderHook(
        ({ focus }) => usePlaybackTransport(MIXED_DAY, focus),
        { initialProps: { focus: { kind: "dispatch" as const, sessionId: "sA", records: sARecords } } },
      );
      expect(result.current.scrubbed).toBe(false);
      expect(result.current.t).toBe(Date.parse("2026-08-07T08:30:00.000Z")); // sA's own end

      rerender({ focus: { kind: "day" } as unknown as { kind: "dispatch"; sessionId: string; records: NormRecord[] } });

      expect(result.current.scrubbed).toBe(false);
      expect(result.current.t).toBe(Date.parse("2026-08-07T20:43:00.000Z")); // the DAY's own end, not sA's stale one
    });
  });

  // (#2347 review, TEST GAP) No prior focus test ever pressed play — a
  // mutation of the play interval's own ceiling (the `Math.min(..., tMax)`
  // clamp) to something day-scoped instead of focus-scoped left every
  // existing hook test green. This presses play on a focus strictly
  // narrower than the day (sA: 08:00-08:30, inside a day ending 20:43) and
  // asserts playback stops at the FOCUS's own end, not the day's later one.
  it("(#2347 TEST GAP) play on a dispatch focus stops at the FOCUS's own tMax, never the day's later end", () => {
    vi.useFakeTimers();
    const { result } = renderHook(() => usePlaybackTransport(MIXED_DAY, { kind: "dispatch", sessionId: "sA", records: sARecords }));
    toHourPerSecond(result);
    act(() => result.current.togglePlay());
    expect(result.current.playing).toBe(true);
    act(() => {
      // Far more wall-clock than sA's own 30-minute span needs at
      // 1h/s (0.5s would already finish it) — if the ceiling were
      // ever day-scoped instead of focus-scoped, this would still be
      // mid-flight toward 20:43 rather than stopped.
      vi.advanceTimersByTime(60_000);
    });
    expect(result.current.playing).toBe(false);
    expect(result.current.t).toBe(result.current.tMax);
    expect(result.current.t).toBe(Date.parse("2026-08-07T08:30:00.000Z"));
  });
});
