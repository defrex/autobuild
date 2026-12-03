import { describe, expect, test } from 'bun:test'
import { EVENT_TYPES } from '../events/payloads'
import { commandObjective, OptimizationLogBuilder } from '../kernel/generators/optimization-log'
import { foldsIntoOptimization } from '../kernel/optimization'
import {
  DISPATCH_FACT_EVENT_TYPES,
  DISPATCH_FACT_V2_EVENT_TYPES,
  foldDispatchEvent,
  initialDispatchFacts,
  onTicketWait,
  openRootPrCandidate,
  OPTIMIZATION_FOLD_EVENT_TYPES,
} from './dispatch-facts'
import {
  applyOptimizationMaintenance,
  foldOptimizationFacts,
  OPTIMIZATION_STATE_VERSION,
  planOptimizationMaintenance,
  type OptimizationFactsRow,
} from './dispatch-optimization'

test('the listed fold types are exactly the types the optimization fold reads', () => {
  expect<string[]>([...OPTIMIZATION_FOLD_EVENT_TYPES].toSorted()).toEqual(
    EVENT_TYPES.filter((type) => foldsIntoOptimization({ type })).toSorted(),
  )
})

test('the v2 facts fold the digest ticket-wait, live-PR and node-target rules', () => {
  expect(
    DISPATCH_FACT_V2_EVENT_TYPES.filter(
      (type) => !(DISPATCH_FACT_EVENT_TYPES as readonly string[]).includes(type),
    ),
  ).toEqual([])
  const facts = initialDispatchFacts()
  let seq = 0
  const fold = (type: string, payload: unknown) =>
    foldDispatchEvent(facts, { type, seq: ++seq, ts: '2026-07-15T12:00:00.000Z', payload })
  const target = (build: string | null) => ({
    target: build === null ? null : { ticket: { source: 'file', id: 'T' }, build },
    branch: 'main',
  })
  fold('build.created', {
    kind: 'node',
    target: { ticket: { source: 'file', id: 'T' }, build: 'a' },
  })
  expect([facts.nodeTarget, [...facts.nodeTargets]]).toEqual(['a', ['a']])
  fold('node.parent-requested', { old: target('a'), next: target('b') })
  expect([facts.nodeTarget, [...facts.nodeTargets]]).toEqual(['a', ['a', 'b']])
  fold('node.parent-accepted', { old: target('a'), next: target(null) })
  expect([facts.nodeTarget, [...facts.nodeTargets]]).toEqual([null, ['a', 'b']])

  // Ticket waits: an entry without both ids keeps the earlier wait; only the
  // matching end, the matching answer or an unresolvable raise clears it.
  fold('wait.requested', { id: 'w1' })
  expect(onTicketWait(facts)).toBe(true)
  fold('wait.entered', { id: 'w1', escalation: 'e1' })
  expect([facts.waitPending, facts.waitId, facts.waitEscalation]).toEqual([false, 'w1', 'e1'])
  fold('wait.entered', { id: 'w2' })
  fold('wait.ended', { id: 'w2' })
  fold('escalation.answered', { id: 'e2' })
  fold('escalation.raised', { policyCause: 'review-round-limit' })
  expect(facts.waitId).toBe('w1')
  fold('escalation.answered', { id: 'e1' })
  expect(onTicketWait(facts)).toBe(false)
  fold('wait.entered', { id: 'w3', escalation: 'e3' })
  fold('escalation.raised', { policyCause: 'wait-unresolvable' })
  expect(onTicketWait(facts)).toBe(false)

  // Live PRs follow the latest PR fact.
  for (const [type, live] of [
    ['pr.opened', true],
    ['pr.closed', false],
    ['pr.conflicted', true],
    ['pr.merged', false],
    ['finalize.completed', true],
  ] as const) {
    fold(type, { pr: { number: 1 } })
    expect(openRootPrCandidate(facts)).toBe(live)
  }
})

describe('persisted optimization state maintenance', () => {
  const builder = new OptimizationLogBuilder()
    .accept(commandObjective({ budget: { maxHours: 1 } }), 1)
    .execution('started', 'n1')
    .wait(20)
    .baseline(1, 50, 1)
    .execution('ended', 'n1')
    .request('r1', 2)
    .execution('started', 'n2')
  const events = builder.events
  const last = events.at(-1)!
  const row = (overrides: Partial<OptimizationFactsRow>): OptimizationFactsRow => ({
    node: true,
    state: null,
    version: OPTIMIZATION_STATE_VERSION,
    writtenThrough: last.seq,
    foldedThrough: last.seq - 1,
    ...overrides,
  })

  test('only a node whose state is behind, at this version or lower, folds', () => {
    const appended = { seq: last.seq }
    expect(planOptimizationMaintenance(null, appended)).toEqual({ fold: false })
    expect(planOptimizationMaintenance(row({ node: false }), appended)).toEqual({ fold: false })
    expect(
      planOptimizationMaintenance(row({ version: OPTIMIZATION_STATE_VERSION + 1 }), appended),
    ).toEqual({ fold: false })
    expect(planOptimizationMaintenance(row({ foldedThrough: last.seq }), appended)).toEqual({
      fold: false,
    })
    // Never folded, or folded by a lower version: once from the start.
    for (const stale of [row({ foldedThrough: null }), row({ version: 0, state: '{}' })])
      expect(planOptimizationMaintenance(stale, appended)).toEqual({
        fold: true,
        afterSeq: 0,
        beforeSeq: last.seq,
        base: undefined,
      })
  })

  test('an older writer’s gap is folded exactly once, to the full fold’s state', () => {
    const full = foldOptimizationFacts(undefined, events)
    expect(full.due).not.toBeNull()
    // A current binary folded through the third event; an older one then
    // appended up to the one before `last` without folding.
    const folded = events[2]!.seq
    const saved = foldOptimizationFacts(undefined, events.slice(0, 3)).state
    const plan = planOptimizationMaintenance(
      row({ state: JSON.stringify(saved), foldedThrough: folded }),
      last,
    )
    expect(plan).toMatchObject({ fold: true, afterSeq: folded, beforeSeq: last.seq })
    if (!plan.fold) throw new Error('expected a fold')
    const gap = events.filter((event) => event.seq > folded && event.seq < last.seq)
    const update = applyOptimizationMaintenance(plan, gap, structuredClone(last), last.seq)
    expect(update).toEqual({
      state: full.state!,
      version: OPTIMIZATION_STATE_VERSION,
      foldedThrough: last.seq,
      due: full.due,
    })
  })
})
