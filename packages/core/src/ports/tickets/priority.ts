import { z } from 'zod'
import type { TicketStartPriority } from '../../events/repository'
import type { BuildPriority, Ticket, TicketPriority, TicketSource } from '../types'

export type { BuildPriority, TicketPriority } from '../types'

/** Every ticket priority level, highest first. */
export const TICKET_PRIORITIES = ['urgent', 'high', 'normal', 'low'] as const

export const ticketPrioritySchema = z.enum(TICKET_PRIORITIES)

/** A build's slot-admission tier; deliberately two-level. */
export const buildPrioritySchema = z.enum(['urgent', 'normal'])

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

/** The build tier a ticket is claimed at: `urgent` stays urgent, every other
 * level is normal. */
export function dispatchPriority(ticket: { priority?: unknown }): BuildPriority {
  return ticketPriority(ticket) === 'urgent' ? 'urgent' : 'normal'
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

/** The value with `priority` always named, `normal` when absent. */
export function namedPriority<T extends { priority?: unknown }>(
  value: T,
): Omit<T, 'priority'> & { priority: TicketPriority } {
  return { ...value, priority: ticketPriority(value) }
}

/** Stable partition: urgent candidates first, then the rest, each in input order. */
export function urgentFirst<T extends Pick<Ticket, 'priority'>>(tickets: readonly T[]): T[] {
  const urgent: T[] = []
  const normal: T[] = []
  for (const ticket of tickets) (ticket.priority === 'urgent' ? urgent : normal).push(ticket)
  return [...urgent, ...normal]
}

/** Stable partition by a caller's tier: urgent first, then the rest, each in
 * input order. */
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

/** `ab priority`: a build's slot-admission tier. */
export function parseBuildPriorityFlag(value: string, flag = 'priority'): BuildPriority {
  const result = buildPrioritySchema.safeParse(value.trim())
  if (!result.success) throw new Error(`${flag}: expected urgent or normal, got "${value}"`)
  return result.data
}

const START_PRIORITIES: readonly TicketStartPriority[] = ['manual', 'urgent', 'normal']

/** `ab start --priority`: a start request's admission tier. */
export function parseStartPriorityFlag(value: string, flag = '--priority'): TicketStartPriority {
  const priority = START_PRIORITIES.find((tier) => tier === value.trim())
  if (priority === undefined)
    throw new Error(`${flag}: expected manual, urgent or normal, got "${value}"`)
  return priority
}
