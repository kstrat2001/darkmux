import { describe, it, expect } from "vitest";
import {
  absorbNewFacetValues,
  activityOf,
  activitySectionOf,
  ACT_ORDER,
  computeFacets,
  createFacetSeen,
  createStoredPicks,
  DEFAULT_ACTIVITIES,
  defaultFilterState,
  groupActivitiesBySections,
  hiddenCauseLabel,
  isPeriodicOnlyWindow,
  matchesFilters,
  MODEL_ACTIVITIES,
  PERIODIC_SAMPLE_ACTIVITIES,
  activeFilterCount,
  restoreFilterState,
  persistFilterState,
  storedFilterPicks,
  applyStoredPicks,
  sortUnmappedActivities,
} from "./eventFilters";
import type { Facets, StoredPicks } from "./eventFilters";
import { onlyModelFacet } from "../components/FiltersDialog";
import type { NormRecord } from "./ingest";
import { norm, type RawRecord } from "../testing/records";
import { ACTION } from "./ingest";
import { recordMachineKey, recordMachines } from "./machineIdentity";
import { FLEET_UID as U, lower } from "../testing/machineFleet";

function rec(overrides: RawRecord): NormRecord {
  return norm({ ts: "2026-08-08T12:00:00.000Z", category: "work", action: "dispatch.reasoning", ...overrides });
}

describe("activityOf", () => {
  it("maps the full legacy set, including branches the old row-label subset omitted", () => {
    expect(activityOf(rec({ action: "session.end" }))).toBe("session end");
    expect(activityOf(rec({ action: "machine.online" }))).toBe("machine online");
    expect(activityOf(rec({ action: "operator.note" }))).toBe("note");
    // (#2902 step 5) Budget records are their own facet, not generic telemetry.
    expect(activityOf(rec({ action: "budget.wait", category: "telemetry", source: "budget" }))).toBe("budget");
    expect(activityOf(rec({ action: undefined, source: "adjudication" }))).toBe("note");
  });

  it("(#2983) a non-note record tagged `source: orchestrator` files under its own action", () => {
    expect(activityOf(rec({ action: "operator.catch", source: "orchestrator" }))).toBe("operator.catch");
  });

  it("(#2413) machine.telemetry maps to the 'host telemetry' facet", () => {
    expect(activityOf(rec({ action: "machine.telemetry", category: "machinery", source: "host" }))).toBe(
      "host telemetry",
    );
  });

  // (silent-miss audit, 2026-09-06) `"step.error"`/`"phase.abandon"` have
  // no dedicated branch above — they fall through the literal `return a ||
  // "other"`, so `activityOf` hands them back UNCHANGED as the facet value.
  it("scheduler step/phase actions with no dedicated branch pass through verbatim", () => {
    expect(activityOf(rec({ action: "step.error" }))).toBe("step.error");
    expect(activityOf(rec({ action: "phase.abandon" }))).toBe("phase.abandon");
    expect(activityOf(rec({ action: "step.start" }))).toBe("step.start");
  });
});

describe("computeFacets / defaultFilterState", () => {
  it("derives facets from records, and defaultFilterState includes every one of them (a non-act facet)", () => {
    const records = [rec({ tier: "darkmux", source: "lms" }), rec({ tier: "frontier", category: "telemetry", source: "lms" })];
    const facets = computeFacets(records);
    expect(facets.tier.sort()).toEqual(["darkmux", "frontier"]);
    const filters = defaultFilterState(facets);
    expect(filters.tier.has("darkmux")).toBe(true);
    expect(filters.tier.has("frontier")).toBe(true);
    expect(filters.q).toBe("");
  });

  // (#2116) On a busy day `activityOf()`'s own fallback — `return a ||
  // "other"` — passes still-unmapped `r.action` strings straight through,
  // and those used to land at the END of the activity facet in bare
  // Set-iteration (first-seen) order. This proves the replacement:
  // grouped by namespace prefix, alphabetical within a group, regardless
  // of arrival order.
  it("groups still-unmapped activity strings by namespace prefix, after the known ACT_ORDER entries", () => {
    const records = [
      // flow-action-guard:allow-start — made-up actions: the test needs ones no mapping knows
      rec({ action: "hook.enqueue" }),
      rec({ action: "step.dispatch" }),
      rec({ action: "mission.debrief" }),
      rec({ action: "mission.start" }),
      rec({ action: "phase.begin" }),
      rec({ action: "dispatch.reasoning" }), // a KNOWN activity — "reasoning"
    ];
    const facets = computeFacets(records);
    // "reasoning" is a known ACT_ORDER entry and sorts first regardless of
    // this test's own record order; the four unmapped raw actions follow,
    // grouped by prefix and alphabetical within each group — not the
    // first-seen order the records above were listed in.
    expect(facets.act).toEqual(["reasoning", "hook.enqueue", "mission.debrief", "mission.start", "phase.begin", "step.dispatch"]);
  });

  it("sortUnmappedActivities groups by prefix before falling back to the full string", () => {
    expect(sortUnmappedActivities(["step.b", "mission.z", "step.a", "mission.a"])).toEqual([
      "mission.a",
      "mission.z",
      "step.a",
      "step.b",
    ]);
  });

  it("sortUnmappedActivities leaves a prefix-less value alone (groups with itself)", () => {
    expect(sortUnmappedActivities(["zeta", "mission.a", "alpha"])).toEqual(["alpha", "mission.a", "zeta"]);
      // flow-action-guard:allow-end
  });
});

describe("matchesFilters", () => {
  it("a failed utility job shows by default, and its start does not", () => {
    const recs = [rec({ action: "utility.error" }), rec({ action: "utility.start" }), rec({ action: "dispatch.turn" })];
    const filters = defaultFilterState(computeFacets(recs));
    expect(recs.map((r) => matchesFilters(r, filters))).toEqual([true, false, true]);
  });

  it("excludes a record whose facet value is present but unchecked", () => {
    const facets = computeFacets([rec({ tier: "darkmux" }), rec({ tier: "frontier" })]);
    const filters = defaultFilterState(facets);
    filters.tier.delete("frontier");
    expect(matchesFilters(rec({ tier: "darkmux" }), filters)).toBe(true);
    expect(matchesFilters(rec({ tier: "frontier" }), filters)).toBe(false);
  });

  it("never excludes on a facet the record simply doesn't carry", () => {
    const filters = defaultFilterState({ act: ["reasoning"], cat: [], tier: [], src: [], mach: [] });
    // `rec()` defaults `category: "work"` — override it too, since the
    // point of this test is a facet the record genuinely lacks (tier, here)
    // being absent from the checkbox model entirely, not category (which
    // this test's `filters.cat` also leaves empty and would otherwise
    // exclude on for an unrelated reason).
    expect(matchesFilters(rec({ category: undefined, tier: undefined }), filters)).toBe(true);
  });

  it("free-text search matches across the whole record", () => {
    const filters = defaultFilterState(computeFacets([rec({ session_id: "s-alpha" })]));
    filters.q = "alpha";
    expect(matchesFilters(rec({ session_id: "s-alpha" }), filters)).toBe(true);
    expect(matchesFilters(rec({ session_id: "s-beta" }), filters)).toBe(false);
  });
});

