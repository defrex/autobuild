import { expect, test } from 'bun:test'
import { MAX_PASS_STATE_PENDING } from '../events/repository'
import {
  PASS_PLACE_NAMES,
  PRE_FLOOR_PLACES,
  PassPlaceTracker,
  boundPlaceRecords,
  boundedPassPlan,
  formatLegacyPassStages,
  formatPassPlaces,
  formatPlaceDeadlineStop,
  halfTimeLeftCut,
  isPreFloorPlace,
  legacyDeadlineStopDetail,
  pendingFirst,
  pendingSuffix,
  placeCut,
  placeFirstItemAllowed,
  placeHardStop,
  startFit,
} from './pass-stages'

test('a bounded pass reserves the documented admission and intake floor (#1460)', () => {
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

test('place cuts and hard stops enforce priority-queue limits before and inside the floor (#1495)', () => {
  const plan = boundedPassPlan(210_000, 210_000, 30_000)
  expect(PASS_PLACE_NAMES).toEqual([
    'store-settlement',
    'continuations',
    'settlement',
    'waits',
    'woken',
    'due',
    'early-starts',
    'floor-continuations',
    'admission',
    'intake',
  ])
  expect(PRE_FLOOR_PLACES).toEqual([
    'store-settlement',
    'continuations',
    'settlement',
    'waits',
    'woken',
    'due',
  ])
  expect(isPreFloorPlace('continuations')).toBe(true)
  expect(isPreFloorPlace('early-starts')).toBe(false)

  // Store-settlement and continuations may use all time before the floor.
  expect(placeCut('store-settlement', 5_000, plan, 210_000)).toBe(plan.floorAt)
  expect(placeCut('continuations', 5_000, plan, 210_000)).toBe(plan.floorAt)
  // Settlement, waits, woken, and due run until half the time left before the floor.
  expect(halfTimeLeftCut(5_000, 105_000)).toBe(55_000)
  expect(placeCut('settlement', 5_000, plan, 210_000)).toBe(55_000)
  expect(placeCut('waits', 5_000, plan, 210_000)).toBe(55_000)
  expect(placeCut('woken', 5_000, plan, 210_000)).toBe(55_000)
  expect(placeCut('due', 5_000, plan, 210_000)).toBe(55_000)
  // Starting past floor leaves no remaining time.
  expect(placeCut('due', 120_000, plan, 210_000)).toBe(120_000)
  // Floor places.
  expect(placeCut('early-starts', 105_000, plan, 210_000)).toBe(plan.intakeAt)
  expect(placeCut('floor-continuations', 120_000, plan, 210_000)).toBe(plan.intakeAt)
  expect(placeCut('admission', 130_000, plan, 210_000)).toBe(plan.intakeAt)
  expect(placeCut('intake', 170_000, plan, 210_000)).toBe(plan.intakeCut)

  // Hard stops.
  expect(placeHardStop('woken', plan, 210_000)).toBe(plan.floorAt)
  expect(placeHardStop('early-starts', plan, 210_000)).toBe(plan.intakeAt)
  expect(placeHardStop('floor-continuations', plan, 210_000)).toBe(plan.intakeAt)
  expect(placeHardStop('admission', plan, 210_000)).toBe(plan.intakeAt)
  expect(placeHardStop('intake', plan, 210_000)).toBe(210_000)
})

test('only waits gets a first-item exemption past half-time-left while before the floor (#1495)', () => {
  expect(placeFirstItemAllowed('waits', 0, 80_000, 105_000)).toBe(true)
  expect(placeFirstItemAllowed('waits', 1, 80_000, 105_000)).toBe(false)
  expect(placeFirstItemAllowed('waits', 0, 105_000, 105_000)).toBe(false)
  expect(placeFirstItemAllowed('settlement', 0, 80_000, 105_000)).toBe(false)
  expect(placeFirstItemAllowed('woken', 0, 80_000, 105_000)).toBe(false)
  expect(placeFirstItemAllowed('due', 0, 80_000, 105_000)).toBe(false)
})

test('pending-first ordering serves cut items first next pass with no cursor rotation (#1495)', () => {
  const key = (item: string) => item
  expect(pendingFirst(['d', 'a', 'c', 'b'], key)).toEqual(['a', 'b', 'c', 'd'])
  // Pending items still present come first in recorded order; gone items drop;
  // remaining items stay in canonical key order (no cursor wrap).
  expect(pendingFirst(['d', 'a', 'c', 'b'], key, ['c', 'gone', 'a'])).toEqual(['c', 'a', 'b', 'd'])
  expect(pendingSuffix(['c', 'a', 'b'], 1)).toEqual(['a', 'b'])
  expect(pendingSuffix(['c', 'a', 'b'], 3)).toBeUndefined()
  const many = Array.from({ length: MAX_PASS_STATE_PENDING + 5 }, (_, i) => `s${i}`)
  expect(pendingSuffix(many, 0)).toHaveLength(MAX_PASS_STATE_PENDING)
})

test('PassPlaceTracker merges re-entries, tracks started/finished/carried and renders lines (#1495)', () => {
  let now = 0
  const tracker = new PassPlaceTracker(() => now)
  tracker.begin('continuations')
  tracker.start()
  now = 1_000
  tracker.finish()
  tracker.end()

  tracker.begin('settlement')
  tracker.start()
  now = 3_000
  tracker.finish()
  tracker.stop('limit')
  tracker.carry(2)
  tracker.end()

  // Mid-pass signal re-enters continuations: merges into first entry.
  tracker.begin('continuations')
  tracker.start()
  now = 5_500
  tracker.finish()
  tracker.end()

  tracker.begin('woken')
  tracker.start()
  now = 8_000
  const summary = tracker.summary()
  expect(tracker.totalStarted()).toBe(4)
  expect(summary).toEqual([
    { place: 'continuations', ms: 3_500, started: 2, finished: 2, carried: 0 },
    { place: 'settlement', ms: 2_000, started: 1, finished: 1, carried: 2, stopped: 'limit' },
    { place: 'woken', ms: 2_500, started: 1, finished: 0, carried: 0, stopped: 'deadline' },
  ])
  expect(formatPassPlaces(summary)).toBe(
    'continuations 3.5s 2/2/0 · settlement 2.0s 1/1/2 (limit) · woken 2.5s 1/0/0 (deadline)',
  )
  expect(formatPlaceDeadlineStop(summary)).toBe(
    'work deadline reached during woken (started 1, finished 0, carried 0)',
  )
  expect(formatPlaceDeadlineStop(summary.slice(0, 2))).toBeUndefined()
})

test('carried tickets and parked admissions are recorded per place and bounded for durable counters', () => {
  const tracker = new PassPlaceTracker(() => 0)
  tracker.begin('admission')
  tracker.admission('admitted', 'b', 'high')
  tracker.admission('deferred', 'c', 'normal')
  tracker.end()
  tracker.begin('intake')
  tracker.carryTicket('FLINT-1490')
  tracker.carryTicket('FLINT-1490')
  tracker.carry(1)
  tracker.end()
  tracker.carriedAdmission('c', 'normal')
  const [admission, intake] = tracker.summary()
  expect(admission?.admissions).toEqual([
    { slug: 'b', level: 'high', outcome: 'admitted' },
    { slug: 'c', level: 'normal', outcome: 'deferred' },
  ])
  expect(intake?.carriedTickets).toEqual(['FLINT-1490'])
  expect(intake?.admissions).toEqual([{ slug: 'c', level: 'normal', outcome: 'carried' }])
  expect(formatPassPlaces([admission!, intake!])).toBe(
    'admission 0.0s 0/0/0 admitted b high; deferred c normal · intake 0.0s 0/0/1 carried FLINT-1490 carried c normal',
  )

  const many = Array.from({ length: 1003 }, (_, i) => ({
    slug: `w${i}`,
    level: 'normal' as const,
    outcome: 'carried' as const,
  }))
  const [bounded] = boundPlaceRecords([{ ...intake!, admissions: many }])
  expect(bounded?.admissions).toHaveLength(1000)
  expect(bounded?.admissionsOmitted).toBe(3)
  expect(formatPassPlaces([bounded!])).toEndWith('; and 3 more admissions')
})

test('unbounded pass opens no place, so tracker records nothing', () => {
  const tracker = new PassPlaceTracker(() => 0)
  tracker.start()
  tracker.finish()
  tracker.carry(1)
  tracker.carryTicket('T-1')
  tracker.admission('deferred', 'w', 'normal')
  expect(tracker.totalStarted()).toBe(0)
  expect(tracker.summary()).toEqual([])
})

test('legacy stage formatting renders pre-1.25 historical tick records', () => {
  const legacy = [
    { stage: 'janitor' as const, ms: 125_400, items: 4, total: 12, stopped: 'share' as const },
    { stage: 'sweep' as const, ms: 10_000, items: 1, total: 3, stopped: 'deadline' as const },
  ]
  expect(formatLegacyPassStages(legacy)).toBe(
    'janitor 125.4s 4/12 (share) · sweep 10.0s 1/3 (deadline)',
  )
  expect(legacyDeadlineStopDetail(legacy)).toBe('sweep (1 of 3)')
})
