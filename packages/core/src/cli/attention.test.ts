import { describe, expect, test } from 'bun:test'
import type { AbEvent } from '../events/catalog'
import { DISPATCHER, KERNEL, humanActor } from '../events/envelope'
import type { RepositoryEvent } from '../events/repository'
import { autoMergeDeferralObservation } from '../kernel/auto-merge'
import { MemoryBuildStore } from '../store/memory'
import { manualClock } from '../testing/fixed'
import { mergeDecision, RepositoryAttention, repositoryNeedsAttention } from './attention'

const start = '2026-10-15T00:00:00.000Z'
const at = (ms: number) => new Date(Date.parse(start) + ms)
function repo(type: string, payload: unknown, seq: number, ms = 0): RepositoryEvent {
  return {
    repo: 'repo',
    type,
    payload,
    seq,
    ts: at(ms).toISOString(),
    actor: DISPATCHER,
  } as RepositoryEvent
}
const degraded = (seq: number, ms = 0, extra = {}) =>
  repo(
    'dispatcher.ticket-source-degraded',
    {
      source: 'linear',
      cause: 'ready-scan-failed',
      operation: 'ready-scan',
      message: 'offline',
      ...extra,
    },
    seq,
    ms,
  )
const failed = (seq: number, ms = 0, run = 'r1') =>
  repo('dispatcher.tick-failed', { run, error: 'offline' }, seq, ms)