describe("absorbNewFacetValues — viewer.html's absorbNewFilterValues()/SEEN (#1640 live-tail bug)", () => {
  it("auto-includes a brand-new NON-act facet value the first time it's ever seen", () => {
    const seen = createFacetSeen();
    let filters = defaultFilterState({ act: [], cat: [], tier: [], src: [], mach: [] }); // the empty-at-mount snapshot
    const facets = computeFacets([rec({ tier: "darkmux" })]);
    filters = absorbNewFacetValues(filters, facets, seen, createStoredPicks());
    expect(filters.tier.has("darkmux")).toBe(true);
  });

  // RED-PROVED: this is the exact regression `tests/parity/next-parity-live.spec.ts`
  // caught — a record whose activity is brand new (never seen before) must
  // still be counted once absorbed, or a live-streamed record silently
  // vanishes from the log the instant it introduces a new activity type.
  // Confirmed by temporarily making `absorbNewFacetValues` a no-op (`return
  // filters;` as its first line) and re-running this test, which then
  // failed on the second `matchesFilters` assertion; restored afterward.
  //
  // (#2416) The new activity is "dispatch.tool" ("tool call"), not the
  // original "note" ("note") — "note" is outside `DEFAULT_ACTIVITIES`
  // and no longer absorbs on by default (see the dedicated #2416 describe
  // block below for that case). "tool call" IS in the allowlist, so this
  // keeps testing the SAME live-tail absorb-on-first-sight mechanism without
  // needing to pass stored overrides.
  it("a record with a brand-new (allowlisted) activity value is absorbed and then matches", () => {
    const seen = createFacetSeen();
    let filters = defaultFilterState(computeFacets([rec({ action: "dispatch.reasoning" })]));
    seen.act.add("reasoning"); // mark the initial batch as already-seen, matching real usage
    filters = absorbNewFacetValues(filters, computeFacets([rec({ action: "dispatch.reasoning" })]), seen, createStoredPicks());

    // A new record arrives with an activity that was never in the initial batch.
    const newRecord = rec({ action: "dispatch.tool" });
    const facetsWithNew = computeFacets([rec({ action: "dispatch.reasoning" }), newRecord]);
    filters = absorbNewFacetValues(filters, facetsWithNew, seen, createStoredPicks());

    expect(filters.act.has("tool call")).toBe(true);
    expect(matchesFilters(newRecord, filters)).toBe(true);
  });

  it("does NOT re-include an already-seen value the operator explicitly unchecked", () => {
    const seen = createFacetSeen();
    let filters = defaultFilterState(computeFacets([rec({ tier: "cloud" })]));
    filters = absorbNewFacetValues(filters, computeFacets([rec({ tier: "cloud" })]), seen, createStoredPicks());
    filters = { ...filters, tier: new Set(filters.tier) };
    filters.tier.delete("cloud"); // operator unchecks it

    // The SAME value shows up again in a later record set — already seen,
    // so it must stay excluded.
    filters = absorbNewFacetValues(filters, computeFacets([rec({ tier: "cloud" })]), seen, createStoredPicks());
    expect(filters.tier.has("cloud")).toBe(false);
  });

  it("returns the SAME filters reference when nothing new appeared (no spurious re-render)", () => {
    const seen = createFacetSeen();
    const facets = computeFacets([rec({ tier: "darkmux" })]);
    let filters = defaultFilterState(facets);
    filters = absorbNewFacetValues(filters, facets, seen, createStoredPicks());
    const again = absorbNewFacetValues(filters, facets, seen, createStoredPicks());
    expect(again).toBe(filters);
  });
});

describe("MODEL_ACTIVITIES — the model-doing-something vocabulary", () => {
  // (#2416) `heartbeat` LEFT this set. Liveness is now carried by the
  // header's live-status badge and the run lens's own clock/pulse, and the
  // operator was unchecking `heartbeat` by hand on every single run — a busy
  // dispatch turns 171 heartbeats over twelve minutes into pure noise
  // between the turns that actually matter. `MODEL_ACTIVITIES` no longer
  // drives "model only" either — see `DEFAULT_ACTIVITIES` and
  // `onlyModelFacet` below.
  it("no longer includes heartbeat", () => {
    expect(MODEL_ACTIVITIES.has("heartbeat")).toBe(false);
  });

  it("still includes the per-turn activities it was written for", () => {
    for (const a of ["reasoning", "tool call", "turn"]) {
      expect(MODEL_ACTIVITIES.has(a)).toBe(true);
    }
  });

  it("excludes activity that is not the model working", () => {
    // Host telemetry and lifecycle bookends are about the RUN, not the model.
    for (const a of ["host telemetry", "dispatch start", "dispatch end", "note"]) {
      expect(MODEL_ACTIVITIES.has(a)).toBe(false);
    }
  });

  // (#2416) This inverts the pre-fix regression guard: a heartbeat-only
  // session is now CORRECTLY empty under "model only" — heartbeat is no
  // longer treated as model activity because the event log doesn't have to
  // prove liveness with rows any more (the header badge does that).
  it("a heartbeat-only session IS empty under the model-doing-something vocabulary", () => {
    const activities = ["heartbeat", "heartbeat", "host telemetry", "heartbeat"];
    const kept = activities.filter((a) => MODEL_ACTIVITIES.has(a));
    expect(kept).toHaveLength(0);
  });
});

describe("'model only' over the PRODUCTION filter path", () => {
  // The other MODEL_ACTIVITIES tests assert on the Set object and reimplement
  // the filter inline, so they exercise `Set.prototype.has` and can never fail
  // for a production reason. Two mutations that reproduce the exact bug this
  // fixes both left 967/967 green: gating heartbeat out inside
  // `onlyModelFacet`, and renaming the label `activityOf` returns so the set
  // member is dead. This test runs the real chain — activityOf -> computeFacets
  // -> onlyModelFacet -> matchesFilters — and dies under both.
  const heartbeat: NormRecord = norm({
    ts: "2026-08-08T12:00:00.000Z",
    category: "work",
    action: "dispatch.turn.heartbeat",
  });
  const hostTelemetry: NormRecord = norm({
    ts: "2026-08-08T12:00:01.000Z",
    category: "telemetry",
    source: "host",
  });

  // (#2416) This is the deliberate behavior change the fix accepts: a
  // first-turn session showing only heartbeats now reads as EMPTY under
  // "model only", not as "the model is working". That's fine — the header's
  // live-status badge and the run lens's own clock/pulse carry liveness now,
  // so the event log isn't the only place proving something is happening.
  it("a first-turn session with only heartbeats now shows nothing under 'model only'", () => {
    const records = [heartbeat, hostTelemetry];
    const facets = computeFacets(records);
    const filters = { ...defaultFilterState(facets), act: onlyModelFacet(facets) };
    const shown = records.filter((r) => matchesFilters(r, filters));

    expect(shown).toHaveLength(0);
  });

  it("'model only' still excludes host telemetry", () => {
    const facets = computeFacets([heartbeat, hostTelemetry]);
    expect(matchesFilters(hostTelemetry, {
      ...defaultFilterState(facets),
      act: onlyModelFacet(facets),
    })).toBe(false);
  });
});

