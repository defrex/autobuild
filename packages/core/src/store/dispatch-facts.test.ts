import { describe, expect, test } from 'bun:test'
import { EVENT_TYPES } from '../events/payloads'
import { commandObjective, OptimizationLogBuilder } from '../kernel/generators/optimization-log'
import { foldsIntoOptimization } from '../kernel/optimization'
import { OPTIMIZATION_FOLD_EVENT_TYPES } from './dispatch-facts'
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
