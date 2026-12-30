/** The role executions a run page covers when its session's latest attempt is
 *  not the whole of it: a map's items, a step's draws, a task's steps (#1442). */
import { ACTION, byReceiveOrder, byTime, isAsOf, isExecutionAction, latestByTime, payloadOf, recordsAsOf, stepIdOf, type NormRecord } from "./ingest";
import { DEFAULT_POLICY, NO_PRESENCE, lifecycleAt, lifecycleOfAll, recordedWallMs, toRunState, underStep, type Attempt, type Lifecycle, type LifecyclePolicy, type Presence } from "./lifecycle";
import { pushTo, recordsOfGroup, runIndex, sessionRun, type RunGroup, type RunRecords } from "./runRef";

export interface Execution {
  /** Its attempt, standing alone: a sibling's later start does not end it. */
  readonly run: RunRecords;
  readonly attempt: Attempt;
  readonly stepId: string | null;
  /** A map item's position (0-based, as the wire carries it). */
  readonly item: number | null;
  /** A later execution ran the same item, draw or step again. */
  readonly superseded: boolean;
}

/** The executions a page covers as of an instant, in the order they opened,
 *  each step's own bookend records, and its mission's ends. */
export interface Work {
  readonly executions: readonly Execution[];
  readonly stepRecords: readonly NormRecord[];
  readonly missionEnds: readonly NormRecord[];
}

type Draft = Omit<Execution, "superseded">;

const STEP_BOOKENDS: ReadonlySet<unknown> = new Set([ACTION.StepStart, ACTION.StepComplete, ACTION.StepError]);

const MISSION_ENDS: ReadonlySet<unknown> = new Set([ACTION.RunComplete, ACTION.RunError, ACTION.MissionClose, ACTION.MissionAbort]);

function groupBy<K, V>(xs: readonly V[], keyOf: (x: V) => K): Map<K, V[]> {
  const groups = new Map<K, V[]>();
  for (const x of xs) pushTo(groups, keyOf(x), x);
  return groups;
}

/** The step a bookend belongs to. */
const handleOf = (r: NormRecord): string | null => r.handle ?? null;

const isExecution = (a: Attempt): boolean => a.executionId !== null || a.start?.action === ACTION.DispatchStart;

function stepOf(a: Attempt): string | null {
  for (const r of a.records) {
    const id = isExecutionAction(r.action) ? stepIdOf(r) : undefined;
    if (id) return id;
  }
  return null;
}

/** What the draws of one unit share. A draw that failed before its first turn
 *  names no step: its unit does. */
function unitOf(a: Attempt): string | null {
  const c = payloadOf(a.start, ACTION.DispatchStart)?.context;
  return c?.unit ? JSON.stringify([c.workspace, c.source, c.unit, c.rule, c.rules]) : null;
}

/** Each unit's step, by its draws that name one; none for a unit several
 *  steps ran. */
function stepsOfUnits(attempts: readonly Attempt[]): ReadonlyMap<string, string | null> {
  const steps = new Map<string, string | null>();
  for (const a of attempts) {
    const unit = unitOf(a);
    const step = stepOf(a);
    if (unit && step) steps.set(unit, steps.has(unit) && steps.get(unit) !== step ? null : step);
  }
  return steps;
}

function itemOf(a: Attempt): number | null {
  const start = payloadOf(a.start, ACTION.DispatchStart)?.item_index;
  return typeof start === "number" ? start : null;
}

/** An attempt with no successor of its own: another item's start does not
 *  supersede it, and presence speaks for the session's latest only. */
function standingAlone(g: RunGroup, index: number): RunRecords {
  return { ...recordsOfGroup(g, { sessionId: g.sessionId, missionId: g.missionId, attempt: index }), next: null };
}

/** Each record's place in receive order. A `ts` is whole seconds, so a tie
 *  keeps the order the records arrived in. */
type Places = ReadonlyMap<NormRecord, number>;
const placesOf = (records: readonly NormRecord[]): Places => new Map([...records].sort(byReceiveOrder).map((r, i) => [r, i]));
/** Its own first record: a step's start can have opened its attempt. */
const firstOf = (a: Attempt): NormRecord => a.start ?? a.opening;
const placeOf = (places: Places, e: Draft): number => places.get(firstOf(e.attempt)) ?? 0;

function draftsOf(groups: readonly RunGroup[], asOf: number, places: Places): Draft[] {
  const units = stepsOfUnits(groups.flatMap((g) => g.attempts));
  const stepIdFor = (a: Attempt) => stepOf(a) ?? units.get(unitOf(a) ?? "") ?? null;
  return groups
    .flatMap((g) => g.attempts.map((attempt, i) => ({ run: standingAlone(g, i), attempt, stepId: stepIdFor(attempt), item: itemOf(attempt) })))
    .filter((e) => isExecution(e.attempt) && isAsOf(firstOf(e.attempt), asOf))
    .sort((a, b) => placeOf(places, a) - placeOf(places, b));
}