// ── Active-filter count + session persistence (#2018) ────────────────────
describe("activeFilterCount", () => {
  // `act` uses two values that ARE in `DEFAULT_ACTIVITIES` so "every value
  // selected" is actually achievable via the plain default (#2416 gave `act`
  // a curated allowlist instead of everything-present).
  const facets: Facets = { act: ["reasoning", "turn"], cat: ["work"], tier: ["operator"], src: ["cli"], mach: [] };

  it("counts nothing when every value is selected", () => {
    expect(activeFilterCount(defaultFilterState(facets), facets)).toBe(0);
  });

  it("counts a facet only when it is a STRICT subset", () => {
    const st = defaultFilterState(facets);
    st.act = new Set(["reasoning"]);
    expect(activeFilterCount(st, facets)).toBe(1);
  });

  // (#2417 round 2, MF2) The count is HIDDEN VALUES, not hidden facets — a
  // facet hiding seventeen values must read as 17, not 1, or the button
  // reads "filters · 1" whether one value or seventeen are hidden from a
  // busy facet.
  it("counts every hidden PRESENT value, not one per facet", () => {
    const wide: Facets = { act: [], cat: Array.from({ length: 20 }, (_, i) => `c${i}`), tier: [], src: [], mach: [] };
    const st = defaultFilterState(wide);
    st.cat = new Set(Array.from({ length: 3 }, (_, i) => `c${i}`)); // 3 of 20 selected, 17 hidden
    expect(activeFilterCount(st, wide)).toBe(17);
  });

  it("sums hidden values across multiple facets, not just one", () => {
    const both: Facets = { act: [], cat: ["a", "b", "c"], tier: ["x", "y"], src: [], mach: [] };
    const st = defaultFilterState(both);
    st.cat = new Set(["a"]); // 2 hidden
    st.tier = new Set(["x"]); // 1 hidden
    expect(activeFilterCount(st, both)).toBe(3);
  });

  it("does not count a facet with nothing on offer", () => {
    // Otherwise a fresh page opens claiming filters it never applied.
    const empty: Facets = { act: [], cat: [], tier: [], src: [], mach: [] };
    expect(activeFilterCount(defaultFilterState(empty), empty)).toBe(0);
  });

  it("counts the free-text query, which hides rows the same way a facet does", () => {
    const st = defaultFilterState(facets);
    st.q = "boom";
    expect(activeFilterCount(st, facets)).toBe(1);
    st.q = "   ";
    expect(activeFilterCount(st, facets)).toBe(0);
  });
});

describe("filter session persistence — generic mechanics (on `cat`, unaffected by the #2416 act allowlist)", () => {
  // (#2416) `persistFilterState` gained a required `facets` parameter (it
  // now stores INCLUDE/EXCLUDE overrides against each value's default,
  // rather than a flat "currently selected" snapshot — see its own doc) and
  // exercises `act`'s new curated-default behavior extensively in the
  // dedicated describe block below. These tests keep testing the FACET-
  // AGNOSTIC storage mechanics (round-trip, reconciliation against a
  // narrower window, malformed/throwing storage) on `cat`, which still
  // defaults fully-on exactly like every facet used to.
  const facets: Facets = { act: ["reasoning"], cat: ["a", "b"], tier: ["operator"], src: ["cli"], mach: [] };
  function mem() {
    const m = new Map<string, string>();
    return {
      getItem: (k: string) => m.get(k) ?? null,
      setItem: (k: string, v: string) => void m.set(k, v),
    };
  }

  it("round-trips a selection", () => {
    const s = mem();
    const st = defaultFilterState(facets);
    st.cat = new Set(["a"]); // excludes "b", which defaults on — an explicit override
    st.q = "err";
    persistFilterState(st, facets, s);
    const back = restoreFilterState(facets, s);
    expect([...back.cat]).toEqual(["a"]);
    expect(back.q).toBe("err");
  });

  it("a stored value this window no longer offers does not leak into the restored state", () => {
    const s = mem();
    const st = defaultFilterState(facets);
    st.cat = new Set(["a"]); // "b" excluded
    persistFilterState(st, facets, s);
    const narrower: Facets = { ...facets, cat: ["a"] }; // "b" no longer offered at all
    expect([...restoreFilterState(narrower, s).cat]).toEqual(["a"]);
  });

  // (#2416) Superseded assumption, rewritten rather than deleted: the old
  // implementation stored a flat "currently selected" array and fell back to
  // "everything selected" whenever the stored/offered intersection was
  // empty, specifically SO a facet could never render as "hiding everything"
  // — see the pre-#2416 comment this test used to carry. That guarantee no
  // longer holds by design: #2416 needs an explicit exclude to survive even
  // when the excluded value becomes the ONLY thing on offer (a busy fleet's
  // `heartbeat` reappearing after being unchecked is exactly this shape),
  // so a facet CAN now legitimately show nothing. The equivalent coverage —
  // an exclude surviving a disappear/reappear cycle — lives in the dedicated
  // #2416 describe block below.
  it("an excluded value stays excluded even if it becomes the only value on offer", () => {
    const s = mem();
    const st = defaultFilterState(facets);
    st.cat = new Set(["a"]); // "b" excluded
    persistFilterState(st, facets, s);
    const onlyExcluded: Facets = { ...facets, cat: ["b"] };
    expect([...restoreFilterState(onlyExcluded, s).cat]).toEqual([]);
  });

  it("returns the default on unparsable stored data rather than throwing", () => {
    const s = { getItem: () => "{not json", setItem: () => {} };
    expect([...restoreFilterState(facets, s).cat].sort()).toEqual(["a", "b"]);
  });

  it("(#2206) returns the default on stored data that PARSES but is not an object", () => {
    // Reaches the isPlainObject guard itself — the "{not json" case above
    // throws inside JSON.parse and never gets there.
    for (const stored of ["42", '"a string"', "null", "true", "[1,2]"]) {
      const s = { getItem: () => stored, setItem: () => {} };
      expect([...restoreFilterState(facets, s).cat].sort()).toEqual(["a", "b"]);
    }
  });

  it("survives storage that throws outright, not merely one that returns null", () => {
    const boom = {
      getItem: () => { throw new Error("blocked"); },
      setItem: () => { throw new Error("blocked"); },
    };
    expect([...restoreFilterState(facets, boom).cat].sort()).toEqual(["a", "b"]);
    expect(() => persistFilterState(defaultFilterState(facets), facets, boom)).not.toThrow();
  });
});

