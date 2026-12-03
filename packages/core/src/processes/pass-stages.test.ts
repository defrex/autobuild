import { expect, test } from 'bun:test'
import { MAX_PASS_STATE_PENDING, OWED_PASS_PARTS, ROTATED_PASS_PARTS } from '../events/repository'
import {
  PASS_STAGE_NAMES,
  PRE_FLOOR_STAGES,
  PassStageTracker,
  aggregateStage,
  boundStageRecords,
  boundedPassPlan,
  boundedStageCut,
  formatDeadlineStop,
  formatPassStages,
  nextPosition,
  owedFirst,
  owedSuffix,
  rotateFrom,
  stageCut,
  startFit,
} from './pass-stages'

test('a stage may start items until its share of the time left; intake runs to the deadline', () => {
  expect(stageCut('janitor', 0, 250_000)).toBe(125_000)
  expect(stageCut('settlement', 100_000, 300_000)).toBe(150_000)
  expect(stageCut('intake', 100_000, 300_000)).toBe(300_000)
  // A deadline already past leaves no share.
  expect(stageCut('sweep', 400_000, 300_000)).toBe(400_000)
})

test('a bounded pass reserves the documented admission and intake floor', () => {
  const s = 1_000
  // W → [F, I] at the default 30 s preparation estimate.
  for (const [window, floor, reserve] of [
    [210, 105, 45],
    [750, 250, 45],
    [100, 50, 25],
    [40, 20, 10],
  ] as const) {
    const plan = boundedPassPlan(window * s, 1_000 * s, 30 * s)
    expect([plan.floorMs, plan.intakeReserveMs]).toEqual([floor * s, reserve * s])
    expect(plan.floorAt).toBe((1_000 - floor) * s)
    expect(plan.intakeAt).toBe((1_000 - reserve) * s)
    expect(plan.windowStartAt).toBe((1_000 - window) * s)
  }
  expect(boundedPassPlan(210 * s, 1_000 * s, 30 * s).intakeCut).toBe(995 * s)
  // An empty or negative window clamps to nothing.
  const empty = boundedPassPlan(-5 * s, 1_000 * s, 30 * s)
  expect([empty.floorMs, empty.intakeReserveMs, empty.floorAt, empty.intakeCut]).toEqual([
    0,
    0,
    1_000 * s,
    1_000 * s,
  ])
})

test('start fit counts whole preparations left in a window, capped', () => {
  expect(startFit(165_000, 105_000, 30_000, 8)).toBe(2)
  expect(startFit(1_000_000, 0, 30_000, 8)).toBe(8)
  expect(startFit(165_000, 170_000, 30_000, 8)).toBe(0)
  expect(startFit(165_000, 100_000, 0, 8)).toBe(8)
})

test('bounded stage cuts: pre-floor shares before the floor, admission to intakeAt', () => {
  const plan = boundedPassPlan(210_000, 210_000, 30_000)
  expect(boundedStageCut('janitor', 5_000, plan)).toBe(55_000)
  // A pre-floor stage starting past the floor has no share.
  expect(boundedStageCut('sweep', 120_000, plan)).toBe(120_000)
  expect(boundedStageCut('admission', 120_000, plan)).toBe(165_000)
  expect(boundedStageCut('intake', 170_000, plan)).toBe(205_000)
})

test('continuations run after settlement and before the floor, to the floor (#1491)', () => {
  expect(PASS_STAGE_NAMES.indexOf('continuations')).toBe(PASS_STAGE_NAMES.indexOf('settlement') + 1)
  expect(PRE_FLOOR_STAGES).toContain('continuations')
  const plan = boundedPassPlan(210_000, 210_000, 30_000)
  expect(boundedStageCut('continuations', 5_000, plan)).toBe(plan.floorAt)
})

