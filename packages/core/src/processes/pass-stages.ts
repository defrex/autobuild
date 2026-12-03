/**
 * Stage fairness for a bounded dispatcher pass (#1409). Pure: shares, the
 * rotation rule, the per-pass stage record and its rendering. The Dispatcher
 * owns the clock reads and the store writes.
 *
 * A stage that starts at `t` with `R = deadlineAt − t` left may start new
 * items until `t + share × R`; intake runs to the work deadline. Each part (a
 * loop or single-call helper) inside a stage always gets its first item while
 * the work deadline has not passed, so one helper cannot starve its siblings
 * and no stage can consume a whole pass.
 *
 * A bounded pass also reserves a floor at the end of its window for
 * admission and intake (#1460, `boundedPassPlan`): the seven earlier stages
 * take their shares of the time before the floor and start nothing once it
 * begins, not even a part's first item; admission starts nothing after
 * `intakeAt`; intake stops claiming `SCAN_COMPLETION_RESERVE_MS` before the
 * work deadline so its due scan completes.
 *
 * Continuations (#1491), running builds Autobuild owes their next run, are
 * launched ahead of every non-exempt admission or claim in a bounded pass:
 * in the first stage after urgent and manual journaled starts and carried
 * builds, in their own stage after settlement (share 1, so to the floor),
 * and in the floor after urgent and manual starts. None is ever
 * share-limited; the floor and `intakeAt` stop them, and whatever a pass
 * cannot reach is carried to the next pass's first stage.
 */
import {
  MAX_PASS_STATE_PENDING,
  MAX_STAGE_ADMISSIONS,
  OWED_PASS_PARTS,
  PASS_STAGE_NAMES,
  PASS_STAGE_PART_NAMES,
  ROTATED_PASS_PARTS,
} from '../events/repository'
import type { BuildPriority } from '../ports/types'

export { OWED_PASS_PARTS, PASS_STAGE_NAMES, PASS_STAGE_PART_NAMES, ROTATED_PASS_PARTS }

export type PassStage = (typeof PASS_STAGE_NAMES)[number]
export type PassStagePart = (typeof PASS_STAGE_PART_NAMES)[number]
export type RotatedPassPart = (typeof ROTATED_PASS_PARTS)[number]
export type OwedPassPart = (typeof OWED_PASS_PARTS)[number]
export type PassStop = 'share' | 'deadline'
export type PassCursors = Partial<Record<RotatedPassPart, string>>
/** Per owed loop, the items a bounded pass listed and did not reach (#1510). */
export type PassOwed = Partial<Record<OwedPassPart, string[]>>

/** Each stage's parts, in the order its helpers run. */
export const PASS_STAGE_PARTS: Record<PassStage, readonly PassStagePart[]> = {
  deferred: ['deferred', 'continuations'],
  settlement: ['executions', 'harvest', 'sandboxes'],
  continuations: ['continuations'],
  preparations: ['preparations'],
  janitor: ['janitor'],
  recovery: ['handbacks', 'dispatches', 'resume'],
  sweep: ['waits', 'sweep'],
  admission: ['starts', 'continuations', 'nodes'],
  intake: ['tickets', 'parked', 'starts', 'harvest-trigger', 'context'],
}

/** The share of the time left when a stage starts that it may spend starting
 * new items. Intake's 1 runs it to the work deadline, and continuations' 1 to
 * the floor. A bounded pass applies the seven pre-floor shares to the time
 * before its floor; admission's share is read only by `stageCut`'s
 * unbounded-era callers, since a bounded pass runs admission to `intakeAt`
 * (#1460). */
export const PASS_STAGE_SHARES: Record<PassStage, number> = {
  deferred: 1 / 2,
  settlement: 1 / 4,
  continuations: 1,
  preparations: 1 / 4,
  janitor: 1 / 2,
  recovery: 1 / 4,
  sweep: 1 / 2,
  admission: 1 / 4,
  intake: 1,
}

/** The instant after which `stage` starts no further item, beyond the first
 * one of each of its parts. */