const failed = (a: Attempt): boolean => a.records.some((r) => r.action === ACTION.DispatchError);

/** Whether `later` ran `e`'s item again rather than another one. A step's draws
 *  have a session each and none follows a failed one, so a success is a draw. */
function runsAgain(e: Draft, later: Draft, stepRanAgain: boolean): boolean {
  if (stepRanAgain) return true;
  if (e.item !== later.item) return false;
  return e.run.group === later.run.group || failed(e.attempt);
}

/** The executions of ONE step a later one of it ran again. `bookends`: the
 *  places of the step's own. */
function supersededOf(own: readonly Draft[], bookends: readonly number[], places: Places): Draft[] {
  const between = (e: Draft, later: Draft) => bookends.some((at) => at > placeOf(places, e) && at < placeOf(places, later));
  return own.filter((e, i) => own.slice(i + 1).some((later) => runsAgain(e, later, between(e, later))));
}

/** `window`: the records the groups were cut from, in window order.
 *  `mission`: the records of their mission. */
function workOf(window: readonly NormRecord[], groups: readonly RunGroup[], mission: readonly NormRecord[], asOf: number, stepId: string | null): Work {
  const places = placesOf(window);
  const drafts = draftsOf(groups, asOf, places).filter((e) => stepId === null || e.stepId === stepId);
  const stepRecords = window.filter((r) => STEP_BOOKENDS.has(r.action) && isAsOf(r, asOf) && (stepId === null || r.handle === stepId));
  const bookends = groupBy(stepRecords, handleOf);
  const superseded = new Set([...groupBy(drafts, (e) => e.stepId)].flatMap(([step, own]) => supersededOf(own, (bookends.get(step) ?? []).map((r) => places.get(r) ?? 0), places)));
  const missionEnds = mission.filter((r) => MISSION_ENDS.has(r.action) && isAsOf(r, asOf));
  return { executions: drafts.map((e) => ({ ...e, superseded: superseded.has(e) })), stepRecords, missionEnds };
}

/** Every record of a mission in `data`. */
const recordsOfMission = (data: readonly NormRecord[], missionId: string): NormRecord[] => runIndex(data).groupsOfMission(missionId).flatMap((g) => g.records);

/** The work of one session's run: `null` when it is one execution (however
 *  many times it was run), which its latest attempt already is. */
function sessionWork(data: readonly NormRecord[], group: RunGroup, asOf: number): Work | null {
  if (group.attempts.length < 2) return null;
  const mission = group.missionId === null ? [] : recordsOfMission(data, group.missionId);
  const work = workOf(group.records, [group], mission, asOf, null);
  return work.executions.filter((e) => !e.superseded).length > 1 ? work : null;
}

/** The work of a mission, or of one of its steps, across every session it
 *  dispatched in. */
function missionWork(data: readonly NormRecord[], missionId: string, stepId: string | null, asOf: number): Work {
  const own = new Set(recordsOfMission(data, missionId));
  const window = data.filter((r) => own.has(r));
  return workOf(window, runIndex(data).groupsOfMission(missionId), window, asOf, stepId);
}

/** The work of one step: `null` when no execution names it. */
function stepWork(data: readonly NormRecord[], missionId: string, stepId: string, asOf: number): Work | null {
  const work = missionWork(data, missionId, stepId, asOf);
  return work.executions.length > 0 ? work : null;
}

/** What a run page covers: the step its link names, else the executions of
 *  the session it opened; `null` for the run's latest attempt alone. */
export function pageWork(data: readonly NormRecord[], run: RunRecords, stepId: string | null, asOf: number): Work | null {
  const missionId = run.group.missionId;
  const step = stepId !== null && missionId !== null ? stepWork(data, missionId, stepId, asOf) : null;
  return step ?? sessionWork(data, run.group, asOf);
}

/** The run that heads a step's page as of `asOf`: `own`, or, at an instant
 *  before that session opened, the step's newest execution's. */
function stepRunOf(work: Work | null, own: RunRecords): RunRecords | null {
  const opened = work?.executions ?? [];
  return opened.some((e) => e.run.group === own.group) ? own : (opened.at(-1)?.run ?? null);
}

/** The run that heads a page as of `asOf`; `null` when nothing the page
 *  covers has started. */
export function pageRunOf(data: readonly NormRecord[], sessionId: string, stepId: string | null, asOf: number): RunRecords | null {
  const own = sessionRun(data, sessionId, asOf);
  if (!own) return null;
  const missionId = own.group.missionId;
  if (stepId !== null && missionId !== null && stepWork(data, missionId, stepId, Infinity)) return stepRunOf(stepWork(data, missionId, stepId, asOf), own);
  return own.group.records.some((r) => isAsOf(r, asOf)) ? own : null;
}

