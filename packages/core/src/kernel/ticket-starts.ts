import type { RepositoryEvent, TicketStartOutcome, TicketStartPriority } from '../events/repository'
import type { TicketRef } from '../ontology'
import { startTierOf } from '../ports/tickets/priority'
import { defineReducer } from './incremental'

/** An operator's single-ticket start request the dispatcher has not settled. */
export interface PendingTicketStart {
  /** Seq of the `ticket.start-requested` event; settlement names it. */
  seq: number
  ts: string
  ticket: TicketRef
  /** The request's persisted slot-admission tier; a re-request may change
   * it. `level` refines it (`startTierOf`). */
  priority: TicketStartPriority
  /** A high or low tier (#1354), with `priority` then `normal`; omitted
   * otherwise. Read the tier through `startTierOf`. */
  level?: 'high' | 'low'
  /** When a re-request last changed the tier; omitted while unchanged. */
  prioritySetAt?: string
  by?: string
}

/** A settled or cancelled request, newest last. */
export interface SettledTicketStart {
  request: number
  ticket: TicketRef
  priority: TicketStartPriority
  level?: 'high' | 'low'
  outcome: TicketStartOutcome | 'cancelled'
  slug?: string
  detail?: string
  at: string
  by?: string
}

/** Canonical identity of one hosted build's recorded ticket ref. */
export interface RecordedTicketIdentity {
  recorded: string
  canonical: string
}

export interface TicketStarts {
  /** Keyed by `ticketStartKey` of the canonical ref. */
  pending: Record<string, PendingTicketStart>
  recent: SettledTicketStart[]
  /** Keyed by build slug; removed only when a writer releases the build. */
  identities: Record<string, RecordedTicketIdentity>
}

export const TICKET_START_RECENT_LIMIT = 8

export function ticketStartKey(ref: TicketRef): string {
  return `${ref.source}:${ref.id}`
}

/** Pending operator start requests, the most recent settlements, and the
 * durable canonical identities of hosted active builds. A repeated request
 * for a pending key keeps the first request's seq and only updates its
 * tier when that differs, and a settle or cancel
 * applies only to the pending request it names, so a stale one never closes
 * a newer request. Bounded by pending requests, the recent cap, and builds
 * not yet released. */
export const ticketStartsReducer = defineReducer<TicketStarts, RepositoryEvent, TicketStarts>({
  identity: 'ticketStarts',
  initial: () => ({ pending: {}, recent: [], identities: {} }),
  fold(acc, events) {
    const settle = (entry: SettledTicketStart) => {
      acc.recent.push(entry)
      if (acc.recent.length > TICKET_START_RECENT_LIMIT)
        acc.recent.splice(0, acc.recent.length - TICKET_START_RECENT_LIMIT)
    }
    for (const event of events) {
      if (event.type === 'ticket.start-requested') {
        const key = ticketStartKey(event.payload.ticket)
        const existing = acc.pending[key]
        if (existing !== undefined) {
          if (startTierOf(existing) !== startTierOf(event.payload)) {
            existing.priority = event.payload.priority
            if (event.payload.level !== undefined) existing.level = event.payload.level
            else delete existing.level
            existing.prioritySetAt = event.ts
          }
          continue
        }
        acc.pending[key] = {
          seq: event.seq,
          ts: event.ts,
          ticket: event.payload.ticket,
          priority: event.payload.priority,
          ...(event.payload.level !== undefined ? { level: event.payload.level } : {}),
          ...(event.actor.kind === 'human' ? { by: event.actor.user } : {}),
        }
      } else if (event.type === 'ticket.start-cancelled' || event.type === 'ticket.start-settled') {
        const key = ticketStartKey(event.payload.ticket)
        const pending = acc.pending[key]
        if (pending?.seq !== event.payload.request) continue
        delete acc.pending[key]
        settle(
          event.type === 'ticket.start-cancelled'
            ? {
                request: pending.seq,
                ticket: pending.ticket,
                priority: pending.priority,
                ...(pending.level !== undefined ? { level: pending.level } : {}),
                outcome: 'cancelled',
                at: event.ts,
                ...(event.actor.kind === 'human' ? { by: event.actor.user } : {}),
              }
            : {
                request: pending.seq,
                ticket: pending.ticket,
                priority: pending.priority,
                ...(pending.level !== undefined ? { level: pending.level } : {}),
                outcome: event.payload.outcome,
                ...(event.payload.slug !== undefined ? { slug: event.payload.slug } : {}),
                ...(event.payload.detail !== undefined ? { detail: event.payload.detail } : {}),
                at: event.ts,
                ...(pending.by !== undefined ? { by: pending.by } : {}),
              },
        )
      } else if (event.type === 'ticket.identity-recorded') {
        for (const slug of event.payload.released ?? []) delete acc.identities[slug]
        for (const { build, recorded, canonical } of event.payload.identities)
          acc.identities[build] = { recorded, canonical }
      }
    }
  },
  finish: (acc) => structuredClone(acc),
})
