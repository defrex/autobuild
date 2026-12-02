import { describe, expect, test } from 'bun:test'
import type { Ticket } from '../types'
import {
  TICKET_COMPLETION_SCAN_LIMIT,
  TicketCompletionRangeTooBroad,
  matchesPageCriteria,
  orderCompleted,
  usesCompletionCriteria,
} from './completion'

function ticket(id: string, opts: { resolvedAt?: string; labels?: string[] } = {}): Ticket {
  return {
    ref: { source: 'fake', id },
    revision: '1',
    title: id,
    body: '',
    resolved: opts.resolvedAt !== undefined,
    ...(opts.resolvedAt !== undefined ? { resolvedAt: opts.resolvedAt } : {}),
    labels: opts.labels ?? [],
  }
}

describe('completion criteria', () => {
  test('only excludeLabels, a bound or order completed need a completion source', () => {
    expect(usesCompletionCriteria({ state: 'Done', labels: ['a'] }, { limit: 1 })).toBe(false)
    expect(usesCompletionCriteria({ excludeLabels: [] }, { limit: 1, order: 'newest' })).toBe(false)
    expect(usesCompletionCriteria({ excludeLabels: ['x'] })).toBe(true)
    expect(usesCompletionCriteria({ since: '2026-01-01T00:00:00Z' })).toBe(true)
    expect(usesCompletionCriteria({ until: '2026-01-01T00:00:00Z' })).toBe(true)
    expect(usesCompletionCriteria({}, { limit: 1, order: 'completed' })).toBe(true)
  })

  test('the range is half-open over instants, and any excluded label drops a ticket', () => {
    const at = ticket('a', { resolvedAt: '2026-06-01T00:00:00.000Z', labels: ['x', 'y'] })
    // Equal instants written with different offsets.
    expect(matchesPageCriteria(at, { since: '2026-06-01T02:00:00+02:00' })).toBe(true)
    expect(matchesPageCriteria(at, { until: '2026-06-01T02:00:00+02:00' })).toBe(false)
    expect(matchesPageCriteria(at, { until: '2026-06-01T00:00:00.001Z' })).toBe(true)
    expect(matchesPageCriteria(at, { excludeLabels: ['z', 'y'] })).toBe(false)
    expect(matchesPageCriteria(at, { excludeLabels: ['z'] })).toBe(true)
    // No completion time never matches a range, but passes an exclusion.
    expect(matchesPageCriteria(ticket('b'), { since: '2000-01-01T00:00:00Z' })).toBe(false)
    expect(matchesPageCriteria(ticket('b'), { excludeLabels: ['x'] })).toBe(true)
    const stale = { ...ticket('c'), resolvedAt: '2026-06-01T00:00:00Z' }
    expect(matchesPageCriteria(stale, { since: '2000-01-01T00:00:00Z' })).toBe(false)
  })

  test('completed order puts completions first, newest first, ties and the rest newest filed first', () => {
    const filed = [
      ticket('open-1'),
      ticket('early', { resolvedAt: '2026-06-01T00:00:00Z' }),
      ticket('tie-1', { resolvedAt: '2026-06-02T00:00:00Z' }),
      ticket('open-2'),
      ticket('tie-2', { resolvedAt: '2026-06-02T00:00:00Z' }),
    ]
    expect(orderCompleted(filed).map((t) => t.ref.id)).toEqual([
      'tie-2',
      'tie-1',
      'early',
      'open-2',
      'open-1',
    ])
  })

  test('the refusal names its source, its limit and how to narrow', () => {
    const refusal = new TicketCompletionRangeTooBroad('database', TICKET_COMPLETION_SCAN_LIMIT)
    expect(refusal.name).toBe('TicketCompletionRangeTooBroad')
    expect(refusal.limit).toBe(5_000)
    expect(refusal.message).toBe(
      'database ticket source refuses a completion query over more than 5000 tickets; narrow since/until',
    )
  })
})