// ── #2416: event filters default to model activity without heartbeat ────
describe("#2416 — act defaults to DEFAULT_ACTIVITIES, new values absorb off, picks stick", () => {
  function mem() {
    const m = new Map<string, string>();
    return {
      getItem: (k: string) => m.get(k) ?? null,
      setItem: (k: string, v: string) => void m.set(k, v),
    };
  }

  // (a)
  it("defaultFilterState turns on only the DEFAULT_ACTIVITIES allowlist for act", () => {
    const facets = computeFacets([rec({ action: "dispatch.tool" }), rec({ action: "dispatch.turn.heartbeat" })]);
    const filters = defaultFilterState(facets);
    expect(filters.act.has("tool call")).toBe(true);
    expect(filters.act.has("heartbeat")).toBe(false);
  });

  // (silent-miss audit, 2026-09-06) `"step.error"`/`"phase.abandon"` are
  // NOT in the curated `DEFAULT_ACTIVITIES` allowlist (they weren't a
  // known value when it was written), but a failure/abandonment activity
  // must never default off — that's the exact "operator never sees it"
  // failure mode `DEFAULT_ACTIVITIES`'s own `dispatch error` entry exists
  // to prevent, just reached through an unanticipated VALUE this time.
  // `"step.start"` is the control: it names neither failure nor
  // abandonment and must stay off, same as any other non-curated value.
  it("error/abandon-shaped activities default ON even when absent from DEFAULT_ACTIVITIES", () => {
    const facets = computeFacets([
      rec({ action: "step.error" }),
      rec({ action: "phase.abandon" }),
      rec({ action: "step.start" }),
    ]);
    const filters = defaultFilterState(facets);
    expect(filters.act.has("step.error")).toBe(true);
    expect(filters.act.has("phase.abandon")).toBe(true);
    expect(filters.act.has("step.start")).toBe(false);
  });

  // (b)
  it("absorbs a brand-new heartbeat OFF, a brand-new tool call ON, and a stored-include value ON", () => {
    const seen = createFacetSeen();
    const facets = computeFacets([
      rec({ action: "dispatch.turn.heartbeat" }),
      rec({ action: "dispatch.tool" }),
      rec({ action: "operator.note" }), // "note" — outside DEFAULT_ACTIVITIES
    ]);
    const overrides = createStoredPicks();
    overrides.act.include.add("note"); // the operator's own stored pick
    const filters = absorbNewFacetValues(defaultFilterState({ act: [], cat: [], tier: [], src: [], mach: [] }), facets, seen, overrides);
    expect(filters.act.has("heartbeat")).toBe(false);
    expect(filters.act.has("tool call")).toBe(true);
    expect(filters.act.has("note")).toBe(true);
  });

  // (c)
  it("an exclude survives the value disappearing from facets and reappearing later", () => {
    const s = mem();
    // "reasoning" IS in DEFAULT_ACTIVITIES (default on) — excluding it is the
    // shape that actually needs the override ledger, unlike heartbeat (which
    // is already off by default and needs no override to stay off).
    const initial = computeFacets([rec({ action: "dispatch.reasoning" }), rec({ action: "dispatch.turn" })]);
    const st = defaultFilterState(initial);
    st.act.delete("reasoning"); // operator explicitly excludes it
    persistFilterState(st, initial, s);

    // The fleet goes idle: "reasoning" isn't offered at all for a while.
    const idle = computeFacets([rec({ action: "dispatch.turn" })]);
    expect(restoreFilterState(idle, s).act.has("turn")).toBe(true);

    // "reasoning" reappears — it must come back OFF, honoring the earlier
    // exclude, not silently re-enable itself the way the reported bug did.
    const reappeared = computeFacets([rec({ action: "dispatch.reasoning" }), rec({ action: "dispatch.turn" })]);
    const restored = restoreFilterState(reappeared, s);
    expect(restored.act.has("reasoning")).toBe(false);
    expect(restored.act.has("turn")).toBe(true);
  });

  // (d, revised #2417 round 2) There is now exactly ONE store — no scope
  // parameter exists any more on `persistFilterState`/`restoreFilterState`/
  // `storedFilterPicks`. A pick made anywhere is visible everywhere,
  // because there is nowhere else for it to have landed.
  it("a pick made through one caller is visible to every other reader — one global store, no fork", () => {
    const s = mem();
    const facets = computeFacets([rec({ action: "dispatch.reasoning" }), rec({ action: "operator.note" })]);
    const state = defaultFilterState(facets);
    state.act.add("note"); // operator explicitly includes "note"
    persistFilterState(state, facets, s);

    // Every reader — there is only the one key now — sees the same pick.
    expect(restoreFilterState(facets, s).act.has("note")).toBe(true);
    expect(storedFilterPicks(s)?.act.include.has("note")).toBe(true);
  });

  // (e)
  it("an old-format (pre-#2416) stored payload restores as the plain default, without throwing", () => {
    const s = mem();
    // The pre-#2416 flat-array shape, no `version` field.
    s.setItem("dmux.eventfilters", JSON.stringify({ act: ["reasoning"], cat: ["work"], tier: [], src: [], q: "" }));
    const facets = computeFacets([rec({ action: "dispatch.reasoning" }), rec({ action: "dispatch.turn.heartbeat" })]);
    expect(() => restoreFilterState(facets, s)).not.toThrow();
    const restored = restoreFilterState(facets, s);
    expect(restored.act.has("reasoning")).toBe(true); // plain default: reasoning is in DEFAULT_ACTIVITIES
    expect(restored.act.has("heartbeat")).toBe(false); // plain default: heartbeat is not
  });

  // (f)
  it("'model only' (onlyModelFacet) yields exactly DEFAULT_ACTIVITIES intersected with what's offered", () => {
    const facets = computeFacets([
      rec({ action: "dispatch.reasoning" }),
      rec({ action: "dispatch.checkpoint" }),
      rec({ action: "dispatch.tool" }),
      rec({ action: "dispatch.turn" }),
      rec({ action: "dispatch.error" }),
      // (#2863) a default too: the divider between a run's turns
      rec({ action: "dispatch.rest" }),
      rec({ action: "dispatch.turn.heartbeat" }),
      rec({ action: "operator.note" }),
    ]);
    const only = onlyModelFacet(facets);
    expect(only).toEqual(new Set(DEFAULT_ACTIVITIES));
  });

  // (g)
  it("activeFilterCount is nonzero by default on a busy facet set (hidden rows never read as a quiet system)", () => {
    const facets = computeFacets([
      rec({ action: "dispatch.reasoning" }),
      rec({ action: "dispatch.turn.heartbeat" }),
      rec({ action: "operator.note" }),
      rec({ category: "telemetry", source: "host" }),
    ]);
    const filters = defaultFilterState(facets);
    expect(activeFilterCount(filters, facets)).toBeGreaterThan(0);
  });

  it("applyStoredPicks: explicit exclude wins over an explicit include for the same value", () => {
    const picks: StoredPicks = createStoredPicks();
    picks.act.exclude.add("reasoning");
    picks.act.include.add("note");
    const facets = computeFacets([rec({ action: "dispatch.reasoning" }), rec({ action: "operator.note" }), rec({ action: "dispatch.turn" })]);
    const state = applyStoredPicks(picks, facets);
    expect(state.act.has("reasoning")).toBe(false); // explicit exclude wins
    expect(state.act.has("note")).toBe(true); // explicit include
    expect(state.act.has("turn")).toBe(true); // no opinion — falls to DEFAULT_ACTIVITIES
  });

  it("storedFilterPicks returns null when nothing recognizable is stored", () => {
    const s = mem();
    expect(storedFilterPicks(s)).toBeNull();
    s.setItem("dmux.eventfilters", "not json");
    expect(storedFilterPicks(s)).toBeNull();
  });

  // (#2417 round 2, item 4) The full end-to-end sequence the fix is
  // supposed to hold together: empty facets at mount, a dispatch introduces
  // two brand-new activities (one absorbs on, one off), the operator
  // corrects one of them by hand (a real gesture — persisted, just like
  // `EventLogColumn`'s `toggleFacet` does), both activities later vanish
  // and then reappear, and finally a simulated page refresh reads the
  // persisted picks back. Every step uses the exact functions the component
  // wires together (`absorbNewFacetValues`, `persistFilterState`,
  // `restoreFilterState`) rather than re-deriving the sequence by hand.
  it("end-to-end: absorb, operator correction, disappear/reappear, then a simulated refresh", () => {
    const s = mem();
    const seen = createFacetSeen();
    let filters = defaultFilterState({ act: [], cat: [], tier: [], src: [], mach: [] }); // empty at mount

    // Dispatch introduces heartbeat (absorbs OFF) and tool call (absorbs ON).
    const busy = computeFacets([rec({ action: "dispatch.turn.heartbeat" }), rec({ action: "dispatch.tool" })]);
    filters = absorbNewFacetValues(filters, busy, seen, createStoredPicks());
    expect(filters.act.has("heartbeat")).toBe(false);
    expect(filters.act.has("tool call")).toBe(true);

    // The operator unchecks tool call by hand — a gesture, so it persists,
    // exactly like `EventLogColumn.toggleFacet` does.
    filters = { ...filters, act: new Set(filters.act) };
    filters.act.delete("tool call");
    persistFilterState(filters, busy, s);
    expect(filters.act.has("heartbeat")).toBe(false);
    expect(filters.act.has("tool call")).toBe(false); // both now hidden

    // The fleet goes idle: neither activity is offered for a while.
    const idle = computeFacets([rec({ action: "dispatch.turn" })]);
    filters = absorbNewFacetValues(filters, idle, seen, createStoredPicks());

    // Both activities reappear. `seen` already has both marked, so
    // `absorbNewFacetValues` is a no-op for them — they come back exactly
    // as the operator left them: both OFF (heartbeat was never on; tool
    // call is now explicitly excluded).
    const reappeared = computeFacets([
      rec({ action: "dispatch.turn.heartbeat" }),
      rec({ action: "dispatch.tool" }),
      rec({ action: "dispatch.turn" }),
    ]);
    filters = absorbNewFacetValues(filters, reappeared, seen, createStoredPicks());
    expect(filters.act.has("heartbeat")).toBe(false);
    expect(filters.act.has("tool call")).toBe(false);

    // A simulated refresh: a brand-new `restoreFilterState` call against the
    // persisted picks, with no `seen`/`filters` continuity at all.
    const restored = restoreFilterState(reappeared, s);
    expect(restored.act.has("heartbeat")).toBe(false);
    expect(restored.act.has("tool call")).toBe(false);
  });
});