export function stageCut(stage: PassStage, startedAt: number, deadlineAt: number): number {
  if (stage === 'intake') return deadlineAt
  return startedAt + PASS_STAGE_SHARES[stage] * Math.max(0, deadlineAt - startedAt)
}

/** The stages that run before a bounded pass's admission and intake floor. */
export const PRE_FLOOR_STAGES: readonly PassStage[] = [
  'deferred',
  'settlement',
  'continuations',
  'preparations',
  'janitor',
  'recovery',
  'sweep',
]

export function isPreFloorStage(stage: PassStage): boolean {
  return PRE_FLOOR_STAGES.includes(stage)
}

/** What intake keeps after its last claim so its due scan completes. */
export const SCAN_COMPLETION_RESERVE_MS = 5_000
/** Intake's ready listing and preflight, inside its reserve. */
export const INTAKE_LISTING_SLACK_MS = 10_000

/**
 * One bounded pass's admission and intake floor (#1460). With `W` the work
 * window and `p` the preparation estimate:
 *
 * ```
 * F = min( max(4p, W/3), W/2 )        admission + intake floor
 * I = min( F/2, p + 10 s + 5 s )      intake's reserve inside the floor
 * ```
 *
 * At the hosted default (W = 210 s, p = 30 s): F = 105 s and I = 45 s, so the
 * earlier stages share the first 105 s, admission may start work until 165 s
 * and intake claims until 205 s. `floorAt = deadlineAt − F`,
 * `intakeAt = deadlineAt − I`, `intakeCut = deadlineAt − 5 s` (never before
 * `intakeAt`). Every duration is clamped at zero.
 */
export interface BoundedPassPlan {
  windowStartAt: number
  floorMs: number
  intakeReserveMs: number
  floorAt: number
  intakeAt: number
  intakeCut: number
}

export function boundedPassPlan(
  windowMs: number,
  deadlineAt: number,
  preparationEstimateMs: number,
): BoundedPassPlan {
  const window = Math.max(0, windowMs)
  const p = Math.max(0, preparationEstimateMs)
  const floorMs = Math.min(Math.max(4 * p, window / 3), window / 2)
  const intakeReserveMs = Math.min(
    floorMs / 2,
    p + INTAKE_LISTING_SLACK_MS + SCAN_COMPLETION_RESERVE_MS,
  )
  const intakeAt = deadlineAt - intakeReserveMs
  return {
    windowStartAt: deadlineAt - window,
    floorMs,
    intakeReserveMs,
    floorAt: deadlineAt - floorMs,
    intakeAt,
    intakeCut: Math.max(intakeAt, deadlineAt - SCAN_COMPLETION_RESERVE_MS),
  }
}

/** How many preparations of `preparationEstimateMs` fit between `from` and
 * `windowEndAt`, at most `max`. A disabled estimate (≤ 0) fits `max` while
 * the window is open. */
export function startFit(
  windowEndAt: number,
  from: number,
  preparationEstimateMs: number,
  max: number,
): number {
  if (preparationEstimateMs <= 0) return from < windowEndAt ? max : 0
  return Math.min(max, Math.max(0, Math.floor((windowEndAt - from) / preparationEstimateMs)))
}

/** A bounded stage's cut (#1460): a pre-floor stage's share of the time
 * before the floor, admission's `intakeAt`, intake's `intakeCut`. */
export function boundedStageCut(
  stage: PassStage,
  startedAt: number,
  plan: BoundedPassPlan,
): number {
  if (stage === 'admission') return plan.intakeAt
  if (stage === 'intake') return Math.max(startedAt, plan.intakeCut)
  return stageCut(stage, startedAt, plan.floorAt)
}

/** `items` in canonical key order (plain code-unit comparison), starting at
 * the first key strictly greater than `after` and wrapping around. The
 * listing's own order never matters. */
