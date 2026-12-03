import { describe, expect, test } from 'bun:test'
import { MAX_PASS_STATE_PENDING } from '../events/repository'
import {
  identityCovered,
  loadedPassState,
  nextPassState,
  passStateEqual,
  planJanitorSelection,
  previousVisitSeq,
  seedPassState,
  webhookPingDue,
  WEBHOOK_PING_INTERVAL_MS,
  type JanitorSelectionInput,
  type PassState,
} from './pass-state'

const NOW = Date.parse('2026-12-02T12:00:00.000Z')
const HOUR = 3_600_000
const done = { terminal: 'done' as const }
const open = {}

function state(over: Partial<PassState> = {}): PassState {
  return {
    watermark: '10',
    repositoryWakeSeq: 5,
    backstopAt: new Date(NOW - 60_000).toISOString(),
    pending: [],
    ...over,
  }
}

function input(over: Partial<JanitorSelectionInput> = {}): JanitorSelectionInput {
  return {
    previous: state(),
    wake: { head: '10', builds: [], position: '10' },
    repositoryWakeSeq: 5,
    now: NOW,
    backstopMs: HOUR,
    safetyIntervalMs: 0,
    entries: [],
    nodeTargets: () => [],
    due: [],
    ...over,
  }
}

const terminal = (...slugs: string[]) => slugs.map((slug) => ({ slug, digest: done }))

/** Run a pass that finishes the first `reach` selected builds; `started`
 * builds that did not finish are retried. */
function pass(sel: JanitorSelectionInput, reach: number, started: readonly string[] = []) {
  const plan = planJanitorSelection(sel)
  const finished = new Set(plan.order.slice(0, reach).filter((slug) => !started.includes(slug)))
  const next = nextPassState({
    ...(sel.identity !== undefined ? { identity: sel.identity } : {}),
    started: new Set([...finished, ...started]),
    previous: sel.previous,
    plan,
    janitorStarted: true,
    finished,
    now: sel.now,
    safetyIntervalMs: sel.safetyIntervalMs,
    forgeWaiting: new Set(),
  })
  return { plan, finished, next }
}

