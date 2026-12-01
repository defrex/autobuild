import { byPriority, ticketPriority } from '../../ports/tickets/priority'
import type { Ticket, TicketPriority } from '../../ports/types'

/** The word every frontend shows on an urgent queued ticket or build. */
export const URGENT_MARK = 'URGENT'

/** The word every frontend shows for each level; normal is unmarked. */
export const PRIORITY_MARKS: Record<TicketPriority, string | undefined> = {
  urgent: URGENT_MARK,
  high: 'HIGH',
  normal: undefined,
  low: 'LOW',
}

export interface QueuedTicket<T> {
  ticket: T
  level: TicketPriority
  /** The level's mark (`PRIORITY_MARKS`); omitted for normal. */
  mark?: string
}

/** Queued tickets in dispatch order — urgent, high, normal, then low, each in
 * the source's order — each with its level and mark. */
export function queuedTickets<T extends Pick<Ticket, 'priority'>>(
  tickets: readonly T[],
): QueuedTicket<T>[] {
  return byPriority(tickets).map((ticket) => {
    const level = ticketPriority(ticket)
    const mark = PRIORITY_MARKS[level]
    return { ticket, level, ...(mark !== undefined ? { mark } : {}) }
  })
}