export function rotateFrom<T>(items: readonly T[], key: (item: T) => string, after?: string): T[] {
  const sorted = [...items].sort((a, b) => {
    const left = key(a)
    const right = key(b)
    return left < right ? -1 : left > right ? 1 : 0
  })
  if (after === undefined) return sorted
  const start = sorted.findIndex((item) => key(item) > after)
  if (start <= 0) return sorted
  return [...sorted.slice(start), ...sorted.slice(0, start)]
}

/** A rotated loop's next position: cleared once the loop reached every item,
 * the last item it started when it stopped early, and unchanged when it
 * stopped before starting any. */
export function nextPosition(input: {
  lastStarted: string | undefined
  reachedAll: boolean
  previous: string | undefined
}): string | undefined {
  if (input.reachedAll) return undefined
  return input.lastStarted ?? input.previous
}

/** An owed loop's serving order (#1510): the owed keys still present in
 * `items`, in recorded order, then every other item in canonical key order,
 * continuing cyclically after the last recorded owed key. A capped carry
 * ends where a cyclic window ends, so the items the cap left out are served
 * next, ahead of the items the earlier pass already reached: with a stable
 * listing, the order is a rotating cursor and every item is reached within
 * as many passes as there are items, at any listing size. */
export function owedFirst<T>(
  items: readonly T[],
  key: (item: T) => string,
  owed?: readonly string[],
): T[] {
  const byKey = new Map(items.map((item) => [key(item), item]))
  const first: T[] = []
  for (const slug of owed ?? []) {
    const item = byKey.get(slug)
    if (item === undefined) continue
    byKey.delete(slug)
    first.push(item)
  }
  return [...first, ...rotateFrom([...byKey.values()], key, owed?.at(-1))]
}

/** The keys an owed loop did not reach, in serving order and capped at the
 * pass state's list limit (`cap`, overridable for tests); undefined once
 * every item was reached. */
export function owedSuffix(
  ordered: readonly string[],
  reached: number,
  cap = MAX_PASS_STATE_PENDING,
): string[] | undefined {
  if (reached >= ordered.length) return undefined
  return ordered.slice(reached, reached + cap)
}

export interface PassStagePartRecord {
  part: PassStagePart
  items: number
  total?: number
  stopped?: PassStop
  /** Tickets whose preparation this part carried to the next pass. */
  carried?: string[]
}

/** One parked admission a stage decided (#1435): `admitted` took a slot,
 * `deferred` waited for this pass's intake to evaluate claims, `carried`
 * left the deferral to the next pass. */
export interface PassAdmission {
  slug: string
  level: BuildPriority
  outcome: 'admitted' | 'deferred' | 'carried'
  part?: PassStagePart
}

export interface PassStageRecord {
  stage: PassStage
  ms: number
  items: number
  total?: number
  stopped?: PassStop
  /** Tickets whose preparation the stage carried to the next pass (#1431). */
  carried?: string[]
  /** Every parked admission the stage decided, each build once with its
   * latest outcome. Uncapped in memory; `boundStageRecords` bounds the
   * durable copy. */
  admissions?: PassAdmission[]
  /** Admissions the durable record omitted beyond its bound. */
  admissionsOmitted?: number
  /** Continuations the stage launched and the pass carried (#1491). */
  continuations?: PassContinuations
  parts?: PassStagePartRecord[]
}

export interface PassContinuations {
  launched: number
  carried: number
}

/** Most ticket ids one stage or part record carries. */
const MAX_CARRIED = 8

function strongest(a: PassStop | undefined, b: PassStop | undefined): PassStop | undefined {
  if (a === 'deadline' || b === 'deadline') return 'deadline'
  return a ?? b
}

/** One stage's record from its parts: items and totals add, a part with no
 * reported total leaves the stage total unknown, the strongest stop marker
 * wins and carried tickets are unioned (capped). `parts` is kept only for a
 * stage with more than one part. */