// ── #2512: the default must never hide every activity a real corpus
// actually contains ──────────────────────────────────────────────────────
describe("#2512 — the act default never turns on nothing for a corpus that has records", () => {
  // The exact 14 activity values #2512 measured from the real parity
  // corpus — every one lifecycle/telemetry, none in `DEFAULT_ACTIVITIES`,
  // none failure-shaped. Before the fix this produced an empty `act` set:
  // every record loaded, every record hidden, "0 events · N hidden"
  // forever.
  const LIFECYCLE_ONLY_ACTIONS = [
    "dispatch.start",
    "dispatch.complete",
    "machine.online",
    "machine.offline",
    "mission.start",
    "phase.start",
  ];

  it("defaultFilterState: a corpus with no DEFAULT_ACTIVITIES member still shows something", () => {
    const facets = computeFacets(LIFECYCLE_ONLY_ACTIONS.map((action) => rec({ action })));
    // Sanity: confirm none of this corpus's activity values is in the
    // curated allowlist and none reads as a failure — this is exactly the
    // condition the naive fold cannot handle.
    for (const v of facets.act) {
      expect(DEFAULT_ACTIVITIES.has(v)).toBe(false);
    }
    const filters = defaultFilterState(facets);
    expect(filters.act.size).toBeGreaterThan(0);
    // The backstop shows everything the corpus offers, not a partial pick.
    expect(filters.act.size).toBe(facets.act.length);
  });

  it("applyStoredPicks with a fresh (empty) StoredPicks — the real EventLogColumn mount path — also shows something", () => {
    const facets = computeFacets(LIFECYCLE_ONLY_ACTIONS.map((action) => rec({ action })));
    const state = applyStoredPicks(createStoredPicks(), facets);
    expect(state.act.size).toBeGreaterThan(0);
    expect(state.act.size).toBe(facets.act.length);
  });

  it("does not disturb the curated allowlist when the corpus actually contains a DEFAULT_ACTIVITIES member", () => {
    // Same lifecycle-only noise, PLUS one real model activity — the normal
    // "busy fleet" shape #2416 was written for. The backstop must not
    // fire here: the curated denoise (hide the lifecycle tail, show the
    // model signal) is the whole point of #2416 and must survive.
    const facets = computeFacets([...LIFECYCLE_ONLY_ACTIONS, "dispatch.reasoning"].map((action) => rec({ action })));
    const filters = defaultFilterState(facets);
    expect(filters.act.has("reasoning")).toBe(true);
    expect(filters.act.has("dispatch start")).toBe(false);
    expect(filters.act.has("machine online")).toBe(false);
    expect(filters.act.size).toBe(1);
  });

  it("does not override a deliberate operator choice to exclude everything", () => {
    // This is NOT the "no opinion" state the backstop is scoped to — the
    // operator has an explicit exclude recorded for every value the corpus
    // offers, so an empty result here is a real choice, not a default gone
    // wrong, and must stay empty.
    const facets = computeFacets(LIFECYCLE_ONLY_ACTIONS.map((action) => rec({ action })));
    const picks = createStoredPicks();
    for (const v of facets.act) picks.act.exclude.add(v);
    const state = applyStoredPicks(picks, facets);
    expect(state.act.size).toBe(0);
  });

  it("an empty corpus (no records) stays an empty act set — nothing to backstop", () => {
    const facets = computeFacets([]);
    const filters = defaultFilterState(facets);
    expect(filters.act.size).toBe(0);
  });
});

