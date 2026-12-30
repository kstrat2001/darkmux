/**
 * Hash-route parser — a straight TypeScript port of `viewer.html`'s own
 * `catalogQuery`/`labQuery`/`consoleQuery`/`machineQuery` functions (see that
 * file's own comments around line 3210 onward). The grammar and its
 * precedence order are PRESERVED VERBATIM — the CLI prints these deep links
 * (`panel_deep_link`, `mission status`'s reconcile commands, etc.) and every
 * bookmark/phone-shortcut minted against the legacy viewer must keep
 * resolving once `/next` takes over.
 *
 * Precedence when the hash carries multiple intents (same order `boot()`
 * checks them in): `lens=fleet` > `lens=runs` > `lens=machine` >
 * `lens=console` > `mission=`/`dispatch=` > a static-build's
 * `darkmux-flow-src` meta (#1801 — see below) > a bare `#<date>` (or
 * `?date=`) playback pin > default fleet. `lens=fleet` (#1920) is just the
 * EXPLICIT name for the same default the bottom of this function already
 * falls back to with no hash at all — naming it here doesn't change what
 * it resolves to, only whether typing/sharing it dead-ends. `lens` itself
 * is lowercased before every comparison below (#1920), matching `kind`'s
 * existing degrade-gracefully behavior. A `lens` value this build doesn't
 * recognize even after lowercasing (not
 * `fleet`/`runs`/`lab`/`machine`/`console`, and no bare `mission=`/
 * `dispatch=`/date present either) falls through to `unknown` — a visible
 * "unknown route" page naming the raw hash, never a blank
 * page (the overnight runbook's render-sanity contract).
 *
 * (Packet 4) The bare-date form is `targetDate()`'s convenience in
 * `viewer.html` (type/bookmark `#2026-08-07` directly) — a DIFFERENT
 * mechanism from the catalog panel's own day-row click, which does a full
 * navigation to `/play/<date>` (a separate server route this app doesn't own
 * and doesn't try to). This was `unknown` through Packet 1–3 (out of scope
 * until a lens packet owned the catalog); this packet is that lens packet,
 * so it's recognized as its own `playback` route now — see
 * `lenses/catalog/PlaybackLens.tsx` for what it renders (not the full
 * historical-playback view yet, a follow-up; see that file's doc).
 */

import { injectedPlaybackDate } from "./injectedMeta";
import { getSource } from "./source";
import { sanitizeOptParams, describeDroppedOpts } from "../lenses/console/panels";
import { FILTER_DIMS, parseFilterSel, type FilterSel } from "./runsFilterQuery";

export const RUNS_KINDS = ["all", "mission", "dispatch", "lab"] as const;
export type RunsKind = (typeof RUNS_KINDS)[number];

/** The console lens's panel allowlist — a straight port of `viewer.html`'s
 * `PANELS` id list (`crates/darkmux-serve/src/panel.rs::PANEL_IDS` is the
 * server-side twin, hard-capped at 9 BASE VERBS by its own doctrine
 * assertion). Kept here, next to `RUNS_KINDS`, because both exist for the
 * SAME reason: `parseRoute` needs a closed set to validate a hash param
 * against before trusting it. Console-lens-only concerns (tab labels, which
 * panels are manual-only, the declared option space) stay in
 * `lenses/console/panels.ts` — this list is the routing-grammar's business,
 * not the lens's.
 *
 * (#1911) There is no `mission-status-all`: the unlimited board is
 * `mission-status` with `opt.all=all`, mirroring `panel.rs`'s own layer-2
 * guard ("flags are opts, ids are verbs"). A `panel=mission-status-all` hash
 * is an unknown panel. `run-list` is the CLI twin of the RUNS lens's union
 * (`src/run_list.rs`). */
export const PANEL_IDS = [
  "mission-status",
  "role-list",
  "machine-status",
  "machine-list",
  "config-list",
  "flow-status",
  "lab-fixture-list",
  "run-list",
  "profile-list",
  "doctor",
] as const;
export type PanelId = (typeof PANEL_IDS)[number];