export function aggregateStage(
  stage: PassStage,
  ms: number,
  parts: readonly PassStagePartRecord[],
  admissions: readonly PassAdmission[] = [],
  continuations?: PassContinuations,
): PassStageRecord {
  let items = 0
  let total: number | undefined = 0
  let stopped: PassStop | undefined
  const carried = new Set<string>()
  for (const part of parts) {
    items += part.items
    total = total === undefined || part.total === undefined ? undefined : total + part.total
    stopped = strongest(stopped, part.stopped)
    for (const id of part.carried ?? []) carried.add(id)
  }
  return {
    stage,
    ms: Math.max(0, Math.round(ms)),
    items,
    ...(total !== undefined ? { total } : {}),
    ...(stopped !== undefined ? { stopped } : {}),
    ...(carried.size > 0 ? { carried: [...carried].slice(0, MAX_CARRIED) } : {}),
    ...(admissions.length > 0 ? { admissions: admissions.map((entry) => ({ ...entry })) } : {}),
    ...(continuations !== undefined && continuations.launched + continuations.carried > 0
      ? { continuations: { ...continuations } }
      : {}),
    ...(parts.length > 1 ? { parts: parts.map((part) => ({ ...part })) } : {}),
  }
}

/** The records as they become durable: each keeps its first
 * `MAX_STAGE_ADMISSIONS` admissions and counts the rest in
 * `admissionsOmitted`. The in-memory records keep every admission. */
export function boundStageRecords(records: readonly PassStageRecord[]): PassStageRecord[] {
  return records.map((record) => {
    const admissions = record.admissions
    if (admissions === undefined || admissions.length <= MAX_STAGE_ADMISSIONS) return record
    return {
      ...record,
      admissions: admissions.slice(0, MAX_STAGE_ADMISSIONS),
      admissionsOmitted: (record.admissionsOmitted ?? 0) + admissions.length - MAX_STAGE_ADMISSIONS,
    }
  })
}

const progress = (items: number, total: number | undefined) =>
  total === undefined ? `${items}` : `${items}/${total}`

const carriedText = (carried: readonly string[] | undefined) =>
  carried !== undefined && carried.length > 0 ? ` carried ${carried.join(', ')}` : ''

const ADMISSION_OUTCOMES = ['admitted', 'deferred', 'carried'] as const

/** A stage's parked admissions grouped by outcome, each `slug level`, for
 * example ` admitted a high, b normal; deferred c normal`. */
function admissionsText(record: PassStageRecord): string {
  const groups = ADMISSION_OUTCOMES.flatMap((outcome) => {
    const named = (record.admissions ?? []).filter((entry) => entry.outcome === outcome)
    return named.length === 0
      ? []
      : [`${outcome} ${named.map((entry) => `${entry.slug} ${entry.level}`).join(', ')}`]
  })
  if (record.admissionsOmitted !== undefined && record.admissionsOmitted > 0)
    groups.push(`and ${record.admissionsOmitted} more admissions`)
  return groups.length === 0 ? '' : ` ${groups.join('; ')}`
}

/** The dispatch log's `stages:` summary, for example
 * `settlement 3.1s 6/11 (executions 5/9, harvest 1/2, sandboxes 0/0) · janitor 131.4s 4/12 (share)`.
 * A carried preparation reads `intake 2.4s 0/22 (tickets 0/22 carried FLINT-1490, …)`.
 * Continuations launched and carried follow the stop marker (#1491):
 * `continuations 40.2s 2/3 (share) continuations launched 2, carried 1`.
 * Parked admissions follow the stage, grouped by outcome:
 * `sweep 41.0s 12/30 (waits 0/0, sweep 12/30) (share) admitted a high; deferred b normal`. */
export function formatPassStages(records: readonly PassStageRecord[]): string {
  return records
    .map((record) => {
      const parts = record.parts
        ? ` (${record.parts
            .map(
              (part) =>
                `${part.part} ${progress(part.items, part.total)}${carriedText(part.carried)}${part.stopped ? ` ${part.stopped}` : ''}`,
            )
            .join(', ')})`
        : carriedText(record.carried)
      const stopped = record.stopped ? ` (${record.stopped})` : ''
      const continuations = record.continuations
        ? ` continuations launched ${record.continuations.launched}, carried ${record.continuations.carried}`
        : ''
      return `${record.stage} ${(record.ms / 1000).toFixed(1)}s ${progress(record.items, record.total)}${parts}${stopped}${continuations}${admissionsText(record)}`
    })
    .join(' · ')
}