describe('repository attention projection', () => {
  test.each([
    ['harvest.escalated', {}, true],
    ['harvest.recovery-exhausted', {}, true],
    ['dispatcher.config-rejected', {}, true],
    ['dispatcher.config-reloaded', { restartRequired: [] }, false],
    ['dispatcher.config-reloaded', { restartRequired: ['store'] }, true],
    ['dispatcher.run-stopped', { outcome: 'abnormal' }, true],
    ['dispatcher.run-stopped', { outcome: 'normal' }, false],
    ['dispatcher.run-stopped', { outcome: 'forced' }, false],
    ['harvest.failed', {}, false],
    ['dispatcher.harvest-runner-failed', {}, false],
    ['dispatcher.tick-failed', {}, false],
    ['dispatcher.ticket-source-degraded', {}, false],
    ['dispatcher.ticket-source-recovered', {}, false],
    ['dispatcher.kernel-git-unavailable', { executable: 'git', detail: 'missing' }, true],
    ['dispatcher.kernel-git-recovered', { executable: 'git' }, false],
    ['forge.webhook-degraded', { forge: 'github', unannounced: [] }, true],
    ['forge.webhook-recovered', { forge: 'github', deliveryId: 'd', event: 'ping' }, false],
    ['forge.webhook-unannounced', { forge: 'github', slug: 'b', changes: ['merge'] }, false],
    ['hook.failing', { hook: 'notify', attempts: 3, error: 'exit status 1' }, true],
    ['hook.recovered', { hook: 'notify', attempts: 3 }, true],
    ['hook.skipped', { hook: 'notify', reason: 'cursor too old', ranges: [] }, true],
    [
      'forge.credential-limited',
      { process: 'build-runner b', credential: 'unauthenticated' },
      true,
    ],
    ['ticket-preparation.resolved', { outcome: 'abandoned' }, true],
    ['ticket-preparation.resolved', { outcome: 'handed-back' }, false],
    ['ticket-preparation.resolved', { outcome: 'bounced' }, false],
    ['ticket-preparation.resolved', { outcome: 'owned' }, false],
    ['ticket-preparation.resolved', { outcome: 'lost-claim' }, false],
    ['ticket.handed-back', { cause: 'abort', state: 'Ready', role: 'ready' }, true],
    ['ticket.handed-back', { cause: 'spec-bounce', state: 'Triage', role: 'triage' }, true],
    ['ticket.handback-settled', { build: 'b' }, false],
    ['dispatcher.forge-degraded', { forge: 'github' }, true],
    ['dispatcher.forge-degraded', { forge: 'github', continued: true }, false],
    ['ticket.start-settled', { request: 1, outcome: 'started', slug: 'b' }, true],
    ['ticket.start-settled', { request: 1, outcome: 'blocked', detail: 'T-2' }, true],
    ['ticket.start-requested', {}, false],
    ['ticket.start-cancelled', { request: 1 }, false],
    ['ticket.identity-recorded', { identities: [] }, false],
  ])('%s %j direct=%s', (type, payload, expected) => {
    expect(repositoryNeedsAttention(repo(type as string, payload, 1))).toBe(expected as boolean)
  })

  test('degradation threshold, repeated evidence, strengthening, recovery and new episode', () => {
    const projection = new RepositoryAttention()
    projection.fold(degraded(1))
    projection.fold(degraded(2, 14 * 60_000))
    projection.fold(repo('dispatcher.ticket-source-dependency-limited', { source: 'linear' }, 3))
    expect(projection.pending(at(15 * 60_000 - 1))).toEqual([])
    expect(projection.pending(at(15 * 60_000))).toMatchObject([
      {
        identity: 'source:1',
        observation: { episodeSeq: 1, dependencyLimited: true, message: 'offline' },
      },
    ])
    projection.fold(repo('dispatcher.ticket-source-recovered', { source: 'linear' }, 4))
    expect(projection.pending(at(60 * 60_000))).toEqual([])
    projection.fold(degraded(5, 60 * 60_000))
    expect(projection.pending(at(75 * 60_000))[0]?.identity).toBe('source:5')
  })

  test('a forge episode wakes once; continued extensions neither wake nor postpone persistence', () => {
    const forgeDegraded = (seq: number, resetMs: number, continued?: true) =>
      repo(
        'dispatcher.forge-degraded',
        {
          forge: 'github',
          message: 'secondary limit',
          resetAt: at(resetMs).toISOString(),
          firstFailureAt: at(0).toISOString(),
          ...(continued ? { continued } : {}),
        },
        seq,
      )
    const events = [
      forgeDegraded(1, 60_000),
      forgeDegraded(2, 61_000, true),
      forgeDegraded(3, 62_000, true),
      forgeDegraded(4, 63_000, true),
    ]
    expect(events.filter(repositoryNeedsAttention).map((event) => event.seq)).toEqual([1])
    const projection = new RepositoryAttention()
    for (const event of events) projection.fold(event)
    projection.fold(repo('dispatcher.tick-started', { run: 'r1' }, 5, 60_001))
    projection.fold(repo('dispatcher.tick-completed', { run: 'r1' }, 6, 60_002))
    expect(projection.pending(at(60_002))).toMatchObject([
      { identity: 'forge:1', observation: { type: 'dispatcher.forge-persistent', episodeSeq: 1 } },
    ])
  })

  test('reset deadline cannot be postponed; independent sources retain their clocks', () => {
    const projection = new RepositoryAttention()
    projection.fold(degraded(1, 0, { cause: 'rate-limited', resetAt: at(10_000).toISOString() }))
    projection.fold(
      degraded(2, 1_000, { cause: 'rate-limited', resetAt: at(20_000).toISOString() }),
    )
    projection.fold(degraded(3, 0, { source: 'other' }))
    expect(projection.pending(at(9_999))).toEqual([])
    expect(projection.pending(at(10_000))).toEqual([])
    projection.fold(repo('dispatcher.tick-started', { run: 'r1' }, 4, 10_001))
    projection.fold(repo('dispatcher.tick-completed', { run: 'r1' }, 5, 10_002))
    expect(projection.pending(at(10_002))).toHaveLength(1)
    expect(projection.pending(at(15 * 60_000))).toHaveLength(2)
  })

  test('normal recovery on the first post-reset tick never needs attention', () => {
    const projection = new RepositoryAttention()
    const reset = 2 * 60_000
    projection.fold(degraded(1, 0, { cause: 'rate-limited', resetAt: at(reset).toISOString() }))
    let seq = 2
    for (let ms = 1; ms < reset; ms += 10_000) {
      projection.fold(repo('dispatcher.tick-started', { run: 'r1' }, seq++, ms))
      projection.fold(failed(seq++, ms + 1))
    }
    expect(projection.pending(at(reset + 1_000))).toEqual([])
    projection.fold(repo('dispatcher.tick-started', { run: 'r1' }, seq++, reset + 10_000))
    expect(projection.pending(at(reset + 10_001))).toEqual([])
    projection.fold(
      repo('dispatcher.ticket-source-recovered', { source: 'linear' }, seq++, reset + 10_002),
    )
    projection.fold(repo('dispatcher.tick-completed', { run: 'r1' }, seq++, reset + 10_003))
    expect(projection.pending(at(reset + 20_000))).toEqual([])
  })

  test.each(['dispatcher.tick-completed', 'dispatcher.tick-failed'])(
    'persistence requires a post-reset tick outcome: %s',
    (outcome) => {
      const projection = new RepositoryAttention()
      projection.fold(degraded(1, 0, { cause: 'rate-limited', resetAt: at(10_000).toISOString() }))
      // A tick crossing reset while in flight is not evidence of a retry.
      projection.fold(repo('dispatcher.tick-started', { run: 'r1' }, 2, 9_000))
      projection.fold(repo(outcome, { run: 'r1', error: 'offline' }, 3, 11_000))
      expect(projection.pending(at(12_000))).toEqual([])
      projection.fold(repo('dispatcher.tick-started', { run: 'r1' }, 4, 13_000))
      // A foreign run outcome cannot consume this tick's evidence.
      projection.fold(repo(outcome, { run: 'other', error: 'offline' }, 5, 14_000))
      expect(projection.pending(at(15_000))).toEqual([])
      projection.fold(repo(outcome, { run: 'r1', error: 'offline' }, 6, 16_000))
      expect(projection.pending(at(16_000))).toMatchObject([{ identity: 'source:1' }])
    },
  )

  test('a long cooldown cannot become a five-minute dispatcher outage', () => {
    const projection = new RepositoryAttention()
    const reset = 40 * 60_000
    projection.fold(degraded(1, 0, { cause: 'rate-limited', resetAt: at(reset).toISOString() }))
    let seq = 2
    for (let ms = 1; ms < reset; ms += 10_000) {
      projection.fold(repo('dispatcher.tick-started', { run: 'r1' }, seq++, ms))
      projection.fold(failed(seq++, ms + 1))
      expect(projection.pending(at(ms + 1))).toEqual([])
    }
    expect(projection.pending(at(reset + 1_000))).toEqual([])
    projection.fold(repo('dispatcher.tick-started', { run: 'r1' }, seq++, reset + 10_000))
    const firstFailureSeq = seq++
    projection.fold(failed(firstFailureSeq, reset + 10_001))
    expect(projection.pending(at(reset + 10_001)).map((entry) => entry.identity)).toEqual([
      'source:1',
    ])
    expect(projection.pending(at(reset + 310_001)).map((entry) => entry.identity)).toEqual([
      'source:1',
      `tick:${firstFailureSeq}`,
    ])
  })

  test.each(['dispatcher.tick-completed', 'dispatcher.run-stopped'])(
    '%s ends a tick episode',
    (type) => {
      const projection = new RepositoryAttention()
      projection.fold(failed(1))
      projection.fold(repo('dispatcher.tick-started', { run: 'r1' }, 2, 100))
      projection.fold(failed(3, 200))
      expect(projection.pending(at(299_999))).toEqual([])
      expect(projection.pending(at(300_000))).toMatchObject([
        { identity: 'tick:1', observation: { firstFailure: start } },
      ])
      projection.fold(repo(type, { run: 'r1' }, 4, 300_001))
      expect(projection.pending(at(600_000))).toEqual([])
      projection.fold(failed(5, 600_000))
      expect(projection.pending(at(900_000))[0]?.identity).toBe('tick:5')
    },
  )

  test('a foreign stop or new run keeps the episode, a later failing run extends it, any completed tick ends it', () => {
    const projection = new RepositoryAttention()
    projection.fold(failed(1))
    projection.fold(repo('dispatcher.run-stopped', { run: 'old' }, 2))
    projection.fold(repo('dispatcher.run-started', { run: 'new' }, 3, 100))
    expect(projection.pending(at(300_000))).toHaveLength(1)
    projection.fold(failed(4, 300_000, 'new'))
    expect(projection.pending(at(300_001))).toMatchObject([
      { identity: 'tick:1', observation: { run: 'new', firstFailure: start } },
    ])
    projection.fold(repo('dispatcher.tick-completed', { run: 'other' }, 5, 300_002))
    expect(projection.pending(at(600_000))).toEqual([])
  })
})