export type Route =
  | { kind: "fleet" }
  /** `machine` — added for #1809 (finishing #1508 step 4): pins the runs
   * lens to ONE machine, composable with `runsKind`/`lab` (independent
   * params on the same hash — a pinned kind filter, or a pinned lab-run
   * drill-in, are both real reachable states). `null` is "every machine",
   * the pre-existing behavior — every hash this port already emits
   * (`#lens=runs`, `#lens=runs&kind=lab`, …) still parses to `machine:
   * null` and renders identically to before this field existed.
   *
   * An open string, same precedent as the machine route's `machine` below
   * and `dispatch.dispatchId` further down — there is no closed set of
   * machines to validate against here (a key naming no machine degrades
   * gracefully: `RunsBoard` shows "machine not found" and zero rows, and
   * `MachineLens` names it the same way). This is the runs-lens half of
   * `MachineLens`'s `RUNS ON <MACHINE>` list moving out into a real lens —
   * see `MachineLens.tsx`'s own doc and #1508 step 2's commit message
   * (`d2041ae3`), which named this the deliberately-interim piece step 4
   * was always going to replace.
   *
   * (#2929) The value is a machine KEY (`lib/machineKey.ts`: the machine's
   * name, or `<name>~<hash>` / `unnamed-<hash>`), never the hardware uid — a uid in the address
   * bar identifies the physical machine to anyone shown a screenshot or a
   * link. */
  | {
      kind: "runs";
      runsKind: RunsKind;
      lab: string | null;
      machine: string | null;
      /** The dimension filters (`lib/runsFilterQuery.ts`), present only when they
       * say more than the `machine` pin alone: `filters.machine` then holds EVERY
       * selected machine key, and `machine` above is the first of them. */
      filters?: FilterSel;
    }
  /** `machine` (named `uid` before #2929) — widened in the drill-in packet
   * to carry a SPECIFIC machine: `null` for the nav-tab/deep-link entry
   * (`goMachine` in legacy — always "the local machine"), a machine key for
   * a drill into one machine (`drillMachine(uid, false)` in legacy — local
   * OR remote; legacy's argument was the uid, this port's is the key).
   * Legacy itself has NO deep-link form for the remote case (`syncLabHash`'s
   * `inMachine` branch writes only `lens=machine` — a real gap, not a design
   * this port narrows further) — the `machine=` param below is a genuine,
   * deliberate WIDENING beyond legacy's own address-bar behavior, so a drill
   * into a remote machine is bookmarkable/pasteable, where legacy would
   * silently drop you back to the local machine on reload. The value is an
   * open string (not from `PANEL_IDS`/`RUNS_KINDS`'s closed sets), matching
   * `dispatch.dispatchId`'s open-string precedent below. A key naming no
   * machine degrades gracefully (`MachineLens` titles it "machine not
   * found") rather than needing its own validation here.
   *
   * (#2929) Renamed `uid` -> `machine`, and the param with it: the value is
   * a machine KEY (`lib/machineKey.ts`), never the hardware uid, written as
   * `machine=<key>` like the runs lens's pin. The `uid=` spelling is gone: a
   * hash carrying it is not a machine route. */
  | { kind: "machine"; machine: string | null }
  /** `panelId` is `""` for "no explicit panel requested" AND for "an
   * unrecognized id" — both parse the same way, matching legacy's
   * `consoleQuery()`: `PANELS.some(x=>x.id===id) ? id : ""`. The router
   * does the same allowlist check `consoleQuery` does; the lens component
   * owns deciding what "" RENDERS as — `ConsolePanel.tsx` resolves it to
   * `panels.ts::DEFAULT_PANEL_ID` (`"run-list"`).
   *
   * (#1904/#1905 step 3) A client-rendered `ActivityPanel` briefly stood in
   * for `""` — a `/runs`-fed view with no CLI command behind it, genuinely
   * different from any `PanelId`, which meant `mission-status`'s own
   * address-bar collapse (see below) had to be removed so it stayed
   * reachable as itself. #1905 step 3 deleted `ActivityPanel` (a THIRD
   * client-side renderer of `/runs`, the same drift #1905 exists to
   * prevent) in favor of `run-list` (#1910), a real CLI panel that reads
   * the identical union — so `""` is back to meaning "the default CLI
   * panel," the same relationship `mission-status` had pre-#1904. Every
   * `PanelId` (`run-list` included) stays independently addressable by its
   * own explicit `panel=<id>` regardless of which one is the default —
   * `canonicalHash` does not collapse an explicit choice into `""`.
   *
   * `opts` (#1911) — the panel's own resolved `opt.<name>` selections
   * (`{}` when `panelId` is `""`, or a panel declares no options). Only
   * entries `sanitizeOptParams` recognized for THIS panel ever land here —
   * see that function's own doc. Always present (never optional) so every
   * consumer (`ConsolePanel`, `hashSync.canonicalHash`) can read it
   * unconditionally rather than defaulting to `{}` at every call site.
   *
   * `dropped` — present only when the link carried something this build did
   * not honor (an unknown panel, an unknown option or value, a machine with
   * `remote`, a repeated key): one short phrase each, naming what and why, for
   * the console's one-line note. */
  | { kind: "console"; panelId: PanelId | ""; opts: Readonly<Record<string, string>>; dropped?: readonly string[] }
  /** `#dispatch=<id>` — the detail view for ONE dispatch: one role's one
   * model execution (`CLAUDE.md` contract 8, the work-unit vocabulary).
   * Named for the `RunKind` it opens, which is that contract's conformance
   * rule — every other surface already called this thing a dispatch
   * (`RUNS_KINDS`, `RunKind::Dispatch`, `darkmux dispatch <role>`); only the
   * route said "session".
   *
   * There is no `session=` spelling. The `dispatchId` is still the flow
   * `session_id` on the wire: that FIELD keeps its name (renaming it strands
   * every archive; "session" is an internal join key). An open
   * string, same precedent as `machine.machine` above.
   *
   * `missionId` (`dispatch.mission=<id>`, see {@link dispatchHash}) names
   * which mission's run the link means when several missions share the
   * session id (#2125); `null` reads the run that opened last.
   *
   * `stepId` (`dispatch.step=<id>`) is the step a mission's drill-in opened:
   * the page covers every execution of it. Absent for a link to a session. */
  | { kind: "dispatch"; dispatchId: string; missionId: string | null; stepId?: string }
  /** `#mission=<id>` — the mission-graph lens (#1868). A FULL NAVIGATION in
   * the LEGACY viewer (`location.href = "/mission/<id>/graph"`, a separate
   * document with its own vendored React Flow bundle); this port instead
   * renders `MissionGraphLens` IN-PLACE — no navigation, the hash IS the
   * route. Renamed from `mission-redirect` (#1868 — the earlier packets'
   * placeholder name, back when this route only recognized the shape and
   * deferred rendering to the standalone page) now that it renders for
   * real. */
  /** `stepId` (#2189, step drill-in) -- the optional selected step within
   * this mission, read via `step=` with the SAME dual hash/search
   * precedence every other named param uses (`get()`, below) -- no second
   * precedence rule invented for this one param (a past bug had two params
   * obeying opposite rules; see `get()`'s own doc). `null` is "no step
   * selected", the pre-existing behavior: every `#mission=<id>` hash this
   * app already emits still parses to `stepId: null` and renders
   * identically to before this field existed. An open string, same
   * precedent as `dispatch.dispatchId`/`machine.machine` above -- step ids are
   * server-derived identifiers with no closed set to validate against
   * here; an unresolvable step degrades gracefully (the lens just never
   * finds a matching `GraphStep`), not validated at parse time. */
  | { kind: "mission"; missionId: string; stepId: string | null }
  /** A bare `#<date>` hash (or `?date=<date>`, its query-string form) —
   * `viewer.html`'s `targetDate()` fallback. Distinct from `fleet`: legacy's
   * `boot()` computes `live = date===todayUTC()`, which is false for any
   * OTHER date, forcing the playback fetch branch instead of the live
   * window — a genuinely different render, not just a different label on
   * the same one. See `route.ts`'s own module doc for the precedence this
   * sits at (lowest, below every `lens=`/`mission=`/`dispatch=` form).
   *
   * (#1801) `date` is `string | null` — `null` ONLY when a static build (`getSource().kind`)
   * forced this route (see below): a static demo build has no server-
   * assigned date the way `/play/<date>`'s injected meta does, and no daemon
   * to ask `/flow/<date>` for one either. Legacy's own flowSrc branch has the
   * identical gap — `let date=injectedDate||targetDate()` defaults to today,
   * then gets overwritten by `RAW[0].ts` ONLY once the file has actually
   * loaded — so the real date is knowable only after a
   * fetch this synchronous parser can't perform. `null` names that honestly;
   * a consumer that needs a display date derives one from the loaded records
   * via `lib/flow.ts::firstRecordDate`, the same derivation legacy performs,
   * once they exist (see `App.tsx`'s `displayRoute`). */
  | { kind: "playback"; date: string | null }
  | { kind: "unknown"; hash: string };