const ofTotal = (items: number, total: number | undefined) =>
  total === undefined ? `${items} started` : `${items} of ${total}`

/** Where the work deadline stopped a pass: the stage and the part in
 * flight, for example `settlement: harvest 1 of 2 (6 of 11 overall)`.
 * Undefined when no stage stopped at the deadline. */
export function deadlineStopDetail(records: readonly PassStageRecord[]): string | undefined {
  const record = records.findLast((candidate) => candidate.stopped === 'deadline')
  if (record === undefined) return undefined
  const part = record.parts?.findLast((candidate) => candidate.stopped === 'deadline')
  if (part === undefined) return `${record.stage} (${ofTotal(record.items, record.total)})`
  return (
    `${record.stage}: ${part.part} ${ofTotal(part.items, part.total)} ` +
    `(${ofTotal(record.items, record.total)} overall)`
  )
}

/** The dispatch log's deadline line for a pass the work deadline cut short,
 * for example `work deadline reached during janitor (1 of 1)`. */
export function formatDeadlineStop(records: readonly PassStageRecord[]): string | undefined {
  const detail = deadlineStopDetail(records)
  return detail === undefined ? undefined : `work deadline reached during ${detail}`
}

interface PartState {
  part: PassStagePart
  items: number
  /** Items the part's gate let start: the first-item rule counts these. */
  started: number
  total?: number
  stopped?: PassStop
  carried?: string[]
}

interface RunningStage {
  stage: PassStage
  startedAt: number
  parts: PartState[]
  current?: PartState
  /** The part whose item started last: the one in flight when a helper
   * returns after the work deadline. */
  lastStarted?: PartState
  /** Parked admissions decided in this stage, latest outcome per slug. */
  admissions: Map<string, PassAdmission>
  continuations: PassContinuations
}

/**
 * The per-pass stage tracker. A stage opens with `begin`; its loops report
 * `total`, `item` and `stop` against a named part, which also becomes the
 * part in flight. Calls made while no stage is open (an unbounded pass) are
 * no-ops.
 */
export class PassStageTracker {
  readonly records: PassStageRecord[] = []
  private running: RunningStage | undefined

  constructor(private readonly clock: () => number) {}

  begin(stage: PassStage): void {
    this.running = {
      stage,
      startedAt: this.clock(),
      parts: [],
      admissions: new Map(),
      continuations: { launched: 0, carried: 0 },
    }
  }

  /** `part` of the running stage, opened if new, and made the part in flight. */
  private enter(part: PassStagePart): PartState | undefined {
    const running = this.running
    if (running === undefined) return undefined
    let state = running.parts.find((candidate) => candidate.part === part)
    if (state === undefined) {
      state = { part, items: 0, started: 0 }
      running.parts.push(state)
    }
    running.current = state
    return state
  }

  /** Add `n` to `part`'s total. */
  total(part: PassStagePart, n: number): void {
    const state = this.enter(part)
    if (state !== undefined) state.total = (state.total ?? 0) + n
  }

  /** Count one item `part` reached; `started` when its gate let it start (a
   * cheap skip is reached, not started). */
  item(part: PassStagePart, started = true): void {
    const state = this.enter(part)
    if (state === undefined) return
    state.items++
    if (started) {
      state.started++
      this.running!.lastStarted = state
    }
  }

  /** Items `part` of the running stage has started this pass. */
  started(part: PassStagePart): number {
    return this.running?.parts.find((candidate) => candidate.part === part)?.started ?? 0
  }

  /** Record that `part` carried `ticket`'s preparation to the next pass. */
  carry(part: PassStagePart, ticket: string): void {
    const state = this.enter(part)
    if (state === undefined) return
    state.carried ??= []
    if (!state.carried.includes(ticket) && state.carried.length < MAX_CARRIED)
      state.carried.push(ticket)
  }

