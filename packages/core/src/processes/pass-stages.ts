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
 */
import { PASS_STAGE_NAMES, PASS_STAGE_PART_NAMES, ROTATED_PASS_PARTS } from '../events/repository'

export { PASS_STAGE_NAMES, PASS_STAGE_PART_NAMES, ROTATED_PASS_PARTS }

export type PassStage = (typeof PASS_STAGE_NAMES)[number]
export type PassStagePart = (typeof PASS_STAGE_PART_NAMES)[number]
export type RotatedPassPart = (typeof ROTATED_PASS_PARTS)[number]
export type PassStop = 'share' | 'deadline'
export type PassCursors = Partial<Record<RotatedPassPart, string>>

/** Each stage's parts, in the order its helpers run. */
export const PASS_STAGE_PARTS: Record<PassStage, readonly PassStagePart[]> = {
  deferred: ['deferred'],
  settlement: ['executions', 'harvest', 'sandboxes'],
  preparations: ['preparations'],
  janitor: ['janitor'],
  recovery: ['handbacks', 'dispatches', 'resume'],
  sweep: ['waits', 'sweep'],
  admission: ['nodes', 'starts'],
  intake: ['tickets', 'parked', 'starts', 'harvest-trigger', 'context'],
}

/** The share of the time left when a stage starts that it may spend starting
 * new items. Intake's 1 runs it to the work deadline. */
export const PASS_STAGE_SHARES: Record<PassStage, number> = {
  deferred: 1 / 2,
  settlement: 1 / 4,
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

export interface PassStagePartRecord {
  part: PassStagePart
  items: number
  total?: number
  stopped?: PassStop
  /** Tickets whose preparation this part carried to the next pass. */
  carried?: string[]
}

export interface PassStageRecord {
  stage: PassStage
  ms: number
  items: number
  total?: number
  stopped?: PassStop
  /** Tickets whose preparation the stage carried to the next pass (#1431). */
  carried?: string[]
  parts?: PassStagePartRecord[]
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
    ...(parts.length > 1 ? { parts: parts.map((part) => ({ ...part })) } : {}),
  }
}

const progress = (items: number, total: number | undefined) =>
  total === undefined ? `${items}` : `${items}/${total}`

const carriedText = (carried: readonly string[] | undefined) =>
  carried !== undefined && carried.length > 0 ? ` carried ${carried.join(', ')}` : ''

/** The dispatch log's `stages:` summary, for example
 * `settlement 3.1s 6/11 (executions 5/9, harvest 1/2, sandboxes 0/0) · janitor 131.4s 4/12 (share)`.
 * A carried preparation reads `intake 2.4s 0/22 (tickets 0/22 carried FLINT-1490, …)`. */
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
      return `${record.stage} ${(record.ms / 1000).toFixed(1)}s ${progress(record.items, record.total)}${parts}${stopped}`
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
    this.running = { stage, startedAt: this.clock(), parts: [] }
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
    )
  }
}
