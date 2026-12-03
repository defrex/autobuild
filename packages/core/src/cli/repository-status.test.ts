import { expect, test } from 'bun:test'
import { repositoryReadFactsReducer } from '../kernel/read-facts'
import { yieldedNewcomerJournal } from '../testing/dispatch-journals'
import { projectDispatcherLiveness } from '../kernel/dispatcher-liveness'
import {
  OPERATOR_PRESENCE_UNAVAILABLE,
  projectRepositoryStatus,
  renderRepositoryStatus,
  repositoryStatusFromFacts,
  type RepositoryStatus,
} from './repository-status'
const REPO = '/main/repo'

test('human output labels the repository and every dispatcher setting', () => {
  const status = projectRepositoryStatus(REPO, [])
  expect(renderRepositoryStatus(status)).toEqual([
    'operator: unavailable (presence not loaded)',
    'forge requests: unavailable',
    `repository: ${REPO}`,
    'dispatcher: absent — no dispatcher holds the repository',
    'intake: ON',
    'repository pause: OFF',
    'default auto-merge: OFF',
  ])
})

test('human repository status shows the latest bounded pass by stage, and where the deadline stopped it', () => {
  const status = projectRepositoryStatus(REPO, [])
  const stages = [
    {
      stage: 'continuations',
      ms: 40_200,
      items: 2,
      total: 3,
      stopped: 'share',
      continuations: { launched: 2, carried: 0 },
    },
    { stage: 'janitor', ms: 125_400, items: 4, total: 12, stopped: 'share' },
    {
      stage: 'sweep',
      ms: 124_600,
      items: 1,
      total: 3,
      stopped: 'deadline',
      continuations: { launched: 0, carried: 1 },
    },
  ] as const
  status.dispatcher.latestRun = {
    lastTick: { outcome: 'completed', counters: { stages } },
  } as unknown as RepositoryStatus['dispatcher']['latestRun']
  expect(renderRepositoryStatus(status)).toContain(
    'last pass stages: continuations 40.2s 2/3 (share) continuations launched 2, carried 0 · janitor 125.4s 4/12 (share) · sweep 124.6s 1/3 (deadline) continuations launched 0, carried 1; stopped by the work deadline during sweep (1 of 3)',
  )
})

test('human repository status renders per-place started/finished/carried and deadline stop (#1495)', () => {
  const status = projectRepositoryStatus(REPO, [])
  const places = [
    { place: 'continuations', ms: 12_400, started: 2, finished: 2, carried: 0 },
    {
      place: 'settlement',
      ms: 18_000,
      started: 4,
      finished: 3,
      carried: 2,
      stopped: 'limit',
    },
    {
      place: 'woken',
      ms: 9_600,
      started: 1,
      finished: 0,
      carried: 3,
      stopped: 'deadline',
    },
  ] as const
  status.dispatcher.latestRun = {
    lastTick: { outcome: 'completed', counters: { places } },
  } as unknown as RepositoryStatus['dispatcher']['latestRun']
  expect(renderRepositoryStatus(status)).toContain(
    'last pass stages: continuations 12.4s 2/2/0 · settlement 18.0s 4/3/2 (limit) · woken 9.6s 1/0/3 (deadline); stopped by the work deadline during woken (started 1, finished 0, carried 3)',
  )
})

test('human repository status shows the latest pass’s janitor breakdown after its stages (#1481)', () => {
  const status = projectRepositoryStatus(REPO, [])
  const stages = [{ stage: 'janitor', ms: 125_400, items: 4, total: 12 }] as const
  status.dispatcher.latestRun = {
    lastTick: { outcome: 'completed', counters: { stages } },
  } as unknown as RepositoryStatus['dispatcher']['latestRun']
  expect(renderRepositoryStatus(status).some((line) => line.startsWith('last pass janitor:'))).toBe(
    false,
  )
  const janitor = {
    visits: 4,
    ms: 125_400,
    operations: [
      { op: 'PR check', ms: 62_000, visits: 4, changed: 1, calls: { forge: 18, store: 22 } },
    ],
  }
  status.dispatcher.latestRun = {
    lastTick: { outcome: 'completed', counters: { stages, janitor } },
  } as unknown as RepositoryStatus['dispatcher']['latestRun']
  const lines = renderRepositoryStatus(status)
  const at = lines.findIndex((line) => line.startsWith('last pass stages:'))
  expect(lines[at + 1]).toBe(
    'last pass janitor: 4 visits 125.4s — PR check 62.0s ×4 (forge 18, store 22; changed 1)',
  )
})

