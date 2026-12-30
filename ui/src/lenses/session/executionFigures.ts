/** One record set's turns and tokens: what the run page's tiles and its list
 *  of executions both read. */
import { SOURCE, endPayloadOf, isDispatchTerminal, type NormRecord, type NormSource } from "../../lib/ingest";
import { isSingleShotWorkUsage, sumUsage, usageContribution } from "../../lib/usageRecords";

export const bySource = (recs: readonly NormRecord[], source: NormSource): NormRecord[] => recs.filter((r) => r.source === source);

/** (#2902 step 2a, #3067) An execution's token numbers: the plain sum of its
 *  usage records, ALL of them (the one `sumUsage`, the figure the runs board's
 *  TOKENS cell and the server's `Run.tokens` show), with the utility part
 *  (compaction, radio routing) named beside it as `utility` rather than left
 *  out: a page showing less than its row is two answers for one run. `null`
 *  when nothing was measured (the tile shows "—"). */
export function executionTokens(records: readonly NormRecord[]): { prompt: number; completion: number; total: number; utility: number; split: boolean } | null {
  const s = sumUsage(records);
  // No record carried a prompt or completion count: the split was not reported.
  const split = records.some((r) => {
    const a = usageContribution(r);
    return a !== null && (a.prompt > 0 || a.completion > 0);
  });
  return s.reported > 0 ? { prompt: s.prompt, completion: s.completion, total: s.total, utility: s.utility, split } : null;
}

/** THE turn count of a set of records, for every dispatch path: the SUM of the
 *  `total_turns` of the executions' terminal records (one type,
 *  `DispatchEndPayload`, for `dispatch.complete` and `dispatch.error`; every
 *  producer states it). It sums over the same records `executionTokens` sums
 *  usage over, so an execution retried within the set, or several sharing one
 *  session, count once each in both figures. With no terminal that states it
 *  (a run still in progress, or an archive from before every producer did) it
 *  falls back to the turns so far: the `runtime` telemetry record, which
 *  `flowToRenderModel` derives from the `dispatch.turn` records. `null` when
 *  neither exists. */
export function turnCount(records: readonly NormRecord[]): number | null {
  const stated = records.filter((r) => isDispatchTerminal(r.action)).flatMap((r) => endPayloadOf(r)?.total_turns ?? []);
  if (stated.length > 0) return stated.reduce((a, b) => a + b, 0);
  const runtime = bySource(records, SOURCE.Runtime).slice(-1)[0];
  const sofar = Number((runtime?.fields as Record<string, unknown> | undefined)?.turns);
  if (runtime && Number.isFinite(sofar)) return sofar;
  // (5.0 R3) A single-shot run has no turn records: until its terminal states
  // the count, each work call made so far is one turn.
  const calls = records.filter(isSingleShotWorkUsage).length;
  return calls > 0 ? calls : null;
}