// ── #2770 — the #2512 backstop was gated on a GLOBAL "has the operator ever
// recorded any pick for this facet" check, which is wrong: an operator who
// once excluded a value that has since scrolled out of the window (or was
// never part of this corpus at all) carries a non-empty `picks.exclude`
// forever, so the backstop never re-fires the next time a busy corpus's
// activity values are ALL non-default. Live report: "0 EVENTS · 887 HIDDEN",
// "no events match your filters", filter badge "16", empty search box. ────
describe("#2770 — event log blanks when no offered activity is default-on AND the operator has unrelated history", () => {
  // The exact action kinds #2770 measured off a live busy fleet — none of
  // them map to a DEFAULT_ACTIVITIES value and none is failure-shaped.
  const BUSY_NON_DEFAULT_ACTIONS = ["machine.telemetry", "dispatch.turn.heartbeat", "step.start", "dispatch.start", "phase.start"];

  // (operator, 2026-09-23) `machine.telemetry` ("host telemetry") and
  // `dispatch.turn.heartbeat` ("heartbeat") are PERIODIC_SAMPLE_ACTIVITIES
  // as of the fix below — the fallback no longer turns them on, so these
  // two assertions were updated from "all 5 records visible" to "the 3
  // non-periodic records visible" alongside it. The corpus is otherwise
  // unchanged from the original #2770 fixture: it still proves the
  // backstop fires for lifecycle/scheduler noise with no DEFAULT_ACTIVITIES
  // member, just no longer for the periodic-sample tail.
  const NON_PERIODIC_COUNT = 3; // step start, dispatch start, phase begin

  it("LOAD-BEARING: a fixture whose activity values are ALL non-default still renders its non-periodic events, but not the periodic-sample tail (fresh session, no history)", () => {
    const records = BUSY_NON_DEFAULT_ACTIONS.map((action) => rec({ action }));
    const facets = computeFacets(records);
    // Sanity per the requirement: a fixture containing even one default-on
    // value would pass against the bug and prove nothing.
    for (const v of facets.act) {
      expect(DEFAULT_ACTIVITIES.has(v)).toBe(false);
    }
    const filters = defaultFilterState(facets);
    expect(filters.act.has("host telemetry")).toBe(false);
    expect(filters.act.has("heartbeat")).toBe(false);
    const visible = records.filter((r) => matchesFilters(r, filters));
    expect(visible.length).toBe(NON_PERIODIC_COUNT);
  });

  it("still renders the non-periodic events when the operator has a stored exclude for a value NOT in this corpus", () => {
    // The actual #2770 shape: the operator excluded `note` at some earlier,
    // calmer point in the session. That pick is real, but it is an opinion
    // about a value this window does not even offer — it must not suppress
    // the backstop for an UNRELATED empty result.
    const records = BUSY_NON_DEFAULT_ACTIONS.map((action) => rec({ action }));
    const facets = computeFacets(records);
    expect(facets.act.includes("note")).toBe(false); // sanity: not offered this window
    const picks = createStoredPicks();
    picks.act.exclude.add("note");
    const state = applyStoredPicks(picks, facets);
    expect(state.act.size).toBe(NON_PERIODIC_COUNT);
    const visible = records.filter((r) => matchesFilters(r, state));
    expect(visible.length).toBe(NON_PERIODIC_COUNT);
  });

  it("does NOT show everything when the operator explicitly excluded a value this corpus DOES offer", () => {
    // The crux the fix must not break: an opinion about a currently-offered
    // value is a deliberate choice, not "no opinion", even if it alone
    // empties the act set.
    const records = BUSY_NON_DEFAULT_ACTIONS.map((action) => rec({ action }));
    const facets = computeFacets(records);
    const picks = createStoredPicks();
    for (const v of facets.act) picks.act.exclude.add(v); // excludes every offered value
    const state = applyStoredPicks(picks, facets);
    expect(state.act.size).toBe(0);
    const visible = records.filter((r) => matchesFilters(r, state));
    expect(visible.length).toBe(0);
  });
});

describe("hiddenCauseLabel — names the control responsible for a nonzero hidden count (#2770)", () => {
  it("names the activity filter when act alone is narrowed and the query is empty", () => {
    // "host telemetry" is not in DEFAULT_ACTIVITIES, so `defaultFilterState`
    // narrows act to the other three; cat/tier stay fully selected.
    const facets: Facets = { act: ["reasoning", "tool call", "turn", "host telemetry"], cat: ["work"], tier: ["darkmux"], src: [], mach: [] };
    const filters = defaultFilterState(facets);
    expect(filters.act.size).toBe(3);
    expect(hiddenCauseLabel(filters, facets)).toBe("activity filter");
  });

  it("names search when only the free-text query is narrowing", () => {
    const facets: Facets = { act: ["reasoning"], cat: [], tier: [], src: [], mach: [] };
    const filters = { ...defaultFilterState(facets), q: "foo" };
    expect(hiddenCauseLabel(filters, facets)).toBe("search");
  });

  it("returns null (mixed cause) when a facet AND the query are both narrowing", () => {
    const facets: Facets = { act: ["reasoning", "tool call"], cat: [], tier: [], src: [], mach: [] };
    const filters = { act: new Set(["reasoning"]), cat: new Set<string>(), tier: new Set<string>(), src: new Set<string>(), mach: new Set<string>(), q: "foo" };
    expect(hiddenCauseLabel(filters, facets)).toBeNull();
  });

  it("returns null when nothing is narrowed (no hidden cause to name)", () => {
    const facets: Facets = { act: ["reasoning"], cat: [], tier: [], src: [], mach: [] };
    const filters = defaultFilterState(facets);
    expect(hiddenCauseLabel(filters, facets)).toBeNull();
  });
});