  /** Record a parked admission the running stage decided, against the part
   * in flight. Each slug keeps its latest outcome. */
  admission(outcome: PassAdmission['outcome'], slug: string, level: BuildPriority): void {
    const running = this.running
    if (running === undefined) return
    const part = running.current?.part
    running.admissions.set(slug, { slug, level, outcome, ...(part !== undefined ? { part } : {}) })
  }

  /** Record that the pass carried `slug`'s parked admission to the next
   * pass: on the intake stage, running or closed, where the retry would have
   * run; otherwise on the stage still running, or the last one closed. */
  carriedAdmission(slug: string, level: BuildPriority): void {
    const entry: PassAdmission = { slug, level, outcome: 'carried' }
    const running = this.running
    if (running?.stage === 'intake') {
      running.admissions.set(slug, entry)
      return
    }
    const record =
      this.records.find((candidate) => candidate.stage === 'intake') ??
      (running === undefined ? this.records.at(-1) : undefined)
    if (record === undefined) {
      running?.admissions.set(slug, entry)
      return
    }
    const admissions = (record.admissions ?? []).filter((candidate) => candidate.slug !== slug)
    record.admissions = [...admissions, entry]
  }

  /** Count one continuation the running stage launched or carried (#1491). */
  continuation(outcome: keyof PassContinuations): void {
    if (this.running !== undefined) this.running.continuations[outcome]++
  }

  /** Record that the pass carried `n` continuations to the next pass once its
   * stages ran (#1491): on the admission record when there is one, otherwise
   * on the stage still running, or the last one closed. */
  carriedContinuations(n: number): void {
    if (n <= 0) return
    const running = this.running
    if (running?.stage === 'admission') {
      running.continuations.carried += n
      return
    }
    const record =
      this.records.find((candidate) => candidate.stage === 'admission') ??
      (running === undefined ? this.records.at(-1) : undefined)
    if (record === undefined) {
      if (running !== undefined) running.continuations.carried += n
      return
    }
    const counts = record.continuations ?? { launched: 0, carried: 0 }
    record.continuations = { ...counts, carried: counts.carried + n }
  }

  stop(part: PassStagePart, stopped: PassStop): void {
    const state = this.enter(part)
    if (state !== undefined) state.stopped = strongest(state.stopped, stopped)
  }

  /** Close the running stage into `records`. */
  /** `deadline` when the stage's helpers returned after the work deadline:
   * the item that crossed it, the last one started, had no later gate to
   * mark it, so it is marked here and the stage closes stopped by the
   * deadline. */
  end(deadline = false): void {
    const running = this.running
    if (running === undefined) return
    if (deadline && !running.parts.some((part) => part.stopped === 'deadline')) {
      const crossed = running.lastStarted ?? running.current
      if (crossed !== undefined) crossed.stopped = 'deadline'
    }
    const record = this.close(running)
    this.records.push(deadline ? { ...record, stopped: 'deadline' } : record)
    this.running = undefined
  }

  /** Every record, with a stage still running closed as stopped by the
   * deadline (its in-flight part too). Never mutates the tracker. */
  summary(): PassStageRecord[] {
    const running = this.running
    if (running === undefined) return this.records.map((record) => structuredClone(record))
    const parts = running.parts.map((part) =>
      part === running.current ? { ...part, stopped: 'deadline' as const } : { ...part },
    )
    const closed = this.close({ ...running, parts })
    return [
      ...this.records.map((record) => structuredClone(record)),
      { ...closed, stopped: 'deadline' },
    ]
  }

  private close(running: RunningStage): PassStageRecord {
    return aggregateStage(
      running.stage,
      this.clock() - running.startedAt,
      running.parts.map(({ part, items, total, stopped, carried }) => ({
        part,
        items,
        ...(total !== undefined ? { total } : {}),
        ...(stopped !== undefined ? { stopped } : {}),
        ...(carried !== undefined ? { carried: [...carried] } : {}),
      })),
      [...running.admissions.values()],
      running.continuations,
    )
  }
}