/** (Packet 5) Should the App-level live tail (`hooks/useLiveTail.ts` — SSE +
 * reconcile backstop feeding the FLEET-wide rolling window) be running for
 * this route? Mirrors legacy's `wantsPlayback` (
 * `injectedMode==="play" || !!flowSrc || !!cq`, where `cq` is a mission/
 * session catalog query) — `playback`/`session`/`mission` are all requests
 * for a SPECIFIC slice, not the rolling live window, so `boot()` never
 * started `startLiveTail` for any of them. `fleet`/`runs`/`machine`/
 * `console`/`unknown` are the live routes — every one of them renders the
 * SAME rolling `useFlowWindow` this app has no separate playback data
 * pipeline for yet (see `PlaybackLens`'s own module doc).
 *
 * `mission` and `dispatch` WERE excluded (the mission lens mounted its own
 * `useLiveTail`, so the app-level copy was gated off to avoid two mounts on
 * one cache slot); since 2026-09-03 the app-level tail is the only mount and
 * the header badge is the only liveness indicator — see the body. */
export function isLiveRoute(route: Route): boolean {
  // (#1801) A daemon-less build is NEVER live, on any lens. Legacy's gate is
  // GLOBAL — `wantsPlayback = injectedMode==="play" || !!flowSrc || !!cq`
  // — and `startLiveTail(date); startLivePoll();` runs only
  // under `if(mode==="live")`, so a static build never
  // opens an SSE stream or a presence poll no matter which lens is showing.
  //
  // This gate was keyed on route KIND alone, and `parseRoute` resolves `lens=`
  // BEFORE the static-build branch — so `#lens=runs` on the demo parsed to
  // `{kind:"runs"}` and every live consumer opened. Measured on the served
  // demo: an EventSource to `/flow/<today>/stream`, `/fleet/machines/live`
  // polled every 5s indefinitely, and the mode badge reading `◌ RECONNECTING`
  // — a page asserting there is something to reconnect TO, on a marketing
  // site with no daemon anywhere near it.
  if (getSource().kind === "static") return false;
  // (header owns liveness, operator 2026-09-03 — "no snowflakes") Every
  // daemon-backed route except playback is live: the masthead's `#modebadge`,
  // the app-level tail and the presence poll run on the mission and dispatch
  // pages exactly as on fleet/runs/machine/console. `mission` and `dispatch`
  // used to be excluded so a lens could mount its OWN tail and paint its OWN
  // pill; the header then went dark on those pages while the card said
  // "● live" — the inconsistency this removes. The mission lens reads the
  // same `flowTail` cache slot the app-level tail writes, so nothing is lost
  // by having one mount instead of two.
  return route.kind !== "playback";
}