test('merge attention respects consent, current deferral, changed heads, and terminal PRs', async () => {
  const clock = manualClock()
  const store = new MemoryBuildStore({ clock })
  await store.createBuild({ slug: 'b', repo: 'repo' })
  const events: AbEvent[] = []
  const read = async () => {
    events.splice(0, events.length, ...(await store.getEvents('b')))
    return mergeDecision(events, clock())
  }
  expect(await read()).toBeNull()
  await store.append('b', {
    actor: humanActor('op'),
    type: 'build.auto-merge-requested',
    payload: {},
  })
  const commandSeq = (await store.getEvents('b')).at(-1)!.seq
  await store.append('b', {
    actor: KERNEL,
    type: 'finalize.completed',
    payload: { pr: { number: 1, url: 'https://example.com/pr/1', headSha: 'aaa' } },
  })
  await store.append('b', {
    actor: DISPATCHER,
    type: 'landing.decided',
    payload: {
      candidate: { head: 'aaa', parent: 'base', cycle: '1' },
      from: 'leaf',
      into: { kind: 'root' },
      labels: [],
      mode: 'consent',
      rule: { default: true },
    },
  })
  expect(await read()).toBeNull() // historical explicit consent is armed
  await store.append(
    'b',
    autoMergeDeferralObservation(
      { code: 'repository-auto-merge-disabled', detail: 'disabled' },
      1,
      commandSeq,
      'obs',
    ),
  )
  expect(await read()).toMatchObject({ type: 'build.merge-decision', pr: { number: 1 } })
  await store.append('b', {
    actor: KERNEL,
    type: 'finalize.completed',
    payload: { pr: { number: 1, url: 'https://example.com/pr/1', headSha: 'bbb' } },
  })
  expect(await read()).toBeNull() // old head's deferral is stale
  await store.append('b', {
    actor: humanActor('op'),
    type: 'build.auto-merge-cancelled',
    payload: {},
  })
  expect(await read()).toBeNull() // holds use consent-ready only when the candidate is ready
  await store.append('b', {
    actor: DISPATCHER,
    type: 'pr.conflicted',
    payload: { baseSha: 'base' },
  })
  expect(await read()).toBeNull()
  await store.append('b', { actor: DISPATCHER, type: 'pr.closed', payload: {} })
  expect(await read()).toBeNull()
})

