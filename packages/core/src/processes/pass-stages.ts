/**
 * Priority-ordered place queue for a bounded dispatcher pass (#1495). Pure:
 * floor sizing, per-place time limits, pending-first ordering, the per-pass
 * place record and its rendering. The Dispatcher owns the clock reads and
 * store writes.
 *
 * A bounded pass reserves a floor at the end of its window for admission and
 * intake (#1460, `boundedPassPlan`):
 *
 *   F = min( max(4p, W/3), W/2 )        admission + intake floor
 *   I = min( F/2, p + 10 s + 5 s )      intake's reserve inside the floor
 *
 * Before the floor (`floorAt = deadlineAt − F`), the pass serves places in
 * priority order:
 *   1. `store-settlement` — store-only settlement of ended executions (all time before floor)
 *   2. `continuations` — running builds' next phases or relaunches (all time before floor)
 *   3. `settlement` — provider/forge settlement and liveness (until half time left before floor)
 *   4. `waits` — ticket waits on cadence (first item while before floor, then half time left)
 *   5. `woken` — woken builds by priority and repo-scoped wake work (half time left)
 *   6. `due` — due builds, safety polls, pending/sweep, backstop, retries (half time left)
 *
 * Inside the floor:
 *   7. `early-starts` — urgent and manual start requests (until `intakeAt`)
 *   8. `floor-continuations` — continuations not yet served (until `intakeAt`)
 *   9. `admission` — remaining admission, carried preparations/parked, nodes (until `intakeAt`)
 *  10. `intake` — ready-ticket scan, claims, late starts, retries, harvest, context (claims until `intakeCut`)
 */
import {
  MAX_PASS_STATE_PENDING,
  MAX_STAGE_ADMISSIONS,
  PASS_PLACE_NAMES,
  PASS_PLACE_STOPS,
  type RepositoryEventPayload,
} from '../events/repository'
import type { BuildPriority } from '../ports/types'

export { PASS_PLACE_NAMES, PASS_PLACE_STOPS }

export type PassPlace = (typeof PASS_PLACE_NAMES)[number]
export type PassPlaceStop = (typeof PASS_PLACE_STOPS)[number]

/** The places that run before a bounded pass's admission and intake floor. */
export const PRE_FLOOR_PLACES: readonly PassPlace[] = [
  'store-settlement',
  'continuations',
  'settlement',
  'waits',
  'woken',
  'due',
]