/** (#2886 pass 4, do-it — fresh-reviewer finding 5+7) The `connected`/
 * `lastContactMs` evidence `App.tsx`'s `renderRoute` hands to `FleetLens`/
 * `SessionReplay` for the tok/s scope's STALL-vs-no-signal read — extracted
 * out of `renderRoute` (which lives in `App.tsx`, a module this file's own
 * test cannot import without dragging in `MissionGraphLens`'s `reactflow`
 * dependency) so the derivation itself is unit-testable on its own.
 *
 * `isLiveRoute(route)` — NOT merely `liveStatus === "live"` — is the load-
 * bearing check: a static/demo build's `useLiveTail` never runs at all
 * (`isLiveRoute` returns `false` for `getSource().kind === "static"`,
 * checked FIRST in that function), so `liveStatus` sits at its pessimistic
 * default, `"reconnecting"`, forever. That is not the same fact as a real
 * daemon connection dropping mid-session, and a static build must never
 * read as "no signal" — there is no signal to have lost. `connected` is
 * therefore `true` whenever this route was never live-tail-backed in the
 * first place (a static build, OR a `playback` route), and otherwise
 * follows the real status. `lastContactMs` follows the same fold: a stale
 * mount-time `Date.now()` from a ref that was never fed real contact events
 * must never feed the half-open check either. */
