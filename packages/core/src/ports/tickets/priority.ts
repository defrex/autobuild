import { z } from 'zod'
import type { TicketStartPriority } from '../../events/repository'
import type { BuildPriority, Ticket, TicketPriority, TicketSource } from '../types'

export type { BuildPriority, TicketPriority } from '../types'

/** Every ticket priority level, highest first. */
export const TICKET_PRIORITIES = ['urgent', 'high', 'normal', 'low'] as const

export const ticketPrioritySchema = z.enum(TICKET_PRIORITIES)

/** A build's slot-admission level, as operators name it: the four ticket
 * levels. Persisted facts encode it compatibly (`prioritySetPayload`). */
export const buildPrioritySchema = ticketPrioritySchema

/** A write naming a level other than `normal` reached a source that cannot
 * store priority. */
export class TicketPriorityUnsupported extends Error {
  constructor(readonly source: string) {
    super(`${source} ticket source cannot store ticket priority; nothing was written`)
    this.name = 'TicketPriorityUnsupported'
  }
}

/** Refuse before any write: every level but `normal` needs the capability;
 * `normal` is the value every source already holds. */
export function refuseUnsupportedPriority(
  source: Pick<TicketSource, 'name' | 'priority'>,
  patch: { priority?: unknown },
): void {
  if (patch.priority !== undefined && patch.priority !== 'normal' && !source.priority)
    throw new TicketPriorityUnsupported(source.name)
}

/** Refuse any level but `normal`, then drop a `normal` no-op for a source without the
 * capability so its write (and wire) never names priority. */
export function withoutUnsupportedPriority<T extends { priority?: unknown }>(
  source: Pick<TicketSource, 'name' | 'priority'>,
  patch: T,
): T {
  refuseUnsupportedPriority(source, patch)
  if (source.priority || !('priority' in patch)) return patch
  const { priority: _priority, ...rest } = patch
  return rest as T
}

/** The stored level; absent and unrecognised values read as normal. */
export function ticketPriority(ticket: { priority?: unknown }): TicketPriority {
  const level = ticket.priority
  return typeof level === 'string' && (TICKET_PRIORITIES as readonly string[]).includes(level)
    ? (level as TicketPriority)
    : 'normal'
}

/** The level a ticket is claimed at, and the level its build takes. */
export function dispatchPriority(ticket: { priority?: unknown }): BuildPriority {
  return ticketPriority(ticket)
}

/** 0 for urgent through 3 for low. */
export function priorityRank(level: TicketPriority): number {
  return TICKET_PRIORITIES.indexOf(level)
}

/** Stable four-tier sort: urgent, high, normal, low, each in input order. */
export function byPriority<T extends { priority?: unknown }>(tickets: readonly T[]): T[] {
  const tiers: T[][] = TICKET_PRIORITIES.map(() => [])
  for (const ticket of tickets) tiers[priorityRank(ticketPriority(ticket))]?.push(ticket)
  return tiers.flat()
}

/** Stable four-tier sort by a caller's level: urgent, high, normal, low,
 * each in input order. */
export function byPriorityBy<T>(items: readonly T[], level: (item: T) => TicketPriority): T[] {
  const tiers: T[][] = TICKET_PRIORITIES.map(() => [])
  for (const item of items) tiers[priorityRank(level(item))]?.push(item)
  return tiers.flat()
}

/** The value with `priority` always named, `normal` when absent. */
export function namedPriority<T extends { priority?: unknown }>(
  value: T,
): Omit<T, 'priority'> & { priority: TicketPriority } {
  return { ...value, priority: ticketPriority(value) }
}

/** Stable partition: urgent candidates first, then the rest, each in input
 * order. Kept for plugins; dispatch orders by `byPriority`. */
export function urgentFirst<T extends Pick<Ticket, 'priority'>>(tickets: readonly T[]): T[] {
  const urgent: T[] = []
  const normal: T[] = []
  for (const ticket of tickets) (ticket.priority === 'urgent' ? urgent : normal).push(ticket)
  return [...urgent, ...normal]
}

/** Stable partition by a caller's tier: urgent first, then the rest, each in
 * input order. Kept for plugins; dispatch orders by `byPriorityBy`. */
export function urgentFirstBy<T>(tickets: readonly T[], tier: (ticket: T) => BuildPriority): T[] {
  const urgent: T[] = []
  const normal: T[] = []
  for (const ticket of tickets) (tier(ticket) === 'urgent' ? urgent : normal).push(ticket)
  return [...urgent, ...normal]
}

export function parsePriorityFlag(value: string, flag = '--priority'): TicketPriority {
  const result = ticketPrioritySchema.safeParse(value.trim())
  if (!result.success)
    throw new Error(`${flag}: expected urgent, high, normal or low, got "${value}"`)
  return result.data
}

/** `ab priority`: a build's slot-admission level. */
export function parseBuildPriorityFlag(value: string, flag = 'priority'): BuildPriority {
  const result = buildPrioritySchema.safeParse(value.trim())
  if (!result.success)
    throw new Error(`${flag}: expected urgent, high, normal or low, got "${value}"`)
  return result.data
}

/** Every start request admission tier, in admission order: `manual` first,
 * then the four ticket levels. */
export const START_TIERS = ['manual', 'urgent', 'high', 'normal', 'low'] as const
export type StartTier = (typeof START_TIERS)[number]

export const startTierSchema = z.enum(START_TIERS)

/** `ab start --priority`: a start request's admission tier. */
export function parseStartPriorityFlag(value: string, flag = '--priority'): StartTier {
  const tier = START_TIERS.find((entry) => entry === value.trim())
  if (tier === undefined)
    throw new Error(`${flag}: expected manual, urgent, high, normal or low, got "${value}"`)
  return tier
}

/** The levels persisted facts carry in their additive `level` key. Older
 * readers drop the key and see the fact's two-level field: normal. */
export type RefinedLevel = 'high' | 'low'

function refined(level: string): level is RefinedLevel {
  return level === 'high' || level === 'low'
}

/** `build.created`'s priority fields for a build's level: `urgent` in
 * `priority`, `high` and `low` in `level`, normal omitted. */
export function createdPriorityFields(level: BuildPriority): {
  priority?: 'urgent'
  level?: RefinedLevel
} {
  if (level === 'urgent') return { priority: 'urgent' }
  return refined(level) ? { level } : {}
}

/** A `build.priority-set` payload for a level: `priority` stays two-level
 * (high and low write `normal`) and `level` refines it. */
export function prioritySetPayload(level: BuildPriority): {
  priority: 'urgent' | 'normal'
  level?: RefinedLevel
} {
  return {
    priority: level === 'urgent' ? 'urgent' : 'normal',
    ...(refined(level) ? { level } : {}),
  }
}

/** A start request's persisted tier fields: `priority` stays in its
 * three-tier domain (high and low write `normal`) and `level` refines it. */
export function startTierFields(tier: StartTier): {
  priority: TicketStartPriority
  level?: RefinedLevel
} {
  return refined(tier) ? { priority: 'normal', level: tier } : { priority: tier }
}

/** The admission tier a persisted start request names: its `level` when
 * present, otherwise its `priority`. */
export function startTierOf(request: {
  priority: TicketStartPriority
  level?: RefinedLevel
}): StartTier {
  return request.level ?? request.priority
}