/** The end of the step's session: the last word there of the execution the
 *  step ran last, whose own ending came before it. */
function sessionEndOf(own: readonly Execution[], asOf: number): NormRecord[] {
  const last = recordsAsOf(own.at(-1)?.attempt.records ?? [], asOf).at(-1);
  return last?.action === ACTION.SessionEnd ? [last] : [];
}

/** Where each step of a piece of work stands: its executions as one under its
 *  own bookend (`lifecycle.ts` rule 7). */
function stepLifecycles(work: Work, asOf: number, policy: LifecyclePolicy, presence: Presence): Map<string | null, Lifecycle> {
  const bookends = groupBy(work.stepRecords, handleOf);
  const steps = groupBy(work.executions.filter((e) => !e.superseded), (e) => e.stepId);
  const standing = (step: string | null, own: readonly Execution[]) => {
    const ls = own.map((e) => lifecycleAt(e.run, asOf, policy, presence));
    const stops = [...work.missionEnds, ...sessionEndOf(own, asOf)].sort(byTime);
    return underStep(ls, latestByTime(bookends.get(step) ?? []), stops, asOf, policy, own.some((e) => presence.has(e.run.ref.sessionId)));
  };
  return new Map([...steps].map(([step, own]) => [step, standing(step, own)]));
}

/** Where a piece of work stands: its steps as one. */
export function workLifecycle(work: Work, asOf: number, policy: LifecyclePolicy, presence: Presence): Lifecycle {
  return lifecycleOfAll([...stepLifecycles(work, asOf, policy, presence).values()]);
}

/** The lifecycle of what a run page shows: its work's, else its run's current
 *  attempt's. */
export function pageLifecycleOf(data: readonly NormRecord[], run: RunRecords, stepId: string | null, asOf: number, policy: LifecyclePolicy, presence: Presence): Lifecycle {
  const work = pageWork(data, run, stepId, asOf);
  return work ? workLifecycle(work, asOf, policy, presence) : lifecycleAt(run, asOf, policy, presence);
}

/** The steps of a mission with failed work in them, and how each one's own
 *  page reads: some of it is degraded, all of it an error. */
export function stepsWithFailedWork(data: readonly NormRecord[], missionId: string): ReadonlyMap<string, "degraded" | "error"> {
  const marks = new Map<string, "degraded" | "error">();
  // The cheap answer for most missions: only a failed execution fails a step.
  if (!data.some((r) => r.action === ACTION.DispatchError)) return marks;
  for (const [step, l] of stepLifecycles(missionWork(data, missionId, null, Infinity), Infinity, DEFAULT_POLICY, NO_PRESENCE)) {
    const { status } = toRunState(l);
    if (step !== null && (status === "degraded" || status === "error")) marks.set(step, status);
  }
  return marks;
}

/** A session's lifecycle as its own page, opened with no step named, states
 *  it: what its timeline bar reads. */
export function sessionLifecycle(data: readonly NormRecord[], run: RunRecords, asOf: number, policy: LifecyclePolicy, presence: Presence): Lifecycle {
  return pageLifecycleOf(data, run, null, asOf, policy, presence);
}

/** Every record of the work's executions and steps. */
export function recordsOfWork(work: Work): Set<NormRecord> {
  return new Set([...work.executions.flatMap((e) => e.attempt.records), ...work.stepRecords]);
}

/** The step a record names: its payload's, or a step bookend's handle. */
const stepNamedBy = (r: NormRecord): string | undefined => stepIdOf(r) ?? (STEP_BOOKENDS.has(r.action) ? (r.handle ?? undefined) : undefined);

/** What a step's event log lists: its own records and the host samples beside
 *  them. `null` when no execution names the step. */
export function stepLogRecords(data: readonly NormRecord[], missionId: string, stepId: string): NormRecord[] | null {
  const work = stepWork(data, missionId, stepId, Infinity);
  if (!work) return null;
  const own = recordsOfWork(work);
  const isStepsOwn = (r: NormRecord) => {
    const named = stepNamedBy(r);
    return named === undefined ? own.has(r) : named === stepId && r.mission_id === missionId;
  };
  return data.filter((r) => isStepsOwn(r) || (!r.session_id && !r.mission_id));
}

/** The measured duration of what a run page covers (`recordedWallMs`): `null`
 *  while it has no terminal, and for several, whose span none measured. */
export function pageWallMs(data: readonly NormRecord[], run: RunRecords, stepId: string | null): number | null {
  const work = pageWork(data, run, stepId, Infinity);
  if (work && work.executions.length > 1) return null;
  return recordedWallMs(lifecycleAt(work?.executions[0].run ?? run, Infinity, DEFAULT_POLICY).close);
}