test('continuations launched and carried are counted per stage and rendered (#1491)', () => {
  const tracker = new PassStageTracker(() => 0)
  tracker.begin('deferred')
  tracker.total('deferred', 0)
  tracker.total('continuations', 3)
  tracker.item('continuations')
  tracker.continuation('launched')
  tracker.item('continuations')
  tracker.continuation('launched')
  tracker.stop('continuations', 'share')
  tracker.end()
  tracker.begin('janitor')
  tracker.end()
  // No admission stage ran: the carry lands on the stage still running.
  tracker.begin('sweep')
  tracker.carriedContinuations(1)
  expect(tracker.summary().at(-1)?.continuations).toEqual({ launched: 0, carried: 1 })
  tracker.end()
  tracker.begin('admission')
  tracker.end()
  tracker.begin('intake')
  tracker.end()
  // Once admission closed, a carry lands on its record.
  tracker.carriedContinuations(2)
  tracker.carriedContinuations(0)
  const [deferred, janitor, sweep, admission] = tracker.summary()
  expect(deferred?.continuations).toEqual({ launched: 2, carried: 0 })
  // Zero counts are omitted.
  expect(janitor?.continuations).toBeUndefined()
  expect(sweep?.continuations).toEqual({ launched: 0, carried: 1 })
  expect(admission?.continuations).toEqual({ launched: 0, carried: 2 })
  expect(formatPassStages([deferred!])).toBe(
    'deferred 0.0s 2/3 (deferred 0/0, continuations 2/3 share) (share) continuations launched 2, carried 0',
  )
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

test('owed loops (#1510) serve owed items first, then slug order, and owe the unreached suffix', () => {
  const key = (item: string) => item
  // Retired positions: settlement's executions and the lease sweep carry items.
  for (const part of OWED_PASS_PARTS) expect(ROTATED_PASS_PARTS).not.toContain(part as never)
  expect(owedFirst(['d', 'a', 'c', 'b'], key)).toEqual(['a', 'b', 'c', 'd'])
  // Owed items still listed come first in recorded order; a vanished one drops.
  expect(owedFirst(['d', 'a', 'c', 'b'], key, ['c', 'gone', 'a'])).toEqual(['c', 'a', 'b', 'd'])
  expect(owedSuffix(['c', 'a', 'b'], 1)).toEqual(['a', 'b'])
  expect(owedSuffix(['c', 'a', 'b'], 3)).toBeUndefined()
  const many = Array.from({ length: MAX_PASS_STATE_PENDING + 5 }, (_, i) => `s${i}`)
  expect(owedSuffix(many, 0)).toHaveLength(MAX_PASS_STATE_PENDING)
  // A persistent slow first item: each pass reaches only the item it starts
  // first, and still every item is reached within as many passes as items.
  const items = ['a', 'b', 'c', 'd', 'e']
  const reached = new Set<string>()
  let owed: string[] | undefined
  for (let pass = 0; pass < items.length; pass++) {
    const order = owedFirst(items, key, owed)
    reached.add(order[0]!)
    owed = owedSuffix(order, 1)
  }
  expect([...reached].sort()).toEqual(items)
  // Above the carry cap (finding f_946dc5c0): the items the cap leaves out
  // are served before the ones already reached, so none starves.
  for (const reach of [1, 2]) {
    const listed = Array.from({ length: 7 }, (_, i) => `s${i}`)
    const seen = new Set<string>()
    let carry: string[] | undefined
    for (let pass = 0; pass < Math.ceil(listed.length / reach); pass++) {
      const order = owedFirst(listed, key, carry)
      for (const item of order.slice(0, reach)) seen.add(item)
      carry = owedSuffix(order, reach, 2)
    }
    expect([...seen].sort()).toEqual(listed)
  }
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

test('parked admissions are named per stage, latest outcome per build, uncapped in memory', () => {
  const tracker = new PassStageTracker(() => 0)
  tracker.begin('sweep')
  tracker.total('sweep', 3)
  tracker.admission('admitted', 'b', 'high')
  tracker.admission('deferred', 'c', 'normal')
  tracker.admission('deferred', 'b', 'high')
  tracker.admission('admitted', 'b', 'high')
  tracker.end()
  tracker.begin('admission')
  // No intake stage ran: the carry lands on the stage still running.
  tracker.carriedAdmission('c', 'normal')
  expect(tracker.summary().at(-1)?.admissions).toEqual([
    { slug: 'c', level: 'normal', outcome: 'carried' },
  ])
  tracker.end()
  tracker.begin('intake')
  tracker.total('parked', 0)
  tracker.end()
  // Once intake closed, a carry lands on its record.
  tracker.carriedAdmission('c', 'normal')
  const [sweep, , intake] = tracker.summary()
  expect(sweep?.admissions).toEqual([
    { slug: 'b', level: 'high', outcome: 'admitted', part: 'sweep' },
    { slug: 'c', level: 'normal', outcome: 'deferred', part: 'sweep' },
  ])
  expect(intake?.admissions).toEqual([{ slug: 'c', level: 'normal', outcome: 'carried' }])
  expect(formatPassStages([sweep!])).toBe('sweep 0.0s 0/3 admitted b high; deferred c normal')

  // The durable copy keeps the first 1000 and counts the rest.
  const many = Array.from({ length: 1003 }, (_, i) => ({
    slug: `w${i}`,
    level: 'normal' as const,
    outcome: 'carried' as const,
  }))
  const [bounded] = boundStageRecords([{ ...intake!, admissions: many }])
  expect(bounded?.admissions).toHaveLength(1000)
  expect(bounded?.admissionsOmitted).toBe(3)
  expect(formatPassStages([bounded!])).toEndWith('; and 3 more admissions')
})

test('an unbounded pass opens no stage, so the tracker records nothing', () => {
  const tracker = new PassStageTracker(() => 0)
  tracker.total('janitor', 3)
  tracker.item('janitor')
  tracker.carry('tickets', 'T-1')
  tracker.admission('deferred', 'w', 'normal')
  tracker.carriedAdmission('w', 'normal')
  expect(tracker.started('janitor')).toBe(0)
  expect(tracker.summary()).toEqual([])
})