export function tokRateConnectionEvidence(
  route: Route,
  liveStatus: "live" | "reconnecting",
  lastContactMs: number | null,
): { connected: boolean; lastContactMs: number | null } {
  const routeIsLive = isLiveRoute(route);
  return {
    connected: !routeIsLive || liveStatus === "live",
    lastContactMs: routeIsLive ? lastContactMs : null,
  };
}

/** Should the event-log column (`components/EventLogColumn.tsx` — the
 * per-record stream + its search/filter/follow chrome and the `#detail`
 * selected-event panel) render for this route?
 *
 * QA CORRECTION (2026-08-09, this packet): the packet brief this function
 * was written against claimed the column "shows on fleet, console, and the
 * catalog/replay overlay; hidden on runs and machine" — that is WRONG,
 * verified two ways against the actual legacy source:
 *
 * 1. Reading `renderCrumb()`: `document.body.classList
 *    .toggle("runs-mode", inRuns||inConsole)` — CONSOLE sets `runs-mode`
 *    too, not just runs. `machine-mode` is its own separate toggle
 *    (line 2523). The CSS hides `.log`/`.split`/
 *    `.scrub` on BOTH `body.runs-mode` and `body.machine-mode`.
 * 2. A throwaway Playwright probe against the recorded corpus
 *    (`getComputedStyle('.log').display` per lens, via the harness's own
 *    `installCorpusRoutes`/`waitSettled`) measured it directly rather than
 *    trusting the read: `fleet` → `flex` (visible); `console` → `none`;
 *    `runs` → `none`; `machine` → `none`; back to `fleet` → `flex` again.
 *
 * So the real rule is the INVERSE of the brief for `console`: the column is
 * hidden on `runs`, `console`, AND `machine` (every `state.level` legacy
 * sets `runs-mode`/`machine-mode` for), and shown everywhere else — `fleet`,
 * a session drill-in (`state.level==="subsystem"`), a bare-date playback
 * (stays at the `fleet` level, per `targetDate()`'s boot path never
 * reassigning `state.level`). `unknown` has no legacy analog; defaults to
 * shown (the fleet-like default) rather than inventing a hide rule with no
 * source to verify it against.
 *
 * `mission` (#1868) WAS a NEW exclusion this packet added, with no legacy
 * analog to verify against (legacy's `#mission=<id>` was always a full
 * navigation away, past render — see `route.ts`'s own `mission` doc), for
 * as long as `MissionGraphLens` rendered its OWN second `EventLogColumn`
 * instance in-place, fed mission-scoped records — showing the App-level
 * column too would have put two event logs on one page, disagreeing about
 * scope.
 *
 * RETIRED (operator finding, post-#2107/#2108): once every OTHER route got
 * the events column as "a collapsible mainstay on all tabs," `mission`
 * being the one holdout with its own separate, collapsed-by-default events
 * chrome stopped being a deliberate design choice and became the one route
 * where the mainstay column — including the phone drawer's Events tab,
 * which has no route-specific escape hatch the way desktop's inline
 * `MissionGraphLens` panel did — silently rendered BLANK. `MissionGraphLens`
 * now reports its already-correctly-scoped events UPWARD (its `onEvents`
 * prop) instead of rendering them itself, so there is exactly ONE
 * `EventLogColumn` display surface for every route, mission included, same
 * as everywhere else. */
export function showsEventLog(_route: Route): boolean {
  // (#1066) `runs`/`console`/`machine` no longer hide it. Those three were
  // parity with `viewer.html`'s `runs-mode`/`machine-mode` — measured, and
  // correct while that viewer still served users. It was DELETED in #1865,
  // so the rule was matching a thing that no longer exists, against an
  // operator asking for the opposite: "the events panel being a collapsible
  // mainstay on all tabs." A pane the operator can collapse is strictly more
  // capable than one the route hides for them.
  //
  // `mission` no longer needs the #1868 exclusion — see this function's own
  // doc above. Every route shows the mainstay column now; a route-specific
  // `Route` argument stays in the signature (every call site passes one,
  // and a future genuinely-structural exclusion would need it again) even
  // though today's answer no longer depends on it.
  return true;
}