// ── operator finding (2026-09-06): activity facet sections replace
// "model only" / "clear all" with per-section header toggles ────────────
describe("activitySectionOf / groupActivitiesBySections (#2450-ish, filter panel sections)", () => {
  it("maps every known ACT_ORDER value to exactly one section", () => {
    const expected: Record<string, string> = {
      reasoning: "MODEL",
      "tool call": "MODEL",
      checkpoint: "MODEL",
      turn: "MODEL",
      heartbeat: "DISPATCH",
      "dispatch start": "DISPATCH",
      "dispatch end": "DISPATCH",
      "dispatch error": "DISPATCH",
      feedback: "DISPATCH",
      routing: "DISPATCH",
      compaction: "DISPATCH",
      "session end": "DISPATCH",
      detector: "DISPATCH",
      runtime: "DISPATCH",
      tokens: "DISPATCH",
      lms: "DISPATCH",
      note: "MISSION",
      "machine online": "MACHINE",
      "machine offline": "MACHINE",
      "host telemetry": "MACHINE",
      utility: "MACHINE",
      "utility error": "MACHINE",
      telemetry: "DISPATCH",
      other: "OTHER",
    };
    for (const value of ACT_ORDER) {
      expect(expected[value], `no expectation named for ACT_ORDER value ${JSON.stringify(value)}`).toBeDefined();
      expect(activitySectionOf(value)).toBe(expected[value]);
    }
    // Every ACT_ORDER value has an expectation and vice versa (round-trip
    // the fixture against the exported vocabulary rather than letting it drift).
    expect(Object.keys(expected).sort()).toEqual([...ACT_ORDER].sort());
  });

  it("routes absorbed (unmapped) raw activity values by prefix, per the operator's mapping", () => {
    expect(activitySectionOf("dispatch.rest")).toBe("DISPATCH");
    expect(activitySectionOf("hook.fired")).toBe("MISSION");
    expect(activitySectionOf("machine.thermal")).toBe("MACHINE");
    expect(activitySectionOf("mission.grow")).toBe("MISSION");
    expect(activitySectionOf("mission.close")).toBe("MISSION");
    expect(activitySectionOf("phase.abandon")).toBe("MISSION");
    expect(activitySectionOf("step.timing")).toBe("MISSION");
    expect(activitySectionOf("zzz-unknown")).toBe("OTHER");
  });

  it("groupActivitiesBySections orders sections MODEL, DISPATCH, MISSION, MACHINE, OTHER and preserves value order within a section", () => {
    const groups = groupActivitiesBySections(["reasoning", "turn", "dispatch start", "note", "machine online", "zzz-unknown"]);
    expect(groups.map((g) => g.title)).toEqual(["MODEL", "DISPATCH", "MISSION", "MACHINE", "OTHER"]);
    expect(groups.find((g) => g.title === "MODEL")?.values).toEqual(["reasoning", "turn"]);
    expect(groups.find((g) => g.title === "OTHER")?.values).toEqual(["zzz-unknown"]);
  });

  it("groupActivitiesBySections omits a section with zero present values", () => {
    const groups = groupActivitiesBySections(["reasoning", "turn"]);
    expect(groups.map((g) => g.title)).toEqual(["MODEL"]);
  });

  it("groupActivitiesBySections on an empty list returns no sections", () => {
    expect(groupActivitiesBySections([])).toEqual([]);
  });
});

// ── operator finding, 2026-09-23 — the #2512 backstop must never turn on
// PERIODIC-SAMPLE activities. Live report: "EVENTS LAST 24H · 50 OF 2883
// EVENTS · 103 HIDDEN", the list wall-to-wall `machine.telemetry` from two
// idle machines sampling every ~2s. ─────────────────────────────────────
describe("PERIODIC_SAMPLE_ACTIVITIES — the fallback shows lifecycle noise, never sampler noise", () => {
  it("a corpus of only host telemetry: defaultFilterState shows nothing, and isPeriodicOnlyWindow names why", () => {
    const records = [rec({ action: "machine.telemetry" }), rec({ action: "machine.telemetry" })];
    const facets = computeFacets(records);
    expect(facets.act).toEqual(["host telemetry"]);
    const filters = defaultFilterState(facets);
    expect(filters.act.size).toBe(0);
    const visible = records.filter((r) => matchesFilters(r, filters));
    expect(visible.length).toBe(0);
    expect(isPeriodicOnlyWindow(facets)).toBe(true);
  });

  it("battery health is a machine fact, not activity: off by default like the samplers", () => {
    // Operator, 2026-09-24: the machine lens's events list was all
    // `machine.battery_health` rows. The lens already shows the values.
    const records = [rec({ action: "machine.battery_health" }), rec({ action: "machine.battery_health" }), rec({ action: "step.complete" })];
    const facets = computeFacets(records);
    const filters = defaultFilterState(facets);
    expect(filters.act.has("machine.battery_health")).toBe(false);
    expect(filters.act.has("step.complete")).toBe(true);
  });

  it("telemetry plus dispatch start/step complete (no DEFAULT_ACTIVITIES member): the lifecycle rows show, telemetry does not", () => {
    const records = [
      rec({ action: "machine.telemetry" }),
      rec({ action: "machine.telemetry" }),
      rec({ action: "dispatch.start" }),
      rec({ action: "step.complete" }),
    ];
    const facets = computeFacets(records);
    const filters = defaultFilterState(facets);
    expect(filters.act.has("host telemetry")).toBe(false);
    expect(filters.act.has("dispatch start")).toBe(true);
    expect(filters.act.has("step.complete")).toBe(true);
    const visible = records.filter((r) => matchesFilters(r, filters));
    expect(visible.length).toBe(2);
    expect(visible.every((r) => r.action !== ACTION.MachineTelemetry)).toBe(true);
    expect(isPeriodicOnlyWindow(facets)).toBe(false);
  });

  it("DEFAULT_ACTIVITIES present in the corpus: unchanged — the fallback never runs, host telemetry stays off by the ordinary curated rule", () => {
    const records = [
      rec({ action: "machine.telemetry" }),
      rec({ action: "dispatch.reasoning" }),
      rec({ action: "dispatch.tool" }),
    ];
    const facets = computeFacets(records);
    const filters = defaultFilterState(facets);
    expect(filters.act.has("reasoning")).toBe(true);
    expect(filters.act.has("tool call")).toBe(true);
    expect(filters.act.has("host telemetry")).toBe(false);
    expect(filters.act.size).toBe(2);
  });

  it("operator explicitly included host telemetry: shown, even on an otherwise periodic-only window", () => {
    const records = [rec({ action: "machine.telemetry" }), rec({ action: "machine.telemetry" })];
    const facets = computeFacets(records);
    const picks = createStoredPicks();
    picks.act.include.add("host telemetry");
    const state = applyStoredPicks(picks, facets);
    expect(state.act.has("host telemetry")).toBe(true);
    const visible = records.filter((r) => matchesFilters(r, state));
    expect(visible.length).toBe(2);
  });

  it("isPeriodicOnlyWindow is false for an empty facet set (nothing to backstop) and false once any non-periodic value is offered", () => {
    expect(isPeriodicOnlyWindow({ act: [], cat: [], tier: [], src: [], mach: [] })).toBe(false);
    expect(isPeriodicOnlyWindow({ act: ["host telemetry", "heartbeat"], cat: [], tier: [], src: [], mach: [] })).toBe(true);
    expect(isPeriodicOnlyWindow({ act: ["host telemetry", "dispatch start"], cat: [], tier: [], src: [], mach: [] })).toBe(false);
  });

  // Mutation-proof: PERIODIC_SAMPLE_ACTIVITIES must actually name the value
  // the live report flooded on, or this whole fix protects nothing.
  it("names every value the fix was written for", () => {
    expect(PERIODIC_SAMPLE_ACTIVITIES.has("host telemetry")).toBe(true);
    expect(PERIODIC_SAMPLE_ACTIVITIES.has("heartbeat")).toBe(true);
    expect(PERIODIC_SAMPLE_ACTIVITIES.has("tokens")).toBe(true);
    expect(PERIODIC_SAMPLE_ACTIVITIES.has("lms")).toBe(true);
    expect(PERIODIC_SAMPLE_ACTIVITIES.has("telemetry")).toBe(true);
    // event-triggered, not periodic — must stay OFF this list.
    expect(PERIODIC_SAMPLE_ACTIVITIES.has("detector")).toBe(false);
    expect(PERIODIC_SAMPLE_ACTIVITIES.has("dispatch start")).toBe(false);
  });
});