test('buffered start uses actual time and a quiet recovery resets continuous failures', () => {
  const projection = new RepositoryAttention()
  projection.fold(degraded(1, 0, { cause: 'rate-limited', resetAt: at(10_000).toISOString() }))
  projection.fold(
    repo('dispatcher.tick-started', { run: 'r1', startedAt: at(9_000).toISOString() }, 2, 11_000),
  )
  projection.fold(repo('dispatcher.tick-completed', { run: 'r1' }, 3, 12_000))
  expect(projection.pending(at(13_000))).toEqual([])
  projection.fold(
    repo('dispatcher.tick-started', { run: 'r1', startedAt: at(13_000).toISOString() }, 4, 14_000),
  )
  projection.fold(repo('dispatcher.tick-completed', { run: 'r1' }, 5, 14_000))
  expect(projection.pending(at(14_000))).toHaveLength(1)
  projection.fold(repo('dispatcher.ticket-source-recovered', { source: 'linear' }, 6, 15_000))
  projection.fold(failed(7, 16_000))
  projection.fold(repo('dispatcher.tick-completed', { run: 'r1' }, 8, 17_000))
  expect(projection.pending(at(600_000))).toEqual([])
})

test('a landing awaiting a human merge is merge attention for every cause; polling is not', async () => {
  const candidate = { head: 'aaa', parent: 'base', cycle: '1' }
  for (const [cause, detail, expected] of [
    [
      'merge-queue-rule',
      'main requires its merge queue (ruleset)',
      'main requires its merge queue',
    ],
    ['merge-queue-activity', 'GitHub reports merge-queue merges on main', 'merge-queue merges'],
    [
      'merge-refused',
      'Pull Request is not mergeable',
      'GitHub refused the merge: "Pull Request is not mergeable"',
    ],
  ] as const) {
    const clock = manualClock()
    const store = new MemoryBuildStore({ clock })
    await store.createBuild({ slug: 'b', repo: 'repo' })
    const read = async () => mergeDecision(await store.getEvents('b'), clock())
    await store.append('b', {
      actor: KERNEL,
      type: 'finalize.completed',
      payload: { pr: { number: 1, url: 'https://example.com/pr/1', headSha: 'aaa' } },
    })
    const decided = await store.append('b', {
      actor: DISPATCHER,
      type: 'landing.decided',
      payload: {
        candidate,
        from: 'leaf',
        into: { kind: 'root' },
        labels: [],
        mode: 'auto',
        rule: { default: true },
      },
    })
    await store.append('b', {
      actor: DISPATCHER,
      type: 'landing.polling-selected',
      payload: { candidate, decisionSeq: decided.seq, detail: 'GitHub GraphQL is unavailable' },
    })
    expect(await read()).toBeNull()
    await store.append('b', {
      actor: DISPATCHER,
      type: 'landing.human-merge-required',
      payload: { candidate, decisionSeq: decided.seq, cause, detail },
    })
    const decision = await read()
    expect(decision).toMatchObject({ type: 'build.merge-decision', pr: { number: 1 } })
    expect(decision!.reason).toStartWith('Awaiting a human merge — ')
    expect(decision!.reason).toContain(expected)
    expect(decision!.reason).toEndWith('merge PR #1 on GitHub')
    await store.append('b', { actor: DISPATCHER, type: 'pr.merged', payload: { sha: 'squash' } })
    expect(await read()).toBeNull()
  }
})
