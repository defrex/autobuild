/** Status surfaces name a build's slot-admission level (SPEC §12 "Slot
 * admission order"); normal builds stay unmarked. */
import { expect, test } from 'bun:test'
import { DISPATCHER, humanActor } from '../events/envelope'
import { MemoryBuildStore } from '../store/memory'
import { detail, renderDetail, renderSummaries, summarize, summarizeFrom } from './status'
import { reduceBuild } from '../kernel/reducer'

const now = new Date('2026-11-20T00:00:00Z')

async function seeded(level?: 'urgent' | 'high' | 'low') {
  const store = new MemoryBuildStore()
  const record = await store.createBuild({ slug: 'expedite', repo: '/repo' })
  await store.append(record.slug, {
    actor: DISPATCHER,
    type: 'build.created',
    payload: {
      ticket: { source: 'fake', id: 'T-1' },
      repo: '/repo',
      baseBranch: 'main',
      ...(level === 'urgent' ? { priority: level } : level !== undefined ? { level } : {}),
    },
  })
  return { store, record }
}

test('a normal build carries no priority in JSON or text', async () => {
  const { store, record } = await seeded()
  const events = await store.getEvents(record.slug)
  const summary = summarize(record, events, now)
  expect(summary).not.toHaveProperty('priority')
  expect(renderSummaries([summary], now, '').join('\n')).not.toContain('URGENT')
  expect(renderDetail(detail(record, events, now), now)).not.toContain('  priority: urgent')
})

for (const [level, mark] of [
  ['urgent', 'URGENT'],
  ['high', 'HIGH'],
  ['low', 'LOW'],
] as const)
  test(`a ${level} build is marked in JSON, the builds row and build status`, async () => {
    const { store, record } = await seeded(level)
    const events = await store.getEvents(record.slug)
    const summary = summarize(record, events, now)
    expect(summary.priority).toBe(level)
    expect(renderSummaries([summary], now, '')[1]).toContain(mark)
    expect(renderDetail(detail(record, events, now), now)).toContain(`  priority: ${level}`)
  })

test('a slot wait names the waiter priority', async () => {
  const { store, record } = await seeded()
  await store.append(record.slug, {
    actor: humanActor('operator'),
    type: 'build.priority-set',
    payload: { priority: 'urgent' },
  })
  const state = reduceBuild(await store.getEvents(record.slug))
  const urgent = { ...summarizeFrom(record, state, now), slotWait: 'reconcile' as const }
  expect(renderSummaries([urgent], now, '')[1]).toContain(
    'urgent reconcile waiting for a slot ahead of high, normal and low work',
  )
  const normal = {
    ...summarizeFrom(record, { ...state, priority: 'normal' }, now),
    slotWait: 'reconcile' as const,
  }
  expect(renderSummaries([normal], now, '')[1]).toContain(
    'reconcile waiting for a slot ahead of normal ticket claims',
  )
  const low = {
    ...summarizeFrom(record, { ...state, priority: 'normal', priorityLevel: 'low' }, now),
    slotWait: 'reconcile' as const,
  }
  expect(renderSummaries([low], now, '')[1]).toContain(
    'low reconcile waiting for a slot ahead of low ticket claims',
  )
})
