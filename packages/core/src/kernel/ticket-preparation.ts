import type { RepositoryEvent } from '../events/repository'
import type { TicketRef } from '../ontology'
import { defineReducer } from './incremental'

export interface TicketPreparation {
  attempt: string
  ticket: TicketRef
  readyState: string
  claimedState: string
  claimed: boolean
  slug?: string
  /** Present when the store attested keyed creation for this attempt. */
  creationKey?: string
  handback?: string
  stage?: string
  error?: string
  recoveryError?: string
  retryAt?: string
  /** Spec-standard parts a bounce found missing. */
  missing?: string[]
  /** Its hand-back has been reported (`ticket.handed-back`). */
  reported?: boolean
  /** The bounded invocation's work deadline (ISO) the latest `intended` was
   * written under. An attempt past it with no recorded failure or bounce was
   * interrupted by that deadline: it resumes and is never handed back. */
  workDeadlineAt?: string
  /** Admitted without a claim call (the preparation would not fit before the
   * work deadline); cleared when a later `intended` records the claim start. */
  claimDeferred?: true
  /** The build level admission decided, recorded by a bounded pass. A
   * carried attempt resumes with it. */
  level?: 'urgent' | 'high' | 'normal' | 'low'
}
/** Completed attempts leave no historical entries in the canonical value. */
export const ticketPreparationReducer = defineReducer<
  Record<string, TicketPreparation>,
  RepositoryEvent,
  Record<string, TicketPreparation>
>({
  identity: 'ticketPreparation',
  initial: () => ({}),
  fold(acc, events) {
    for (const event of events) {
      if (event.type === 'ticket-preparation.intended') {
        acc[event.payload.attempt] = { ...event.payload, claimed: false }
        continue
      }
      if (event.type === 'ticket.handed-back') {
        const attempt = event.payload.attempt
        const held = attempt === undefined ? undefined : acc[attempt]
        if (held) held.reported = true
        continue
      }
      if (!event.type.startsWith('ticket-preparation.')) continue
      if (!('attempt' in event.payload)) continue
      const held = acc[event.payload.attempt]
      if (!held) continue
      switch (event.type) {
        case 'ticket-preparation.claimed':
          held.claimed = true
          break
        case 'ticket-preparation.creation-selected':
          held.slug = event.payload.slug
          if (event.payload.creationKey) held.creationKey = event.payload.creationKey
          break
        case 'ticket-preparation.handback-selected':
          held.handback = event.payload.state
          if (event.payload.missing) held.missing = [...event.payload.missing]
          break
        case 'ticket-preparation.failed':
          held.claimed = event.payload.claimed
          held.error ??= event.payload.error
          held.stage = event.payload.stage
          held.handback = event.payload.handback
          break
        case 'ticket-preparation.recovery-failed':
          held.claimed ||= event.payload.claimed ?? false
          if (event.payload.handback) held.handback = event.payload.handback
          if (event.payload.preparationError) held.error ??= event.payload.preparationError
          held.recoveryError = event.payload.error
          held.retryAt = event.payload.retryAt
          break
        case 'ticket-preparation.resolved':
          delete acc[event.payload.attempt]
          break
      }
    }
  },
  finish: (acc) => structuredClone(acc),
})

/** The one operator line for a durably abandoned attempt. An unconfirmed
 * claim is never reported as applied: its provider outcome is unknown. An
 * event written before claim certainty was recorded says so. */
export function abandonedPreparationDiagnostic(
  attempt: { attempt: string; ticket: TicketRef; claimed?: boolean },
  reason?: string,
): string {
  const claim =
    attempt.claimed === true
      ? 'claim confirmed'
      : attempt.claimed === false
        ? 'claim unconfirmed (provider outcome unknown; it may have applied the claim)'
        : 'claim certainty not recorded (provider outcome unknown)'
  return `ticket ${attempt.ticket.id} (${attempt.ticket.source}): preparation ${attempt.attempt} abandoned; ${claim}; ticket unchanged — ${reason ?? 'no reason recorded'}`
}
