// Completion filters for `listPage`: the shared matcher and order used by the
// operator's exhaustive fallback, and the typed refusal a native source raises
// when a completion query would examine more rows than its per-request cap.
// Dependency-light on purpose: it imports only port types.
import type { Ticket, TicketPage, TicketPageCriteria } from '../types'

/** Per-request ceiling on ticket rows a native completion query may examine. */
export const TICKET_COMPLETION_SCAN_LIMIT = 5_000

/** A native completion query would examine more than `limit` tickets of the
 * requested state and range; nothing past the cap was read. */
export class TicketCompletionRangeTooBroad extends Error {
  constructor(
    readonly source: string,
    readonly limit: number,
  ) {
    super(
      `${source} ticket source refuses a completion query over more than ${limit} tickets; narrow since/until`,
    )
    this.name = 'TicketCompletionRangeTooBroad'
  }
}

/** True when the request needs a source declaring `completionPaging`. */
export function usesCompletionCriteria(criteria: TicketPageCriteria, page?: TicketPage): boolean {
  return (
    (criteria.excludeLabels?.length ?? 0) > 0 ||
    criteria.since !== undefined ||
    criteria.until !== undefined ||
    page?.order === 'completed'
  )
}

/** The ticket's completion time, when it is resolved and the source knows it. */
export function completionTime(ticket: Ticket): string | undefined {
  return ticket.resolved ? ticket.resolvedAt : undefined
}

/** `excludeLabels` (any match drops) and the half-open completion range. */
export function matchesPageCriteria(ticket: Ticket, criteria: TicketPageCriteria): boolean {
  const excluded = criteria.excludeLabels ?? []
  if (excluded.some((label) => ticket.labels.includes(label))) return false
  if (criteria.since === undefined && criteria.until === undefined) return true
  const at = completionTime(ticket)
  if (at === undefined) return false
  const time = Date.parse(at)
  if (Number.isNaN(time)) return false
  if (criteria.since !== undefined && time < Date.parse(criteria.since)) return false
  if (criteria.until !== undefined && time >= Date.parse(criteria.until)) return false
  return true
}

/** Tickets with a completion time first, most recent first, ties newest filed
 * (latest in input order) first; the rest follow newest filed first. Input is
 * in filing order. */
export function orderCompleted(tickets: readonly Ticket[]): Ticket[] {
  const indexed = tickets.map((ticket, index) => {
    const at = completionTime(ticket)
    const time = at === undefined ? Number.NaN : Date.parse(at)
    return { ticket, index, time }
  })
  return indexed
    .sort((a, b) => {
      const aHas = !Number.isNaN(a.time)
      const bHas = !Number.isNaN(b.time)
      if (aHas !== bHas) return aHas ? -1 : 1
      if (aHas && a.time !== b.time) return b.time - a.time
      return b.index - a.index
    })
    .map((entry) => entry.ticket)
}
