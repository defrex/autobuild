import { describe, expect, test } from 'bun:test'
import type { TicketPriority } from '../../ports/types'
import { PRIORITY_MARKS, queuedTickets, URGENT_MARK } from './queue'

const t = (id: string, priority?: TicketPriority) => ({
  id,
  ...(priority ? { priority } : {}),
})

describe('queuedTickets', () => {
  test('orders by level, each level in source order, and marks all but normal', () => {
    const rows = queuedTickets([
      t('L1', 'low'),
      t('N1'),
      t('U1', 'urgent'),
      t('H1', 'high'),
      t('N2', 'normal'),
      t('U2', 'urgent'),
    ])
    expect(rows.map((row) => row.ticket.id)).toEqual(['U1', 'U2', 'H1', 'N1', 'N2', 'L1'])
    expect(rows.map((row) => row.mark)).toEqual([
      'URGENT',
      'URGENT',
      'HIGH',
      undefined,
      undefined,
      'LOW',
    ])
    expect(rows.map((row) => row.level)).toEqual([
      'urgent',
      'urgent',
      'high',
      'normal',
      'normal',
      'low',
    ])
  })

  test('keeps an all-normal or empty list in order, unmarked', () => {
    expect(queuedTickets([])).toEqual([])
    const rows = queuedTickets([t('A'), t('B', 'normal'), t('C')])
    expect(rows.map((row) => row.ticket.id)).toEqual(['A', 'B', 'C'])
    expect(rows.every((row) => !('mark' in row))).toBe(true)
  })

  test('is stable over a page the server already ordered', () => {
    const page = [t('U1', 'urgent'), t('H1', 'high'), t('N1'), t('L1', 'low')]
    const once = queuedTickets(page).map((row) => row.ticket)
    expect(queuedTickets(once).map((row) => row.ticket.id)).toEqual(['U1', 'H1', 'N1', 'L1'])
  })

  test('names the marks once for every frontend', () => {
    expect(URGENT_MARK).toBe('URGENT')
    expect(PRIORITY_MARKS).toEqual({
      urgent: 'URGENT',
      high: 'HIGH',
      normal: undefined,
      low: 'LOW',
    })
  })
})