const DATE_RE = /^\d{4}-\d{2}-\d{2}$/;

function hashParams(): URLSearchParams {
  return new URLSearchParams((location.hash || "").replace(/^#/, ""));
}

/** A retired link must not silently open some other view. `session=`
 * (anywhere) and `uid=` on the machine lens land on the unknown-route page,
 * and the value they carried is withheld from it: a session id is internal,
 * and a uid is hardware identity. */
function retiredLink(lens: string, get: (name: string) => string): Route | null {
  if (get("session")) return { kind: "unknown", hash: "session=(retired, value withheld)" };
  if (lens === "machine" && get("uid")) return { kind: "unknown", hash: "lens=machine&uid=(retired, value withheld)" };
  return null;
}

/** The `lens=runs` route: kind, the drilled lab run, and the dimension filters. */
function parseRunsRoute(get: (name: string) => string, search: URLSearchParams, hash: URLSearchParams): Route {
  const rawKind = (get("kind") || "all").toLowerCase();
  const runsKind = (RUNS_KINDS as readonly string[]).includes(rawKind) ? (rawKind as RunsKind) : "all";
  // (#1974) `lab=<dir>` opens a lab run, named for the run kind it opens
  // (CLAUDE.md contract 8). The pre-5.0 `run=` spelling has no alias: it is an
  // ordinary unknown param, so an old link lands on the runs board.
  const lab = search.has("lab") ? search.get("lab") : hash.has("lab") ? hash.get("lab") : null;
  const filters = parseFilterSel((name) => {
    const own = search.getAll(name);
    return own.length ? own : hash.getAll(name);
  });
  const machine = filters.machine[0] ?? null;
  // `filters` rides only when it says more than the bare `machine` pin does.
  const beyondPin = FILTER_DIMS.some((d) => (d === "machine" ? filters.machine.length > 1 : filters[d].length > 0));
  return { kind: "runs", runsKind, lab: lab === null ? null : lab.trim(), machine, ...(beyondPin ? { filters } : {}) };
}

/** The `dispatch=<session>` route, `null` when the link names none. */
function parseDispatchRoute(get: (name: string) => string): Route | null {
  const dispatchId = get("dispatch");
  if (!dispatchId) return null;
  const stepId = get("dispatch.step"); // flow-action-guard:allow — a URL parameter, not an action
  // flow-action-guard:allow — a URL parameter, not an action
  return { kind: "dispatch", dispatchId, missionId: get("dispatch.mission") || null, ...(stepId ? { stepId } : {}) };
}

/** What a console deep link carried that was not honored, as short phrases:
 * a `panel=` that is not a panel, `opt.*` params the panel's table does not
 * accept, and any `panel`/`opt.*` key repeated within one source (`search` or
 * `hash`), whose value the parse then resolves to the last one given. */
function droppedFromConsoleLink(
  rawPanel: string,
  panelId: PanelId | "",
  rawOpts: Readonly<Record<string, string>>,
  sources: readonly URLSearchParams[],
): string[] {
  const out: string[] = [];
  if (rawPanel && !panelId) out.push(`panel=${rawPanel.slice(0, 40)} (not a panel)`);
  if (panelId) out.push(...describeDroppedOpts(panelId, rawOpts));
  for (const src of sources) {
    const repeated = new Set([...src.keys()].filter((k) => (k === "panel" || k.startsWith("opt.")) && src.getAll(k).length > 1));
    for (const k of repeated) out.push(`${k.slice(0, 40)} (given more than once)`);
  }
  return out;
}

/** The `lens=console` route: the panel, its `opt.*` selections, and what the
 * link carried that was not used. */
function parseConsoleRoute(get: (name: string) => string, search: URLSearchParams, hash: URLSearchParams): Route {
  const rawPanel = get("panel");
  const panelId: PanelId | "" = (PANEL_IDS as readonly string[]).includes(rawPanel) ? (rawPanel as PanelId) : "";
  // (#1911) `opt.<name>` — read from BOTH the hash and the query string,
  // same dual-source posture `get()` already gives every other param;
  // hash wins on a name present in both. Validated against `panelId`'s
  // OWN table (an id this build doesn't recognize has no table to
  // validate against, so it gets no opts at all — matching "an
  // unrecognized `panel` parses the same as absent").
  // (#1920) Hash first, then search fills only what the hash did not
  // set — so a non-empty SEARCH value wins, matching `get()` above
  // (`search.get(name) || hash.get(name)`) and therefore every other
  // NAMED param: `lens`, `panel`, `machine`, `mission`,
  // `dispatch`. The first draft appended hash last and let it overwrite
  // unconditionally, so `opt.kind=` and `panel=` on one page obeyed
  // opposite rules.
  //
  // Note this repo does have a deliberate hash-wins case, pinned by
  // "an in-hash date wins over a co-present ?date= query param" — but
  // that is the BARE `#<date>` form, a positional hash shape rather
  // than a named param, so it is a different rule for a different
  // thing, not a precedent for this one.
  const rawOpts: Record<string, string> = {};
  for (const [k, v] of hash.entries()) if (k.startsWith("opt.")) rawOpts[k.slice(4)] = v;
  for (const [k, v] of search.entries()) if (k.startsWith("opt.") && v !== "") rawOpts[k.slice(4)] = v;
  const opts: Readonly<Record<string, string>> = panelId ? sanitizeOptParams(panelId, rawOpts) : {};
  const dropped = droppedFromConsoleLink(rawPanel, panelId, rawOpts, [search, hash]);
  return { kind: "console", panelId, opts, ...(dropped.length ? { dropped } : {}) };
}

/** Parse the CURRENT `location.hash` into a [[Route]]. Pure function of
 * `location.hash` (and, matching the legacy grammar, `location.search` as a
 * fallback source for the same param names) — call it fresh on every
 * `hashchange`, never cache across navigations. */
export function parseRoute(): Route {
  const search = new URLSearchParams(location.search);
  const hash = hashParams();
  const get = (name: string): string =>
    (search.get(name) || hash.get(name) || "").trim();

  // (#1920) Lowercased the same way `kind` already is below — `lens` is a
  // closed-set param (`runs`/`lab`/`machine`/`console`/`fleet`) exactly
  // like `kind` is, and a hand-typed or autocapitalized `#lens=RUNS` used
  // to compare with strict `===` against every branch, never matching, and
  // falling all the way to `unknown`. `kind`'s own degrade-gracefully
  // behavior is the target this brings `lens` in line with, not a new
  // invention.
  const lens = get("lens").toLowerCase();

  const retired = retiredLink(lens, get);
  if (retired) return retired;

  // (#1920) `fleet` is the bare-root default (no hash at all falls
  // through to `{kind:"fleet"}` at the bottom of this function) but had no
  // EXPLICIT `lens=` form of its own — an operator typing or sharing
  // `#lens=fleet` (a wholly plausible guess: it's the one lens every other
  // `lens=` value sits beside, and the nav tab's own hash-write for the
  // fleet tab is `""`, not `"lens=fleet"`, so nothing in this app ever
  // MINTS that hash, but a person composing one by hand doesn't know
  // that) hit the `unknown` placeholder instead of the lens that was
  // already the default. Named explicitly here, same as every other real
  // lens above and below it, so the fleet lens is addressable by name, not
  // only by omission.
  if (lens === "fleet") {
    return { kind: "fleet" };
  }

  if (lens === "runs") return parseRunsRoute(get, search, hash);

  if (lens === "machine") {
    const machine = get("machine");
    return { kind: "machine", machine: machine ? machine : null };
  }

  if (lens === "console") return parseConsoleRoute(get, search, hash);

  const mission = get("mission");
  if (mission) {
    // (#2189) `step` -- SAME dual hash/search precedence as `get()` gives
    // every other named param (search wins over hash when both are
    // present). No bespoke precedence for this one param -- see the
    // `stepId` field's own doc on the `mission` Route variant.
    const step = get("step");
    return { kind: "mission", missionId: mission, stepId: step ? step : null };
  }

  const dispatch = parseDispatchRoute(get);
  if (dispatch) return dispatch;

  const raw = (location.hash || "").replace(/^#/, "");
  if (lens) {
    // A `lens=` value this build doesn't recognize (typo, a future lens the
    // legacy viewer grew after this port, etc.) — name it rather than
    // silently falling back to fleet, which would hide a broken bookmark.
    return { kind: "unknown", hash: raw };
  }

  // (#1801) `darkmux-flow-src` (the static demo's committed .jsonl) forces
  // playback UNCONDITIONALLY — checked here, above even an explicit bare
  // `#<date>` hash, because it mirrors legacy's own precedence exactly:
  // `wantsPlayback = injectedMode==="play" || !!flowSrc || !!cq`
  // forces the playback branch regardless of what `date`
  // holds, and the flowSrc RECORD-LOADING branch itself (3897-3906) reads
  // the committed file unconditionally too — a hash like `#2026-08-01` on a
  // static build has no daemon behind it to serve THAT day, so legacy
  // renders the one file it has and lets the file's own first record
  // relabel the date (`firstRecordDate`, `lib/flow.ts`), never treats the
  // hash as a request for a day that doesn't exist. Only `lens=`/`mission=`/
  // `dispatch=` (already checked above) can still preempt this — matching
  // this port's existing precedence order (see this file's own module doc);
  // legacy's stricter `cq` suppression of mission/session under flowSrc
  // (`(flowSrc||lq||mq||nq!=null) ? null : catalogQuery()`) is NOT ported —
  // narrower scope, named here rather than silently dropped.
  if (getSource().kind === "static") {
    return { kind: "playback", date: null };
  }

  if (!raw) {
    // (Packet 4) `?date=<date>` — the query-string form of the same
    // `targetDate()` fallback the bare hash below reads, checked here only
    // when the hash itself is empty (matching legacy's own precedence: an
    // in-hash date wins when both are present, since the hash check below
    // runs first when `raw` is non-empty).
    const qDate = search.get("date");
    if (qDate && DATE_RE.test(qDate)) {
      return { kind: "playback", date: qDate };
    }
    // (the flip) `GET /play/<date>` carries its date in an INJECTED META TAG,
    // not in the URL the client can read as a route: the server responds to
    // the path with `inject_mode_meta(html, "play", Some(date))`, and the
    // browser's `location` shows `/play/2026-08-07` with no hash and no query.
    // Legacy reads those metas at boot (`injectedMode`/`injectedDate`) — this port read only version/schema, so before the
    // flip it had no way to know and no reason to: `/play/:date` served
    // LEGACY, and `/next` was live-only by construction.
    //
    // That stops being true the moment `/play/:date` serves this app. Without
    // this branch the flip would render the LIVE fleet view at a playback URL
    // — today's numbers under yesterday's address, silently, which is the
    // exact failure class the whole #1800 P2 gate was about. Checked LAST so
    // an explicit hash or `?date=` still wins; a page served in live mode
    // injects no date at all and falls through unchanged.
    const injected = injectedPlaybackDate();
    if (injected) {
      return { kind: "playback", date: injected };
    }
    return { kind: "fleet" };
  }
  // (Packet 4) A bare `#<date>` hash — `targetDate()`'s convenience form
  // (type/bookmark a date directly). A garbage non-date, non-`lens=` hash
  // falls through to the final `fleet` below, matching legacy's own silent
  // fallback verbatim (targetDate() defaults to today for anything it can't
  // parse, which is the same live view as no hash at all) — only a
  // genuinely date-shaped hash gets its own route.
  if (DATE_RE.test(raw)) {
    return { kind: "playback", date: raw };
  }
  return { kind: "fleet" };
}

/** The hash of a run's detail view: its session id, and the mission whose
 *  run it is when it has one, since a session id alone names the run that
 *  opened last of every mission sharing it (#2125). The one way a link to a
 *  run is written. */
export function dispatchHash(sessionId: string, missionId: string | null, stepId?: string): string {
  const p = new URLSearchParams();
  p.set("dispatch", sessionId);
  // flow-action-guard:allow — a URL parameter, not an action
  if (missionId) p.set("dispatch.mission", missionId);
  // flow-action-guard:allow — a URL parameter, not an action
  if (stepId) p.set("dispatch.step", stepId);
  return p.toString();
}
