import { expect, test } from 'bun:test'
import {
  PassStageTracker,
  aggregateStage,
  formatDeadlineStop,
  formatPassStages,
  nextPosition,
  rotateFrom,
  stageCut,
} from './pass-stages'

test('a stage may start items until its share of the time left; intake runs to the deadline', () => {
  expect(stageCut('janitor', 0, 250_000)).toBe(125_000)
  expect(stageCut('settlement', 100_000, 300_000)).toBe(150_000)
  expect(stageCut('intake', 100_000, 300_000)).toBe(300_000)
  // A deadline already past leaves no share.
  expect(stageCut('sweep', 400_000, 300_000)).toBe(400_000)
})

test('rotation starts after the saved key in key order, whatever the listing order', () => {
  const key = (item: string) => item
  expect(rotateFrom(['c', 'a', 'b'], key)).toEqual(['a', 'b', 'c'])
  expect(rotateFrom(['c', 'a', 'd', 'b'], key, 'b')).toEqual(['c', 'd', 'a', 'b'])
  // A saved key that is gone starts at the next greater key.
  expect(rotateFrom(['d', 'a', 'c'], key, 'b')).toEqual(['c', 'd', 'a'])
  // Past the last key, it wraps to the first.
  expect(rotateFrom(['a', 'b'], key, 'z')).toEqual(['a', 'b'])
})

test('the next position clears after a full visit and keeps its place otherwise', () => {
  expect(nextPosition({ lastStarted: 'c', reachedAll: true, previous: 'a' })).toBeUndefined()
  expect(nextPosition({ lastStarted: 'c', reachedAll: false, previous: 'a' })).toBe('c')
  expect(nextPosition({ lastStarted: undefined, reachedAll: false, previous: 'a' })).toBe('a')
})

test('stage records add their parts, and an unreported total stays unknown', () => {
  expect(
    aggregateStage('recovery', 12.4, [
      { part: 'handbacks', items: 0, total: 0 },
      { part: 'dispatches', items: 3, total: 3, stopped: 'share' },
      { part: 'resume', items: 1, total: 3, stopped: 'deadline' },
    ]),
  ).toMatchObject({ stage: 'recovery', ms: 12, items: 4, total: 6, stopped: 'deadline' })
  const unknown = aggregateStage('intake', 0, [
    { part: 'tickets', items: 2, total: 2 },
    { part: 'context', items: 1 },
  ])
  expect(unknown.total).toBeUndefined()
  // A single-part stage keeps no breakdown.
  expect(aggregateStage('janitor', 0, [{ part: 'janitor', items: 1, total: 2 }]).parts).toBe(
    undefined,
  )
})

test('the summary closes a stage in flight at its running part, and the lines name it', () => {
  let now = 0
  const tracker = new PassStageTracker(() => now)
  tracker.begin('janitor')
  tracker.total('janitor', 12)
  for (let i = 0; i < 4; i++) tracker.item('janitor')
  tracker.stop('janitor', 'share')
  now = 131_400
  tracker.end()
  tracker.begin('settlement')
  tracker.total('executions', 9)
  tracker.item('executions')
  tracker.total('harvest', 2)
  tracker.item('harvest')
  now = 250_000
  const summary = tracker.summary()
  // Summarizing never closes the running stage.
  expect(tracker.records).toHaveLength(1)
  expect(formatPassStages(summary)).toBe(
    'janitor 131.4s 4/12 (share) · settlement 118.6s 2/11 (executions 1/9, harvest 1/2 deadline) (deadline)',
  )
  expect(formatDeadlineStop(summary)).toBe(
    'work deadline reached during settlement: harvest 1 of 2 (2 of 11 overall)',
  )
  expect(formatDeadlineStop(summary.slice(0, 1))).toBeUndefined()
  expect(
    formatDeadlineStop([{ stage: 'janitor', ms: 0, items: 1, total: 1, stopped: 'deadline' }]),
  ).toBe('work deadline reached during janitor (1 of 1)')
})

test('carried preparations are named on their part and unioned, capped, on the stage', () => {
  const tracker = new PassStageTracker(() => 2_400)
  tracker.begin('intake')
  tracker.total('tickets', 22)
  tracker.carry('tickets', 'FLINT-1490')
  tracker.carry('tickets', 'FLINT-1490')
  tracker.total('parked', 0)
  tracker.end()
  tracker.begin('deferred')
  tracker.total('deferred', 1)
  tracker.carry('deferred', 'FLINT-7')
  tracker.end()
  const [intake, deferred] = tracker.summary()
  expect(intake?.carried).toEqual(['FLINT-1490'])
  expect(intake?.parts?.[0]?.carried).toEqual(['FLINT-1490'])
  expect(formatPassStages([intake!, deferred!])).toBe(
    'intake 0.0s 0/22 (tickets 0/22 carried FLINT-1490, parked 0/0) · deferred 0.0s 0/1 carried FLINT-7',
  )
  const many = Array.from({ length: 6 }, (_, i) => `T-${i}`)
  expect(
    aggregateStage('intake', 0, [
      { part: 'tickets', items: 0, carried: many },
      { part: 'starts', items: 0, carried: [...many.slice(0, 2), 'S-1', 'S-2', 'S-3'] },
    ]).carried,
  ).toHaveLength(8)
})

test('an unbounded pass opens no stage, so the tracker records nothing', () => {
  const tracker = new PassStageTracker(() => 0)
  tracker.total('janitor', 3)
  tracker.item('janitor')
  tracker.carry('tickets', 'T-1')
  expect(tracker.started('janitor')).toBe(0)
  expect(tracker.summary()).toEqual([])
})