describe('janitor selection split into woken and due (#1493, #1495)', () => {
  test('splits carried/woken builds (priority-ordered) from due/safety/sweep/retry builds', () => {
    const plan = planJanitorSelection(
      input({
        previous: state({
          placePending: { woken: ['carried-w'] },
          pending: ['p', 'gone'],
        }),
        wake: {
          head: '12',
          builds: ['w-normal-z', 'w-urgent', 'w-normal-a', 'w-low', 'finished-child'],
          position: '12',
        },
        entries: [
          { slug: 'carried-w', digest: done },
          { slug: 'w-normal-z', digest: done },
          { slug: 'w-normal-a', digest: done },
          { slug: 'w-urgent', digest: { ...done, priority: 'urgent' } },
          { slug: 'w-low', digest: { ...done, priority: 'low' } },
          { slug: 'node', digest: { ...done, priority: 'high' } },
          { slug: 'p', digest: done },
          { slug: 'd', digest: done },
          { slug: 'idle', digest: done },
          { slug: 'leaf', digest: open },
        ],
        nodeTargets: (slug) => (slug === 'finished-child' ? ['node', 'not-work'] : []),
        due: ['d', 'p'],
      }),
    )
    // Place 5 (`woken`): previously carried woken first, then fresh woken +
    // fanned-out nodeTargets sorted by priority (urgent → high → normal → low),
    // preserving wake arrival order within each priority tier (`w-normal-z`
    // ahead of `w-normal-a`).
    expect(plan.wokenOrder).toEqual([
      'carried-w',
      'w-urgent',
      'node',
      'w-normal-z',
      'w-normal-a',
      'w-low',
    ])
    expect([...plan.carriedWoken]).toEqual(['carried-w'])
    // Place 6 (`due`): previously carried pending, then due, then safety.
    expect(plan.dueOrder).toEqual(['p', 'd', 'leaf'])
    expect(plan.order).toEqual([...plan.wokenOrder, ...plan.dueOrder])
    expect(plan.full).toBe(false)
    expect(plan.nextWatermark).toBe('12')
  })

  test('an idle pass selects nothing and records nothing new', () => {
    const sel = input({ entries: terminal('a', 'b') })
    const { plan, next } = pass(sel, 0)
    expect(plan.order).toEqual([])
    expect(passStateEqual(next, sel.previous)).toBe(true)
    expect(next).not.toHaveProperty('deferred')
    expect(next).not.toHaveProperty('cursors')
    expect(next).not.toHaveProperty('owed')
  })

  test('full passes: missing state, a head below the watermark, a repository wake', () => {
    const entries = terminal('b', 'a')
    for (const sel of [
      input({ previous: undefined, entries }),
      input({ previous: seedPassState({}), entries }),
      input({ wake: { head: '3', builds: [], position: '3' }, entries }),
      input({ repositoryWakeSeq: 6, entries }),
    ]) {
      const plan = planJanitorSelection(sel)
      expect(plan.full).toBe(true)
      expect(plan.dueOrder).toEqual(['a', 'b'])
      expect(plan.nextBackstopAt).toBe(new Date(NOW).toISOString())
    }
  })

  test('unavailable wake reads select every work entry and keep the watermark', () => {
    const sel = input({ wake: 'unavailable', entries: terminal('a', 'b') })
    const { plan, next } = pass(sel, 2)
    expect(plan.degraded).toBe(true)
    expect(plan.dueOrder).toEqual(['a', 'b'])
    expect(next.watermark).toBe('10')
    expect(next.repositoryWakeSeq).toBe(5)
  })

  test('the backstop sweeps when due and not before', () => {
    const entries = terminal('a')
    expect(planJanitorSelection(input({ entries })).order).toEqual([])
    const due = input({
      entries,
      previous: state({ backstopAt: new Date(NOW - HOUR).toISOString() }),
    })
    const { plan, next } = pass(due, 1)
    expect(plan.backstop).toBe(true)
    expect(plan.dueOrder).toEqual(['a'])
    expect(next.backstopAt).toBe(new Date(NOW).toISOString())
    expect(next.sweep).toBeUndefined()
  })

  test('unfinished woken stays in placePending.woken and due stays in pending; nothing commits without janitor', () => {
    const sel = input({
      previous: state({ pending: ['p'] }),
      wake: { head: '20', builds: ['a', 'b', 'c'], position: '20' },
      entries: terminal('p', 'a', 'b', 'c'),
    })
    const { next } = pass(sel, 2)
    expect(next.placePending?.woken).toEqual(['c'])
    expect(next.pending).toEqual(['p'])
    expect(next.watermark).toBe('20')

    const kept = nextPassState({
      previous: sel.previous,
      plan: planJanitorSelection(sel),
      janitorStarted: false,
      finished: new Set(),
      now: NOW,
      safetyIntervalMs: 0,
      forgeWaiting: new Set(),
      placePending: { continuations: [{ slug: 'x', step: 'launch' }] },
      waitsCheckedAt: new Date(NOW).toISOString(),
    })
    expect(kept.pending).toEqual(['p'])
    expect(kept.watermark).toBe('10')
    expect(kept.placePending?.continuations).toEqual([{ slug: 'x', step: 'launch' }])
    expect(kept.waitsCheckedAt).toBe(new Date(NOW).toISOString())
  })

  test('the sweep advances only over its finished prefix', () => {
    const entries = terminal('a', 'b', 'c', 'd')
    const sel = input({ previous: state({ sweep: {} }), entries, due: ['c'] })
    const plan = planJanitorSelection(sel)
    expect(plan.dueOrder).toEqual(['c', 'a', 'b', 'd'])
    const next = nextPassState({
      previous: sel.previous,
      plan,
      janitorStarted: true,
      finished: new Set(['a', 'c']),
      now: NOW,
      safetyIntervalMs: 0,
      forgeWaiting: new Set(),
    })
    expect(next.sweep).toEqual({ after: 'a' })
    expect(next.pending).toEqual([])
    const drained = pass(input({ previous: next, entries }), 3).next
    expect(drained.sweep).toBeUndefined()
    const restarted = planJanitorSelection(
      input({ previous: state({ sweep: { after: 'b' } }), repositoryWakeSeq: 9, entries }),
    )
    expect(restarted.sweep).toEqual({})
  })

  test('a started visit that did not finish is retried after every other selection', () => {
    const run = (wake: string[], started: string[], finished: string[]) => {
      const sel = input({
        previous: state({ sweep: {} }),
        wake: { head: '12', builds: wake, position: '12' },
        entries: terminal('a', 'b', 'c', 'w', 'x', 'y'),
      })
      return nextPassState({
        previous: sel.previous,
        plan: planJanitorSelection(sel),
        janitorStarted: true,
        started: new Set(started),
        finished: new Set(finished),
        now: NOW,
        safetyIntervalMs: 0,
        forgeWaiting: new Set(),
      })
    }
    const cut = run(['w', 'x', 'y'], ['w', 'x'], ['w'])
    expect(cut.placePending?.woken).toEqual(['y'])
    expect(cut.retry).toEqual(['x'])
    expect(
      planJanitorSelection(
        input({ previous: cut, entries: terminal('a', 'b', 'c', 'w', 'x', 'y') }),
      ).order,
    ).toEqual(['y', 'a', 'b', 'c', 'w', 'x'])
    const swept = run([], ['a', 'b'], ['b'])
    expect(swept.pending).toEqual([])
    expect(swept.retry).toEqual(['a'])
    expect(swept.sweep).toEqual({ after: 'b' })
  })

  test('a visit that consumes every deadline never starves the owed sweep', () => {
    const entries = terminal('a', 'b', 'c')
    let previous: PassState = state({ sweep: {} })
    const visited: string[] = []
    const orders: string[][] = []
    for (let round = 0; round < 4; round++) {
      const sel = input({ previous, entries })
      const plan = planJanitorSelection(sel)
      orders.push(plan.order)
      const cutAt = plan.order.indexOf('a')
      const finished = new Set(plan.order.slice(0, cutAt === -1 ? plan.order.length : cutAt))
      for (const slug of finished) visited.push(slug)
      previous = nextPassState({
        previous,
        plan,
        janitorStarted: true,
        started: new Set([...finished, ...(cutAt === -1 ? [] : ['a'])]),
        finished,
        now: NOW,
        safetyIntervalMs: 0,
        forgeWaiting: new Set(),
      })
    }
    expect(orders[0]).toEqual(['a', 'b', 'c'])
    expect(orders[1]).toEqual(['b', 'c', 'a'])
    expect(visited).toEqual(['b', 'c'])
    expect(previous.sweep).toBeUndefined()
    expect(previous.pending).toEqual([])
    expect(previous.retry).toEqual(['a'])
    expect(orders[3]).toEqual(['a'])
  })

  test('a retried visit the pass never reaches stays pending next pass and is kept without janitor', () => {
    const entries = terminal('a', 'b')
    const sel = input({ previous: state({ pending: ['b'], retry: ['a'] }), entries })
    const plan = planJanitorSelection(sel)
    expect(plan.dueOrder).toEqual(['b', 'a'])
    const overlap = planJanitorSelection(
      input({
        previous: state({ retry: ['a'] }),
        wake: { head: '11', builds: ['a'], position: '11' },
        entries: [
          { slug: 'a', digest: open },
          { slug: 'b', digest: open },
        ],
        due: ['a'],
      }),
    )
    expect(overlap.order).toEqual(['b', 'a'])
    const next = nextPassState({
      previous: sel.previous,
      plan,
      janitorStarted: true,
      started: new Set(['b']),
      finished: new Set(['b']),
      now: NOW,
      safetyIntervalMs: 0,
      forgeWaiting: new Set(),
    })
    expect(next.pending).toEqual(['a'])
    expect(next.retry).toBeUndefined()
    const kept = nextPassState({
      previous: sel.previous,
      plan,
      janitorStarted: false,
      finished: new Set(),
      now: NOW,
      safetyIntervalMs: 0,
      forgeWaiting: new Set(),
    })
    expect(kept.retry).toEqual(['a'])
  })

  test('a cut over the pending cap owes a sweep and loses no build', () => {
    const slugs = Array.from(
      { length: MAX_PASS_STATE_PENDING + 50 },
      (_, i) => `b-${String(i).padStart(5, '0')}`,
    )
    const entries = terminal(...slugs)
    for (const first of [
      input({ previous: undefined, entries }),
      input({ wake: { head: '99', builds: [...slugs].reverse(), position: '99' }, entries }),
    ]) {
      const visited = new Set<string>()
      let sel = first
      for (let round = 0; ; round++) {
        expect(round).toBeLessThan(200)
        const { finished, next } = pass(sel, round === 0 ? 20 : 500)
        for (const slug of finished) visited.add(slug)
        if (round === 0) {
          if (first.previous === undefined) {
            expect(next.pending).toEqual([])
            expect(next.sweep).toEqual({ after: slugs[19] })
          } else {
            expect(next.placePending?.woken).toHaveLength(MAX_PASS_STATE_PENDING)
            expect(next.sweep).toEqual({})
          }
          expect(next.watermark).toBe(first.previous === undefined ? '10' : '99')
        }
        const pending = new Set([...next.pending, ...(next.placePending?.woken ?? [])])
        const after = next.sweep?.after
        for (const slug of slugs)
          if (!visited.has(slug))
            expect(
              pending.has(slug) ||
                (next.sweep !== undefined && (after === undefined || slug > after)),
            ).toBe(true)
        if (
          next.pending.length === 0 &&
          (next.placePending?.woken?.length ?? 0) === 0 &&
          next.sweep === undefined
        )
          break
        sel = input({ previous: next, entries })
      }
      expect(visited.size).toBe(slugs.length)
    }
  })

  test('safety polls every pass at interval 0, and on schedule otherwise', () => {
    const entries = [{ slug: 'pr', digest: open }, ...terminal('t')]
    expect(planJanitorSelection(input({ entries })).safety).toEqual(['pr'])
    const sel = input({ entries, safetyIntervalMs: 60_000 })
    const plan = planJanitorSelection(sel)
    const next = nextPassState({
      previous: sel.previous,
      plan,
      janitorStarted: true,
      finished: new Set(['pr']),
      now: NOW,
      safetyIntervalMs: 60_000,
      forgeWaiting: new Set(['pr']),
    })
    expect(next.safetyPolls).toEqual([{ slug: 'pr', at: new Date(NOW + 60_000).toISOString() }])
    expect(
      planJanitorSelection(input({ entries, safetyIntervalMs: 60_000, previous: next })).order,
    ).toEqual([])
    const later = input({ entries, safetyIntervalMs: 60_000, previous: next, now: NOW + 60_000 })
    expect(planJanitorSelection(later).order).toEqual(['pr'])
    const dropped = nextPassState({
      previous: next,
      plan: planJanitorSelection(later),
      janitorStarted: true,
      finished: new Set(),
      now: NOW,
      safetyIntervalMs: 60_000,
      forgeWaiting: new Set(),
    })
    expect(dropped.safetyPolls).toBeUndefined()
  })

  test('safety-only visits exclude every other reason a build was selected (#1509)', () => {
    const slugs = ['pending', 'retried', 'woken', 'node', 'due', 'swept', 'safety']
    const entries = slugs.map((slug) => ({ slug, digest: open }))
    const plan = planJanitorSelection(
      input({
        entries,
        previous: state({ pending: ['pending'], retry: ['retried'], sweep: { after: 'safety' } }),
        wake: { head: '11', builds: ['woken'], position: '11' },
        nodeTargets: (slug) => (slug === 'woken' ? ['node'] : []),
        due: ['due'],
      }),
    )
    expect(plan.safety.toSorted()).toEqual(slugs.toSorted())
    expect([...plan.safetyOnly].toSorted()).toEqual(['safety', 'swept'])
  })

  test('every finished visit records where it started; an unknown one keeps its seq (#1509)', () => {
    const entries = ['woken', 'polled', 'cut'].map((slug) => ({ slug, digest: open }))
    const at = new Date(NOW + 30_000).toISOString()
    const sel = input({
      entries,
      safetyIntervalMs: 60_000,
      previous: state({
        safetyPolls: [
          { slug: 'cut', at: new Date(NOW).toISOString(), seq: 3 },
          { slug: 'woken', at, seq: 4 },
        ],
      }),
      wake: { head: '11', builds: ['woken'], position: '11' },
    })
    const plan = planJanitorSelection(sel)
    const next = nextPassState({
      previous: sel.previous,
      plan,
      janitorStarted: true,
      finished: new Set(['woken', 'polled', 'cut']),
      now: NOW,
      safetyIntervalMs: 60_000,
      forgeWaiting: new Set(['woken', 'polled', 'cut']),
      visitCursors: new Map([
        ['woken', 9],
        ['polled', 7],
      ]),
    })
    const due = new Date(NOW + 60_000).toISOString()
    expect(next.safetyPolls).toEqual([
      { slug: 'cut', at: due, seq: 3 },
      { slug: 'polled', at: due, seq: 7 },
      { slug: 'woken', at, seq: 9 },
    ])
    expect(previousVisitSeq(next, 'polled')).toBe(7)
    expect(previousVisitSeq(next, 'absent')).toBeUndefined()
  })
})

