import { expect, test } from 'bun:test'
import { reduceDispatchStatus } from '../kernel/dispatch-status'
import { DISPATCHER } from '../events/envelope'
import type { RepositoryEvent } from '../events/repository'
import { emptyTickReport } from './dispatcher'
import { dispatcherRunFactsReducer, repositoryReadFactsReducer } from '../kernel/read-facts'
import { shouldPublishTick, shouldPublishTickFromFacts } from './tick-publication'

const at = '2026-10-17T12:00:00.000Z'
const report = emptyTickReport()
const {
  queued,
  janitorDiagnostics,
  blockedDiagnostics,
  ticketDiagnostics,
  creationDiagnostics,
  dependencyDiagnostics,
  agentContextDiagnostics,
  deferredDiagnostics,
  ...counters
} = report
const baseline: RepositoryEvent = {
  repo: 'r',
  seq: 1,
  ts: at,
  actor: DISPATCHER,
  type: 'dispatcher.tick-completed',
  payload: {
    run: 'run',
    queued,
    counters,
    janitorDiagnostics,
    blockedDiagnostics,
    ticketDiagnostics,
    creationDiagnostics,
    dependencyDiagnostics,
  },
}
const decide = (
  value = report,
  events: RepositoryEvent[] = [baseline],
  standing?: { triage?: number },
) => {
  const historical = shouldPublishTick(value, events, 'run', at, standing)
  expect(
    shouldPublishTickFromFacts(
      value,
      repositoryReadFactsReducer.reduce(events),
      dispatcherRunFactsReducer('run').reduce(events),
      at,
      standing,
    ),
  ).toBe(historical)
  return historical
}

test('first sample, queue transitions and unchanged nonempty queues', () => {
  expect(decide(report, [])).toBe(true)
  expect(decide()).toBe(false)
  expect(decide({ ...report, queued: 2 })).toBe(true)
  expect(
    decide({ ...report, queued: 2 }, [
      { ...baseline, payload: { ...baseline.payload, queued: 2 } },
    ]),
  ).toBe(false) // A bounded pass's stage records are display only, never activity.
  expect(
    decide({ ...report, stages: [{ stage: 'janitor', ms: 125_000, items: 4, total: 12 }] }),
  ).toBe(false)
  // Nor is the janitor's per-operation breakdown (#1481).
  expect(
    decide({
      ...report,
      janitor: {
        visits: 1,
        ms: 30_000,
        operations: [{ op: 'PR check', ms: 30_000, visits: 1, changed: 1, calls: { forge: 3 } }],
      },
    }),
  ).toBe(false)
})
test('a sampled triage count is standing state: changes publish, repeats stay idle', () => {
  const sampled = { ...baseline, payload: { ...baseline.payload, triage: 3 } }
  expect(decide(report, [baseline], {})).toBe(false)
  expect(decide(report, [baseline], { triage: undefined })).toBe(false)
  // A legacy fact without the field publishes the first defined sample once.
  expect(decide(report, [baseline], { triage: 3 })).toBe(true)
  expect(decide(report, [sampled], { triage: 3 })).toBe(false)
  expect(decide(report, [sampled], { triage: 4 })).toBe(true)
  expect(decide(report, [sampled], { triage: 0 })).toBe(true)
})
for (const [key, value] of Object.entries(report)) {
  if (key === 'queued') continue
  test(`records ${key}`, () => {
    expect(decide({ ...report, [key]: typeof value === 'number' ? 1 : ['diagnostic'] })).toBe(true)
  })
}
test('records diagnostic clearing and recovery from failed ticks', () => {
  for (const key of [
    'janitorDiagnostics',
    'blockedDiagnostics',
    'ticketDiagnostics',
    'creationDiagnostics',
    'dependencyDiagnostics',
  ]) {
    expect(
      decide(report, [{ ...baseline, payload: { ...baseline.payload, [key]: ['old'] } }]),
    ).toBe(true)
  }
  expect(
    decide(report, [
      baseline,
      {
        ...baseline,
        seq: 2,
        type: 'dispatcher.tick-failed',
        payload: { run: 'run', error: 'failed' },
      },
    ]),
  ).toBe(true)
})
test('retains the first retry starting after reset, using actual buffered start times', () => {
  const degraded: RepositoryEvent = {
    ...baseline,
    seq: 2,
    type: 'dispatcher.ticket-source-degraded',
    payload: {
      source: 'file',
      operation: 'ready-scan',
      message: 'limited',
      cause: 'rate-limited',
      resetAt: at,
    },
  }
  const start: RepositoryEvent = {
    ...baseline,
    seq: 3,
    type: 'dispatcher.tick-started',
    payload: { run: 'run', startedAt: '2026-10-17T11:59:00.000Z' },
  }
  expect(decide(report, [baseline, degraded])).toBe(true)
  expect(decide(report, [baseline, degraded, start, { ...baseline, seq: 4 }])).toBe(true)
  expect(
    decide(report, [
      baseline,
      degraded,
      { ...start, payload: { run: 'run', startedAt: at } },
      { ...baseline, seq: 4 },
    ]),
  ).toBe(false)
})

