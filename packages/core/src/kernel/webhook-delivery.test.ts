import { describe, expect, test } from 'bun:test'
import type { RepositoryEvent } from '../events/repository'
import {
  WEBHOOK_UNANNOUNCED_WINDOW_MS,
  forgeSafetyIntervalMs,
  recentUnannounced,
  signalAnnounces,
  unmatchedChanges,
  webhookDeliveryHealth,
  webhookDeliveryReducer,
  type ForgeChange,
  type ForgeSignal,
} from './webhook-delivery'

const T0 = Date.parse('2026-12-01T00:00:00.000Z')
const HOUR = 60 * 60_000
const HEAD = 'b'.repeat(40)
const at = (ms: number) => new Date(T0 + ms).toISOString()

let seq = 0
function event(ms: number, type: RepositoryEvent['type'], payload: unknown): RepositoryEvent {
  return {
    repo: 'r',
    seq: ++seq,
    ts: at(ms),
    actor: { kind: 'dispatcher' },
    type,
    payload,
  } as RepositoryEvent
}
const received = (ms: number, deliveryId = `d-${ms}`) =>
  event(ms, 'forge.webhook-received', { forge: 'github', event: 'ping', deliveryId })
const unannounced = (ms: number, slug: string) =>
  event(ms, 'forge.webhook-unannounced', { forge: 'github', slug, changes: ['merge'] })
const degraded = (ms: number) =>
  event(ms, 'forge.webhook-degraded', {
    forge: 'github',
    unannounced: [{ slug: 'a', changes: ['merge'], at: at(ms) }],
  })

describe('signal matching', () => {
  const closed = (number: number, action = 'closed'): ForgeSignal => ({
    event: 'pull_request',
    action,
    subject: { kind: 'pull-request', number },
  })
  const commit = (event: string, sha: string): ForgeSignal => ({
    event,
    subject: { kind: 'commit', sha },
  })
  const push = (branch: string): ForgeSignal => ({
    event: 'push',
    subject: { kind: 'branch', branch, sha: 'e'.repeat(40) },
  })

  test('each change kind matches only its own event, subject and action', () => {
    const cases: [ForgeChange, ForgeSignal[], ForgeSignal[]][] = [
      [
        { kind: 'merge', pr: 1 },
        [closed(1)],
        [closed(1, 'edited'), closed(2), commit('check_suite', HEAD), push('main')],
      ],
      [
        { kind: 'pr-check', check: 'closed', pr: 1 },
        [closed(1)],
        [closed(1, 'reopened'), closed(2)],
      ],
      [
        { kind: 'pr-check', check: 'ci', pr: 1, head: HEAD, targetBranch: 'main' },
        [
          commit('check_suite', HEAD.toUpperCase()),
          commit('status', HEAD),
          {
            event: 'merge_group',
            subject: { kind: 'merge-group', baseBranch: 'main', headSha: 'f'.repeat(40) },
          },
        ],
        [commit('check_suite', 'c'.repeat(40)), closed(1), push('main')],
      ],
      [
        { kind: 'target', branch: 'main' },
        [push('main')],
        [push('ab/leaf'), commit('check_suite', HEAD), closed(1)],
      ],
      [
        { kind: 'ticket-target', source: 'github', id: '7' },
        [
          {
            event: 'issues',
            action: 'edited',
            subject: { kind: 'ticket', source: 'github', id: '7' },
          },
        ],
        [
          {
            event: 'issues',
            action: 'edited',
            subject: { kind: 'ticket', source: 'github', id: '8' },
          },
          {
            event: 'issues',
            action: 'edited',
            subject: { kind: 'ticket', source: 'file', id: '7' },
          },
        ],
      ],
    ]
    for (const [change, matching, other] of cases) {
      for (const signal of matching) expect(signalAnnounces(change, signal)).toBe(true)
      for (const signal of other) expect(signalAnnounces(change, signal)).toBe(false)
    }
  })

  test('only the changes no signal matches remain', () => {
    const merge: ForgeChange = { kind: 'merge', pr: 1 }
    const target: ForgeChange = { kind: 'target', branch: 'main' }
    expect(unmatchedChanges([merge, target], [closed(1), commit('check_suite', HEAD)])).toEqual([
      target,
    ])
    expect(unmatchedChanges([merge, target], [closed(1), push('main')])).toEqual([])
  })
})

describe('webhook delivery health', () => {
  const health = (events: RepositoryEvent[], now: number, forge = 'github') =>
    webhookDeliveryHealth(webhookDeliveryReducer.reduce(events), { now: T0 + now, forge })

  test('verified after any delivery, unverified without one, unavailable off GitHub', () => {
    expect(health([], 0).status).toBe('unverified')
    expect(health([received(0)], HOUR).status).toBe('verified')
    // A quiet repository stays verified.
    expect(health([received(0)], 30 * 24 * HOUR).status).toBe('verified')
    expect(health([received(0)], HOUR, 'gitlab').status).toBe('unavailable')
    expect(forgeSafetyIntervalMs('verified', 600)).toBe(600_000)
    for (const status of ['unverified', 'degraded', 'unavailable'] as const)
      expect(forgeSafetyIntervalMs(status, 600)).toBe(0)
  })

  test('a degradation holds 24 hours, then the first later delivery recovers it', () => {
    const base = [received(0), degraded(HOUR)]
    const hold = health([...base, received(2 * HOUR)], 25 * HOUR)
    expect(hold.status).toBe('degraded')
    expect(hold.recoverable).toBeUndefined()
    expect(hold.degraded?.until).toBe(at(25 * HOUR))
    // A delivery at the hold's end does not recover it; one after does.
    expect(health([...base, received(25 * HOUR)], 26 * HOUR).recoverable).toBeUndefined()
    const later = [...base, received(26 * HOUR, 'd-after')]
    expect(health(later, 26 * HOUR).recoverable).toEqual({ deliveryId: 'd-after', event: 'ping' })
    const recovered = event(26 * HOUR, 'forge.webhook-recovered', {
      forge: 'github',
      deliveryId: 'd-after',
      event: 'ping',
    })
    expect(health([...later, recovered], 26 * HOUR).status).toBe('verified')
  })

  test('the reducer keeps the latest three unannounced changes since a degrade or recover', () => {
    const value = webhookDeliveryReducer.reduce([
      unannounced(0, 'a'),
      unannounced(1, 'b'),
      unannounced(2, 'c'),
      unannounced(3, 'd'),
    ])
    expect(value.unannounced.map((entry) => entry.slug)).toEqual(['b', 'c', 'd'])
    expect(webhookDeliveryReducer.reduce([unannounced(0, 'a'), degraded(1)]).unannounced).toEqual(
      [],
    )
    // Only entries inside the window count toward the threshold.
    expect(
      recentUnannounced(value.unannounced, T0 + WEBHOOK_UNANNOUNCED_WINDOW_MS + 2).map(
        (entry) => entry.slug,
      ),
    ).toEqual(['d'])
  })
})