describe('pass-state loading and legacy migration (#1495)', () => {
  test('legacy facts migrate into placePending and top-level carries without watermark or cursors', () => {
    const seeded = seedPassState({
      deferredWork: {
        seq: 3,
        builds: [
          { slug: 'rel', step: 'launch', instance: 'inst-1' },
          { slug: 'a', step: 'launch' },
        ],
        starts: [4],
      },
      passCursors: { cursors: { janitor: 'x', sweep: 'y', executions: 'z', dispatches: 'd' } },
    })
    expect(seeded).toEqual({
      pending: [],
      placePending: {
        storeSettlement: [{ slug: 'rel', instance: 'inst-1' }],
        continuations: [{ slug: 'a', step: 'launch' }],
      },
      starts: [4],
    })
    expect(seeded).not.toHaveProperty('deferred')
    expect(seeded).not.toHaveProperty('cursors')
    expect(seeded).not.toHaveProperty('owed')
  })

  test('legacy deferred and owed on recorded pass-state migrate once and retired keys differ once', () => {
    const recorded = {
      seq: 10,
      ...state({
        deferred: { builds: [{ slug: 'old', step: 'provision' }] },
        cursors: { dispatches: 'old' },
        owed: { executions: ['ex-1'], sweep: ['s-1'] },
      }),
    }
    const loaded = loadedPassState({
      passState: recorded,
      deferredWork: { seq: 11, builds: [{ slug: 'b', step: 'provision' }] },
      passCursors: { seq: 9, cursors: { dispatches: 'older' } },
    })
    expect(loaded.placePending?.continuations).toEqual([{ slug: 'b', step: 'provision' }])
    expect(loaded.placePending?.settlement).toEqual([{ kind: 'execution', id: 'ex-1' }])
    expect(loaded.pending).toEqual(['s-1'])
    expect(loaded.watermark).toBe('10')
    expect(loaded).not.toHaveProperty('deferred')
    expect(loaded).not.toHaveProperty('cursors')
    expect(loaded).not.toHaveProperty('owed')
    // Legacy recorded state differs from migrated canonical state once so the next write clears it.
    expect(passStateEqual(recorded, loaded)).toBe(false)
    expect(passStateEqual(loaded, loadedPassState({ passState: { seq: 12, ...loaded } }))).toBe(
      true,
    )
  })

  test('equality ignores key order', () => {
    const a = state({
      parked: {
        slugs: ['x'],
        witness: { position: '1', holders: [], waiters: [], volatile: [] },
      },
    })
    const b = JSON.parse(JSON.stringify(a, Object.keys(a).sort())) as PassState
    b.parked = {
      witness: { volatile: [], waiters: [], holders: [], position: '1' },
      slugs: ['x'],
    }
    expect(passStateEqual(a, b)).toBe(true)
  })
})