export function isPreFloorPlace(place: PassPlace): boolean {
  return PRE_FLOOR_PLACES.includes(place)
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
 * pre-floor places share the first 105 s, floor admission places (`early-starts`,
 * `floor-continuations`, `admission`) may start work until 165 s, and `intake`
 * claims until 205 s. `floorAt = deadlineAt − F`, `intakeAt = deadlineAt − I`,
 * `intakeCut = deadlineAt − 5 s` (never before `intakeAt`). Every duration is
 * clamped at zero.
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

/** Half the time left between `startedAt` and `limitAt`. */
export function halfTimeLeftCut(startedAt: number, limitAt: number): number {
  return startedAt + 0.5 * Math.max(0, limitAt - startedAt)
}

/** A bounded place's hard stop: `floorAt` before the floor, `intakeAt` for
 * `early-starts`/`floor-continuations`/`admission`, and `deadlineAt` for
 * `intake`. */
export function placeHardStop(place: PassPlace, plan: BoundedPassPlan, deadlineAt: number): number {
  if (isPreFloorPlace(place)) return plan.floorAt
  if (place === 'intake') return deadlineAt
  return plan.intakeAt
}

/** A bounded place's soft start limit:
 * - `store-settlement`, `continuations`: all time before `floorAt`
 * - `settlement`, `waits`, `woken`, `due`: half the time left before `floorAt`
 * - `early-starts`, `floor-continuations`, `admission`: `intakeAt`
 * - `intake`: `intakeCut` (for claims/retries)
 */
export function placeCut(
  place: PassPlace,
  startedAt: number,
  plan: BoundedPassPlan,
  _deadlineAt: number,
): number {
  switch (place) {
    case 'store-settlement':
    case 'continuations':
      return plan.floorAt
    case 'settlement':
    case 'waits':
    case 'woken':
    case 'due':
      return halfTimeLeftCut(startedAt, plan.floorAt)
    case 'early-starts':
    case 'floor-continuations':
    case 'admission':
      return plan.intakeAt
    case 'intake':
      return plan.intakeCut
  }
}

/** Whether `place` may start its first item even if its half-time-left cut has
 * already passed while before its hard stop: only `waits` (whose batched
 * tracker lookup precedes its per-item loop) carries this rule (#1495). */
export function placeFirstItemAllowed(
  place: PassPlace,
  startedInPlace: number,
  now: number,
  hardStopAt: number,
): boolean {
  return place === 'waits' && startedInPlace === 0 && now < hardStopAt
}

/** Pending-first serving order (#1495): items whose key was recorded pending
 * from an earlier cut pass first, in recorded order, then all remaining items
 * in canonical key order (plain code-unit comparison), with no cursor
 * rotation. */
export function pendingFirst<T>(
  items: readonly T[],
  key: (item: T) => string,
  pending?: readonly string[],
): T[] {
  const byKey = new Map<string, T>()
  for (const item of items) byKey.set(key(item), item)
  const first: T[] = []
  for (const id of pending ?? []) {
    const item = byKey.get(id)
    if (item === undefined) continue
    byKey.delete(id)
    first.push(item)
  }
  const rest = [...byKey.values()].sort((a, b) => {
    const left = key(a)
    const right = key(b)
    return left < right ? -1 : left > right ? 1 : 0
  })
  return [...first, ...rest]
}

/** The keys a place loop did not reach, in serving order and capped at `cap`;
 * undefined once every item was reached. */
export function pendingSuffix(
  ordered: readonly string[],
  reached: number,
  cap = MAX_PASS_STATE_PENDING,
): string[] | undefined {
  if (reached >= ordered.length) return undefined
  return ordered.slice(reached, reached + cap)
}

/** One parked admission a place decided (#1435): `admitted` took a slot,
 * `deferred` waited for this pass's intake to evaluate claims, `carried`
 * left the deferral to the next pass. */
export interface PassAdmission {
  slug: string
  level: BuildPriority
  outcome: 'admitted' | 'deferred' | 'carried'
}

export interface PassPlaceRecord {
  place: PassPlace
  ms: number
  started: number
  finished: number
  carried: number
  stopped?: PassPlaceStop
  /** Tickets whose preparation this place carried to the next pass (#1431). */
  carriedTickets?: string[]
  /** Every parked admission the place decided, each build once with its
   * latest outcome. Uncapped in memory; `boundPlaceRecords` bounds the
   * durable copy. */
  admissions?: PassAdmission[]
  /** Admissions the durable record omitted beyond its bound. */
  admissionsOmitted?: number
}

/** Most ticket ids one place record carries. */
const MAX_CARRIED = 8

function strongestPlaceStop(
  a: PassPlaceStop | undefined,
  b: PassPlaceStop | undefined,
): PassPlaceStop | undefined {
  if (a === 'deadline' || b === 'deadline') return 'deadline'
  if (a === 'floor' || b === 'floor') return 'floor'
  return a ?? b
}

/** The records as they become durable: each keeps its first
 * `MAX_STAGE_ADMISSIONS` admissions and counts the rest in
 * `admissionsOmitted`. The in-memory records keep every admission. */
export function boundPlaceRecords(records: readonly PassPlaceRecord[]): PassPlaceRecord[] {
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

const carriedText = (carried: readonly string[] | undefined) =>
  carried !== undefined && carried.length > 0 ? ` carried ${carried.join(', ')}` : ''

const ADMISSION_OUTCOMES = ['admitted', 'deferred', 'carried'] as const

function admissionsText(record: {
  admissions?: readonly PassAdmission[]
  admissionsOmitted?: number
}): string {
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

/** The dispatch log's `stages:` summary for priority-ordered places (#1495),
 * reporting `started/finished/carried` per place, for example:
 * `continuations 12.4s 3/3/0 · settlement 18.0s 4/3/2 (limit) · early-starts 1.0s 1/1/0 · intake 2.4s 0/0/1 carried FLINT-1490 (deadline)`. */
export function formatPassPlaces(records: readonly PassPlaceRecord[]): string {
  return records
    .map((record) => {
      const tickets = carriedText(record.carriedTickets)
      const stopped = record.stopped ? ` (${record.stopped})` : ''
      return `${record.place} ${(record.ms / 1000).toFixed(1)}s ${record.started}/${record.finished}/${record.carried}${tickets}${stopped}${admissionsText(record)}`
    })
    .join(' · ')
}

/** Where the work deadline stopped a bounded pass: the place in flight with
 * its started/finished/carried counts, for example
 * `settlement (started 4, finished 3, carried 2)`. Undefined when no place
 * stopped at the deadline. */
export function placeDeadlineStopDetail(records: readonly PassPlaceRecord[]): string | undefined {
  const record = records.findLast((candidate) => candidate.stopped === 'deadline')
  if (record === undefined) return undefined
  return `${record.place} (started ${record.started}, finished ${record.finished}, carried ${record.carried})`
}

/** The dispatch log's deadline line for a pass the work deadline cut short,
 * for example `work deadline reached during settlement (started 4, finished 3, carried 2)`. */
export function formatPlaceDeadlineStop(records: readonly PassPlaceRecord[]): string | undefined {
  const detail = placeDeadlineStopDetail(records)
  return detail === undefined ? undefined : `work deadline reached during ${detail}`
}

interface PlaceState {
  place: PassPlace
  ms: number
  started: number
  finished: number
  carried: number
  stopped?: PassPlaceStop
  carriedTickets: string[]
  admissions: Map<string, PassAdmission>
}

interface RunningPlace {
  state: PlaceState
  enteredAt: number
}

/**
 * The per-pass place tracker (#1495). Places open with `begin(place)` and
 * merge re-entries (for example when a mid-pass signal re-enters
 * `continuations`) into the same place record in first-entry order. Calls made
 * while no place is open (an unbounded pass) are no-ops.
 */
export class PassPlaceTracker {
  private readonly places: PlaceState[] = []
  private running: RunningPlace | undefined
  private _totalStarted = 0

  constructor(private readonly clock: () => number) {}

  begin(place: PassPlace): void {
    let state = this.places.find((candidate) => candidate.place === place)
    if (state === undefined) {
      state = {
        place,
        ms: 0,
        started: 0,
        finished: 0,
        carried: 0,
        carriedTickets: [],
        admissions: new Map(),
      }
      this.places.push(state)
    }
    this.running = { state, enteredAt: this.clock() }
  }

  /** Record one work item starting in the active place. */
  start(): void {
    if (this.running === undefined) return
    this.running.state.started += 1
    this._totalStarted += 1
  }

  /** Record one work item finishing in the active place. */
  finish(): void {
    if (this.running === undefined) return
    this.running.state.finished += 1
  }

  /** Record `n` items carried to the next pass from the active place. */
  carry(n = 1): void {
    if (this.running === undefined || n <= 0) return
    this.running.state.carried += n
  }

  /** Record `n` carried items on `place` (running or already recorded, falling
   * back to the active or last recorded place if `place` never ran). */
  carryOn(place: PassPlace, n: number): void {
    if (n <= 0) return
    const target =
      (this.running?.state.place === place ? this.running.state : undefined) ??
      this.places.find((candidate) => candidate.place === place) ??
      this.running?.state ??
      this.places.at(-1)
    if (target !== undefined) {
      target.carried += n
      return
    }
    this.places.push({
      place,
      ms: 0,
      started: 0,
      finished: 0,
      carried: n,
      carriedTickets: [],
      admissions: new Map(),
    })
  }

  /** Record a ticket id whose preparation the active place carried. */
  carryTicket(ticket: string): void {
    const state = this.running?.state
    if (state === undefined) return
    if (!state.carriedTickets.includes(ticket) && state.carriedTickets.length < MAX_CARRIED)
      state.carriedTickets.push(ticket)
  }

  /** Items started in `place` (or the active place when omitted). */
  startedCount(place?: PassPlace): number {
    if (place === undefined) return this.running?.state.started ?? 0
    return this.places.find((candidate) => candidate.place === place)?.started ?? 0
  }

  /** Total items started across all places in this pass. */
  totalStarted(): number {
    return this._totalStarted
  }

  /** Record why the active place stopped starting new items. */
  stop(stopped: PassPlaceStop): void {
    if (this.running === undefined) return
    this.running.state.stopped = strongestPlaceStop(this.running.state.stopped, stopped)
  }

  /** Record a parked admission decided in the active place. */
  admission(outcome: PassAdmission['outcome'], slug: string, level: BuildPriority): void {
    if (this.running === undefined) return
    this.running.state.admissions.set(slug, { slug, level, outcome })
  }

  /** Record that the pass carried `slug`'s parked admission to the next pass:
   * on `intake` if open/recorded, else `admission` if open/recorded, else the
   * active or last recorded place. */
  carriedAdmission(slug: string, level: BuildPriority): void {
    const entry: PassAdmission = { slug, level, outcome: 'carried' }
    const target =
      (this.running?.state.place === 'intake' ? this.running.state : undefined) ??
      this.places.find((candidate) => candidate.place === 'intake') ??
      (this.running?.state.place === 'admission' ? this.running.state : undefined) ??
      this.places.find((candidate) => candidate.place === 'admission') ??
      this.running?.state ??
      this.places.at(-1)
    if (target !== undefined) target.admissions.set(slug, entry)
  }

  /** Close the active place entry, accumulating elapsed ms. */
  end(deadline = false): void {
    const running = this.running
    if (running === undefined) return
    running.state.ms += Math.max(0, Math.round(this.clock() - running.enteredAt))
    if (deadline) running.state.stopped = strongestPlaceStop(running.state.stopped, 'deadline')
    this.running = undefined
  }

  /** Every recorded place, with any active place closed as stopped by the
   * deadline without mutating the tracker. */
  summary(): PassPlaceRecord[] {
    const running = this.running
    return this.places.map((state) => {
      const active = running !== undefined && running.state === state
      const ms = state.ms + (active ? Math.max(0, Math.round(this.clock() - running.enteredAt)) : 0)
      const stopped = active ? strongestPlaceStop(state.stopped, 'deadline') : state.stopped
      const admissions = [...state.admissions.values()].map((entry) => ({ ...entry }))
      return {
        place: state.place,
        ms,
        started: state.started,
        finished: state.finished,
        carried: state.carried,
        ...(stopped !== undefined ? { stopped } : {}),
        ...(state.carriedTickets.length > 0 ? { carriedTickets: [...state.carriedTickets] } : {}),
        ...(admissions.length > 0 ? { admissions } : {}),
      }
    })
  }
}

// ── Legacy pre-1.25 stage rendering (historical tick replay only) ──────────

export type LegacyPassStageRecord = NonNullable<
  RepositoryEventPayload<'dispatcher.tick-completed'>['counters']['stages']
>[number]

const legacyProgress = (items: number, total: number | undefined) =>
  total === undefined ? `${items}` : `${items}/${total}`

const legacyOfTotal = (items: number, total: number | undefined) =>
  total === undefined ? `${items} started` : `${items} of ${total}`

/** Render historical pre-1.25 `counters.stages` records in `ab repository status`. */
export function formatLegacyPassStages(records: readonly LegacyPassStageRecord[]): string {
  return records
    .map((record) => {
      const parts = record.parts
        ? ` (${record.parts
            .map(
              (part) =>
                `${part.part} ${legacyProgress(part.items, part.total)}${carriedText(part.carried)}${part.stopped ? ` ${part.stopped}` : ''}`,
            )
            .join(', ')})`
        : carriedText(record.carried)
      const stopped = record.stopped ? ` (${record.stopped})` : ''
      const continuations = record.continuations
        ? ` continuations launched ${record.continuations.launched}, carried ${record.continuations.carried}`
        : ''
      return `${record.stage} ${(record.ms / 1000).toFixed(1)}s ${legacyProgress(record.items, record.total)}${parts}${stopped}${continuations}${admissionsText(record)}`
    })
    .join(' · ')
}

/** Historical pre-1.25 deadline stop detail for `ab repository status`. */
export function legacyDeadlineStopDetail(
  records: readonly LegacyPassStageRecord[],
): string | undefined {
  const record = records.findLast((candidate) => candidate.stopped === 'deadline')
  if (record === undefined) return undefined
  const part = record.parts?.findLast((candidate) => candidate.stopped === 'deadline')
  if (part === undefined) return `${record.stage} (${legacyOfTotal(record.items, record.total)})`
  return (
    `${record.stage}: ${part.part} ${legacyOfTotal(part.items, part.total)} ` +
    `(${legacyOfTotal(record.items, record.total)} overall)`
  )
}
