/**
 * Webhook delivery health and the forge safety-poll interval (SPEC §12
 * "Forge safety poll and webhook delivery health", RFC 0008 §6.3, #1509).
 * Pure: no IO, no clock.
 *
 * A repository's GitHub webhook delivery is verified once a verified delivery
 * or ping (`forge.webhook-received`) exists and no active degradation holds
 * it. While verified, a build that waits on the forge is safety-polled once
 * per `policy.forgeSafetyPollSeconds`; otherwise every pass. A safety poll
 * that observes a forge change no matching `forge.signaled` announced records
 * `forge.webhook-unannounced`; the third within 24 hours raises one
 * `forge.webhook-degraded`, held for 24 hours and recovered by the first
 * delivery received after the hold (`forge.webhook-recovered`).
 */
import type { EventPayload } from '../events/payloads'
import type { RepositoryEvent, RepositoryEventPayload } from '../events/repository'
import { defineReducer } from './incremental'

/** Unannounced changes within the window that degrade delivery. */
export const WEBHOOK_UNANNOUNCED_THRESHOLD = 3
/** The threshold's window, and how long a degradation holds before a later
 * delivery can recover it. */
export const WEBHOOK_UNANNOUNCED_WINDOW_MS = 24 * 60 * 60 * 1000

export type UnannouncedChange =
  RepositoryEventPayload<'forge.webhook-degraded'>['unannounced'][number]
export type ForgeChangeKind = UnannouncedChange['changes'][number]

export interface WebhookDeliveryValue {
  /** The latest verified delivery or ping; `at` is its receipt time. */
  latest?: { at: string; event: string; deliveryId: string }
  /** The active degradation; `since` is its `forge.webhook-degraded` time. */
  degraded?: { since: string; unannounced: UnannouncedChange[] }
  /** Unannounced changes since the last degradation or recovery, newest
   * last, at most the threshold. */
  unannounced: UnannouncedChange[]
}

export const webhookDeliveryReducer = defineReducer<
  WebhookDeliveryValue,
  RepositoryEvent,
  WebhookDeliveryValue
>({
  identity: 'webhookDelivery',
  initial: () => ({ unannounced: [] }),
  fold(acc, events) {
    for (const event of events) {
      if (event.type === 'forge.webhook-received')
        acc.latest = {
          at: event.ts,
          event: event.payload.event,
          deliveryId: event.payload.deliveryId,
        }
      else if (event.type === 'forge.webhook-unannounced') {
        acc.unannounced.push({
          slug: event.payload.slug,
          changes: [...event.payload.changes],
          at: event.ts,
        })
        acc.unannounced = acc.unannounced.slice(-WEBHOOK_UNANNOUNCED_THRESHOLD)
      } else if (event.type === 'forge.webhook-degraded') {
        acc.degraded = { since: event.ts, unannounced: structuredClone(event.payload.unannounced) }
        acc.unannounced = []
      } else if (event.type === 'forge.webhook-recovered') {
        delete acc.degraded
        acc.unannounced = []
      }
    }
  },
  finish: (acc) => structuredClone(acc),
})

export type WebhookDeliveryStatus = 'unavailable' | 'unverified' | 'verified' | 'degraded'

export interface WebhookDeliveryHealth {
  status: WebhookDeliveryStatus
  latest?: WebhookDeliveryValue['latest']
  degraded?: WebhookDeliveryValue['degraded'] & { until: string }
  /** A degraded repository's recovering delivery: one received after the
   * hold ended. */
  recoverable?: { deliveryId: string; event: string }
}

/** The repository's delivery health at `now`. A non-GitHub forge has no
 * webhook delivery. */
export function webhookDeliveryHealth(
  value: WebhookDeliveryValue | undefined,
  input: { now: number; forge: string },
): WebhookDeliveryHealth {
  if (input.forge !== 'github') return { status: 'unavailable' }
  const latest = value?.latest
  const degraded = value?.degraded
  if (degraded !== undefined) {
    const until = Date.parse(degraded.since) + WEBHOOK_UNANNOUNCED_WINDOW_MS
    const recoverable =
      latest !== undefined && input.now >= until && Date.parse(latest.at) > until
        ? { deliveryId: latest.deliveryId, event: latest.event }
        : undefined
    return {
      status: 'degraded',
      ...(latest !== undefined ? { latest } : {}),
      degraded: { ...degraded, until: new Date(until).toISOString() },
      ...(recoverable !== undefined ? { recoverable } : {}),
    }
  }
  if (latest === undefined) return { status: 'unverified' }
  return { status: 'verified', latest }
}

/** The forge safety-poll interval: the configured one only while delivery is
 * verified, otherwise zero (every pass). */
export function forgeSafetyIntervalMs(
  status: WebhookDeliveryStatus,
  policySeconds: number,
): number {
  return status === 'verified' ? policySeconds * 1000 : 0
}

/** The unannounced changes within the window ending at `now`. */
export function recentUnannounced(
  entries: readonly UnannouncedChange[],
  now: number,
): UnannouncedChange[] {
  return entries.filter((entry) => now - Date.parse(entry.at) < WEBHOOK_UNANNOUNCED_WINDOW_MS)
}

/** A forge change one janitor visit observed and recorded, with its subject. */
export type ForgeChange =
  | { kind: 'merge'; pr: number }
  | { kind: 'pr-check'; check: 'closed'; pr: number }
  | { kind: 'pr-check'; check: 'ci'; pr: number; head: string; targetBranch?: string }
  | { kind: 'target'; branch: string }
  | { kind: 'ticket-target'; source: 'github'; id: string }

export type ForgeSignal = Pick<EventPayload<'forge.signaled'>, 'event' | 'action' | 'subject'>

/** Whether `signal` announces `change`: its event, subject and, where it
 * matters, action fit that change. The one place matching is defined. */
export function signalAnnounces(change: ForgeChange, signal: ForgeSignal): boolean {
  const { subject } = signal
  switch (change.kind) {
    case 'merge':
      return (
        signal.event === 'pull_request' &&
        signal.action === 'closed' &&
        subject.kind === 'pull-request' &&
        subject.number === change.pr
      )
    case 'pr-check':
      if (change.check === 'closed')
        return (
          signal.event === 'pull_request' &&
          signal.action === 'closed' &&
          subject.kind === 'pull-request' &&
          subject.number === change.pr
        )
      if (signal.event === 'check_suite' || signal.event === 'status')
        return subject.kind === 'commit' && subject.sha.toLowerCase() === change.head.toLowerCase()
      return (
        signal.event === 'merge_group' &&
        subject.kind === 'merge-group' &&
        change.targetBranch !== undefined &&
        subject.baseBranch === change.targetBranch
      )
    case 'target':
      return (
        signal.event === 'push' && subject.kind === 'branch' && subject.branch === change.branch
      )
    case 'ticket-target':
      return (
        signal.event === 'issues' &&
        subject.kind === 'ticket' &&
        subject.source === change.source &&
        subject.id === change.id
      )
  }
}

/** The changes no signal announces. */
export function unmatchedChanges(
  changes: readonly ForgeChange[],
  signals: readonly ForgeSignal[],
): ForgeChange[] {
  return changes.filter((change) => !signals.some((signal) => signalAnnounces(change, signal)))
}

/** The sorted, deduplicated kinds of `changes`. */
export function changeKinds(changes: readonly ForgeChange[]): ForgeChangeKind[] {
  return [...new Set(changes.map((change) => change.kind))].sort()
}