test('a webhook ping is due a day after its reservation, and after skew or garbage', () => {
  const at = (ms: number) => new Date(ms).toISOString()
  expect(webhookPingDue(undefined, NOW)).toBe(true)
  expect(webhookPingDue(at(NOW - WEBHOOK_PING_INTERVAL_MS + 1), NOW)).toBe(false)
  expect(webhookPingDue(at(NOW - WEBHOOK_PING_INTERVAL_MS), NOW)).toBe(true)
  expect(webhookPingDue(at(NOW + WEBHOOK_PING_INTERVAL_MS), NOW)).toBe(false)
  expect(webhookPingDue(at(NOW + WEBHOOK_PING_INTERVAL_MS + 1), NOW)).toBe(true)
  expect(webhookPingDue('garbage', NOW)).toBe(true)
})

describe('hosted identity coverage (#1520)', () => {
  const key = { source: 'hosted', migrations: 1 }
  const entries = [...terminal('a', 'b'), { slug: 'c', digest: open }]
  const covered = (over: Partial<PassState> = {}) =>
    state({ identity: { ...key, covered: true }, ...over })

  test('absent coverage forces a sweep, earned once it drains with retried builds still owed', () => {
    const first = input({ identity: key, entries })
    const { plan, next } = pass(first, 3, ['b'])
    expect(plan.sweep).toEqual({})
    expect(next.retry).toEqual(['b'])
    expect(identityCovered(next, key)).toBe(true)
    expect(planJanitorSelection(input({ previous: next, identity: key, entries })).sweep).toBe(
      undefined,
    )
  })

  test('a partial sweep stays uncovered and keeps its range under the same key', () => {
    const { next } = pass(input({ identity: key, entries }), 2)
    expect(next.sweep).toEqual({ after: 'a' })
    expect(next.identity).toEqual(key)
    const again = pass(input({ previous: next, identity: key, entries }), 2)
    expect(again.plan.sweep).toEqual({ after: 'a' })
    expect(identityCovered(again.next, key)).toBe(true)
  })

  test('a sweep owed under another key, or by a writer recording none, restarts', () => {
    for (const previous of [
      state({ sweep: { after: 'a' } }),
      state({ sweep: { after: 'a' }, identity: { source: 'hosted', migrations: 0 } }),
    ])
      expect(planJanitorSelection(input({ previous, identity: key, entries })).sweep).toEqual({})
  })

  test('watermark loss, regression and pending overflow lose coverage', () => {
    const lost = pass(
      input({ previous: covered({ watermark: undefined }), identity: key, entries }),
      0,
    )
    expect(lost.next.identity).toEqual(key)
    const regressed = input({
      previous: covered({ watermark: '20' }),
      wake: { head: '5', builds: [], position: '5' },
      identity: key,
      entries,
    })
    expect(pass(regressed, 0).next.identity).toEqual(key)
    const slugs = Array.from({ length: MAX_PASS_STATE_PENDING + 1 }, (_, i) => `p-${i}`)
    const overflow = input({
      previous: covered(),
      wake: { head: '11', builds: slugs, position: '11' },
      identity: key,
      entries: terminal(...slugs),
    })
    expect(pass(overflow, 0).next.identity).toEqual(key)
  })

  test('a source or migration-count change is uncovered with a forced sweep', () => {
    for (const changed of [
      { source: 'database', migrations: 1 },
      { source: 'hosted', migrations: 2 },
    ]) {
      const { plan, next } = pass(input({ previous: covered(), identity: changed, entries }), 0)
      expect(plan.sweep).toEqual({})
      expect(identityCovered(next, changed)).toBe(false)
    }
  })

  test('repository wakes, backstops and degraded wake reads keep coverage', () => {
    for (const sel of [
      input({ previous: covered(), repositoryWakeSeq: 9, identity: key, entries }),
      input({ previous: covered({ backstopAt: undefined }), identity: key, entries }),
      input({ previous: covered(), wake: 'unavailable', identity: key, entries }),
    ])
      expect(identityCovered(pass(sel, 0).next, key)).toBe(true)
  })

  test('a non-hosted key records nothing; a pass without a janitor keeps the recorded value', () => {
    const plain = pass(input({ entries }), 3).next
    expect(plain.identity).toBeUndefined()
    const kept = nextPassState({
      previous: covered(),
      janitorStarted: false,
      finished: new Set(),
      now: NOW,
      safetyIntervalMs: 0,
      forgeWaiting: new Set(),
      identity: key,
    })
    expect(identityCovered(kept, key)).toBe(true)
  })
})