test('human repository status reports slot holders against configured capacity', () => {
  const status = projectRepositoryStatus(REPO, [])
  expect(status.capacity).toBeUndefined()
  status.capacity = {
    configured: 2,
    occupied: 2,
    effective: 2,
    borrowingNodes: [],
    waitingNodes: [{ slug: 'release-node', request: 'verification' }],
    waitingBuilds: [{ slug: 'fix', request: 'resume', priority: 'urgent' }],
    slots: {
      'release-node': { state: 'requested', request: 'verification' },
      fix: { state: 'requested', request: 'resume', priority: 'urgent' },
      b: { state: 'held' },
      a: { state: 'held' },
      parked: { state: 'none' },
    },
  }
  const lines = renderRepositoryStatus(status)
  const at = lines.findIndex((entry) => entry.startsWith('capacity:'))
  expect(lines.slice(at, at + 2)).toEqual([
    'capacity: 2/2; 1 parked build waiting for a slot ahead of urgent ticket claims: fix (resume, urgent); 1 node waiting for a slot ahead of normal ticket claims: release-node (verification)',
    // Every build's slot state; occupancy counts exactly the held ones.
    'slots: held a, b; requested fix (resume, urgent), release-node (verification); none parked',
  ])
  expect(JSON.parse(JSON.stringify(status)).capacity).toEqual(status.capacity)
  status.capacity = { ...status.capacity, slots: {} }
  expect(renderRepositoryStatus(status)).toContain('slots: none')
  // An older server's projection renders its occupancy as-is, never borrowing,
  // and without slot states reports none of them: unknown is never `none`.
  status.capacity = { configured: 5, occupied: 6, effective: 6, borrowingNodes: ['website-node'] }
  const older = renderRepositoryStatus(status)
  expect(older).toContain('capacity: 6/5')
  expect(older.some((line) => line.startsWith('slots:'))).toBe(false)
})

test('human repository status names high claim demand and start requests by tier', () => {
  const requested = (seq: number, id: string, priority: 'manual' | 'normal', level?: 'low') => ({
    repo: REPO,
    seq,
    ts: '2026-11-30T00:00:00.000Z',
    actor: { kind: 'human' as const, user: 'op' },
    type: 'ticket.start-requested' as const,
    payload: { ticket: { source: 'fake', id }, priority, ...(level ? { level } : {}) },
  })
  const status = projectRepositoryStatus(REPO, [
    requested(1, 'T-1', 'manual'),
    requested(2, 'T-2', 'normal', 'low'),
  ])
  status.capacity = {
    configured: 1,
    occupied: 1,
    effective: 1,
    borrowingNodes: [],
    waitingBuilds: [{ slug: 'fix', request: 'reconcile', priority: 'low' }],
    highClaims: 1,
    startRequests: { manual: 1, low: 1 },
  }
  const lines = renderRepositoryStatus(status)
  expect(lines).toContain(
    'capacity: 1/1; 1 manual start request waiting ahead of all other work; 1 high ticket claim waiting ahead of normal and low parked work; 1 parked build waiting for a slot ahead of low ticket claims: fix (reconcile, low); 1 low start request waiting for a slot',
  )
  expect(status.ticketStarts?.pending.map((entry) => entry.priority)).toEqual(['manual', 'low'])
  expect(lines).toContain('start request T-2 (low): pending since 2026-11-30T00:00:00.000Z (by op)')
})

test('the event projection and the facts projection agree on forge rate limits', () => {
  const now = new Date('2026-11-20T12:00:00.000Z')
  const resetAt = new Date(now.getTime() + 60_000).toISOString()
  const degraded = {
    repo: REPO,
    seq: 1,
    ts: now.toISOString(),
    actor: { kind: 'kernel' as const },
    type: 'dispatcher.forge-degraded' as const,
    payload: { forge: 'github', message: 'limit', resetAt, firstFailureAt: now.toISOString() },
  }
  const fromEvents = projectRepositoryStatus(REPO, [degraded], undefined, now)
  expect(fromEvents.forgeRateLimit).toEqual({ limits: [], paused: true, pausedUntil: resetAt })
  expect(renderRepositoryStatus(fromEvents)).toContain(
    `forge landing/polling paused until ${resetAt} (rate-limit cooldown)`,
  )
})

test('the event projection and the facts projection agree on warning lines across a yielded run', () => {
  const events = yieldedNewcomerJournal()
  const now = new Date(0)
  const dispatcher = projectDispatcherLiveness(null, [], now)
  const fromEvents = projectRepositoryStatus(REPO, events, dispatcher, now)
  expect(fromEvents.warningLines).toEqual([
    'A role warning',
    expect.stringContaining('run-a cannot squash'),
  ])
  expect(
    repositoryStatusFromFacts(REPO, repositoryReadFactsReducer.reduce(events), dispatcher, now)
      .warningLines,
  ).toEqual(fromEvents.warningLines)
})

test('human output renders one line distinguishing unavailable, absent and present', () => {
  const lines = (operator: RepositoryStatus['operator']): string[] =>
    renderRepositoryStatus({ ...projectRepositoryStatus(REPO, []), operator }).filter((line) =>
      line.startsWith('operator:'),
    )
  const row = {
    id: 'a',
    repo: REPO,
    host: 'one',
    pid: 10,
    startedAt: '2026-10-24T12:00:00.000Z',
    heartbeatAt: '2026-10-24T12:00:00.000Z',
    heartbeatAgeMs: 0,
  }
  expect(lines({ presence: 'unavailable', reason: OPERATOR_PRESENCE_UNAVAILABLE })).toEqual([
    'operator: unavailable (presence not loaded)',
  ])
  expect(lines({ presence: 'loaded', registrations: [] })).toEqual(['operator: absent'])
  expect(lines({ presence: 'loaded', registrations: [row, { ...row, id: 'b' }] })).toEqual([
    'operator: present (2 registrations)',
  ])
})