test('retry publication retains the earliest degradation deadline across cause changes', () => {
  const generic: RepositoryEvent = {
    ...baseline,
    seq: 2,
    ts: '2026-10-17T11:45:00.000Z',
    type: 'dispatcher.ticket-source-degraded',
    payload: {
      source: 'file',
      operation: 'ready-scan',
      message: 'offline',
      cause: 'ready-scan-failed',
    },
  }
  const limited: RepositoryEvent = {
    ...baseline,
    seq: 3,
    type: 'dispatcher.ticket-source-degraded',
    payload: {
      source: 'file',
      operation: 'ready-scan',
      message: 'limited',
      cause: 'rate-limited',
      resetAt: '2026-10-17T12:05:00.000Z',
    },
  }
  expect(decide(report, [baseline, generic, limited])).toBe(true)
})

test('restart publishes an unchanged nonempty queue for the new run before suppressing idle ticks', () => {
  const previousRun: RepositoryEvent = {
    ...baseline,
    payload: { ...baseline.payload, run: 'previous', queued: 3 },
  }
  const events: RepositoryEvent[] = [
    previousRun,
    {
      ...baseline,
      seq: 2,
      type: 'dispatcher.run-stopped',
      payload: { run: 'previous', outcome: 'normal', exitCode: 0 },
    },
  ]
  const queued = { ...report, queued: 3 }
  expect(reduceDispatchStatus(events, 'run').queued).toBeUndefined()
  expect(decide(queued, events)).toBe(true)
  events.push({ ...baseline, seq: 3, payload: { ...baseline.payload, queued: 3 } })
  expect(reduceDispatchStatus(events, 'run').queued).toBe(3)
  expect(decide(queued, events)).toBe(false)
})

test('request outcome categories survive completed and failed event/tick payloads', async () => {
  const { validateRepositoryEventWrite } = await import('../events/repository')
  const { repoTickCompletionSchema } = await import('../store/repo-tick')
  const forgeRequests = {
    total: 5,
    unattributed: 1,
    builds: [{ build: 'node', requests: 4 }],
    complete: true,
    restPrimary: 1,
    restNotModified: 2,
    graphql: 1,
  }
  const completed = { ...counters, forgeRequests }
  expect(repoTickCompletionSchema.parse({ outcome: 'completed', counters: completed })).toEqual({
    outcome: 'completed',
    counters: completed,
  })
  expect(
    repoTickCompletionSchema.parse({ outcome: 'failed', error: 'offline', forgeRequests }),
  ).toEqual({ outcome: 'failed', error: 'offline', forgeRequests })
  expect(
    validateRepositoryEventWrite({
      actor: DISPATCHER,
      type: 'dispatcher.tick-failed',
      payload: { run: 'run', error: 'offline' },
    }).payload,
  ).toMatchObject({ error: 'offline' })
  expect(
    validateRepositoryEventWrite({
      actor: DISPATCHER,
      type: 'dispatcher.tick-completed',
      payload: { ...baseline.payload, counters: completed },
    }).payload,
  ).toMatchObject({ counters: completed })
  expect(decide({ ...report, forgeRequests })).toBe(false)
})

for (const key of ['invalidTickets', 'dependencyBlocked', 'creationWithheld'] as const) {
  test(`suppresses standing ${key} but publishes its changes`, () => {
    const standing = { ...report, [key]: 2 }
    const previous = {
      ...baseline,
      payload: { ...baseline.payload, counters: { ...counters, [key]: 2 } },
    }
    expect(decide(standing, [previous])).toBe(false)
    expect(decide({ ...standing, [key]: 1 }, [previous])).toBe(true)
    expect(decide(report, [previous])).toBe(true)
    expect(decide(standing, [{ ...previous, payload: { ...previous.payload, run: 'old' } }])).toBe(
      true,
    )
    for (const [activity, value] of Object.entries(report)) {
      if (
        typeof value !== 'number' ||
        ['queued', 'invalidTickets', 'dependencyBlocked', 'creationWithheld'].includes(activity)
      )
        continue
      expect(
        decide({ ...standing, [activity]: 1 }, [
          {
            ...previous,
            payload: {
              ...previous.payload,
              counters: { ...previous.payload.counters, [activity]: 1 },
            },
          },
        ]),
      ).toBe(true)
    }
  })
}
for (const key of [
  'blockedDiagnostics',
  'janitorDiagnostics',
  'ticketDiagnostics',
  'creationDiagnostics',
  'dependencyDiagnostics',
] as const) {
  test(`compares standing ${key} in order`, () => {
    const previous = { ...baseline, payload: { ...baseline.payload, [key]: ['a', 'b'] } }
    expect(decide({ ...report, [key]: ['a', 'b'] }, [previous])).toBe(false)
    for (const next of [[], ['a'], ['a', 'c'], ['b', 'a'], ['a', 'b', 'c']])
      expect(decide({ ...report, [key]: next }, [previous])).toBe(true)
  })
}
test('absent historical optional state normalizes to empty', () => {
  const previous = structuredClone(baseline)
  delete previous.payload.blockedDiagnostics
  delete previous.payload.creationDiagnostics
  delete previous.payload.counters.creationWithheld
  expect(decide(report, [previous])).toBe(false)
})