test('targeted safety evidence preserves unknown polls and overflow owes a sweep', () => {
  const previous = state({
    safetyPolls: [
      { slug: 'future', at: new Date(NOW + 60_000).toISOString(), seq: 7 },
      { slug: 'terminal', at: new Date(NOW + 60_000).toISOString() },
    ],
  })
  const plan = planJanitorSelection({
    previous,
    wake: { head: '10', position: '10', builds: [] },
    now: NOW,
    backstopMs: 3_600_000,
    safetyIntervalMs: 60_000,
    entries: [],
    nodeTargets: () => [],
    due: [],
  })
  const outcome = {
    previous,
    plan,
    janitorStarted: true,
    finished: new Set<string>(),
    now: NOW,
    safetyIntervalMs: 60_000,
    forgeWaiting: new Set<string>(),
    observed: new Set(['terminal']),
  }
  expect(nextPassState(outcome).safetyPolls).toEqual([previous.safetyPolls![0]!])
  const overflow = nextPassState({
    ...outcome,
    forgeWaiting: new Set(
      Array.from({ length: MAX_PASS_STATE_PENDING + 1 }, (_, i) => `open-${i}`),
    ),
  })
  expect(overflow.safetyPolls).toHaveLength(MAX_PASS_STATE_PENDING)
  expect(overflow.sweep).toEqual({})
})
