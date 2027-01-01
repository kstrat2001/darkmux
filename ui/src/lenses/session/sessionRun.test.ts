// `clk()` (`lib/format.ts`) reads the PROCESS timezone via
// `toLocaleTimeString`, with no override — the parity harness's own
// Playwright context pins `timezoneId: 'UTC'` (see `extract.spec.ts`), but
// this vitest suite has no such pin by default. The BYTE-PARITY test below
// compares directly against a golden captured under that UTC pin, so this
// one file forces the SAME timezone for the process — set before any
// `clk()` call happens (module import order doesn't matter here since
// `clk()` only runs at test-execution time, but this stays at the top for
// visibility). The OTHER describe block ("pure-logic unit coverage") is
// deliberately NOT written to depend on this — see its own tests, none of
// which assert a literal `clk()`-derived clock string (following this
// codebase's existing convention — see `timeline.test.ts`'s own doc for why
// a TZ-dependent literal is the wrong pattern for a non-golden unit test).
process.env.TZ = "UTC";

import { describe, it, expect } from "vitest";
import { readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";
import path from "node:path";
import { CLEAN_DETECTORS, runRegions } from "./sessionRun";
import { flowToRenderModel as shapeSession } from "../../lib/flow";
import { normAll, type RawRecord, norm } from "../../testing/records";
import { ACTION, recordsAsOf, type NormRecord } from "../../lib/ingest";
import { DEFAULT_POLICY, NO_PRESENCE } from "../../lib/lifecycle";
import { localMachineUid } from "../../lib/machineIdentity";

/** Fixture records through the app's boundary, then the session shaping. */
const flowToRenderModel = (records: readonly (RawRecord | NormRecord)[]) => shapeSession(normAll(records as readonly RawRecord[]));

const __dirname = path.dirname(fileURLToPath(import.meta.url));
// `ui/src/lenses/session/` -> repo root is four levels up.
const REPO_ROOT = path.resolve(__dirname, "../../../..");

function readCorpus(name: string): RawRecord[] {
  const raw = JSON.parse(readFileSync(path.join(REPO_ROOT, "tests/parity/corpus", name), "utf8")) as { records: RawRecord[] };
  return raw.records;
}

/** The `=== stage ===` section of a legacy golden, in the SAME normalized
 * form the parity harness's own extraction produces (trimmed lines, no
 * leading `=== stage ===` marker) — reused here as an independent
 * differential check that this module's derivation matches the REAL
 * recorded legacy output, not a hand-rolled approximation of the source. */
function stageSectionOf(goldenText: string): string[] {
  const lines = goldenText.split("\n");
  const start = lines.findIndex((l) => l.trim() === "=== stage ===");
  const rest = lines.slice(start + 1);
  const end = rest.findIndex((l) => l.trim().startsWith("==="));
  const stage = end === -1 ? rest : rest.slice(0, end);
  // Trailing blank lines are a golden-file artifact (the file ends with a
  // newline); drop them so the comparison is content-only.
  while (stage.length && stage[stage.length - 1] === "") stage.pop();
  return stage;
}

/** Flattens a `SessionRunView` into the SAME line sequence
 * `SessionReplay.tsx` renders (one `<div>`/text-run per element) — see that
 * component's own doc for the exact DOM shape this mirrors. */
function flattenView(view: ReturnType<typeof runRegions>): string[] {
  const lines: string[] = [];
  lines.push(`${view.header.pillLabel} ${view.header.role} (${view.header.sid} on ${view.header.machineName})`);
  lines.push(...view.briefLines.map((e) => e.text));
  // (#2863) Mirrors the page's three sections in reading order: MODEL (its
  // tiles, then the model card), SYSTEM, SIGNALS. The section headers are
  // CSS-generated, so they are not in the text. The model section is ABSENT
  // for a unit that did no model work (#1973), so iterate by scope rather
  // than over the flat `metrics` array.
  const tiles = (idx: number[]) => {
    for (const i of idx) {
      const m = view.metrics[i];
      if (m) lines.push(m.value + (m.unit ?? ""), m.label);
    }
  };
  tiles(view.metricScope.model);
  if (view.showModelCard) {
    lines.push(view.modelTrackLabel);
    // (#2863) Mirrors the card: with per-model structure, each row is its
    // name, its size and its tag; otherwise the text lines.
    if (view.modelEntries) {
      for (const m of view.modelEntries) {
        lines.push(m.name, m.gb != null ? `${m.gb} GB` : "?");
        if (m.ran != null) lines.push(m.ran ? "ran this run" : "also loaded");
      }
    } else {
      lines.push(...view.modelTrackLines);
    }
  }
  tiles(view.metricScope.system);
  // (#1973) Mirrors the SIGNALS block's DOM: either the clean pair or, per
  // group, a head line and one line per signal. Note this mirror is NOT
  // enforced against the component (#1978) — the rendered assertions live in
  // `SessionReplay.test.tsx`. What this pins is the DERIVATION.
  if (view.signalGroups.length === 0) {
    // (#2863) The shared chip renders its label upper-cased, as it does
    // COMPLETE; the detector cells read from the one list the card uses.
    // (#2887 N2/F1) `repetition`'s cell text varies with `repetitionOff`/
    // `repetitionRecorded` the same way `SessionReplay.tsx`'s own render
    // does — kept in sync here so THIS golden-compared mirror can catch a
    // wording drift too, not just `SessionReplay.test.tsx`'s DOM assertions.
    lines.push(
      "CLEAN",
      "no detector flagged this run",
      ...CLEAN_DETECTORS.map((d) => {
        if (d !== "repetition") return d;
        if (view.repetitionOff) return `${d} (off)`;
        if (!view.repetitionRecorded) return `${d} (not recorded)`;
        return d;
      }),
    );
  } else {
    for (const g of view.signalGroups) {
      lines.push(`${g.severity === "warn" ? "⚠" : "✓"}${g.kind}${g.count > 1 ? `×${g.count}` : ""}`);
      for (const sig of g.signals) {
        lines.push(`${sig.offsetLabel}${sig.detail}${sig.fix ? `fix: ${sig.fix}` : ""}`);
      }
    }
  }
  return lines;
}

describe("runRegions — byte parity against the real recorded legacy golden", () => {
  it("matches goldens/session-task-list.txt's #stage section for the real flow-dispatch-task-list.json corpus", () => {
    const records = readCorpus("flow-dispatch-task-list.json");
    const data = flowToRenderModel(records);
    // Viewed as the browser parity run views it: from MacBook-Pro, the machine
    // the corpus ran on, with the viewer's uid derived as `App.tsx` derives it.
    // The golden is shared with that run, so both must see the same viewer.
    const viewerUid = localMachineUid(data, new Map(), "MacBook-Pro", null);
    const view = runRegions(data, "task-list", undefined, true, null, null, NO_PRESENCE, DEFAULT_POLICY, viewerUid);

    const golden = readFileSync(path.join(REPO_ROOT, "tests/parity/goldens/session-task-list.txt"), "utf8");
    const expected = stageSectionOf(golden);

    expect(flattenView(view)).toEqual(expected);
  });
});

describe("runRegions — pure-logic unit coverage beyond the one recorded corpus", () => {
  const BASE_TS = "2026-01-01T00:00:00Z";

  it("a clean, completed local dispatch: 'complete' pill, full brief, real metrics", () => {
    const data: RawRecord[] = [
      {
        ts: BASE_TS,
        session_id: "s1",
        action: "dispatch.start",
        handle: "darkmux/coder",
        model: "darkmux:qwen3-coder",
        payload: { image: "darkmux-runtime:latest", workspace: "/tmp/wt", prompt_chars: 500 },
      },
      {
        ts: "2026-01-01T00:05:00Z",
        session_id: "s1",
        action: "dispatch.turn",
        payload: { turn_seq: 3 },
      },
      {
        ts: "2026-01-01T00:05:30Z",
        session_id: "s1",
        category: "telemetry",
        source: "tokens",
        payload: { prompt_tokens: 1000, completion_tokens: 200 },
      },
      {
        ts: "2026-01-01T00:10:00Z",
        session_id: "s1",
        action: "dispatch.complete",
        payload: { prompt_tokens: 1000, completion_tokens: 200 },
      },
    ];
    const view = runRegions(flowToRenderModel(data), "s1");
    expect(view.header.pillLabel).toBe("COMPLETE");
    expect(view.header.status).toBe("complete");
    expect(view.header.role).toBe("CODER");
    expect(view.briefLines.map((e) => e.text)).toContain("route");
    // The records name no machine, so the route claims none (it used to say "this machine").
    expect(view.briefLines.map((e) => e.text)).toContain("LMStudio · local");
    expect(view.briefLines.map((e) => e.text)).not.toContain("runtime");
    expect(view.briefLines.map((e) => e.text)).toContain("image");
    expect(view.briefLines.map((e) => e.text)).toContain("darkmux-runtime:latest");
    expect(view.briefLines.map((e) => e.text)).toContain("model");
    expect(view.briefLines.map((e) => e.text)).toContain("darkmux:qwen3-coder");
    expect(view.briefLines.map((e) => e.text)).toContain("workspace");
    expect(view.briefLines.map((e) => e.text)).toContain("/tmp/wt");
    expect(view.briefLines.map((e) => e.text)).toContain("prompt");
    expect(view.briefLines.map((e) => e.text)).toContain("500 chars");
    expect(view.metrics.find((m) => m.label === "TURNS")?.value).toBe("3");
    // `fmtC` — the COMPACT formatter (`lib/format.ts`), same as legacy's own
    // `fmtC(tokIn)` on the metric tile (NOT `fmtN`'s comma-grouped form).
    expect(view.metrics.find((m) => m.label === "TOKENS IN")?.value).toBe("1.00k");
    expect(view.metrics.find((m) => m.label === "TOKENS OUT")?.value).toBe("200");
    expect(view.metrics.find((m) => m.label === "ACTIVE TIME")?.value).toBe("10:00");
  });

  // (#2877) Live token-rate scope. `nowOverride` freezes the clock so
  // `done`'s liveness math is a fixed parameter, not whatever `Date.now()`
  // happens to be when the suite runs.
  it("a run still in progress with two heartbeats gets a live scope reading, no TOK/S metric tile", () => {
    const beat1Ms = Date.parse("2026-01-01T00:00:01Z");
    const beat2Ms = Date.parse("2026-01-01T00:00:03Z");
    const data: RawRecord[] = [
      { ts: BASE_TS, session_id: "s1", action: "dispatch.start", handle: "coder" },
      { ts: "2026-01-01T00:00:01Z", session_id: "s1", action: "dispatch.turn.heartbeat", payload: { sampled_at_ms: beat1Ms, generated_chars: 40 } },
      { ts: "2026-01-01T00:00:03Z", session_id: "s1", action: "dispatch.turn.heartbeat", payload: { sampled_at_ms: beat2Ms, generated_chars: 120 } },
    ];
    const view = runRegions(flowToRenderModel(data), "s1", beat2Ms);
    expect(view.liveTokScope).not.toBeNull();
    // 80 chars / 2000ms = 40 chars/sec, DEFAULT_CHARS_PER_TOKEN (4) → 10 tok/s.
    expect(view.liveTokScope!.tokensPerSec).toBeCloseTo(10, 5);
    expect(view.liveTokScope!.stalled).toBe(false);
    // The finished-run tile must NOT also be present while still running.
    expect(view.metrics.find((m) => m.label === "TOK/S")).toBeUndefined();
  });

  // (#2928) The live overlay drives the run page's scope, and only its scope.
  it("the live overlay drives the scope's rate between durable heartbeats, and nothing else", async () => {
    const { LiveStore } = await import("../../lib/liveChannel");
    const beat1Ms = Date.parse("2026-01-01T00:00:01Z");
    const beat2Ms = Date.parse("2026-01-01T00:00:03Z");
    const data: RawRecord[] = [
      { ts: BASE_TS, session_id: "s1", action: "dispatch.start", handle: "coder" },
      { ts: "2026-01-01T00:00:01Z", session_id: "s1", action: "dispatch.turn.heartbeat", payload: { sampled_at_ms: beat1Ms, generated_chars: 40 } },
      { ts: "2026-01-01T00:00:03Z", session_id: "s1", action: "dispatch.turn.heartbeat", payload: { sampled_at_ms: beat2Ms, generated_chars: 120 } },
    ];
    const store = new LiveStore();
    const sample = (at: number, gen: number) =>
      JSON.stringify({ v: 1, kind: "model", session_id: "s1", at_ms: at, cadence_ms: 250, fields: { sampled_at_ms: at, generated_chars: gen } });
    store.ingest(sample(beat2Ms + 250, 220), beat2Ms + 250);
    store.ingest(sample(beat2Ms + 500, 420), beat2Ms + 500);
    const now = beat2Ms + 500;
    const durableView = runRegions(flowToRenderModel(data), "s1", now);
    const liveView = runRegions(flowToRenderModel(data), "s1", now, true, null, store.snapshot());
    // 200 chars / 250 ms at 4 chars/token = 200 tok/s, where the durable pair reads 10.
    expect(durableView.liveTokScope!.tokensPerSec).toBeCloseTo(10, 5);
    expect(liveView.liveTokScope!.tokensPerSec).toBeCloseTo(200, 5);
    // Turns, tokens and the event rows never see a live sample.
    expect(liveView.metrics).toEqual(durableView.metrics);
  });

  // (#2950) The live channel carries no rests, so why a run rests is read
  // from the durable `dispatch.rest` record, live and in playback alike.
  it("a resting run's scope carries the rest record's own reason, with or without the live overlay", async () => {
    const { LiveStore } = await import("../../lib/liveChannel");
    const beat1Ms = Date.parse("2026-01-01T00:00:01Z");
    const beat2Ms = Date.parse("2026-01-01T00:00:03Z");
    const data: RawRecord[] = [
      { ts: BASE_TS, session_id: "s1", action: "dispatch.start", handle: "coder" },
      { ts: "2026-01-01T00:00:01Z", session_id: "s1", action: "dispatch.turn.heartbeat", payload: { sampled_at_ms: beat1Ms, generated_chars: 40 } },
      { ts: "2026-01-01T00:00:03Z", session_id: "s1", action: "dispatch.turn.heartbeat", payload: { sampled_at_ms: beat2Ms, generated_chars: 120 } },
      { ts: "2026-01-01T00:00:04Z", session_id: "s1", action: "dispatch.rest", payload: { ms: 10_000, reason: "thermal-duty-cycle", state: "fair", turn: 1 } },
    ];
    const store = new LiveStore();
    store.ingest(JSON.stringify({ v: 1, kind: "model", session_id: "s1", at_ms: beat2Ms + 250, cadence_ms: 250, fields: { sampled_at_ms: beat2Ms + 250, generated_chars: 220 } }), beat2Ms + 250);
    const now = Date.parse("2026-01-01T00:00:06Z");
    for (const view of [runRegions(flowToRenderModel(data), "s1", now), runRegions(flowToRenderModel(data), "s1", now, true, null, store.snapshot())]) {
      expect(view.liveTokScope).toMatchObject({ state: "rest", restSecondsLeft: 8, restReason: "thermal pacing · fair" });
    }
    // Once the rest has elapsed, no reading keeps its reason.
    expect(runRegions(flowToRenderModel(data), "s1", Date.parse("2026-01-01T00:00:20Z")).liveTokScope?.restReason).toBeUndefined();
  });

  // (#3210) The engine's prefill progress reaches the run page's scope.
  it("(#3210) a run reading its prompt carries the engine's prefill progress to the scope", () => {
    const opener = Date.parse("2026-01-01T00:00:01Z");
    const beat = (sec: number, extra: Record<string, unknown>): RawRecord => ({
      ts: `2026-01-01T00:00:${String(sec).padStart(2, "0")}Z`,
      session_id: "s1",
      action: "dispatch.turn.heartbeat",
      payload: { turn_seq: 1, sampled_at_ms: Date.parse(`2026-01-01T00:00:${String(sec).padStart(2, "0")}Z`), generated_chars: 0, cumulative_chars: 0, ...extra },
    });
    const data: RawRecord[] = [
      { ts: BASE_TS, session_id: "s1", action: "dispatch.start", handle: "coder" },
      beat(1, { prompt_chars: 9_000 }),
      beat(9, { prompt_processed: 512, prompt_total: 2_516 }),
    ];
    const view = runRegions(flowToRenderModel(data), "s1", opener + 9_000);
    expect(view.liveTokScope).toMatchObject({ state: "prompt", promptProgress: { processed: 512, total: 2_516, percent: 20 } });
  });

  it("a run with heartbeats but a long gap since the last one reads as stalled", () => {
    const beat1Ms = Date.parse("2026-01-01T00:00:01Z");
    const beat2Ms = Date.parse("2026-01-01T00:00:03Z");
    const data: RawRecord[] = [
      { ts: BASE_TS, session_id: "s1", action: "dispatch.start", handle: "coder" },
      { ts: "2026-01-01T00:00:01Z", session_id: "s1", action: "dispatch.turn.heartbeat", payload: { sampled_at_ms: beat1Ms, generated_chars: 40 } },
      { ts: "2026-01-01T00:00:03Z", session_id: "s1", action: "dispatch.turn.heartbeat", payload: { sampled_at_ms: beat2Ms, generated_chars: 120 } },
    ];
    // 60s after the last heartbeat, well past STALL_AFTER_MS (30s).
    const view = runRegions(flowToRenderModel(data), "s1", beat2Ms + 60_000);
    expect(view.liveTokScope).not.toBeNull();
    expect(view.liveTokScope!.stalled).toBe(true);
  });

  // (#2890) The finished average lives in the MODEL hero scope's center now,
  // not in a TOK/S tile; the labeling rules are unchanged.
  it("a FINISHED run gets its average rate (output tokens / wall clock) and no live scope", () => {
    const data: RawRecord[] = [
      { ts: BASE_TS, session_id: "s1", action: "dispatch.start", handle: "coder" },
      {
        ts: "2026-01-01T00:00:10Z",
        session_id: "s1",
        category: "telemetry",
        source: "tokens",
        payload: { prompt_tokens: 100, completion_tokens: 200 },
      },
      { ts: "2026-01-01T00:00:10Z", session_id: "s1", action: "dispatch.complete", payload: { prompt_tokens: 100, completion_tokens: 200 } },
    ];
    const view = runRegions(flowToRenderModel(data), "s1");
    expect(view.liveTokScope).toBeNull();
    // No `generation_ms` (a pre-1.53 runtime): 200 completion tokens over a
    // 10s wall clock = 20 tok/s, and the tile says which average it is.
    expect(view.metrics.find((m) => m.label === "TOK/S")).toBeUndefined();
    expect(view.finishedTokRate).toEqual({ average: "20", sub: "avg · wall clock" });
  });

  it("a FINISHED run's TOK/S averages over GENERATION time when turns carry generation_ms, labeled avg", () => {
    const data: RawRecord[] = [
      { ts: BASE_TS, session_id: "s1", action: "dispatch.start", handle: "coder" },
      { ts: "2026-01-01T00:00:04Z", session_id: "s1", action: "dispatch.turn", payload: { turn_seq: 1, generation_ms: 2_500 } },
      {
        ts: "2026-01-01T00:00:04Z",
        session_id: "s1",
        category: "telemetry",
        source: "tokens",
        action: "telemetry.tokens",
        payload: { turn_seq: 1, prompt_tokens: 100, completion_tokens: 200 },
      },
      { ts: "2026-01-01T00:00:10Z", session_id: "s1", action: "dispatch.complete", payload: { prompt_tokens: 100, completion_tokens: 200 } },
    ];
    const view = runRegions(flowToRenderModel(data), "s1");
    // 200 tokens over 2.5s of generation = 80, not 200 over the 10s wall clock.
    // The ordinary average needs no sub line: the center's unit already says "avg tok/s".
    expect(view.finishedTokRate).toEqual({ average: "80", sub: null });
  });

  // (#2886) A checkpointed turn is excluded from the finished-run average,
  // and the tile says how many of the paired turns were billed.
  it("a FINISHED run's TOK/S excludes a checkpointed turn and labels 'avg · N of M turns'", () => {
    const data: RawRecord[] = [
      { ts: BASE_TS, session_id: "s1", action: "dispatch.start", handle: "coder" },
      // Turn 1: ordinary, billed. 20 tokens / 0.2s = 100 tok/s.
      { ts: "2026-01-01T00:00:00.200Z", session_id: "s1", action: "dispatch.turn", payload: { turn_seq: 1, generation_ms: 200 } },
      { ts: "2026-01-01T00:00:00.200Z", session_id: "s1", action: "telemetry.tokens", payload: { turn_seq: 1, completion_tokens: 20 } },
      // Turn 2: checkpointed. Huge generation_ms, tiny billed tokens — must
      // not drag the average down.
      { ts: "2026-01-01T00:00:04Z", session_id: "s1", action: "dispatch.turn", payload: { turn_seq: 2, generation_ms: 220_000 } },
      { ts: "2026-01-01T00:00:04Z", session_id: "s1", action: "telemetry.tokens", payload: { turn_seq: 2, completion_tokens: 91 } },
      { ts: "2026-01-01T00:00:04Z", session_id: "s1", action: "dispatch.checkpoint", payload: { turn_seq: 2, checkpoint: 1, verdict: "conclude" } },
      { ts: "2026-01-01T00:00:10Z", session_id: "s1", action: "dispatch.complete", payload: { prompt_tokens: 100, completion_tokens: 111 } },
    ];
    const view = runRegions(flowToRenderModel(data), "s1");
    expect(view.finishedTokRate).toEqual({ average: "100", sub: "avg · 1 of 2 turns" });
  });

  it("a FINISHED run's TOK/S shows '—' (not a wrong number) when EVERY paired turn is checkpointed", () => {
    const data: RawRecord[] = [
      { ts: BASE_TS, session_id: "s1", action: "dispatch.start", handle: "coder" },
      { ts: "2026-01-01T00:00:04Z", session_id: "s1", action: "dispatch.turn", payload: { turn_seq: 1, generation_ms: 220_000 } },
      { ts: "2026-01-01T00:00:04Z", session_id: "s1", action: "telemetry.tokens", payload: { turn_seq: 1, completion_tokens: 91 } },
      { ts: "2026-01-01T00:00:04Z", session_id: "s1", action: "dispatch.checkpoint", payload: { turn_seq: 1, checkpoint: 1, verdict: "conclude" } },
      { ts: "2026-01-01T00:00:10Z", session_id: "s1", action: "dispatch.complete", payload: { prompt_tokens: 100, completion_tokens: 91 } },
    ];
    const view = runRegions(flowToRenderModel(data), "s1");
    expect(view.finishedTokRate?.average).toBe("—");
  });

  // (#2885) A short turn's own first heartbeat carries the previous turn's
  // measured rate rather than reading "no reading yet".
  it("a live run's scope carries the last measured rate into a new turn's lone first heartbeat", () => {
    const beat1Ms = Date.parse("2026-01-01T00:00:00Z");
    const beat2Ms = Date.parse("2026-01-01T00:00:02Z");
    const beat3Ms = Date.parse("2026-01-01T00:00:04Z");
    const beat4Ms = Date.parse("2026-01-01T00:00:22Z");
    const data: RawRecord[] = [
      { ts: BASE_TS, session_id: "s1", action: "dispatch.start", handle: "coder" },
      // Turn 1 opens at 0 (every turn does — #2886 pass 4 finding 2), then
      // two real-progress intervals (400 chars/s each) before turn 2's lone
      // first heartbeat. The carry must read the SECOND interval, not the
      // 0-opening one.
      { ts: "2026-01-01T00:00:00Z", session_id: "s1", action: "dispatch.turn.heartbeat", payload: { sampled_at_ms: beat1Ms, generated_chars: 0, turn_seq: 1 } },
      { ts: "2026-01-01T00:00:02Z", session_id: "s1", action: "dispatch.turn.heartbeat", payload: { sampled_at_ms: beat2Ms, generated_chars: 800, turn_seq: 1 } },
      { ts: "2026-01-01T00:00:04Z", session_id: "s1", action: "dispatch.turn.heartbeat", payload: { sampled_at_ms: beat3Ms, generated_chars: 1_600, turn_seq: 1 } },
      { ts: "2026-01-01T00:00:22Z", session_id: "s1", action: "dispatch.turn.heartbeat", payload: { sampled_at_ms: beat4Ms, generated_chars: 50, turn_seq: 2 } },
    ];
    const view = runRegions(flowToRenderModel(data), "s1", beat4Ms);
    expect(view.liveTokScope).not.toBeNull();
    // Turn 1: 800 chars / 2s = 400 chars/s -> 100 tok/s at the default.
    expect(view.liveTokScope!.tokensPerSec).toBeCloseTo(100, 5);
    expect(view.liveTokScope!.carried).toBe(true);
  });

  // (#2886 pass 3, "STALL while disconnected") A page that has lost its own
  // connection to the daemon must not claim the run stalled from the same
  // silence a healthy connection just hasn't reported yet.
  it("reads no live state (not stalled) when disconnected, even past STALL_AFTER_MS", () => {
    const beat1Ms = Date.parse("2026-01-01T00:00:01Z");
    const beat2Ms = Date.parse("2026-01-01T00:00:03Z");
    const data: RawRecord[] = [
      { ts: BASE_TS, session_id: "s1", action: "dispatch.start", handle: "coder" },
      { ts: "2026-01-01T00:00:01Z", session_id: "s1", action: "dispatch.turn.heartbeat", payload: { sampled_at_ms: beat1Ms, generated_chars: 40 } },
      { ts: "2026-01-01T00:00:03Z", session_id: "s1", action: "dispatch.turn.heartbeat", payload: { sampled_at_ms: beat2Ms, generated_chars: 120 } },
    ];
    const nowMs = beat2Ms + 60_000; // well past STALL_AFTER_MS (30s)
    // Connected (the default): reads stalled, as before.
    const connectedView = runRegions(flowToRenderModel(data), "s1", nowMs, true);
    expect(connectedView.liveTokScope!.stalled).toBe(true);
    expect(connectedView.liveTokScope!.state).toBe("stalled");
    // Disconnected: the SAME records and clock must not read stalled.
    const disconnectedView = runRegions(flowToRenderModel(data), "s1", nowMs, false);
    expect(disconnectedView.liveTokScope!.stalled).toBe(false);
    expect(disconnectedView.liveTokScope!.state).toBeNull();
    // (#2886 pass 4, finding 7) This IS the connection-downgrade case, so
    // it must read noSignal — distinct from the "genuinely no live
    // execution" case covered below.
    expect(disconnectedView.liveTokScope!.noSignal).toBe(true);
    expect(connectedView.liveTokScope!.noSignal).toBe(false);
  });

  // (#2886 pass 4, do-it — fresh-reviewer finding 5, "half-open connection
  // race") Same fixture as above — connected=true, but the last confirmed
  // daemon contact predates the deadline (last heartbeat + STALL_AFTER_MS,
  // 3,000 + 30,000 = 33,000ms).
  it("downgrades a stall to no-signal via the half-open check even while connected=true", () => {
    const beat1Ms = Date.parse("2026-01-01T00:00:01Z");
    const beat2Ms = Date.parse("2026-01-01T00:00:03Z");
    const data: RawRecord[] = [
      { ts: BASE_TS, session_id: "s1", action: "dispatch.start", handle: "coder" },
      { ts: "2026-01-01T00:00:01Z", session_id: "s1", action: "dispatch.turn.heartbeat", payload: { sampled_at_ms: beat1Ms, generated_chars: 40 } },
      { ts: "2026-01-01T00:00:03Z", session_id: "s1", action: "dispatch.turn.heartbeat", payload: { sampled_at_ms: beat2Ms, generated_chars: 120 } },
    ];
    const nowMs = beat2Ms + 60_000;
    // Contact confirmed BEFORE the 33,000ms-from-epoch deadline.
    const staleContact = runRegions(flowToRenderModel(data), "s1", nowMs, true, beat2Ms + 29_999);
    expect(staleContact.liveTokScope!.stalled).toBe(false);
    expect(staleContact.liveTokScope!.state).toBeNull();
    expect(staleContact.liveTokScope!.noSignal).toBe(true);
    // Contact confirmed AFTER the deadline — a genuine, trustworthy stall.
    const freshContact = runRegions(flowToRenderModel(data), "s1", nowMs, true, beat2Ms + 30_001);
    expect(freshContact.liveTokScope!.stalled).toBe(true);
    expect(freshContact.liveTokScope!.state).toBe("stalled");
    expect(freshContact.liveTokScope!.noSignal).toBe(false);
  });

  it("never reads noSignal for a genuinely idle run (no live execution) even though state is also null", () => {
    // A mission's own run-grain session never generates — it opens on
    // `run.start`, so `liveExecutions` excludes it:
    // there is model work (this session DID start), but no live EXECUTION
    // to derive a state from. `state` reads null the same as the
    // disconnected case above, for a wholly unrelated reason — and even
    // while `connected` is explicitly `false` here, `noSignal` must stay
    // `false`, since nothing about THIS null came from a connection problem.
    const data: RawRecord[] = [{ ts: BASE_TS, session_id: "s1", action: "run.start", handle: "coder" }];
    const view = runRegions(flowToRenderModel(data), "s1", Date.parse(BASE_TS) + 1_000, false);
    expect(view.liveTokScope).not.toBeNull();
    expect(view.liveTokScope!.state).toBeNull();
    expect(view.liveTokScope!.noSignal).toBe(false);
  });

  it("an errored (non-killed) dispatch names the exit code and reads red", () => {
    const data: RawRecord[] = [
      { ts: BASE_TS, session_id: "s1", action: "dispatch.start", handle: "coder" },
      { ts: "2026-01-01T00:01:00Z", session_id: "s1", action: "dispatch.error", payload: { exit_code: 1 } },
    ];
    const view = runRegions(flowToRenderModel(data), "s1");
    expect(view.header.pillLabel).toBe("ERROR");
    expect(view.header.status).toBe("error");
    // (#2860) The figure alone in `value`, the outcome on the `sub` line: the
    // tile value is `nowrap` because it is contracted to be one short figure
    // (`styles.css`, `.session-run .mv`), and "3:38 · errored (exit 1)" ran
    // straight through the COMPACTIONS tile beside it on a phone.
    const wall = view.metrics.find((m) => m.label === "ACTIVE TIME");
    expect(wall?.value).toBe("1:00");
    expect(wall?.sub).toBe("errored (exit 1)");
  });

  // Why: #3772. Exit 137 is any SIGKILL (a time limit, a memory limit, an outside `kill -9`), and a killed sandbox
  // on the host can read -1: only the record's own cause says which.
  it.each([
    [{ exit_code: 137, killed_by: "inactivity_timeout" }, "killed (timeout)"],
    [{ exit_code: -1, killed_by: "inactivity_timeout" }, "killed (timeout)"],
    [{ exit_code: 137, killed_by: "memory_limit" }, "killed (memory limit)"],
    [{ exit_code: 137, killed_by: "runtime_memory_limit" }, "killed (memory limit, the runtime's own)"],
    [{ exit_code: 137 }, "killed (exit 137)"],
    [{ exit_code: 137, killed_by: "a_later_cause" }, "killed (exit 137)"],
    [{ exit_code: 139 }, "errored (exit 139)"],
  ])("a killed dispatch reads ERROR on the pill, and the tile says what its record says ended it: %j", (payload, says) => {
    const data: RawRecord[] = [
      { ts: BASE_TS, session_id: "s1", action: "dispatch.start", handle: "coder" },
      { ts: "2026-01-01T00:01:00Z", session_id: "s1", action: "dispatch.error", payload },
    ];
    const view = runRegions(flowToRenderModel(data), "s1");
    expect(view.header.pillLabel).toBe("ERROR");
    const wall = view.metrics.find((m) => m.label === "ACTIVE TIME");
    expect(wall?.value).toBe("1:00");
    expect(wall?.sub).toBe(says);
  });

  // ── (#2011) the wall clock reads the RECORD, not a subtraction ──────
  //
  // `dispatch complete` carries `wall_ms` — the runtime's own measure of the
  // execution, taken between the start and terminal record writes. The view
  // recomputed its own from two timestamps instead, which is the same
  // payload-present-and-unused shape as #1960/#1973/#2007. The fixtures below
  // make the two disagree by hours, so a test cannot pass on both.

  it("(#2011) takes WALL CLOCK from the terminal record's own wall_ms, not from a timestamp subtraction", () => {
    const data: RawRecord[] = [
      { ts: BASE_TS, session_id: "s1", action: "dispatch.start", handle: "coder" },
      // Two hours apart on the clock; the runtime measured 10:15.92 of work.
      // A subtraction says "120:00" — a plausible, wrong, unfalsifiable number.
      { ts: "2026-01-01T02:00:00Z", session_id: "s1", action: "dispatch.complete", payload: { wall_ms: 615920 } },
    ];
    const view = runRegions(flowToRenderModel(data), "s1");
    expect(view.metrics.find((m) => m.label === "ACTIVE TIME")?.value).toBe("10:15");
    // The brief's timing line reports the SAME duration. Two derivations of
    // one quantity on one page is how they drift apart.
    expect(view.briefLines.map((e) => e.text).some((t) => t.includes("(10:15)"))).toBe(true);
  });

  it("(#2011) falls back to the timestamps when the terminal record carries no wall_ms", () => {
    // A `session.end` close-edge (`presence_reconciler.rs`'s abandoned-run
    // bracket) has NO payload at all, and older `dispatch complete` records
    // predate the field. The subtraction is still the best available answer
    // there — this is the inverted case, and it must keep working.
    const data: RawRecord[] = [
      { ts: BASE_TS, session_id: "s1", action: "dispatch.start", handle: "coder" },
      { ts: "2026-01-01T00:02:00Z", session_id: "s1", action: "session.end" },
    ];
    const view = runRegions(flowToRenderModel(data), "s1");
    expect(view.metrics.find((m) => m.label === "ACTIVE TIME")?.value).toBe("2:00");
  });

  // (#2863 review, finding 1) `wall_ms` INCLUDES rest time
  // (`dispatch_internal.rs`'s own comment: "wall stays wall"), so a tile
  // reading "model time" over that figure overstates how long the model
  // actually worked. Measured on `darkmux-coding-refresh-rotation-1790125784225`:
  // wall_ms 243705 ("4:03"), rest_ms 90000 ("1:30"), turn headers summing to
  // ~127s of real model time — none of which this tile can show honestly, so
  // it names itself for what it actually is (run time) and surfaces the rest
  // separately rather than inventing a model-only figure.
  //
  // (#2863 review round 2, finding 4) The sub line said "thermal rest" for
  // ALL of `rest_ms` — but `rest_ms` sums EVERY inter-turn rest (routine
  // `turn_delay` cool-downs and battery/operator pauses included, not
  // thermal-only; `dispatch_internal.rs`'s own doc on the `rest_ms` field).
  // Only `paced_rest_ms` is the non-routine share, and even that is not
  // thermal-only (a battery pause's `reason` is also `!= "turn_delay"`).
  // So the base line names no cause ("incl. N rest") and only a non-zero
  // `paced_rest_ms` gets its own, honestly-named clause ("N paced").
  it("(rest-reason cards) WALL CLOCK sub no longer mentions rest — cards carry that now", () => {
    const rest = (sec: number) => ({
      ts: `2026-01-01T00:0${Math.floor(sec / 60)}:${String(sec % 60).padStart(2, "0")}Z`,
      session_id: "s1",
      action: "dispatch.rest",
      payload: { ms: 15000, reason: "thermal-duty-cycle", state: "fair" },
    });
    const data: RawRecord[] = [
      { ts: BASE_TS, session_id: "s1", action: "dispatch.start", handle: "coder" },
      // A pacing CHANGE record (delay_ms, no ms) is not a rest and must not count.
      { ts: "2026-01-01T00:00:05Z", session_id: "s1", action: "dispatch.rest", payload: { delay_ms: 15000, reason: "thermal-duty-cycle", state: "fair", pause: false } },
      ...[10, 30, 50, 70, 90, 110].map(rest),
      {
        ts: "2026-01-01T00:04:03.705Z",
        session_id: "s1",
        action: "dispatch.complete",
        payload: { wall_ms: 243705, rest_ms: 90000, rests: 6, paced_rest_ms: 90000 },
      },
    ] as RawRecord[];
    const view = runRegions(flowToRenderModel(data), "s1");
    // (#2890) The run time is the MODEL section's ACTIVE TIME cell now, and
    // the thermal rest it includes rides under it instead of a SYSTEM tile.
    const wall = view.metrics.find((m) => m.label === "ACTIVE TIME");
    // wall 4:03 minus rest_ms 1:30.
    expect(wall?.value).toBe("2:33");
    expect(wall?.sub).toBe("1:30 thermal rest");
    expect(view.metrics.find((m) => m.label === "THERMAL REST")).toBeUndefined();
  });

  it("(rest-reason cards) mixed rest causes each get their own card", () => {
    const data: RawRecord[] = [
      { ts: BASE_TS, session_id: "s1", action: "dispatch.start", handle: "coder" },
      { ts: "2026-01-01T00:00:10Z", session_id: "s1", action: "dispatch.rest", payload: { ms: 30000, reason: "turn_delay" } },
      { ts: "2026-01-01T00:00:50Z", session_id: "s1", action: "dispatch.rest", payload: { ms: 60000, reason: "thermal-duty-cycle", state: "fair" } },
      { ts: "2026-01-01T00:04:03Z", session_id: "s1", action: "dispatch.complete", payload: { wall_ms: 243000, rest_ms: 90000, rests: 2, paced_rest_ms: 60000 } },
    ] as RawRecord[];
    const view = runRegions(flowToRenderModel(data), "s1");
    // (#2890) Thermal under ACTIVE TIME; every other kind keeps its card.
    const delay = view.metrics.find((m) => m.label === "TURN DELAY");
    expect(view.metrics.find((m) => m.label === "ACTIVE TIME")?.sub).toBe("1:00 thermal rest");
    expect(delay?.value).toBe("0:30");
    expect(delay?.sub).toBe("1 rest · 30 s each");
  });

  it("(rest-reason cards) a configured turn delay alone is named as such, never as thermal", () => {
    // The runtime writes `reason: "turn_delay"` for the operator's own
    // `turn_delay_ms` sleep (`runtime/src/trajectory.rs` `append_rest`).
    const data: RawRecord[] = [
      { ts: BASE_TS, session_id: "s1", action: "dispatch.start", handle: "coder" },
      { ts: "2026-01-01T00:00:10Z", session_id: "s1", action: "dispatch.rest", payload: { ms: 45000, reason: "turn_delay" } },
      { ts: "2026-01-01T00:01:10Z", session_id: "s1", action: "dispatch.rest", payload: { ms: 45000, reason: "turn_delay" } },
      { ts: "2026-01-01T00:04:03Z", session_id: "s1", action: "dispatch.complete", payload: { wall_ms: 243000, rest_ms: 90000, rests: 2, paced_rest_ms: 0 } },
    ] as RawRecord[];
    const view = runRegions(flowToRenderModel(data), "s1");
    const delay = view.metrics.find((m) => m.label === "TURN DELAY");
    expect(delay?.value).toBe("1:30");
    expect(delay?.sub).toBe("2 rests · 45 s each");
    expect(view.metrics.find((m) => m.label === "THERMAL REST")).toBeUndefined();
  });

  it("(rest-reason cards) pacing-change records (delay_ms, no ms) are never counted as rests", () => {
    const data: RawRecord[] = [
      { ts: BASE_TS, session_id: "s1", action: "dispatch.start", handle: "coder" },
      { ts: "2026-01-01T00:00:10Z", session_id: "s1", action: "dispatch.rest", payload: { delay_ms: 15000, reason: "thermal-duty-cycle", state: "fair", pause: false } },
      { ts: "2026-01-01T00:04:03Z", session_id: "s1", action: "dispatch.complete", payload: { wall_ms: 243000 } },
    ] as RawRecord[];
    const view = runRegions(flowToRenderModel(data), "s1");
    expect(view.metrics.find((m) => m.label === "THERMAL REST")).toBeUndefined();
  });

  it("(rest-reason cards) an old run with no bounds but thermal rests still shows the card", () => {
    const data: RawRecord[] = [
      { ts: BASE_TS, session_id: "s1", action: "dispatch.start", handle: "coder" },
      { ts: "2026-01-01T00:00:10Z", session_id: "s1", action: "dispatch.rest", payload: { ms: 15000, reason: "thermal-duty-cycle" } },
      { ts: "2026-01-01T00:04:03Z", session_id: "s1", action: "dispatch.complete", payload: { wall_ms: 243000, rest_ms: 90000, rests: 6 } },
    ] as RawRecord[];
    const view = runRegions(flowToRenderModel(data), "s1");
    const wall = view.metrics.find((m) => m.label === "ACTIVE TIME");
    expect(wall?.sub).toBe("0:15 thermal rest");
  });

  it("(rest-reason cards) rest with no per-rest records shows no card at all", () => {
    const data: RawRecord[] = [
      { ts: BASE_TS, session_id: "s1", action: "dispatch.start", handle: "coder" },
      {
        ts: "2026-01-01T00:04:03.705Z",
        session_id: "s1",
        action: "dispatch.complete",
        payload: { wall_ms: 243705, rest_ms: 90000, rests: 6, paced_rest_ms: 0 },
      },
    ];
    const view = runRegions(flowToRenderModel(data), "s1");
    const wall = view.metrics.find((m) => m.label === "ACTIVE TIME");
    expect(wall?.sub).toBeUndefined();
    expect(view.metrics.find((m) => m.label === "THERMAL REST")).toBeUndefined();
    expect(view.metrics.find((m) => m.label === "TURN DELAY")).toBeUndefined();
  });

  it("(rest-reason cards) a run with no rest gets no rest sub line and no cards", () => {
    const data: RawRecord[] = [
      { ts: BASE_TS, session_id: "s1", action: "dispatch.start", handle: "coder" },
      { ts: "2026-01-01T00:10:00Z", session_id: "s1", action: "dispatch.complete", payload: { wall_ms: 600000 } },
    ];
    const view = runRegions(flowToRenderModel(data), "s1");
    const wall = view.metrics.find((m) => m.label === "ACTIVE TIME");
    expect(wall?.sub).toBeUndefined();
    expect(wall?.hintTitle).toContain("wall clock minus every rest");
  });

  it("(rest-reason cards) an errored run's WALL CLOCK sub names only the outcome, not rest", () => {
    const data: RawRecord[] = [
      { ts: BASE_TS, session_id: "s1", action: "dispatch.start", handle: "coder" },
      {
        ts: "2026-01-01T00:01:00Z",
        session_id: "s1",
        action: "dispatch.error",
        payload: { exit_code: 1, wall_ms: 60000, rest_ms: 15000, rests: 1, paced_rest_ms: 15000 },
      },
    ];
    const view = runRegions(flowToRenderModel(data), "s1");
    const wall = view.metrics.find((m) => m.label === "ACTIVE TIME");
    expect(wall?.sub).toBe("errored (exit 1)");
    expect(wall?.value).toBe("0:45");
  });

  it("(rest-reason cards) thermal configured with 0 rests shows an armed-but-quiet card", () => {
    const data: RawRecord[] = [
      {
        ts: BASE_TS,
        session_id: "s1",
        action: "dispatch.start",
        handle: "coder",
        payload: { bounds: { thermal_pacing_enabled: { value: true, source: "built-in" } } },
      },
      { ts: "2026-01-01T00:10:00Z", session_id: "s1", action: "dispatch.complete", payload: { wall_ms: 600000 } },
    ] as RawRecord[];
    const view = runRegions(flowToRenderModel(data), "s1");
    // (#2890) Armed and quiet reads under ACTIVE TIME now.
    expect(view.metrics.find((m) => m.label === "ACTIVE TIME")?.sub).toBe("0:00 thermal rest");
    expect(view.metrics.find((m) => m.label === "THERMAL REST")).toBeUndefined();
  });

  it("(rest-reason cards) thermal NOT configured and no rests shows no card", () => {
    const data: RawRecord[] = [
      {
        ts: BASE_TS,
        session_id: "s1",
        action: "dispatch.start",
        handle: "coder",
        payload: { bounds: { thermal_pacing_enabled: { value: false, source: "config" } } },
      },
      { ts: "2026-01-01T00:10:00Z", session_id: "s1", action: "dispatch.complete", payload: { wall_ms: 600000 } },
    ] as RawRecord[];
    const view = runRegions(flowToRenderModel(data), "s1");
    expect(view.metrics.find((m) => m.label === "THERMAL REST")).toBeUndefined();
  });

  it("(rest-reason cards) turn delay configured 15s with 3 rests reads '0:45' / '3 rests · 15 s each'", () => {
    const data: RawRecord[] = [
      {
        ts: BASE_TS,
        session_id: "s1",
        action: "dispatch.start",
        handle: "coder",
        payload: { bounds: { turn_delay_ms: { value: 15000, source: "config" } } },
      },
      { ts: "2026-01-01T00:00:10Z", session_id: "s1", action: "dispatch.rest", payload: { ms: 15000, reason: "turn_delay" } },
      { ts: "2026-01-01T00:00:40Z", session_id: "s1", action: "dispatch.rest", payload: { ms: 15000, reason: "turn_delay" } },
      { ts: "2026-01-01T00:01:10Z", session_id: "s1", action: "dispatch.rest", payload: { ms: 15000, reason: "turn_delay" } },
      { ts: "2026-01-01T00:02:00Z", session_id: "s1", action: "dispatch.complete", payload: { wall_ms: 120000 } },
    ] as RawRecord[];
    const view = runRegions(flowToRenderModel(data), "s1");
    const delay = view.metrics.find((m) => m.label === "TURN DELAY");
    expect(delay?.value).toBe("0:45");
    expect(delay?.sub).toBe("3 rests · 15 s each");
  });

  it("a remote (endpoint-served) run names the endpoint and omits the local model track", () => {
    const data: RawRecord[] = [
      { ts: BASE_TS, session_id: "s1", action: "dispatch.start", handle: "reviewer", payload: { endpoint: "azure:my-host/gpt-4o" } },
      { ts: "2026-01-01T00:01:00Z", session_id: "s1", action: "dispatch.complete", payload: {} },
    ];
    const view = runRegions(flowToRenderModel(data), "s1");
    expect(view.briefLines.map((e) => e.text)).toContain("Azure OpenAI · my-host/gpt-4o");
    // (#2863) No model card: all it could say is the model's name, which the
    // brief's own `model` row already shows. (It used to add "no local model
    // loaded", false for an endpoint on this machine.)
    expect(view.showModelCard).toBe(false);
    expect(view.briefLines.map((e) => e.text)).toContain("gpt-4o");
  });

  it("a jit-model-swap (more than one local model loaded in one run) surfaces as a warning detection", () => {
    // (#1934) The fixture carries seat tags because the detector only judges
    // a fully tagged set — `a` is the run's own primary, resident from the
    // sampler's first tick; `b` is a second specialist arriving mid-run,
    // which is what a real swap looks like on the wire. The UNTAGGED version
    // of this same shape is covered by its own case further down, where the
    // answer is deliberately different.
    const data: RawRecord[] = [
      { ts: BASE_TS, session_id: "s1", action: "dispatch.start", handle: "coder" },
      { ts: "2026-01-01T00:00:10Z", session_id: "s1", category: "telemetry", source: "lms", fields: { event: "load", model: "a", gb: 10, role: "primary", baseline: true } },
      { ts: "2026-01-01T00:02:00Z", session_id: "s1", category: "telemetry", source: "lms", fields: { event: "load", model: "b", gb: 20, role: "resident" } },
      { ts: "2026-01-01T00:05:00Z", session_id: "s1", action: "dispatch.complete", payload: {} },
    ];
    const view = runRegions(flowToRenderModel(data), "s1");
    expect(view.signalsLabel).toBe("signals (1)");
    expect(view.signalGroups).toHaveLength(1);
    expect(view.signalGroups[0].kind).toBe("jit-model-swap");
    expect(view.signalGroups[0].severity).toBe("warn");
    expect(view.signalGroups[0].signals[0].detail).toMatch(/2 models loaded in one run \(a → b\)/);
    expect(view.signalGroups[0].signals[0].fix).toMatch(/^pin one model/);
    // Synthesized from the load track, so it has no record and no moment —
    // it must say so rather than borrow one.
    expect(view.signalGroups[0].signals[0].atMs).toBeNull();
    expect(view.signalGroups[0].signals[0].offsetLabel).toBe("");
    expect(view.modelTrackLines).toEqual(["a · 10GB", "b · 20GB"]);
  });

  // (#1934) The detection above used to fire on ANY two distinct model ids
  // in the load track, which a correct `deep`/`balanced` profile trips by
  // construction (primary + compactor, sometimes + the internal utility
  // model) and which also counted a merely-resident leftover from an
  // earlier session this run never touched. The producer now tags every
  // `telemetry.lms` load/unload with `role` and marks the sampler's first
  // ("baseline") tick — these four cases are both directions of the fix:
  // a correct profile must go silent, and a real swap must still fire.

  it("(#1934) a correct primary+compactor+utility profile does NOT fire — all three are staffing, not a swap", () => {
    // Mirrors the live #1934 report exactly: 3 models loaded in one run,
    // none of it a swap — primary, the declared compactor, and the
    // declared utility model, all resident from the sampler's first tick.
    const data: RawRecord[] = [
      { ts: BASE_TS, session_id: "s1", action: "dispatch.start", handle: "coder", model: "primary-35b" },
      {
        ts: "2026-01-01T00:00:02Z",
        session_id: "s1",
        category: "telemetry",
        source: "lms",
        fields: { event: "load", model: "primary-35b", gb: 20, role: "primary", baseline: true },
      },
      {
        ts: "2026-01-01T00:00:02Z",
        session_id: "s1",
        category: "telemetry",
        source: "lms",
        fields: { event: "load", model: "compactor-4b", gb: 2, role: "compactor", baseline: true },
      },
      {
        ts: "2026-01-01T00:00:02Z",
        session_id: "s1",
        category: "telemetry",
        source: "lms",
        fields: { event: "load", model: "utility-4b", gb: 2, role: "utility", baseline: true },
      },
      { ts: "2026-01-01T00:05:00Z", session_id: "s1", action: "dispatch.complete", payload: {} },
    ];
    const view = runRegions(flowToRenderModel(data), "s1");
    expect(view.signalGroups.find((g) => g.kind === "jit-model-swap")).toBeUndefined();
    expect(view.signalGroups).toHaveLength(0);
  });

  it("(#1934) a resident leftover from an earlier session does NOT fire — this run never touched it", () => {
    const data: RawRecord[] = [
      { ts: BASE_TS, session_id: "s1", action: "dispatch.start", handle: "coder", model: "primary-35b" },
      {
        ts: "2026-01-01T00:00:02Z",
        session_id: "s1",
        category: "telemetry",
        source: "lms",
        fields: { event: "load", model: "primary-35b", gb: 20, role: "primary", baseline: true },
      },
      // The stray resident: not the primary, not a declared compactor/
      // utility, but ALSO already loaded before this attempt did anything —
      // `role: "resident"` and `baseline: true` both apply.
      {
        ts: "2026-01-01T00:00:02Z",
        session_id: "s1",
        category: "telemetry",
        source: "lms",
        fields: { event: "load", model: "leftover-from-earlier-session", gb: 8, role: "resident", baseline: true },
      },
      { ts: "2026-01-01T00:05:00Z", session_id: "s1", action: "dispatch.complete", payload: {} },
    ];
    const view = runRegions(flowToRenderModel(data), "s1");
    expect(view.signalGroups.find((g) => g.kind === "jit-model-swap")).toBeUndefined();
  });

  it("(#1934) a real mid-run swap to a DIFFERENT specialist model still fires", () => {
    const data: RawRecord[] = [
      { ts: BASE_TS, session_id: "s1", action: "dispatch.start", handle: "coder", model: "primary-35b" },
      {
        ts: "2026-01-01T00:00:02Z",
        session_id: "s1",
        category: "telemetry",
        source: "lms",
        fields: { event: "load", model: "primary-35b", gb: 20, role: "primary", baseline: true },
      },
      // A SECOND specialist model goes resident well after the baseline
      // tick — never staffed as compactor/utility, so it can only be a
      // genuine swap.
      {
        ts: "2026-01-01T00:02:00Z",
        session_id: "s1",
        category: "telemetry",
        source: "lms",
        fields: { event: "load", model: "other-specialist-14b", gb: 14, role: "resident" },
      },
      { ts: "2026-01-01T00:05:00Z", session_id: "s1", action: "dispatch.complete", payload: {} },
    ];
    const view = runRegions(flowToRenderModel(data), "s1");
    expect(view.signalGroups).toHaveLength(1);
    expect(view.signalGroups[0].kind).toBe("jit-model-swap");
    expect(view.signalGroups[0].signals[0].detail).toMatch(/2 models loaded in one run \(primary-35b → other-specialist-14b\)/);
  });

  it("(#1934) the SAME primary model unloaded and reloaded mid-run still fires — the reload still stalls the dispatch", () => {
    const data: RawRecord[] = [
      { ts: BASE_TS, session_id: "s1", action: "dispatch.start", handle: "coder", model: "primary-35b" },
      {
        ts: "2026-01-01T00:00:02Z",
        session_id: "s1",
        category: "telemetry",
        source: "lms",
        fields: { event: "load", model: "primary-35b", gb: 20, role: "primary", baseline: true },
      },
      {
        ts: "2026-01-01T00:02:00Z",
        session_id: "s1",
        category: "telemetry",
        source: "lms",
        fields: { event: "unload", model: "primary-35b", role: "primary" },
      },
      {
        ts: "2026-01-01T00:02:30Z",
        session_id: "s1",
        category: "telemetry",
        source: "lms",
        fields: { event: "load", model: "primary-35b", gb: 20, role: "primary" },
      },
      { ts: "2026-01-01T00:05:00Z", session_id: "s1", action: "dispatch.complete", payload: {} },
    ];
    const view = runRegions(flowToRenderModel(data), "s1");
    expect(view.signalGroups).toHaveLength(1);
    expect(view.signalGroups[0].kind).toBe("jit-model-swap");
    expect(view.signalGroups[0].signals[0].detail).toMatch(/primary-35b was unloaded mid-run/);
  });

  it("(#1934) a compactor that JIT-loads LATER (not resident at the baseline tick) still does NOT fire", () => {
    // A profile that doesn't pre-warm its compactor: the primary is
    // resident from the sampler's first tick, but the compactor only goes
    // resident once compaction actually triggers, well into the run. That
    // load is non-baseline, so a baseline-only exclusion would miss it and
    // the `role` check is what keeps it silent. (Honest about what this
    // pins: neutralizing the BASELINE check also reds this case, because
    // the primary's own seed load would then be admitted too. It proves the
    // role check is NECESSARY for a late compactor load, not that it is the
    // only check involved.)
    const data: RawRecord[] = [
      { ts: BASE_TS, session_id: "s1", action: "dispatch.start", handle: "coder", model: "primary-35b" },
      {
        ts: "2026-01-01T00:00:02Z",
        session_id: "s1",
        category: "telemetry",
        source: "lms",
        fields: { event: "load", model: "primary-35b", gb: 20, role: "primary", baseline: true },
      },
      {
        ts: "2026-01-01T00:03:00Z",
        session_id: "s1",
        category: "telemetry",
        source: "lms",
        fields: { event: "load", model: "compactor-4b", gb: 2, role: "compactor" },
      },
      { ts: "2026-01-01T00:05:00Z", session_id: "s1", action: "dispatch.complete", payload: {} },
    ];
    const view = runRegions(flowToRenderModel(data), "s1");
    expect(view.signalGroups.find((g) => g.kind === "jit-model-swap")).toBeUndefined();
  });

  // (#1934, review round 2) The UNTAGGED path — the half the first revision
  // of this fix got backwards. It claimed untagged records "fall back to the
  // pre-#1934 reading"; they did not. `isUtilitySeat(undefined)` is false and
  // `isBaselineLoad` requires a `role`, so every load and unload was admitted
  // and the gate silently became `n > 0` instead of `n > 1`. On this repo's
  // own committed demo corpus that took firings from 8 of 11 sessions to
  // 11 of 11, three of them stating an unload that never happened.

  it("(#1934) an untagged record set is NOT judged — it gets an info naming why, never a swap warning", () => {
    // Exactly the staffing #1934 is about, as a PRE-fix recording: primary
    // plus the declared compactor, no seat tags on either record. The old
    // count-based rule raised `jit-model-swap` here; the tagged rule cannot
    // apply at all. So: no warning, and an `info` that says what it could
    // not tell apart.
    const data: RawRecord[] = [
      { ts: BASE_TS, session_id: "s1", action: "dispatch.start", handle: "coder", model: "primary-35b" },
      {
        ts: "2026-01-01T00:00:02Z",
        session_id: "s1",
        category: "telemetry",
        source: "lms",
        fields: { event: "load", model: "primary-35b", gb: 20 },
      },
      {
        ts: "2026-01-01T00:03:00Z",
        session_id: "s1",
        category: "telemetry",
        source: "lms",
        fields: { event: "load", model: "compactor-4b", gb: 2 },
      },
      { ts: "2026-01-01T00:05:00Z", session_id: "s1", action: "dispatch.complete", payload: {} },
    ];
    const view = runRegions(flowToRenderModel(data), "s1");
    expect(view.signalGroups.find((g) => g.kind === "jit-model-swap")).toBeUndefined();
    const unclassified = view.signalGroups.find((g) => g.kind === "model-track-unclassified");
    expect(unclassified).toBeDefined();
    expect(unclassified!.signals[0].severity).toBe("info");
    expect(unclassified!.signals[0].detail).toMatch(/no seat tag/);
    expect(unclassified!.signals[0].detail).toMatch(/primary-35b → compactor-4b/);
  });

  it("(#1934) an untagged run with ONE model loaded twice is silent — it must never claim an unload", () => {
    // The regression that shipped: three demo sessions have two `load`
    // records for the SAME model and no unload anywhere. Under the count
    // rule they were correctly silent; the presence gate admitted both loads
    // and rendered "X was unloaded mid-run" — a false factual claim, not
    // noise. Silence is the only correct output here.
    const data: RawRecord[] = [
      { ts: BASE_TS, session_id: "s1", action: "dispatch.start", handle: "scribe", model: "util-4b" },
      {
        ts: "2026-01-01T00:00:02Z",
        session_id: "s1",
        category: "telemetry",
        source: "lms",
        fields: { event: "load", model: "util-4b", gb: 18 },
      },
      {
        ts: "2026-01-01T00:00:02Z",
        session_id: "s1",
        category: "telemetry",
        source: "lms",
        fields: { event: "load", model: "util-4b", gb: 2 },
      },
      { ts: "2026-01-01T00:05:00Z", session_id: "s1", action: "dispatch.complete", payload: {} },
    ];
    const view = runRegions(flowToRenderModel(data), "s1");
    expect(view.signalGroups).toHaveLength(0);
  });

  it("(#1934) a PARTIALLY tagged set is not judged either — one untagged record makes the seat reading unsound", () => {
    // A fleet mid-upgrade, or a replayed day file spanning the cutover. The
    // tagged half would look like "primary staffed, nothing else", and the
    // untagged record could be anything — including the swap. Judging the
    // subset would be judging an incomplete track.
    const data: RawRecord[] = [
      { ts: BASE_TS, session_id: "s1", action: "dispatch.start", handle: "coder", model: "primary-35b" },
      {
        ts: "2026-01-01T00:00:02Z",
        session_id: "s1",
        category: "telemetry",
        source: "lms",
        fields: { event: "load", model: "primary-35b", gb: 20, role: "primary", baseline: true },
      },
      {
        ts: "2026-01-01T00:02:00Z",
        session_id: "s1",
        category: "telemetry",
        source: "lms",
        fields: { event: "load", model: "other-specialist-14b", gb: 14 },
      },
      { ts: "2026-01-01T00:05:00Z", session_id: "s1", action: "dispatch.complete", payload: {} },
    ];
    const view = runRegions(flowToRenderModel(data), "s1");
    expect(view.signalGroups.find((g) => g.kind === "jit-model-swap")).toBeUndefined();
    expect(view.signalGroups.find((g) => g.kind === "model-track-unclassified")).toBeDefined();
  });

  it("(#1934) a tagged set whose only event is a mid-run specialist LOAD says 'loaded', not 'unloaded'", () => {
    // The detail line must describe what the records say happened. Keying
    // the two branches on the model COUNT alone made a single-model,
    // load-only set render "was unloaded mid-run".
    const data: RawRecord[] = [
      { ts: BASE_TS, session_id: "s1", action: "dispatch.start", handle: "coder", model: "primary-35b" },
      {
        ts: "2026-01-01T00:02:00Z",
        session_id: "s1",
        category: "telemetry",
        source: "lms",
        fields: { event: "load", model: "primary-35b", gb: 20, role: "primary" },
      },
      { ts: "2026-01-01T00:05:00Z", session_id: "s1", action: "dispatch.complete", payload: {} },
    ];
    const view = runRegions(flowToRenderModel(data), "s1");
    const swap = view.signalGroups.find((g) => g.kind === "jit-model-swap");
    expect(swap).toBeDefined();
    expect(swap!.signals[0].detail).toMatch(/primary-35b loaded mid-run/);
    expect(swap!.signals[0].detail).not.toMatch(/unloaded/);
  });

  it("(#1973, revised #2107) host CPU/RAM/GPU land in the system pane as avg + high", () => {
    // This telemetry was fetched and discarded (`void procs`) with a comment
    // parking it for "a future packet". `high` (the pre-#2107 "PEAK") alone
    // answered whether the machine ever saturated; `avg` answers how hard it
    // was driven ON AVERAGE — the operator's own framing ("add the avg to
    // the card with the high").
    const proc = (ts: string, cpu: number, mem: number, gpu: number) =>
      ({
        ts,
        action: "machine.telemetry",
        machine_uid: "m-1",
        category: "machinery",
        source: "host",
        payload: { cpu_pct: cpu, mem_pct: mem, gpu_pct: gpu },
      }) as unknown as RawRecord;
    const data: RawRecord[] = [
      { ts: BASE_TS, session_id: "s1", action: "dispatch.start", handle: "coder", machine_uid: "m-1" } as RawRecord,
      proc("2026-01-01T00:00:10Z", 30, 60, 20),
      proc("2026-01-01T00:00:20Z", 39, 68, 97),
      // A LATER, lower sample — a "latest" reading would report 12% GPU on a
      // run that pegged it at 97; `high` must still say 97.
      proc("2026-01-01T00:00:30Z", 12, 61, 12),
      { ts: "2026-01-01T00:01:00Z", session_id: "s1", action: "dispatch.complete", payload: {} },
    ];
    const view = runRegions(flowToRenderModel(data), "s1");
    const tileFor = (l: string) => view.metrics[view.metricScope.system.find((i) => view.metrics[i].label === l) ?? -1];
    // cpu [30,39,12]: avg 27, high 39. mem [60,68,61]: avg 63, high 68.
    // gpu [20,97,12]: avg 43, high 97.
    //
    // (operator, 2026-09-05, second pass) The value slot holds ONE figure on
    // ONE line, always — the primary (average) reading — with the peak
    // qualifying it in `sub`, same split CTX got. The single combined
    // string this used to be (`27% avg · 39% high` as the VALUE) is exactly
    // the shape that forced `white-space: nowrap` to either split mid-word
    // or overflow the tile; a value can never again contain a second,
    // space-separated figure.
    expect(tileFor("CPU")?.value).toBe("27%");
    expect(tileFor("CPU")?.sub).toBe("39% high");
    expect(tileFor("CPU")?.unit).toBe("avg");
    expect(tileFor("RAM")?.value).toBe("63%");
    expect(tileFor("RAM")?.sub).toBe("68% high");
    expect(tileFor("RAM")?.unit).toBe("avg");
    expect(tileFor("GPU")?.value).toBe("43%");
    expect(tileFor("GPU")?.sub).toBe("97% high");
    expect(tileFor("GPU")?.unit).toBe("avg");
    // No metric's value smuggles a second figure back in via a space.
    for (const l of ["CPU", "RAM", "GPU"]) {
      expect(tileFor(l)?.value, `${l}'s value must be one figure`).not.toContain(" ");
    }
    // ...and they are HARNESS facts, not the model's own work.
    expect(view.metricScope.model.map((i) => view.metrics[i].label)).not.toContain("GPU");
  });

  it("(#1973, #2413 M4) a run with no host telemetry shows an explicit HOST tile rather than zeros or silence", () => {
    // Older runs predate the sampler. A `0%` would assert the machine was
    // idle, which is a different claim from "not measured". #2413 M4
    // upgraded this further: silently omitting the tile read the same as
    // "this pane doesn't cover host stats" — an explicit "no host samples"
    // tile (matching the machine drawer's own wording) says so instead.
    const data: RawRecord[] = [
      { ts: BASE_TS, session_id: "s1", action: "dispatch.start", handle: "coder" },
      { ts: "2026-01-01T00:01:00Z", session_id: "s1", action: "dispatch.complete", payload: {} },
    ];
    const view = runRegions(flowToRenderModel(data), "s1");
    const labels = view.metricScope.system.map((i) => view.metrics[i].label);
    // COMPACTIONS is present because this fixture DID dispatch (it just had
    // no host sampler); the no-model case is covered separately below.
    // (#2890) Run time is the MODEL section's ACTIVE TIME for a dispatch.
    expect(labels).toEqual(["COMPACTIONS", "HOST"]);
    const hostIdx = view.metricScope.system[labels.indexOf("HOST")];
    expect(view.metrics[hostIdx].sub).toBe("no host samples for this run");
  });

  it("(#2413 M4) a run WITH a machine-scoped host sample joined into its record set renders CPU/RAM/GPU tiles", () => {
    // The server joins `machine.telemetry` (category "machinery", source
    // "host", no session_id) into a session's own record set by
    // machine_uid + time window (darkmux-serve's `join_host_samples_
    // into_session_records`) — this fixture simulates that already-joined
    // shape, since this module's own tests exercise the CLIENT-side read
    // of it, not the server join itself (covered in darkmux-serve's Rust
    // tests).
    const data: RawRecord[] = [
      { ts: BASE_TS, session_id: "s1", action: "dispatch.start", handle: "coder", machine_uid: "m-1" } as RawRecord,
      {
        ts: "2026-01-01T00:00:30Z",
        action: "machine.telemetry",
        machine_uid: "m-1",
        category: "machinery",
        source: "host",
        payload: { cpu_pct: 40, mem_pct: 60, gpu_pct: 10 },
      } as unknown as RawRecord,
      { ts: "2026-01-01T00:01:00Z", session_id: "s1", action: "dispatch.complete", payload: {} },
    ];
    const view = runRegions(flowToRenderModel(data), "s1");
    const labels = view.metricScope.system.map((i) => view.metrics[i].label);
    expect(labels).toContain("CPU");
    expect(labels).toContain("RAM");
    expect(labels).toContain("GPU");
    expect(labels).not.toContain("HOST");
  });

  it("(#2413 round 3 CONSIDER 3) a machine-scoped sample from a DIFFERENT machine is never rendered", () => {
    // A multi-machine playback fixture (records from more than one
    // machine's day file) must not let this run's SYSTEM pane render
    // another machine's samples just because they land in the same time
    // window — only `machine_uid === this run's own machine_uid` counts.
    const data: RawRecord[] = [
      { ts: BASE_TS, session_id: "s1", action: "dispatch.start", handle: "coder", machine_uid: "m-1" } as RawRecord,
      {
        ts: "2026-01-01T00:00:30Z",
        action: "machine.telemetry",
        machine_uid: "m-2",
        category: "machinery",
        source: "host",
        payload: { cpu_pct: 40, mem_pct: 60, gpu_pct: 10 },
      } as unknown as RawRecord,
      { ts: "2026-01-01T00:01:00Z", session_id: "s1", action: "dispatch.complete", payload: {} },
    ];
    const view = runRegions(flowToRenderModel(data), "s1");
    const labels = view.metricScope.system.map((i) => view.metrics[i].label);
    expect(labels).not.toContain("CPU");
    expect(labels).toContain("HOST");
  });

  it("(#1973) a unit that did NO model work has no model pane and no loaded-models track", () => {
    // A `procedural.shell` step compiles, moves files or runs a command. It
    // will never have turns, tokens, a context window or a compaction, so
    // rendering `— TURNS` and `0 COMPACTIONS` is a lie shaped like data: the
    // zero asserts "this happened, none occurred" when the truth is "this
    // cannot happen here". The pane split exists to make the model half
    // ABSENT, and this is what uses it.
    const data: RawRecord[] = [
      { ts: BASE_TS, session_id: "s1", action: "step.start", handle: "build" },
      { ts: "2026-01-01T00:00:04Z", session_id: "s1", action: "step.complete", handle: "build" },
    ];
    const view = runRegions(flowToRenderModel(data), "s1");
    expect(view.hasModelWork).toBe(false);
    expect(view.metricScope.model).toEqual([]);
    // The harness half still renders — wall clock is a fact about any unit.
    // No model work -> no COMPACTIONS either: nothing here has a context to
    // compact, and a `0` would assert the harness declined rather than that
    // the question does not arise.
    expect(view.metricScope.system.map((i) => view.metrics[i].label)).toEqual(["WALL CLOCK"]);
  });

  it("(#2902 step 5) a hosted call held by its budget, before any start, is model work", () => {
    // Its gate writes `budget.wait` before `dispatch start` (contract 2):
    // the MODEL pane (where REST reads "budget · <endpoint>") must be there
    // while it waits, not grow in when the call is finally sent.
    const data: NormRecord[] = [
      norm({ ts: BASE_TS, session_id: "s1", action: "budget.wait", handle: "coder", payload: { endpoint_id: "azure", wait_ms: 600000 } }),
    ];
    expect(runRegions(flowToRenderModel(data), "s1").hasModelWork).toBe(true);
  });

  it("(#2902 step 5) a hosted wait stopped before its call closes the run; a later start reopens it", () => {
    const wait = norm({ ts: BASE_TS, session_id: "s1", action: "budget.wait", payload: { endpoint_id: "azure", wait_ms: 86000000 } });
    const stop = norm({ ts: "2026-01-01T00:01:00Z", session_id: "s1", action: "budget.stop", payload: { endpoint_id: "azure", reason: "mission `m` is aborted" } });
    const stopped = runRegions(flowToRenderModel([wait, stop]), "s1", Date.parse("2026-01-01T05:00:00Z"));
    expect(stopped.live).toBe(false);
    // Closed, but never a clean completion: the call was never sent.
    expect(JSON.stringify(stopped.header)).not.toMatch(/complete/i);
    const start = norm({ ts: "2026-01-01T00:02:00Z", session_id: "s1", action: "dispatch.start", payload: {} });
    expect(runRegions(flowToRenderModel([wait, stop, start]), "s1", Date.parse("2026-01-01T00:03:00Z")).live).toBe(true);
  });

  it("(#1973) a dispatch that has STARTED but reported nothing keeps its model pane", () => {
    // The discriminator is EVIDENCE of model work, not the absence of
    // numbers. A live dispatch whose first turn has not landed would
    // otherwise render no model metrics and then GROW a pane mid-run, which
    // is worse than showing em-dashes that are about to fill in.
    const data: RawRecord[] = [
      { ts: BASE_TS, session_id: "s1", action: "dispatch.start", handle: "coder" },
    ];
    const view = runRegions(flowToRenderModel(data), "s1");
    expect(view.hasModelWork).toBe(true);
    const modelLabels = view.metricScope.model.map((i) => view.metrics[i].label);
    // (#2890) Tool calls and active time sit between turns and tokens.
    expect(modelLabels).toEqual(["TURNS", "TOOL CALLS", "ACTIVE TIME", "TOKENS IN", "TOKENS OUT", "CONTEXT"]);
    expect(modelLabels).not.toContain("COMPACTIONS");
  });

  it("(#1973) marks the PRIMARY loaded model from the dispatch record, and labels the rest honestly", () => {
    // `model (lms)` named the subsystem, not the content, and listed the
    // specialist beside the compactor with nothing telling them apart — the
    // operator question that started this redesign.
    //
    // The primary needs no new wire field: the `dispatch start` record's own
    // `model` is ground truth for what this role ran on. The others are
    // "also loaded" and deliberately NOT named as the compactor — what a
    // secondary model was FOR is unknowable until `telemetry.lms` carries the
    // declared role, and guessing by size or load order is exactly the
    // inference #1934 is about.
    const data: RawRecord[] = [
      { ts: BASE_TS, session_id: "s1", action: "dispatch.start", handle: "coder", model: "big-specialist" },
      { ts: "2026-01-01T00:00:05Z", session_id: "s1", category: "telemetry", source: "lms", fields: { event: "load", model: "big-specialist", gb: 18 } },
      { ts: "2026-01-01T00:00:10Z", session_id: "s1", category: "telemetry", source: "lms", fields: { event: "load", model: "small-utility", gb: 2 } },
    ];
    const view = runRegions(flowToRenderModel(data), "s1");
    expect(view.modelTrackLabel).toBe("loaded models");
    expect(view.showModelCard).toBe(true);
    expect(view.modelTrackLines).toEqual([
      "big-specialist · 18GB · primary",
      "small-utility · 2GB · also loaded",
    ]);
  });

  it("(#2863) the model that ran is found through darkmux's namespace, and listed first", () => {
    // Since #2240 a local dispatch puts the NAMESPACED identifier on the wire
    // (`darkmux:<key>`), while LM Studio's load telemetry reports the bare
    // key. Compared as-is they never matched, so on a real run every model,
    // including the one that did the work, read "also loaded".
    const data: RawRecord[] = [
      { ts: BASE_TS, session_id: "s1", action: "dispatch.start", handle: "coder", model: "darkmux:big-specialist" },
      { ts: "2026-01-01T00:00:05Z", session_id: "s1", category: "telemetry", source: "lms", fields: { event: "load", model: "small-utility", gb: 2 } },
      { ts: "2026-01-01T00:00:10Z", session_id: "s1", category: "telemetry", source: "lms", fields: { event: "load", model: "big-specialist", gb: 18 } },
    ];
    const view = runRegions(flowToRenderModel(data), "s1");
    expect(view.modelTrackLines).toEqual([
      "big-specialist · 18GB · primary",
      "small-utility · 2GB · also loaded",
    ]);
    expect(view.modelEntries).toEqual([
      { name: "big-specialist", gb: 18, ran: true },
      { name: "small-utility", gb: 2, ran: false },
    ]);
  });

  it("(#1973) marks NOTHING primary when the dispatch record names no model — a guess must not be labelled ground truth", () => {
    // Without `record.model` the only candidate is the FIRST-LOADED model,
    // which is a heuristic. Marking it "primary" would assert something the
    // data does not support; the list simply reports what was loaded.
    const data: RawRecord[] = [
      { ts: BASE_TS, session_id: "s1", action: "dispatch.start", handle: "coder" },
      { ts: "2026-01-01T00:00:05Z", session_id: "s1", category: "telemetry", source: "lms", fields: { event: "load", model: "a", gb: 10 } },
      { ts: "2026-01-01T00:00:10Z", session_id: "s1", category: "telemetry", source: "lms", fields: { event: "load", model: "b", gb: 2 } },
    ];
    const view = runRegions(flowToRenderModel(data), "s1");
    expect(view.modelTrackLines).toEqual(["a · 10GB", "b · 2GB"]);
  });

  it("a real detector finding carries its severity/kind/detail, without a fix line", () => {
    const data: RawRecord[] = [
      { ts: BASE_TS, session_id: "s1", action: "dispatch.start", handle: "coder" },
      {
        ts: "2026-01-01T00:00:30Z",
        session_id: "s1",
        category: "telemetry",
        source: "detector",
        fields: { severity: "warn", kind: "cycle", detail: "repeated identical tool call 4x" },
      },
      { ts: "2026-01-01T00:01:00Z", session_id: "s1", action: "dispatch.complete", payload: {} },
    ];
    const view = runRegions(flowToRenderModel(data), "s1");
    expect(view.signalGroups).toEqual([
      {
        kind: "cycle",
        severity: "warn",
        count: 1,
        signals: [
          {
            kind: "cycle",
            severity: "warn",
            detail: "repeated identical tool call 4x",
            // 30s after `dispatch.start` — run-relative, because "how far in
            // did this start" is the question, and a wall-clock stamp makes
            // the reader compute it.
            atMs: Date.parse("2026-01-01T00:00:30Z"),
            offsetLabel: "+0:30",
          },
        ],
      },
    ]);
  });

  const detRec = (fields: Record<string, unknown>) => ({
    ts: "2026-01-01T00:00:30Z",
    session_id: "s1",
    category: "telemetry" as const,
    source: "detector",
    fields,
  });

  it("(#1989) a missing `kind` is named, not rendered as the literal string `undefined`", () => {
    // `String(f.kind)` produced `"undefined"` and it reached the DOM as a
    // group heading — an operator scanning SIGNALS reads that as a finding
    // BY THAT NAME. A malformed payload must stay visible and be named
    // honestly, which is the discipline the severity field already had.
    const data: RawRecord[] = [
      { ts: BASE_TS, session_id: "s1", action: "dispatch.start", handle: "coder" },
      detRec({ severity: "warn", detail: "something fired" }),
    ];
    const view = runRegions(flowToRenderModel(data), "s1");
    expect(view.signalGroups[0].kind).toBe("unknown-signal");
  });

  it("(#1989) an empty-string `kind` is treated as missing, not as a blank heading", () => {
    const data: RawRecord[] = [
      { ts: BASE_TS, session_id: "s1", action: "dispatch.start", handle: "coder" },
      detRec({ severity: "warn", kind: "", detail: "d" }),
    ];
    const view = runRegions(flowToRenderModel(data), "s1");
    expect(view.signalGroups[0].kind).toBe("unknown-signal");
  });

  it("(#1989) a structured `detail` is SERIALIZED, not collapsed to `[object Object]`", () => {
    // The operator can act on a JSON blob and cannot act on `[object
    // Object]`. This is the case where a detector carried real diagnostic
    // data and the viewer threw it away.
    const data: RawRecord[] = [
      { ts: BASE_TS, session_id: "s1", action: "dispatch.start", handle: "coder" },
      detRec({ severity: "warn", kind: "structured", detail: { tool: "read_file", count: 4 } }),
    ];
    const view = runRegions(flowToRenderModel(data), "s1");
    const d = view.signalGroups[0].signals[0].detail;
    expect(d).not.toContain("[object Object]");
    expect(d).toContain("read_file");
    expect(d).toContain("4");
  });

  it("(#1989) an absent `detail` says so rather than printing `undefined`", () => {
    const data: RawRecord[] = [
      { ts: BASE_TS, session_id: "s1", action: "dispatch.start", handle: "coder" },
      detRec({ severity: "warn", kind: "no-detail" }),
    ];
    const view = runRegions(flowToRenderModel(data), "s1");
    expect(view.signalGroups[0].signals[0].detail).toBe("(no detail)");
  });

  it("(#1989) a circular `detail` degrades instead of throwing — a malformed signal must not take the page down", () => {
    const circular: Record<string, unknown> = { a: 1 };
    circular.self = circular;
    const data: RawRecord[] = [
      { ts: BASE_TS, session_id: "s1", action: "dispatch.start", handle: "coder" },
      detRec({ severity: "warn", kind: "circular", detail: circular }),
    ];
    expect(() => runRegions(flowToRenderModel(data), "s1")).not.toThrow();
  });

  it("(#1988) a malformed start timestamp no longer makes a finished run read RUNNING forever", () => {
    // `T(ts)` is NaN for an unparsable timestamp, and every comparison
    // against NaN is false — including `NaN <= nowMs`. One bad string used to
    // drop the start record, leave `startTs` as NaN, and make `inAttempt`
    // false for EVERY record including a perfectly good `dispatch.complete`.
    const data: RawRecord[] = [
      { ts: "not-a-real-timestamp", session_id: "s1", action: "dispatch.start", handle: "coder", payload: { prompt: "the brief", workspace: "/tmp/wt" } },
      { ts: "2026-01-01T00:05:00Z", session_id: "s1", action: "dispatch.complete", payload: {} },
    ];
    const view = runRegions(flowToRenderModel(data), "s1");
    expect(view.live).toBe(false);
  });

  it("(#1988) ...and it keeps its BRIEF, which vanished with the dropped start record", () => {
    // The record serves two purposes: payload source and clock source. A bad
    // clock must not cost the payload — losing prompt, runtime, image,
    // workspace and model is what removed any way to diagnose the run.
    const data: RawRecord[] = [
      { ts: "garbage", session_id: "s1", action: "dispatch.start", handle: "coder", payload: { prompt: "the brief", workspace: "/tmp/wt" } },
      { ts: "2026-01-01T00:05:00Z", session_id: "s1", action: "dispatch.complete", payload: {} },
    ];
    const view = runRegions(flowToRenderModel(data), "s1");
    expect(view.disclosures.map((x) => x.text)).toContain("the brief");
    expect(view.briefLines.some((e) => e.text === "/tmp/wt")).toBe(true);
  });

  it("(#1988) a malformed start timestamp does not silently erase the run's telemetry", () => {
    // The subtler half, and the one the first two tests did NOT cover: even
    // with the outcome repaired, a `NaN` `startTs` makes `inAttempt` false for
    // every FINITE-ts record (`t >= NaN` is false), so metrics, signals and
    // the last-beat all quietly disappear while the page still looks
    // plausible. Walking outward for a usable clock is what prevents that,
    // and only an assertion on the CONTENT catches it — the close fallback
    // masks it from any assertion on `live`.
    const data: RawRecord[] = [
      { ts: "not-a-timestamp", session_id: "s1", action: "dispatch.start", handle: "coder" },
      {
        ts: "2026-01-01T00:00:30Z",
        session_id: "s1",
        category: "telemetry",
        source: "detector",
        fields: { severity: "warn", kind: "cycle", detail: "repeated tool call" },
      },
      { ts: "2026-01-01T00:05:00Z", session_id: "s1", action: "dispatch.complete", payload: {} },
    ];
    const view = runRegions(flowToRenderModel(data), "s1");
    expect(view.signalGroups.map((g) => g.kind)).toContain("cycle");
    expect(view.lastBeatMs).not.toBeNull();
  });

  it("(#1988) a terminal timestamped BEFORE its own start still terminates the run", () => {
    // Ordinary cross-machine clock skew, which this function's own `nowMs`
    // clamp already anticipates. Guarding the elapsed-time arithmetic against
    // skew while leaving the terminal SELECTION exposed to it was the
    // inconsistency: a finished dispatch reported as perpetually in flight.
    const data: RawRecord[] = [
      { ts: "2026-01-01T00:10:00Z", session_id: "s1", action: "dispatch.start", handle: "coder" },
      { ts: "2026-01-01T00:09:00Z", session_id: "s1", action: "dispatch.complete", payload: {} },
    ];
    const view = runRegions(flowToRenderModel(data), "s1");
    expect(view.live).toBe(false);
  });

  it("(#1988) ...and SAYS the timeline is unreliable rather than presenting a repair as fact", () => {
    // Honoring a skewed terminal is right; pretending the timeline is sound
    // is not. The reading is repaired AND the repair is disclosed.
    const data: RawRecord[] = [
      { ts: "2026-01-01T00:10:00Z", session_id: "s1", action: "dispatch.start", handle: "coder" },
      { ts: "2026-01-01T00:09:00Z", session_id: "s1", action: "dispatch.complete", payload: {} },
    ];
    const view = runRegions(flowToRenderModel(data), "s1");
    expect(view.signalGroups.map((g) => g.kind)).toContain("clock-skew");
  });

  it("(#1988) a healthy run raises NO clock-skew signal", () => {
    // The guard against a warning that fires on every normal run.
    const data: RawRecord[] = [
      { ts: BASE_TS, session_id: "s1", action: "dispatch.start", handle: "coder" },
      { ts: "2026-01-01T00:05:00Z", session_id: "s1", action: "dispatch.complete", payload: {} },
    ];
    const view = runRegions(flowToRenderModel(data), "s1");
    expect(view.signalGroups.map((g) => g.kind)).not.toContain("clock-skew");
    expect(view.live).toBe(false);
  });

  it("(#1973) an `info` signal is NOT rendered as a warning — a recovery is not a struggle", () => {
    // `dispatch_internal` emits `severity: "info"` for `intra-turn-stall`,
    // which reports that a stall RECOVERED. The old viewer dropped severity
    // entirely and prefixed every entry with `⚠`, so a successful recovery
    // looked exactly like a doom loop.
    const data: RawRecord[] = [
      { ts: BASE_TS, session_id: "s1", action: "dispatch.start", handle: "coder" },
      {
        ts: "2026-01-01T00:00:30Z",
        session_id: "s1",
        category: "telemetry",
        source: "detector",
        fields: { severity: "info", kind: "intra-turn-stall", detail: "stall recovered after 45s" },
      },
    ];
    const view = runRegions(flowToRenderModel(data), "s1");
    expect(view.signalGroups[0].severity).toBe("info");
  });

  it("(#1973) an UNRECOGNIZED severity degrades to warn, never to info", () => {
    // A severity this build does not know is more likely to matter than not.
    // Degrading it to `info` is how a new detector ships invisible.
    const data: RawRecord[] = [
      { ts: BASE_TS, session_id: "s1", action: "dispatch.start", handle: "coder" },
      {
        ts: "2026-01-01T00:00:05Z",
        session_id: "s1",
        category: "telemetry",
        source: "detector",
        fields: { severity: "catastrophic", kind: "future-detector", detail: "something new" },
      },
    ];
    const view = runRegions(flowToRenderModel(data), "s1");
    expect(view.signalGroups[0].severity).toBe("warn");
  });

  it("(#1973) groups repeats by kind with a count, and orders warn before info", () => {
    // Eleven cycle detections should be ONE row that says 11, not eleven rows
    // that bury everything else — and a recovery must never outrank a
    // struggle, whatever order the records happen to arrive in.
    const det = (ts: string, kind: string, severity: string) => ({
      ts,
      session_id: "s1",
      category: "telemetry" as const,
      source: "detector",
      fields: { severity, kind, detail: `${kind} at ${ts}` },
    });
    const data: RawRecord[] = [
      { ts: BASE_TS, session_id: "s1", action: "dispatch.start", handle: "coder" },
      // The `info` one arrives LAST in time, so recency alone would float it.
      det("2026-01-01T00:00:10Z", "cycle", "warn"),
      det("2026-01-01T00:00:20Z", "cycle", "warn"),
      det("2026-01-01T00:00:50Z", "intra-turn-stall", "info"),
    ];
    const view = runRegions(flowToRenderModel(data), "s1");
    expect(view.signalsLabel).toBe("signals (3)");
    expect(view.signalGroups.map((g) => [g.kind, g.count, g.severity])).toEqual([
      ["cycle", 2, "warn"],
      ["intra-turn-stall", 1, "info"],
    ]);
    // Newest first WITHIN a group.
    expect(view.signalGroups[0].signals.map((x) => x.offsetLabel)).toEqual(["+0:20", "+0:10"]);
  });

  it("no dispatch.start at all falls back to the first record on the session for its name", () => {
    const data: RawRecord[] = [
      { ts: BASE_TS, session_id: "s1", action: "step.start", handle: "fetch-render" },
      { ts: "2026-01-01T00:00:05Z", session_id: "s1", action: "step.complete" },
    ];
    const view = runRegions(flowToRenderModel(data), "s1");
    expect(view.header.role).toBe("FETCH-RENDER");
    // The step's own terminal closes it (`lib/lifecycle.ts`): the page says
    // what the mission graph says about the same step.
    expect(view.header.pillLabel).toBe("COMPLETE");
  });

  it("(operator, 2026-09-05) the CTX tile splits label/value/sub — the label never restates the value", () => {
    // The quirk: `CTX PEAK 19K / 262.144K WINDOW` was the LABEL, sitting
    // directly under a VALUE tile that already printed `19K` once. The
    // fixed anatomy: `label` names the number, `value` IS the number, `sub`
    // carries the window ceiling — and none of the three repeats another.
    const data: RawRecord[] = [
      { ts: BASE_TS, session_id: "s1", action: "dispatch.start", handle: "coder" },
      { ts: "2026-01-01T00:01:00Z", session_id: "s1", category: "telemetry", source: "context", fields: { max: 100000, used: 20000 } },
      { ts: "2026-01-01T00:02:00Z", session_id: "s1", category: "telemetry", source: "context", fields: { max: 100000, used: 45000 } },
      { ts: "2026-01-01T00:03:00Z", session_id: "s1", action: "dispatch.complete", payload: {} },
    ];
    const view = runRegions(flowToRenderModel(data), "s1");
    const ctx = view.metrics.find((m) => m.label.startsWith("CTX"));
    expect(ctx?.label).toBe("CTX PEAK");
    expect(ctx?.value).toBe("45.00k"); // done -> headline is peak, not the last sample
    expect(ctx?.sub).toBe("of 100.00k");
    // The defect, stated as an assertion: the label must never contain the
    // value it sits beside.
    expect(ctx?.label).not.toContain(ctx?.value ?? "\0");
  });

  it("(operator, 2026-09-05) a LIVE ctx tile names the current value, with the peak-so-far and the window in sub", () => {
    const data: RawRecord[] = [
      { ts: BASE_TS, session_id: "s1", action: "dispatch.start", handle: "coder" },
      { ts: "2026-01-01T00:01:00Z", session_id: "s1", category: "telemetry", source: "context", fields: { max: 262144, used: 20000 } },
      { ts: "2026-01-01T00:02:00Z", session_id: "s1", category: "telemetry", source: "context", fields: { max: 262144, used: 19000 } },
      // No dispatch.complete — still running.
    ];
    const view = runRegions(flowToRenderModel(data), "s1");
    const ctx = view.metrics.find((m) => m.label.startsWith("CTX"));
    expect(ctx?.label).toBe("CTX NOW");
    expect(ctx?.value).toBe("19.00k"); // live -> headline is the LAST sample, not the peak
    expect(ctx?.sub).toBe("peak 20.00k · of 262.14k"); // 262144 -> "262.00k", the bug's exact number
    expect(ctx?.label).not.toContain(ctx?.value ?? "\0");
  });

  it("no metric tile's label contains its own value (the shape of the CTX quirk, checked for every tile)", () => {
    // Reuses the recorded, real-corpus completed run from the byte-parity
    // fixture above plus a live context stream, so TURNS/TOKENS IN/TOKENS
    // OUT/WALL CLOCK/CTX are all populated with real values — not just CTX,
    // which is the one this quirk was found on but not the only one that
    // could grow the same defect.
    const data: RawRecord[] = [
      {
        ts: BASE_TS,
        session_id: "s1",
        action: "dispatch.start",
        handle: "darkmux/coder",
        model: "darkmux:qwen3-coder",
        payload: { image: "darkmux-runtime:latest", workspace: "/tmp/wt", prompt_chars: 500 },
      },
      { ts: "2026-01-01T00:01:00Z", session_id: "s1", category: "telemetry", source: "context", fields: { max: 262144, used: 19000 } },
      { ts: "2026-01-01T00:05:00Z", session_id: "s1", action: "dispatch.turn", payload: { turn_seq: 3 } },
      { ts: "2026-01-01T00:05:30Z", session_id: "s1", category: "telemetry", source: "tokens", payload: { prompt_tokens: 50000, completion_tokens: 3000 } },
      { ts: "2026-01-01T00:10:00Z", session_id: "s1", action: "dispatch.complete", payload: { prompt_tokens: 50000, completion_tokens: 3000 } },
    ];
    const view = runRegions(flowToRenderModel(data), "s1");
    // A real assertion, not a vacuous loop: fail loudly if the fixture
    // didn't actually populate the tiles this test exists to check.
    expect(view.metrics.map((m) => m.label)).toEqual(
      expect.arrayContaining(["TURNS", "TOOL CALLS", "TOKENS IN", "TOKENS OUT", "CTX PEAK", "ACTIVE TIME"]),
    );
    for (const m of view.metrics) {
      if (m.value === "—" || m.value === "") continue; // a placeholder can't "restate" anything
      expect(m.label, `label "${m.label}" must not restate value "${m.value}"`).not.toContain(m.value);
    }
  });

  // (#1945 review) The mission drill-out was entirely unpinned: deleting the
  // `href:` line left 967/967 green, and parity cannot reach it either — that
  // corpus's only start record is `step start`, so `d` is null and the brief
  // renders route+timing with no mission row at all.
  it("a dispatch carrying a mission_id gets a clickable drill-out to the mission", () => {
    const data = [
      {
        ts: "2026-01-01T00:00:00Z",
        session_id: "s2",
        action: "dispatch.start",
        mission_id: "m-42",
        phase_id: "p1",
        payload: { role: "coder" },
      },
    ] as never[];
    const view = runRegions(flowToRenderModel(data), "s2");

    const label = view.briefLines.find((e) => e.text === "mission");
    expect(label?.kind).toBe("label");

    const value = view.briefLines.find((e) => e.text.startsWith("m-42"));
    expect(value?.kind).toBe("value");
    expect(value?.text).toBe("m-42 · phase p1");
    // The route the viewer actually understands (`lib/route.ts` -> kind
    // "mission"), with the id encoded the same way CatalogPanel encodes it.
    expect(value?.href).toBe("#mission=m-42");
  });

  it("a dispatch with no mission_id renders no mission row", () => {
    const data = [
      {
        ts: "2026-01-01T00:00:00Z",
        session_id: "s3",
        action: "dispatch.start",
        payload: { role: "coder" },
      },
    ] as never[];
    const view = runRegions(flowToRenderModel(data), "s3");
    expect(view.briefLines.some((e) => e.text === "mission")).toBe(false);
    expect(view.briefLines.some((e) => e.href?.startsWith("#mission="))).toBe(false);
  });

  // (#2887) The central defect this packet fixes: a run the degeneracy gate
  // flagged must never read CLEAN. Fixture mirrors the forwarder's real
  // output shape (`category=telemetry, source=detector, action=telemetry.
  // detector, fields.kind="repetition"`).
  it("(#2887) a degenerate gate observation forwarded to flow makes the run NOT read CLEAN", () => {
    const data: RawRecord[] = [
      { ts: BASE_TS, session_id: "s1", action: "dispatch.start", handle: "coder" },
      {
        ts: "2026-01-01T00:01:00Z",
        session_id: "s1",
        category: "telemetry",
        source: "detector",
        action: "telemetry.detector",
        fields: {
          kind: "repetition",
          severity: "warn",
          detail: "observation 17: tail_ratio=0.242 over 68000 characters — the degeneracy gate judged this repeating (#2836) and ended the call",
          turn_seq: 14,
          observation: 17,
          tail_ratio: 0.242,
          slice_chars: 68000,
          policy: "enforce",
          acted: true,
        },
      },
      { ts: "2026-01-01T00:02:00Z", session_id: "s1", action: "dispatch.complete", payload: {} },
    ];
    const view = runRegions(flowToRenderModel(data), "s1");
    expect(view.signalGroups.length).toBeGreaterThan(0);
    expect(view.signalGroups.find((g) => g.kind === "repetition")).toBeDefined();
    expect(view.signalGroups.find((g) => g.kind === "repetition")?.severity).toBe("warn");
  });

  // (#2887) Companion to the above: under `observe` policy the record still
  // flags (never CLEAN) but its wording says so was NOT enforced — the
  // operator-visible distinction the issue asks for.
  it("(#2887) an observe-policy gate finding reads 'recorded, not concluded', never CLEAN", () => {
    const data: RawRecord[] = [
      { ts: BASE_TS, session_id: "s1", action: "dispatch.start", handle: "coder" },
      {
        ts: "2026-01-01T00:01:00Z",
        session_id: "s1",
        category: "telemetry",
        source: "detector",
        action: "telemetry.detector",
        fields: {
          kind: "repetition",
          severity: "warn",
          detail: "observation 17: tail_ratio=0.242 over 68000 characters — the degeneracy gate judged this repeating (#2836) — flagged (observed), not enforced",
          turn_seq: 14,
          observation: 17,
          tail_ratio: 0.242,
          slice_chars: 68000,
          policy: "observe",
          acted: false,
        },
      },
    ];
    const view = runRegions(flowToRenderModel(data), "s1");
    expect(view.signalGroups.find((g) => g.kind === "repetition")).toBeDefined();
    const sig = view.signalGroups.find((g) => g.kind === "repetition")!.signals[0];
    // (#2947) An archived pre-4.0 `observe` run reads as `record`.
    expect(sig.detail).toMatch(/recorded, not concluded/);
  });

  // (#2887) A reasoning checkpoint that WOULD have concluded under an
  // observe policy — `verdict:"continue"`, `would_conclude:true` — must
  // also flag, worded as observed, even though the harness let the turn
  // keep going. `dispatch.checkpoint` DOES reach the flow stream already
  // (unlike the gate above); the defect here was that nothing counted it.
  it("(#2887) a would-conclude checkpoint under observe policy flags as repetition (observed)", () => {
    const data: RawRecord[] = [
      { ts: BASE_TS, session_id: "s1", action: "dispatch.start", handle: "coder" },
      {
        ts: "2026-01-01T00:01:00Z",
        session_id: "s1",
        action: "dispatch.checkpoint",
        fields: {
          turn_seq: 2,
          checkpoint: 1,
          slice_tokens: 32000,
          tail_ratio: 0.2026,
          verdict: "continue",
          policy: "observe",
          would_conclude: true,
        },
      },
    ];
    const view = runRegions(flowToRenderModel(data), "s1");
    const group = view.signalGroups.find((g) => g.kind === "repetition");
    expect(group).toBeDefined();
    expect(group!.signals[0].detail).toMatch(/recorded, not concluded/);
  });

  // (#2947) The 4.0 vocabulary: `record` reads "recorded, not concluded" and
  // `warn` reads "warned, not concluded" — never CLEAN, never "ended it".
  it("(#2947) record and warn policy checkpoints flag, worded by what the policy did", () => {
    for (const [policy, want] of [["record", /recorded, not concluded/], ["warn", /warned, not concluded/]] as const) {
      const data: RawRecord[] = [
        { ts: BASE_TS, session_id: "s1", action: "dispatch.start", handle: "coder" },
        {
          ts: "2026-01-01T00:01:00Z",
          session_id: "s1",
          action: "dispatch.checkpoint",
          fields: {
            turn_seq: 2,
            checkpoint: 1,
            slice_tokens: 32000,
            tail_ratio: 0.2,
            verdict: "continue",
            policy,
            would_conclude: true,
          },
        },
      ];
      const view = runRegions(flowToRenderModel(data), "s1");
      const group = view.signalGroups.find((g) => g.kind === "repetition");
      expect(group).toBeDefined();
      expect(group!.signals[0].detail).toMatch(want);
      expect(group!.signals[0].detail).not.toMatch(/ended it/);
    }
  });

  // (#2887) The paired case: a checkpoint that actually CONCLUDED
  // (`verdict:"conclude"`, `enforce` policy) flags too, worded as acted —
  // exercising the `acted` branch of the checkpoint wording, not just the
  // observe branch above.
  it("(#2887) a concluded checkpoint under enforce policy flags as repetition, worded as acted (not observed)", () => {
    const data: RawRecord[] = [
      { ts: BASE_TS, session_id: "s1", action: "dispatch.start", handle: "coder" },
      {
        ts: "2026-01-01T00:01:00Z",
        session_id: "s1",
        action: "dispatch.checkpoint",
        fields: {
          turn_seq: 2,
          checkpoint: 1,
          slice_tokens: 32000,
          tail_ratio: 0.05,
          verdict: "conclude",
          policy: "enforce",
          would_conclude: true,
        },
      },
    ];
    const view = runRegions(flowToRenderModel(data), "s1");
    const group = view.signalGroups.find((g) => g.kind === "repetition");
    expect(group).toBeDefined();
    expect(group!.signals[0].detail).toMatch(/ended it/);
    expect(group!.signals[0].detail).not.toMatch(/not concluded/);
  });

  // (#2887) A checkpoint that never judged the turn repetitive at all
  // (`would_conclude:false`) must NOT flag — otherwise every ordinary
  // checkpoint on a healthy run would light up the SIGNALS card.
  it("(#2887) a checkpoint with would_conclude:false does not flag", () => {
    const data: RawRecord[] = [
      { ts: BASE_TS, session_id: "s1", action: "dispatch.start", handle: "coder" },
      {
        ts: "2026-01-01T00:01:00Z",
        session_id: "s1",
        action: "dispatch.checkpoint",
        fields: {
          turn_seq: 2,
          checkpoint: 1,
          slice_tokens: 32000,
          tail_ratio: 0.9,
          verdict: "continue",
          policy: "enforce",
          would_conclude: false,
        },
      },
    ];
    const view = runRegions(flowToRenderModel(data), "s1");
    expect(view.signalGroups.find((g) => g.kind === "repetition")).toBeUndefined();
  });

  // (#2887 F1, fix-pass) A HISTORICAL checkpoint from before #2846 shipped
  // `would_conclude` at all — only `verdict` exists. 85 real sessions on
  // this machine have this exact shape, 53 with no detector record at all,
  // so `verdict==="conclude"` alone must still flag; the old
  // `would_conclude !== true` filter read every one of them as CLEAN with
  // "repetition" ticked.
  it("(#2887 F1) a historical checkpoint with verdict:conclude and NO would_conclude key still flags", () => {
    const data: RawRecord[] = [
      { ts: BASE_TS, session_id: "s1", action: "dispatch.start", handle: "coder" },
      {
        ts: "2026-01-01T00:01:00Z",
        session_id: "s1",
        action: "dispatch.checkpoint",
        fields: {
          turn_seq: 2,
          checkpoint: 1,
          slice_tokens: 32000,
          tail_ratio: 0.05,
          verdict: "conclude",
          // no `would_conclude`, no `policy` — the pre-#2846 shape.
        },
      },
    ];
    const view = runRegions(flowToRenderModel(data), "s1");
    const group = view.signalGroups.find((g) => g.kind === "repetition");
    expect(group).toBeDefined();
    expect(group!.signals[0].detail).toMatch(/ended it/);
  });

  // (#2887 F2) Under a run-level policy of `off` (read from `dispatch.
  // start`'s `payload.bounds.detection_degeneracy_policy.value`), the gate
  // never ran — `repetitionOff` must be true, and even a STRAY
  // repetition-shaped record in the window (a policy flipped mid-
  // investigation, a malformed fixture) must not manufacture a finding for
  // a detector that measured nothing.
  it("(#2887 F2) run-level policy 'off' suppresses repetition entirely and sets repetitionOff", () => {
    const data: RawRecord[] = [
      {
        ts: BASE_TS,
        session_id: "s1",
        action: "dispatch.start",
        handle: "coder",
        fields: { bounds: { detection_degeneracy_policy: { value: "off", source: "config" } } },
      },
      {
        ts: "2026-01-01T00:01:00Z",
        session_id: "s1",
        category: "telemetry",
        source: "detector",
        action: "telemetry.detector",
        fields: {
          kind: "repetition", severity: "warn", detail: "stray record",
          turn_seq: 5, policy: "enforce", acted: true,
        },
      },
    ];
    const view = runRegions(flowToRenderModel(data), "s1");
    expect(view.repetitionOff).toBe(true);
    expect(view.signalGroups.find((g) => g.kind === "repetition")).toBeUndefined();
  });

  // (#2887 F2) A run-level policy that IS armed (`enforce`/`observe`) must
  // read `repetitionOff:false` — the false case covers BOTH "ran and found
  // nothing" and "unknown", so a run with real findings under enforce must
  // not read as off.
  it("(#2887 F2) run-level policy 'enforce' does not set repetitionOff", () => {
    const data: RawRecord[] = [
      {
        ts: BASE_TS,
        session_id: "s1",
        action: "dispatch.start",
        handle: "coder",
        fields: { bounds: { detection_degeneracy_policy: { value: "enforce", source: "config" } } },
      },
    ];
    const view = runRegions(flowToRenderModel(data), "s1");
    expect(view.repetitionOff).toBe(false);
  });

  // (#2887 F2) The run-level policy is PREFERRED for the observed/enforced
  // wording over a record's own (possibly absent) `policy` field — here the
  // gate observation carries no `policy` of its own (an older-runtime
  // shape), but the run's `dispatch.start` says `observe`, so the wording
  // must still read as observed-not-enforced rather than falling through to
  // the bare "judged repeating" sentence.
  it("(#2887 F2) run-level policy fills in wording when the record's own policy is absent", () => {
    const data: RawRecord[] = [
      {
        ts: BASE_TS,
        session_id: "s1",
        action: "dispatch.start",
        handle: "coder",
        fields: { bounds: { detection_degeneracy_policy: { value: "observe", source: "config" } } },
      },
      {
        ts: "2026-01-01T00:01:00Z",
        session_id: "s1",
        category: "telemetry",
        source: "detector",
        action: "telemetry.detector",
        fields: {
          kind: "repetition", severity: "warn", detail: "no policy on the record itself",
          turn_seq: 5, acted: false,
        },
      },
    ];
    const view = runRegions(flowToRenderModel(data), "s1");
    const group = view.signalGroups.find((g) => g.kind === "repetition");
    expect(group).toBeDefined();
    expect(group!.signals[0].detail).toMatch(/recorded, not concluded/);
  });

  // (#2887 F4, fixed per a fresh reviewer's N1, gate fields fixed per F2)
  // Built from the REAL enforce-policy trajectory
  // (`~/.darkmux/runs/refresh-rotation-splash-qwen36-1790241677-1/
  // trajectory.jsonl`, 2026-09-24 bake-off, read-only — never modified):
  // 3 cuts total — turn_seq 2 cut once (one degenerate observation, one
  // abort, one concluding checkpoint), turn_seq 3 cut TWICE (a
  // continuation after the first cut, so two of each). That is 9 raw
  // signal-bearing records across only 2 DISTINCT turns. Grouped by turn,
  // the SIGNALS card must show exactly ONE "repetition" group with count
  // 2 — not 9, not 3.
  //
  // N1: the FIRST version of this test built `ts` as
  // `` `2026-01-01T00:0${observation}:00Z` ``, and observation numbers 14
  // and 17 produced the literal string `"2026-01-01T00:014:00Z"` — an
  // invalid minute component. `Date.parse` on that returns `NaN`, and
  // `runRegions`'s `visible = data.filter((r) => T(r.ts) <= nowMs)` drops
  // any record whose `ts` doesn't parse (`NaN <= nowMs` is always false),
  // so 4 of the 6 gate records never reached `mergeTurn` at all — the
  // three checkpoint records (a FIXED, always-valid `"...:05:00Z"`
  // literal) were carrying the whole assertion. Proven vacuous: keying
  // `mergeTurn` on `f.observation` instead of `f.turn_seq` left every one
  // of the 105 UI tests green, because the gate records that would have
  // exposed the wrong key were silently absent from `visible`.
  //
  // The fix uses the trajectory's OWN epoch-ms timestamps (`ts` fields on
  // the real `dispatch.gate.observation`/`dispatch.gate.abort`/
  // `dispatch.checkpoint` lines), converted to ISO — real values, not a
  // template that can silently overflow a field again.
  //
  // F2 (second review pass): this trajectory was recorded BEFORE the
  // runtime was changed to stamp `policy`/`acted` on the gate's own
  // events (verified against the raw file: its `dispatch.gate.observation`
  // / `dispatch.gate.abort` lines carry neither key at all — only
  // `observation`, `slice_chars`, `tail_ratio`/`degenerate` or
  // `generated_chars`/`tool_call_in_flight`). The CURRENT host forwarder
  // passes `policy`/`acted` through VERBATIM from the trajectory event, so
  // fed this real (pre-stamp) trajectory it forwards them as explicit
  // `null` — the gate fixtures below carry NEITHER field, matching that
  // real shape. (The checkpoint fields `policy`/`would_conclude` DO stay,
  // correctly — those predate this run by #2846, well before #2887, and
  // the real trajectory's checkpoint lines carry them.) A companion test
  // right after this one covers the OPPOSITE case: a run recorded by the
  // runtime AFTER it started stamping the gate's own `policy`/`acted`.
  it("(#2887 F4) real enforce trajectory shape: 3 cuts across 2 turns collapse to one group, count 2", () => {
    const gateRecord = (turnSeq: number, observation: number, tsMs: number) => ({
      ts: new Date(tsMs).toISOString(),
      session_id: "s1",
      category: "telemetry" as const,
      source: "detector" as const,
      action: "telemetry.detector",
      handle: "coder",
      fields: {
        kind: "repetition", severity: "warn",
        detail: `observation ${observation}: judged repeating`,
        turn_seq: turnSeq, observation,
        // No `policy`/`acted` — this trajectory predates the runtime
        // stamping either on a gate event (see the test's own doc above).
      },
    });
    const abortRecord = (turnSeq: number, observation: number, tsMs: number) => ({
      // The real trajectory's abort record shares the observation's
      // millisecond exactly (`ts` is whole-second-truncated on the wire in
      // practice, but this fixture keeps the source file's own values).
      ts: new Date(tsMs).toISOString(),
      session_id: "s1",
      category: "telemetry" as const,
      source: "detector" as const,
      action: "telemetry.detector",
      handle: "coder",
      fields: {
        kind: "repetition", severity: "warn",
        detail: `observation ${observation}: ended the call`,
        turn_seq: turnSeq, observation,
        // (#2887 N4/F2) Only a real `dispatch.gate.abort` ever carries
        // this — it is the signal `mergeTurn` uses to count DISTINCT cuts
        // without double-counting the degenerate OBSERVATION for the same
        // moment, and (F2) the ONLY signal it relies on: an abort's own
        // existence is the acted outcome, whether or not `acted` itself is
        // present on the record.
        generated_chars: 8000,
      },
    });
    const checkpointRecord = (turnSeq: number, tsMs: number) => ({
      ts: new Date(tsMs).toISOString(),
      session_id: "s1",
      action: "dispatch.checkpoint",
      handle: "coder",
      fields: { turn_seq: turnSeq, verdict: "conclude", would_conclude: true, policy: "enforce" },
    });
    const data: RawRecord[] = [
      { ts: new Date(1790241677181).toISOString(), session_id: "s1", action: "dispatch.start", handle: "coder" },
      // turn_seq 2: one cut. Real ts from the trajectory's own lines.
      gateRecord(2, 14, 1790241731958),
      abortRecord(2, 14, 1790241731958),
      checkpointRecord(2, 1790241731962),
      // turn_seq 3: two cuts (a continuation after the first).
      gateRecord(3, 17, 1790241807319),
      abortRecord(3, 17, 1790241807319),
      checkpointRecord(3, 1790241807323),
      gateRecord(3, 3, 1790241856862),
      abortRecord(3, 3, 1790241856862),
      checkpointRecord(3, 1790241856867),
    ];
    const view = runRegions(flowToRenderModel(data), "s1");
    const group = view.signalGroups.find((g) => g.kind === "repetition");
    expect(group).toBeDefined();
    expect(group!.count).toBe(2);
    expect(group!.signals).toHaveLength(2);
    const turnsNamed = group!.signals.map((s) => s.detail).sort();
    expect(turnsNamed[0]).toMatch(/turn 2/);
    expect(turnsNamed[1]).toMatch(/turn 3/);
    // (#2887 N4) turn_seq 2 was cut ONCE — no "N×" clause; turn_seq 3 was
    // cut TWICE (a continuation after the first abort) — "2×".
    const turn2 = group!.signals.find((s) => s.detail.includes("turn 2"))!;
    const turn3 = group!.signals.find((s) => s.detail.includes("turn 3"))!;
    expect(turn2.detail).not.toMatch(/×/);
    expect(turn3.detail).toMatch(/2×/);
    // Both were ended by the GATE (an abort record contributed), so both
    // cite #2836, not the checkpoint's #1221.
    expect(turn2.detail).toMatch(/#2836/);
    expect(turn3.detail).toMatch(/#2836/);
  });

  // (#2887 F2, second review pass) The OTHER case: a run recorded by a
  // runtime AFTER it started stamping `policy`/`acted` on the gate's own
  // trajectory events. Same shape as the real-trajectory test above (one
  // cut on turn 2, two cuts on turn 3), but the gate records carry the
  // stamped fields explicitly — confirms the counting/acted logic gives
  // the SAME answer whether or not the fields are present, since it must
  // never depend on `acted` being there (that was the exact bug: an
  // abort's own existence — `generated_chars != null` — is what proves the
  // call ended, not the newer `acted` field, which older runtimes and
  // hosts alike may still forward as `null`).
  it("(#2887 F2) a run with the runtime's stamped policy/acted fields counts and cites the same as the historical shape", () => {
    const gateRecord = (turnSeq: number, observation: number, tsMs: number) => ({
      ts: new Date(tsMs).toISOString(),
      session_id: "s1",
      category: "telemetry" as const,
      source: "detector" as const,
      action: "telemetry.detector",
      handle: "coder",
      fields: {
        kind: "repetition", severity: "warn",
        detail: `observation ${observation}: judged repeating`,
        turn_seq: turnSeq, observation, policy: "enforce", acted: true,
      },
    });
    const abortRecord = (turnSeq: number, observation: number, tsMs: number) => ({
      ts: new Date(tsMs).toISOString(),
      session_id: "s1",
      category: "telemetry" as const,
      source: "detector" as const,
      action: "telemetry.detector",
      handle: "coder",
      fields: {
        kind: "repetition", severity: "warn",
        detail: `observation ${observation}: ended the call`,
        turn_seq: turnSeq, observation, policy: "enforce", acted: true,
        generated_chars: 8000,
      },
    });
    const checkpointRecord = (turnSeq: number, tsMs: number) => ({
      ts: new Date(tsMs).toISOString(),
      session_id: "s1",
      action: "dispatch.checkpoint",
      handle: "coder",
      fields: { turn_seq: turnSeq, verdict: "conclude", would_conclude: true, policy: "enforce" },
    });
    const data: RawRecord[] = [
      { ts: new Date(1790241677181).toISOString(), session_id: "s1", action: "dispatch.start", handle: "coder" },
      gateRecord(2, 14, 1790241731958),
      abortRecord(2, 14, 1790241731958),
      checkpointRecord(2, 1790241731962),
      gateRecord(3, 17, 1790241807319),
      abortRecord(3, 17, 1790241807319),
      checkpointRecord(3, 1790241807323),
      gateRecord(3, 3, 1790241856862),
      abortRecord(3, 3, 1790241856862),
      checkpointRecord(3, 1790241856867),
    ];
    const view = runRegions(flowToRenderModel(data), "s1");
    const group = view.signalGroups.find((g) => g.kind === "repetition");
    expect(group).toBeDefined();
    expect(group!.count).toBe(2);
    const turn2 = group!.signals.find((s) => s.detail.includes("turn 2"))!;
    const turn3 = group!.signals.find((s) => s.detail.includes("turn 3"))!;
    expect(turn2.detail).not.toMatch(/×/);
    expect(turn3.detail).toMatch(/2×/);
    expect(turn2.detail).toMatch(/#2836/);
    expect(turn3.detail).toMatch(/#2836/);
  });

  // (#2887 N3) A dispatch session id is TASK-scoped — sibling seats fanned
  // out within one task can share ONE session_id, so two DIFFERENT seats
  // can each be on their own "turn 2" concurrently. Keying only on
  // turn_seq would collapse them into one finding, hiding that TWO
  // distinct executions were flagged. `handle` + `payload.step_id`
  // distinguish the seats even though `session_id` cannot.
  it("(#2887 N3) two sibling seats sharing a session each flag their own turn 2 as SEPARATE findings", () => {
    const data: RawRecord[] = [
      { ts: BASE_TS, session_id: "s1", action: "dispatch.start", handle: "coder" },
      {
        ts: "2026-01-01T00:01:00Z", session_id: "s1", category: "telemetry", source: "detector",
        action: "telemetry.detector", handle: "reviewer",
        fields: { kind: "repetition", severity: "warn", detail: "seat A", turn_seq: 2, step_id: "step-a", policy: "enforce", acted: true, generated_chars: 100 },
      },
      {
        ts: "2026-01-01T00:01:05Z", session_id: "s1", category: "telemetry", source: "detector",
        action: "telemetry.detector", handle: "reviewer",
        fields: { kind: "repetition", severity: "warn", detail: "seat B", turn_seq: 2, step_id: "step-b", policy: "enforce", acted: true, generated_chars: 100 },
      },
    ];
    const view = runRegions(flowToRenderModel(data), "s1");
    const group = view.signalGroups.find((g) => g.kind === "repetition");
    expect(group).toBeDefined();
    expect(group!.count).toBe(2);
    expect(group!.signals).toHaveLength(2);
  });

  // (#2887 N3) Records with NO turn_seq at all must not collapse into one
  // shared "turn ?" bucket — a malformed/older record naming no turn is
  // still real evidence, and merging two unrelated ones would either lose
  // one entirely or falsely combine their gate-abort counts.
  it("(#2887 N3) records with no turn_seq stay as separate findings, not one shared 'turn ?' group", () => {
    const data: RawRecord[] = [
      { ts: BASE_TS, session_id: "s1", action: "dispatch.start", handle: "coder" },
      {
        ts: "2026-01-01T00:01:00Z", session_id: "s1", category: "telemetry", source: "detector",
        action: "telemetry.detector", handle: "coder",
        fields: { kind: "repetition", severity: "warn", detail: "no turn_seq A", policy: "enforce", acted: true, generated_chars: 100 },
      },
      {
        ts: "2026-01-01T00:02:00Z", session_id: "s1", category: "telemetry", source: "detector",
        action: "telemetry.detector", handle: "coder",
        fields: { kind: "repetition", severity: "warn", detail: "no turn_seq B", policy: "enforce", acted: true, generated_chars: 100 },
      },
    ];
    const view = runRegions(flowToRenderModel(data), "s1");
    const group = view.signalGroups.find((g) => g.kind === "repetition");
    expect(group).toBeDefined();
    expect(group!.count).toBe(2);
    expect(group!.signals).toHaveLength(2);
  });

  // (#2887 N4) A turn flagged ONLY by the reasoning check-in's own
  // post-hoc judge (no gate-sourced record at all for that turn) must cite
  // #1221, not #2836 — the two are independent detectors.
  it("(#2887 N4) a checkpoint-only flag cites #1221, not the gate's #2836", () => {
    const data: RawRecord[] = [
      { ts: BASE_TS, session_id: "s1", action: "dispatch.start", handle: "coder" },
      {
        ts: "2026-01-01T00:01:00Z", session_id: "s1", action: "dispatch.checkpoint", handle: "coder",
        fields: { turn_seq: 9, checkpoint: 1, tail_ratio: 0.05, verdict: "conclude", would_conclude: true, policy: "enforce" },
      },
    ];
    const view = runRegions(flowToRenderModel(data), "s1");
    const group = view.signalGroups.find((g) => g.kind === "repetition");
    expect(group).toBeDefined();
    expect(group!.signals[0].detail).toMatch(/#1221/);
    expect(group!.signals[0].detail).not.toMatch(/#2836/);
  });

  // (#2887 N2) A pre-1.56 session shape: `dispatch.start` carries no
  // `flow_schema` key at all (every run before this field existed). The
  // card must NOT claim the gate looked and found nothing.
  it("(#2887 N2) a run with no flow_schema on dispatch.start reads repetitionRecorded:false", () => {
    const data: RawRecord[] = [
      { ts: BASE_TS, session_id: "s1", action: "dispatch.start", handle: "coder" },
    ];
    const view = runRegions(flowToRenderModel(data), "s1");
    expect(view.repetitionRecorded).toBe(false);
    expect(view.repetitionOff).toBe(false);
  });

  // (#2887 N2) An explicit pre-1.56.0 flow_schema (not just absent) must
  // read the same way — "too old" and "absent" are the same case.
  it("(#2887 N2) a run with flow_schema below 1.56.0 reads repetitionRecorded:false", () => {
    const data: RawRecord[] = [
      {
        ts: BASE_TS, session_id: "s1", action: "dispatch.start", handle: "coder",
        fields: { flow_schema: "1.55.0" },
      },
    ];
    const view = runRegions(flowToRenderModel(data), "s1");
    expect(view.repetitionRecorded).toBe(false);
  });

  // (#2887 N2) A run recorded at 1.56.0 or later — the checklist may
  // legitimately claim the gate looked and found nothing.
  it("(#2887 N2) a run with flow_schema 1.56.0 or later reads repetitionRecorded:true", () => {
    const data: RawRecord[] = [
      {
        ts: BASE_TS, session_id: "s1", action: "dispatch.start", handle: "coder",
        fields: { flow_schema: "1.56.0" },
      },
    ];
    const view = runRegions(flowToRenderModel(data), "s1");
    expect(view.repetitionRecorded).toBe(true);

    const later: RawRecord[] = [
      {
        ts: BASE_TS, session_id: "s1", action: "dispatch.start", handle: "coder",
        fields: { flow_schema: "1.60.2" },
      },
    ];
    expect(runRegions(flowToRenderModel(later), "s1").repetitionRecorded).toBe(true);
  });

  // (#2887 N2) `"1.9.0"` must read as GREATER than `"1.56.0"` — a plain
  // string compare gets this backwards (`'9' < '5'`... no, `'9' > '5'` as
  // characters, but `"1.56.0" < "1.9.0"` lexicographically is still WRONG
  // because it compares the second component as strings "56" vs "9", and
  // "5" < "9" puts 1.56.0 after 1.9.0 alphabetically despite 56 > 9
  // numerically) unless components are compared as numbers.
  it("(#2887 N2) version comparison is numeric per component, not lexicographic", () => {
    const data: RawRecord[] = [
      {
        ts: BASE_TS, session_id: "s1", action: "dispatch.start", handle: "coder",
        fields: { flow_schema: "1.9.0" },
      },
    ];
    // 1.9.0 < 1.56.0 numerically (minor 9 < minor 56) — must read as NOT
    // recorded, even though "1.9.0" > "1.56.0" as a bare string compare.
    expect(runRegions(flowToRenderModel(data), "s1").repetitionRecorded).toBe(false);
  });

});

// (#2890) The MODEL section is one container: the scope as hero, then a
// collection grid of turns, tool calls, active time, tokens in, tokens out and
// context. Tool calls and active time come up from SYSTEM (no duplicates),
// thermal rest rides under active time, and a finished run's rate lives in the
// scope, not in a TOK/S tile.
describe("runRegions — MODEL section content (#2890)", () => {
  const BASE_TS = "2026-01-01T00:00:00Z";
  const labelsOf = (view: ReturnType<typeof runRegions>, scope: "model" | "system") =>
    view.metricScope[scope].map((i) => view.metrics[i].label);
  const tool = (ts: string, name: string, extra: Record<string, unknown> = {}): RawRecord =>
    ({ ts, session_id: "s1", action: "dispatch.tool", payload: { tool_name: name, ok: true, outcome: "ok", ...extra } }) as unknown as RawRecord;

  const finishedRun = (): RawRecord[] =>
    [
      { ts: BASE_TS, session_id: "s1", action: "dispatch.start", handle: "coder", payload: { bounds: { thermal_pacing_enabled: { value: true } } } },
      { ts: "2026-01-01T00:00:04Z", session_id: "s1", action: "dispatch.turn", payload: { turn_seq: 1, tool_calls_count: 3, generation_ms: 2_500 } },
      { ts: "2026-01-01T00:00:04Z", session_id: "s1", category: "telemetry", source: "tokens", action: "telemetry.tokens", payload: { turn_seq: 1, prompt_tokens: 1000, completion_tokens: 200 } },
      { ts: "2026-01-01T00:00:05Z", session_id: "s1", category: "telemetry", source: "context", payload: { used: 30000, max: 100000 } },
      tool("2026-01-01T00:00:05Z", "read"),
      // Ran and exited non-zero: the tool WORKING (#2008), not a failure.
      tool("2026-01-01T00:00:06Z", "bash", { ok: false, outcome: "reported", exit_code: 1 }),
      tool("2026-01-01T00:00:07Z", "edit", { ok: false, outcome: "failed" }),
      { ts: "2026-01-01T00:00:20Z", session_id: "s1", action: "dispatch.rest", payload: { ms: 45000, reason: "thermal-duty-cycle" } },
      { ts: "2026-01-01T00:01:10Z", session_id: "s1", category: "telemetry", source: "context", payload: { used: 12000, max: 100000 } },
      { ts: "2026-01-01T00:10:00Z", session_id: "s1", action: "dispatch.complete", payload: { wall_ms: 600000, rest_ms: 45000, prompt_tokens: 1000, completion_tokens: 200 } },
    ] as RawRecord[];

  /** The run as of `iso`: records after it are not in the page's data yet
   *  (the caller cuts to its clock, live or playback). */
  const asOf = (iso: string) => recordsAsOf(normAll(finishedRun()), Date.parse(iso));

  it("orders the model cells turns, tool calls, active time, tokens in, tokens out, context", () => {
    const view = runRegions(flowToRenderModel(finishedRun()), "s1");
    expect(labelsOf(view, "model")).toEqual(["TURNS", "TOOL CALLS", "ACTIVE TIME", "TOKENS IN", "TOKENS OUT", "CTX PEAK"]);
  });

  it("counts every tool call, and only the ones that could not run as failed", () => {
    const view = runRegions(flowToRenderModel(finishedRun()), "s1");
    const cell = view.metrics.find((m) => m.label === "TOOL CALLS");
    expect(cell?.value).toBe("3");
    expect(cell?.sub).toBe("1 failed");
  });

  it("active time is the run's wall clock minus its rest, as darkmux run stats reports it, with thermal rest under it", () => {
    const view = runRegions(flowToRenderModel(finishedRun()), "s1");
    const cell = view.metrics.find((m) => m.label === "ACTIVE TIME");
    // wall_ms 600000 (10:00) minus rest_ms 45000 (0:45): the CLI's active_ms.
    expect(cell?.value).toBe("9:15");
    expect(cell?.sub).toBe("0:45 thermal rest");
  });

  it("an armed thermal governor that never fired still says so under active time", () => {
    const data = finishedRun().filter((r) => r.action !== ACTION.DispatchRest);
    const view = runRegions(flowToRenderModel(data), "s1");
    expect(view.metrics.find((m) => m.label === "ACTIVE TIME")?.sub).toBe("0:00 thermal rest");
  });

  it("moves wall clock and thermal rest out of SYSTEM: nothing on the page twice", () => {
    const view = runRegions(flowToRenderModel(finishedRun()), "s1");
    const system = labelsOf(view, "system");
    expect(system).not.toContain("WALL CLOCK");
    expect(system).not.toContain("THERMAL REST");
    expect(view.metrics.filter((m) => m.label === "ACTIVE TIME")).toHaveLength(1);
  });

  it("other rest kinds stay SYSTEM tiles", () => {
    const data = [
      ...finishedRun(),
      { ts: "2026-01-01T00:02:00Z", session_id: "s1", action: "dispatch.rest", payload: { ms: 30000, reason: "turn_delay" } } as unknown as RawRecord,
    ];
    const view = runRegions(flowToRenderModel(data), "s1");
    expect(labelsOf(view, "system")).toContain("TURN DELAY");
  });

  it("the context cell carries a bar: now and peak against the window", () => {
    const view = runRegions(flowToRenderModel(finishedRun()), "s1");
    const cell = view.metrics.find((m) => m.label === "CTX PEAK");
    expect(cell?.value).toBe("30.00k");
    expect(cell?.bar).toEqual({ nowPct: 12, peakPct: 30 });
  });

  it("a finished run has no TOK/S tile; the average goes to the scope instead", () => {
    const view = runRegions(flowToRenderModel(finishedRun()), "s1");
    expect(view.metrics.find((m) => m.label === "TOK/S")).toBeUndefined();
    // 200 tokens over 2.5s of generation.
    expect(view.finishedTokRate).toEqual({ average: "80", sub: null });
  });

  it("a live run has no finished average, and a finished one has no live reading", () => {
    const live = runRegions(flowToRenderModel(asOf("2026-01-01T00:00:08Z")), "s1", Date.parse("2026-01-01T00:00:08Z"));
    expect(live.finishedTokRate).toBeNull();
    expect(live.liveTokScope).not.toBeNull();
    const done = runRegions(flowToRenderModel(finishedRun()), "s1");
    expect(done.liveTokScope).toBeNull();
  });

  it("a live run in TOOLS names the RUNNING call's tool for the scope's icon (#2963)", () => {
    // read and bash have completed by 0:06; the third call, edit, runs.
    const named = asOf("2026-01-01T00:00:06Z").map((r) =>
      r.action === ACTION.DispatchTurn ? ({ ...r, payload: { ...(r as unknown as { payload: object }).payload, tool_names: ["read", "bash", "edit"] } } as unknown as RawRecord) : r,
    );
    const live = runRegions(flowToRenderModel(named), "s1", Date.parse("2026-01-01T00:00:06Z"));
    expect(live.liveTokScope).toMatchObject({ state: "tools", toolName: "edit" });
    // With no list, bash (completed) is never named while edit runs.
    const unnamed = runRegions(flowToRenderModel(asOf("2026-01-01T00:00:06Z")), "s1", Date.parse("2026-01-01T00:00:06Z"));
    expect(unnamed.liveTokScope).toMatchObject({ state: "tools" });
    expect(unnamed.liveTokScope?.toolName).toBeUndefined();
  });

  it("a live run's active time counts up, still in MODEL", () => {
    const live = runRegions(flowToRenderModel(asOf("2026-01-01T00:00:08Z")), "s1", Date.parse("2026-01-01T00:00:08Z"));
    const active = live.metrics.find((m) => m.label === "ACTIVE TIME");
    expect(active?.value).toBe("0:08");
    expect(active?.sub).toContain("so far");
  });

  it("a unit with no model work keeps WALL CLOCK in SYSTEM", () => {
    const data: RawRecord[] = [
      { ts: BASE_TS, session_id: "p1", action: "step.start" },
      { ts: "2026-01-01T00:00:30Z", session_id: "p1", action: "session.end" },
    ] as RawRecord[];
    const view = runRegions(flowToRenderModel(data), "p1");
    expect(view.metricScope.model).toEqual([]);
    expect(labelsOf(view, "system")).toContain("WALL CLOCK");
    expect(view.metrics.find((m) => m.label === "ACTIVE TIME")).toBeUndefined();
  });
});

// The MODEL panel's turn count, resident model and speed for a run that made
// ONE model call with no tools (a single-shot dispatch: a radio answer). Its
// only turn record is the `total_turns` its own `dispatch.complete` wrote; the
// container agent loop's `telemetry.runtime` never exists for it.
describe("runRegions: every dispatch path's MODEL panel reads its own dispatch.complete", () => {
  const T0 = "2026-01-01T00:00:00Z";
  const usage = { call_kind: "single_shot", purpose: "work", requested_model: "darkmux:qwen-x", reported_model: "qwen-x", token_source: "provider", prompt_tokens: 5042, completion_tokens: 205 };
  const singleShot = (extra: RawRecord[] = []): RawRecord[] => [
    { ts: T0, session_id: "ss", action: "dispatch.start", handle: "radio", model: "darkmux:qwen-x", payload: { prompt_chars: 100 } },
    { ts: "2026-01-01T00:00:27Z", session_id: "ss", category: "telemetry", source: "tokens", action: "telemetry.tokens", payload: usage },
    ...extra,
    { ts: "2026-01-01T00:00:27Z", session_id: "ss", action: "dispatch.complete", payload: { total_turns: 1, wall_ms: 27071, prompt_tokens: 5042, completion_tokens: 205 } },
  ] as RawRecord[];
  const view = (data: RawRecord[], sid = "ss") => runRegions(flowToRenderModel(data), sid);
  const tile = (v: ReturnType<typeof runRegions>, label: string) => v.metrics.find((m) => m.label === label);

  it("a single-shot run shows the turn count its dispatch.complete recorded", () => {
    expect(tile(view(singleShot()), "TURNS")?.value).toBe("1");
  });

  it("a single-shot run names the model it ran on, marked already resident, when it loaded none", () => {
    const v = view(singleShot());
    expect(v.modelTrackLines).toEqual(["qwen-x · already resident"]);
    expect(v.modelEntries).toBeUndefined();
  });

  it("a single-shot run's speed is the wall-clock average, labeled (no generation timing is recorded for it), and its context stays a dash", () => {
    const v = view(singleShot());
    expect(v.finishedTokRate).toEqual({ average: "8", sub: "avg · wall clock" });
    expect(tile(v, "CONTEXT")?.value).toBe("—");
  });

  it("the turn count is the complete's, not a live count of turn records", () => {
    const data = [
      { ts: T0, session_id: "ag", action: "dispatch.start", handle: "coder", model: "darkmux:m" },
      { ts: "2026-01-01T00:00:05Z", session_id: "ag", action: "dispatch.turn", payload: { turn_seq: 3 } },
      { ts: "2026-01-01T00:00:09Z", session_id: "ag", action: "dispatch.complete", payload: { total_turns: 4 } },
    ] as RawRecord[];
    expect(tile(view(data, "ag"), "TURNS")?.value).toBe("4");
  });

  it("an agent run still in progress counts its turns so far (no complete yet)", () => {
    const data = [
      { ts: T0, session_id: "ag", action: "dispatch.start", handle: "coder", model: "darkmux:m" },
      { ts: "2026-01-01T00:00:05Z", session_id: "ag", action: "dispatch.turn", payload: { turn_seq: 3 } },
    ] as RawRecord[];
    expect(tile(view(data, "ag"), "TURNS")?.value).toBe("3");
  });

  it("a run that loaded a model lists that load, never the already-resident line", () => {
    const load = { ts: "2026-01-01T00:00:01Z", session_id: "ss", category: "telemetry", source: "lms", fields: { event: "load", model: "qwen-x", gb: 20 } } as unknown as RawRecord;
    const v = view(singleShot([load]));
    expect(v.modelTrackLines).toEqual(["qwen-x · 20GB · primary"]);
  });

  it("the model it ran on is the one dispatch.start names, even where a usage record reports another", () => {
    const data = singleShot().map((r) =>
      r.action === "telemetry.tokens" ? ({ ...r, payload: { ...usage, reported_model: "some-alias", requested_model: "darkmux:other" } } as RawRecord) : r,
    );
    expect(view(data).modelTrackLines).toEqual(["qwen-x · already resident"]);
  });

  it("a run that has only started does not claim its model is resident yet", () => {
    const data = [{ ts: T0, session_id: "ns", action: "dispatch.start", handle: "coder", model: "darkmux:qwen-x" }] as RawRecord[];
    expect(view(data, "ns").modelTrackLines).toEqual(["no telemetry yet"]);
  });

  it("a step-kind single-shot's turn count comes from its own terminal too", () => {
    const data = singleShot().map((r) => (r.action === "dispatch.complete" ? ({ ...r, payload: { total_turns: 1 } } as RawRecord) : r));
    expect(tile(view(data), "TURNS")?.value).toBe("1");
  });

  it("a run with no model telemetry still says no telemetry yet, with a dash for turns", () => {
    const data = [{ ts: T0, session_id: "ns", action: "dispatch.start", handle: "radio" }] as RawRecord[];
    const v = view(data, "ns");
    expect(v.modelTrackLines).toEqual(["no telemetry yet"]);
    expect(tile(v, "TURNS")?.value).toBe("—");
  });
});

// Turns and tokens are two figures over ONE record set: turns are the sum of the
// terminals' `total_turns`, tokens the sum of the usage records, over the same
// executions.
describe("runRegions: turns and tokens sum over the same executions", () => {
  const T0 = "2026-01-01T00:00:00Z";
  const exec = (sid: string, exId: string, t0: number, turns: number, prompt: number, terminal: "dispatch.complete" | "dispatch.error" = "dispatch.complete"): RawRecord[] => {
    const at = (sec: number) => `2026-01-01T00:00:${String(sec).padStart(2, "0")}Z`;
    return [
      { ts: at(t0), session_id: sid, execution_id: exId, action: "dispatch.start", handle: "coder", model: "darkmux:m", mission_id: "m1" },
      { ts: at(t0 + 4), session_id: sid, execution_id: exId, category: "telemetry", source: "tokens", action: "telemetry.tokens", mission_id: "m1", payload: { call_kind: "turn", purpose: "work", token_source: "provider", turn_seq: 1, prompt_tokens: prompt, completion_tokens: 10 } },
      { ts: at(t0 + 5), session_id: sid, execution_id: exId, action: terminal, mission_id: "m1", payload: { total_turns: turns, wall_ms: 5000, prompt_tokens: prompt, completion_tokens: 10 } },
    ] as RawRecord[];
  };
  const tile = (v: ReturnType<typeof runRegions>, label: string) => v.metrics.find((m) => m.label === label)?.value;

  it("two executions of one session (3 and 5 turns) read 8 turns beside both executions' tokens", () => {
    const data = [...exec("s", "e1", 0, 3, 100), ...exec("s", "e2", 10, 5, 200)];
    // The mission's rollup path: the run's own session holds none of the model work.
    const withRun = [{ ts: T0, session_id: "run-1", action: "mission.start", mission_id: "m1" } as RawRecord, ...data];
    const rolled = runRegions(shapeSession(normAll(withRun)), "run-1");
    expect(tile(rolled, "TURNS")).toBe("8");
    expect(tile(rolled, "TOKENS IN")).toBe("300");
  });

  it("an execution retried within its session counts each attempt's turns, as each attempt's tokens", () => {
    const data = [...exec("s", "e1", 0, 2, 100, "dispatch.error"), ...exec("s", "e1", 10, 3, 200)];
    const withRun = [{ ts: T0, session_id: "run-1", action: "mission.start", mission_id: "m1" } as RawRecord, ...data];
    const rolled = runRegions(shapeSession(normAll(withRun)), "run-1");
    expect(tile(rolled, "TURNS")).toBe("5");
    expect(tile(rolled, "TOKENS IN")).toBe("300");
  });
});

// The route line names the machine the run executed on, from the run's own records,
// and says "this machine" only for the viewer's own.
describe("runRegions: the route line names where the run ran", () => {
  // flow-action-guard:allow — a relayed session id, not a flow action
  const RELAY = "radio.solo.relay.darkbook.radio.solo.macbook-1";
  const records = (sid: string, machine: { machine_id: string; machine_uid: string }): RawRecord[] =>
    [
      { ts: "2026-01-01T00:00:00Z", session_id: sid, action: "dispatch.start", handle: "radio", model: "darkmux:qwen-x", ...machine, payload: { prompt_chars: 10 } },
      { ts: "2026-01-01T00:00:05Z", session_id: sid, category: "telemetry", source: "tokens", action: "telemetry.tokens", ...machine, payload: { call_kind: "single_shot", purpose: "work", token_source: "provider", prompt_tokens: 50, completion_tokens: 20 } },
      { ts: "2026-01-01T00:00:05Z", session_id: sid, action: "dispatch.complete", ...machine, payload: { total_turns: 1, wall_ms: 5000, prompt_tokens: 50, completion_tokens: 20 } },
    ] as RawRecord[];
  const MAC = { machine_id: "macbook", machine_uid: "UID-MAC" };
  const DARK = { machine_id: "darkbook", machine_uid: "UID-DARK" };
  const routeOf = (view: ReturnType<typeof runRegions>) => {
    const i = view.briefLines.findIndex((e) => e.text === "route");
    return view.briefLines[i + 1]?.text;
  };
  const run = (data: RawRecord[], sid: string, viewerUid: string | null) =>
    runRegions(flowToRenderModel(data), sid, undefined, true, null, null, undefined, undefined, viewerUid);

  it("a run on the viewer's own machine reads this machine", () => {
    expect(routeOf(run(records("s1", MAC), "s1", "UID-MAC"))).toBe("LMStudio · local · this machine");
  });

  it("the viewer's own machine is recognized whatever case its uid is spelled in", () => {
    expect(routeOf(run(records("s1", MAC), "s1", "uid-mac"))).toBe("LMStudio · local · this machine");
  });

  it("the same records viewed from another machine name the machine that ran them", () => {
    expect(routeOf(run(records("s1", MAC), "s1", "UID-DARK"))).toBe("LMStudio · local · macbook");
  });

  it("a viewer with no known identity claims nothing about which machine is its own", () => {
    expect(routeOf(run(records("s1", MAC), "s1", null))).toBe("LMStudio · local · macbook");
  });

  it("a relayed single-shot run names the executing machine and shows its one turn", () => {
    // Relayed from the viewer's own machine, executed on darkbook: no dispatch.turn records.
    const v = run(records(RELAY, DARK), RELAY, "UID-MAC");
    expect(routeOf(v)).toBe("LMStudio · local · darkbook");
    expect(v.metrics.find((m) => m.label === "TURNS")?.value).toBe("1");
  });

  it("a machine named by its name alone (no uid) is matched by name", () => {
    expect(routeOf(run(records("s1", { machine_id: "macbook", machine_uid: "" }), "s1", "macbook"))).toBe("LMStudio · local · this machine");
  });
});

const T0 = "2026-01-01T00:00:00Z";
// (5.0 R2/R3) A run's host figures are ITS machine's, or they are not shown.
describe("runRegions: host samples belong to the run's own machine (5.0 R2, R3)", () => {
  const sample = (uid: string, name: string): RawRecord =>
    ({ ts: "2026-01-01T00:00:30Z", action: "machine.telemetry", machine_uid: uid, machine_id: name, category: "machinery", source: "host", payload: { cpu_pct: 90, mem_pct: 50, gpu_pct: 5 } }) as unknown as RawRecord;
  const peerRun = (start: Record<string, unknown>): RawRecord[] => [
    { ts: T0, session_id: "s1", action: "dispatch.start", handle: "coder", ...start } as RawRecord,
    { ts: "2026-01-01T00:01:00Z", session_id: "s1", action: "dispatch.complete", ...start, payload: {} } as RawRecord,
  ];
  const labelsOf = (v: ReturnType<typeof runRegions>) => v.metricScope.system.map((i) => v.metrics[i].label);
  const view = (data: RawRecord[], viewerUid: string | null = null) =>
    runRegions(flowToRenderModel(data), "s1", undefined, true, null, null, undefined, undefined, viewerUid);

  it("a run whose records carry no machine uid never shows another machine's CPU, RAM and GPU", () => {
    const v = view([...peerRun({ machine_id: "darkbook" }), sample("UID-MAC", "MacBook-Pro")]);
    expect(labelsOf(v)).not.toContain("CPU");
    expect(labelsOf(v)).toContain("HOST");
  });

  it("a uid-less run still joins samples that share its machine name", () => {
    const v = view([...peerRun({ machine_id: "darkbook" }), sample("UID-DARK", "darkbook")]);
    expect(labelsOf(v)).toContain("CPU");
  });

  it("a peer's run, whose own records are on screen, says no host samples for this run, never that they are not streamed", () => {
    const v = view(peerRun({ machine_id: "darkbook", machine_uid: "UID-DARK" }), "UID-MAC");
    const host = v.metrics.find((m) => m.label === "HOST")!;
    expect(host.sub).toBe("no host samples for this run");
  });

  it("this machine's own run with no samples keeps the plain no-samples line", () => {
    const v = view(peerRun({ machine_id: "macbook", machine_uid: "UID-MAC" }), "UID-MAC");
    expect(v.metrics.find((m) => m.label === "HOST")!.sub).toBe("no host samples for this run");
  });
});

describe("runRegions: the route line asserts only what the records state (5.0 R3)", () => {
  const routeRows = (v: ReturnType<typeof runRegions>) => v.briefLines.map((e) => e.text);
  it("a partial peer run with only a usage record has no route row", () => {
    const data = [
      { ts: T0, session_id: "s1", category: "telemetry", source: "tokens", action: "telemetry.tokens", machine_id: "darkbook", machine_uid: "UID-DARK", payload: { call_kind: "single_shot", purpose: "work", token_source: "provider", prompt_tokens: 5, completion_tokens: 2 } },
    ] as RawRecord[];
    expect(routeRows(runRegions(flowToRenderModel(data), "s1"))).not.toContain("route");
  });

  it("a mission-level session, which makes no model call, has no route row", () => {
    const data = [
      { ts: T0, session_id: "s1", action: "run.start", machine_id: "macbook", machine_uid: "UID-MAC" },
      { ts: "2026-01-01T00:00:09Z", session_id: "s1", action: "run.complete", machine_id: "macbook", machine_uid: "UID-MAC" },
    ] as RawRecord[];
    expect(routeRows(runRegions(flowToRenderModel(data), "s1"))).not.toContain("route");
  });
});

describe("runRegions: turns of a running relayed single-shot (5.0 R3)", () => {
  it("count the calls made so far while no terminal has landed", () => {
    const m = { machine_id: "darkbook", machine_uid: "UID-DARK" };
    const data = [
      { ts: T0, session_id: "s1", action: "dispatch.start", handle: "radio", ...m, payload: { prompt_chars: 10 } },
      { ts: "2026-01-01T00:00:05Z", session_id: "s1", category: "telemetry", source: "tokens", action: "telemetry.tokens", ...m, payload: { call_kind: "single_shot", purpose: "work", token_source: "provider", prompt_tokens: 50, completion_tokens: 20 } },
    ] as RawRecord[];
    const v = runRegions(flowToRenderModel(data), "s1");
    expect(v.metrics.find((x) => x.label === "TURNS")?.value).toBe("1");
  });
});

// (#3236) The brief's `changes` row: what the run's workspace actually
// changed, as its terminal record says. It never claims "no changes" for what
// the measure did not look at, and "not measured" is never shown as zero.
describe("runRegions — the workspace changes row", () => {
  const startRec: RawRecord = {
    ts: "2026-01-01T00:00:00Z",
    session_id: "s1",
    action: "dispatch.start",
    handle: "darkmux/coder",
    payload: { workspace: "/tmp/wt" },
  };
  const briefOf = (workspace_changes: unknown): string[] => {
    const end: RawRecord = {
      ts: "2026-01-01T00:01:00Z",
      session_id: "s1",
      action: "dispatch.complete",
      payload: workspace_changes === undefined ? { total_turns: 1 } : { total_turns: 1, workspace_changes },
    };
    return runRegions(flowToRenderModel([startRec, end]), "s1").briefLines.map((e) => e.text);
  };
  const rowOf = (lines: string[]): string | undefined => {
    const i = lines.indexOf("changes");
    return i >= 0 ? lines[i + 1] : undefined;
  };
  const base = { method: "snapshot", not_measured: null, lines_added: null, lines_removed: null, excluded: [] };

  it("reads 'no changes' only when measured, naming what it left out", () => {
    expect(rowOf(briefOf({ ...base, files_changed: 0, lines_added: 0, lines_removed: 0, excluded: ["dist", "target"] }))).toBe(
      "no changes outside dist/, target/",
    );
    expect(rowOf(briefOf({ ...base, method: "git", files_changed: 0, excluded: ["git-ignored", "nested-repositories"] }))).toBe(
      "no changes outside git-ignored files, nested repositories",
    );
    expect(rowOf(briefOf({ ...base, files_changed: 0 }))).toBe("no changes");
    expect(rowOf(briefOf({ ...base, method: "git", files_changed: 0, excluded: ["git-ignored", "submodules"] }))).toBe(
      "no changes outside git-ignored files, submodules",
    );
    expect(rowOf(briefOf({ ...base, files_changed: 0, excluded: ["files-over-50mb"] }))).toBe(
      "no changes outside files over 50 MB (compared by size and time)",
    );
  });

  it("counts the files and the lines, and says when lines were not measured", () => {
    expect(rowOf(briefOf({ ...base, method: "git", files_changed: 2, lines_added: 12, lines_removed: 3 }))).toBe("2 files · +12 −3");
    expect(rowOf(briefOf({ ...base, files_changed: 1 }))).toBe("1 file · lines not measured");
  });

  it("says 'not measured' with the reason when the workspace could not be read", () => {
    expect(rowOf(briefOf({ ...base, files_changed: null, not_measured: "reading the workspace before the dispatch failed" }))).toBe(
      "not measured: reading the workspace before the dispatch failed",
    );
  });

  it("reads a count it cannot parse as not measured, never as a number", () => {
    expect(rowOf(briefOf({ ...base, files_changed: "two" }))).toBe("not measured: no reason recorded");
  });

  it("shows no row where no workspace was recorded (an older record, a one-call dispatch)", () => {
    const lines = briefOf(undefined);
    expect(lines).toContain("workspace");
    expect(lines).not.toContain("changes");
  });
});