// (#2915 review, C8) Utility job markers get their own facet, filed with the
// machine (a utility job is machine-level), not lumped into "telemetry".
describe("(#2915) utility facet", () => {
  // The error is its own value, so it can show by default. Why: #3773.
  it("utility.start reads as 'utility' and utility.error as 'utility error', under MACHINE", async () => {
    const { activityOf, activitySectionOf, ACT_ORDER } = await import("./eventFilters");
    const { ACTION } = await import("./ingest");
    for (const [action, label] of [[ACTION.UtilityStart, "utility"], [ACTION.UtilityError, "utility error"]] as const) {
      expect(activityOf({ ts: "2026-09-27T00:00:00Z", action, category: "telemetry", source: "utility" } as never)).toBe(label);
      expect(activitySectionOf(label)).toBe("MACHINE");
      expect(ACT_ORDER).toContain(label);
    }
  });
});

describe("activity sections and failures come from typed tables, not spelling", () => {
  it("files every known action's own text by its table row", () => {
    expect(activitySectionOf("hook.fired")).toBe("MISSION");
    expect(activitySectionOf("machine.thermal")).toBe("MACHINE");
    expect(activitySectionOf("dispatch.route")).toBe("DISPATCH");
    expect(activitySectionOf("gh.verb.executed")).toBe("OTHER");
  });

  it("defaults a named failure ON, and an unknown value OFF whatever it ends with", () => {
    const facets = computeFacets([
      rec({ action: "step.error" }),
      rec({ action: "phase.abandon" }),
      rec({ action: "wibble.error" }),
      rec({ action: "dispatch.reasoning" }),
    ]);
    const on = defaultFilterState(facets).act;
    expect(on.has("step.error")).toBe(true);
    expect(on.has("phase.abandon")).toBe(true);
    expect(on.has("wibble.error")).toBe(false);
    expect(activitySectionOf("wibble.error")).toBe("OTHER");
    expect(activitySectionOf("mission-ish")).toBe("OTHER");
  });
});

// A machine facet keyed by the machine's uid (never by the name a record
// carries), and a search that finds a machine by any name it has used.
describe("machine facet and machine search", () => {
  const T = "2026-10-01T10:00:00.000Z";
  const mrec = (uid: string | undefined, name: string | undefined, over: RawRecord = {}) =>
    rec({ ts: T, machine_uid: uid, machine_id: name, ...over });
  const fleet = [
    mrec(U.mbp, "MacBook-Pro"),
    mrec(lower(U.mbp), "MacBook-Pro.local"),
    mrec(U.studio, "m1-max-32gb-studio"),
    mrec(U.macA, "Mac"),
    mrec(U.macB, "Mac"),
  ];

  it("offers one entry per machine: a uid in two cases is one, two uids with one name are two", () => {
    expect(computeFacets(fleet).mach).toHaveLength(4);
  });

  it("every machine starts on", () => {
    const facets = computeFacets(fleet);
    expect(defaultFilterState(facets).mach).toEqual(new Set(facets.mach));
  });

  it("hides the records of an unchecked machine by uid, and keeps a same-named machine's", () => {
    const facets = computeFacets(fleet);
    const filters = defaultFilterState(facets);
    filters.mach.delete(recordMachineKey(fleet[3])!);
    expect(matchesFilters(fleet[3], filters)).toBe(false);
    expect(matchesFilters(fleet[4], filters)).toBe(true);
    expect(matchesFilters(fleet[1], filters)).toBe(true);
  });

  it("a record that names no machine at all is never excluded by the machine facet", () => {
    const filters = defaultFilterState(computeFacets(fleet));
    filters.mach.clear();
    expect(matchesFilters(mrec(undefined, undefined), filters)).toBe(true);
  });

  it("an unchecked machine counts toward the active filters", () => {
    const facets = computeFacets(fleet);
    const filters = defaultFilterState(facets);
    filters.mach.delete(recordMachineKey(fleet[2])!);
    expect(activeFilterCount(filters, facets)).toBe(1);
    expect(hiddenCauseLabel(filters, facets)).toBe("machine filter");
  });

  it("the operator's machine pick survives a persist and restore", () => {
    const store = new Map<string, string>();
    const s = { getItem: (k: string) => store.get(k) ?? null, setItem: (k: string, v: string) => void store.set(k, v) };
    const facets = computeFacets(fleet);
    const filters = defaultFilterState(facets);
    const off = recordMachineKey(fleet[2])!;
    filters.mach.delete(off);
    persistFilterState(filters, facets, s);
    expect(restoreFilterState(facets, s).mach.has(off)).toBe(false);
    expect(restoreFilterState(facets, s).mach.size).toBe(facets.mach.length - 1);
  });

  it("search finds a machine by any name it has used, not only the one in the record", () => {
    const machines = recordMachines(fleet);
    const filters = { ...defaultFilterState(computeFacets(fleet)), q: "macbook-pro.local" };
    // The record says `MacBook-Pro`; its machine was also recorded as `.local`.
    expect(matchesFilters(fleet[0], filters, machines)).toBe(true);
    expect(matchesFilters(fleet[2], filters, machines)).toBe(false);
  });

  it("search does not cross machines that share a name only by coincidence of the query", () => {
    const machines = recordMachines([mrec(U.macA, "alpha"), mrec(U.macA, "alpha-old"), mrec(U.macB, "beta")]);
    const filters = { ...defaultFilterState(computeFacets(fleet)), q: "alpha-old" };
    expect(matchesFilters(mrec(U.macA, "alpha"), filters, machines)).toBe(true);
    expect(matchesFilters(mrec(U.macB, "beta"), filters, machines)).toBe(false);
  });
});
