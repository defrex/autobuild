import { describe, expect, test } from 'bun:test'
import { ticketsSchema } from '../config/schema'
import {
  TICKET_COMPLETION_SCAN_LIMIT,
  TicketCompletionRangeTooBroad,
} from '../ports/tickets/completion'
import type { Ticket, TicketPage, TicketPageCriteria, TicketSource } from '../ports/types'
import { MemoryBuildStore } from '../store/memory'
import { buildRegistry, RegistryError, TICKETS_LIST_MAX_LIMIT } from './registry'
import { listOperatorTickets, type OperatorTicketBackend } from './tickets'

const tickets = ticketsSchema.parse({ source: 'hosted', teamKey: 'ENG', doneState: 'Done' })

function ticket(id: string, state: string, opts: Partial<Ticket> = {}): Ticket {
  return {
    ref: { source: 'fake', id, title: `title ${id}` },
    revision: `r-${id}`,
    kind: 'work',
    title: `title ${id}`,
    body: `body ${id}`,
    comments: [],
    state,
    resolved: state === 'Done',
    labels: [],
    ...opts,
  }
}

/** Filing order: a completed node, then done tickets (one labelled
 * `internal`, one without a completion time) and the open node `P`. */
const filed = [
  ticket('N', 'Done', { kind: 'node', resolvedAt: '2026-04-01T00:00:00.000Z' }),
  ticket('A', 'Done', { resolvedAt: '2026-06-01T01:00:00.000Z', target: 'N' }),
  ticket('B', 'Done', { resolvedAt: '2026-06-01T03:00:00.000Z', labels: ['internal'] }),
  ticket('C', 'Done', { resolvedAt: '2026-06-01T02:00:00.000Z', target: 'P' }),
  ticket('D', 'Done', { resolvedAt: '2026-05-01T00:00:00.000Z' }),
  ticket('E', 'Done'),
]

function source(
  options: {
    listPage?: TicketSource['listPage']
    completionPaging?: boolean
    parents?: Record<string, Ticket | Error>
  } = {},
) {
  const calls = { listReady: 0, get: [] as string[] }
  const value: TicketSource = {
    name: 'fake',
    integrationTree: true,
    async listReady(criteria) {
      calls.listReady++
      return { tickets: filed.filter((t) => t.state === criteria.state), diagnostics: [] }
    },
    async get(id) {
      calls.get.push(id)
      const parent = options.parents?.[id]
      if (parent instanceof Error) throw parent
      return parent ?? null
    },
    async claim() {
      return false
    },
    async comment() {},
    async transition() {},
    async create() {
      throw new Error('unused')
    },
    async update() {},
    async addBlocker() {},
    async removeBlocker() {},
    async dependencyStates() {
      return []
    },
    ...(options.listPage ? { listPage: options.listPage } : {}),
    ...(options.completionPaging ? { completionPaging: true } : {}),
  }
  return { value, calls }
}

function backend(value: TicketSource): OperatorTicketBackend {
  return {
    contextFor: async () => ({ repo: 'repo', tickets, teamKey: 'ENG' }),
    sourceFor: () => value,
    statesFor: () => ['Done'],
  }
}

const list = (value: TicketSource, opts: Partial<Parameters<typeof listOperatorTickets>[0]>) =>
  listOperatorTickets({
    store: new MemoryBuildStore(),
    repo: 'repo',
    backend: backend(value),
    ...opts,
  })

describe('listOperatorTickets completion filters', () => {
  test('the fallback filters, orders by completion and counts after exclusion; a range defaults to done', async () => {
    const { value } = source({ parents: { P: ticket('P', 'Doing', { kind: 'node' }) } })
    const queue = await list(value, {
      since: '2026-06-01T02:00:00+02:00',
      until: '2026-06-02T00:00:00Z',
      excludeLabels: ['internal'],
      page: { limit: 5, order: 'completed' },
    })
    expect(queue.criteria).toEqual({
      state: 'Done',
      excludeLabels: ['internal'],
      since: '2026-06-01T00:00:00.000Z',
      until: '2026-06-02T00:00:00.000Z',
    })
    expect(queue.tickets.map((t) => t.ref.id)).toEqual(['C', 'A'])
    expect(queue.total).toBe(2)
    // Paging slices after filtering; `total` still counts every match.
    const second = await list(value, {
      since: '2026-06-01T00:00:00Z',
      page: { limit: 1, offset: 1, order: 'completed' },
    })
    expect(second.tickets.map((t) => t.ref.id)).toEqual(['C'])
    expect(second.total).toBe(3)
  })

  test('summary keeps every field but body and comments; targetTitle comes from hand, then one get per parent', async () => {
    const { value, calls } = source({ parents: { P: ticket('P', 'Doing', { kind: 'node' }) } })
    const queue = await list(value, { state: 'Done', summary: true, page: { limit: 5 } })
    const byId = Object.fromEntries(queue.tickets.map((t) => [t.ref.id, t]))
    expect(byId.A).toEqual({
      ref: { source: 'fake', id: 'A', title: 'title A' },
      revision: 'r-A',
      kind: 'work',
      target: 'N',
      targetTitle: 'title N',
      title: 'title A',
      state: 'Done',
      resolved: true,
      resolvedAt: '2026-06-01T01:00:00.000Z',
      labels: [],
      priority: 'normal',
    })
    expect(byId.C!.targetTitle).toBe('title P')
    // N was listed, so only P, outside the listing, needed a read.
    expect(calls.get).toEqual(['P'])
    const failing = source({ parents: { P: new Error('gone') } })
    const without = await list(failing.value, { state: 'Done', page: { limit: 5 } })
    expect(without.tickets.find((t) => t.ref.id === 'C')!.targetTitle).toBeUndefined()
    expect((without.tickets.find((t) => t.ref.id === 'A') as Ticket).body).toBe('body A')
  })

  test('completion criteria take the native page only from a source declaring completionPaging', async () => {
    const seen: [TicketPageCriteria, TicketPage][] = []
    const listPage: TicketSource['listPage'] = async (criteria, page) => {
      seen.push([criteria, page])
      return { tickets: [], diagnostics: [], total: 0 }
    }
    const undeclared = source({ listPage })
    await list(undeclared.value, { excludeLabels: ['internal'], page: { limit: 2 } })
    expect(seen).toEqual([])
    expect(undeclared.calls.listReady).toBe(1)
    const declared = source({ listPage, completionPaging: true })
    await list(declared.value, {
      until: '2026-06-02T00:00:00Z',
      page: { limit: 2, order: 'completed' },
    })
    expect(seen).toEqual([
      [
        { state: 'Done', until: '2026-06-02T00:00:00.000Z' },
        { limit: 2, order: 'completed' },
      ],
    ])
    expect(declared.calls.listReady).toBe(0)
  })

  test('a native refusal propagates without a fallback listing', async () => {
    const { value, calls } = source({
      completionPaging: true,
      listPage: async () => {
        throw new TicketCompletionRangeTooBroad('database', TICKET_COMPLETION_SCAN_LIMIT)
      },
    })
    await expect(
      list(value, { since: '2020-01-01T00:00:00Z', page: { limit: 2 } }),
    ).rejects.toBeInstanceOf(TicketCompletionRangeTooBroad)
    expect(calls.listReady).toBe(0)
  })
})

describe('tickets.list tool input', () => {
  function registry(value: TicketSource) {
    const pages: (TicketPage | undefined)[] = []
    const recording: TicketSource = {
      ...value,
      completionPaging: true,
      listPage: async (criteria, page) => {
        pages.push(page)
        return value.listPage!(criteria, page)
      },
      listReady: async (criteria) => {
        pages.push(undefined)
        return value.listReady(criteria)
      },
    }
    return {
      pages,
      call: (input: Record<string, unknown>) =>
        buildRegistry({ store: new MemoryBuildStore(), tickets: backend(recording) }).call(
          'tickets.list',
          { repo: 'repo', ...input },
        ),
    }
  }
  const empty = source({ listPage: async () => ({ tickets: [], diagnostics: [], total: 0 }) }).value

  test('rejects malformed and inverted ranges with clear messages', async () => {
    const { call } = registry(empty)
    const invalid = await call({ since: 'yesterday' }).then(
      () => {
        throw new Error('expected a refusal')
      },
      (error: RegistryError) => error,
    )
    expect(invalid).toBeInstanceOf(RegistryError)
    expect(invalid.message).toContain('since')
    const inverted = await call({
      since: '2026-06-02T00:00:00Z',
      until: '2026-06-01T00:00:00Z',
    }).then(
      () => {
        throw new Error('expected a refusal')
      },
      (error: RegistryError) => error,
    )
    expect(inverted.message).toContain('`since` must be earlier than `until`')
  })

  test('order and offset page without limit; no paging or filter argument stays exhaustive', async () => {
    const { call, pages } = registry(empty)
    await call({ order: 'completed', offset: 3 })
    await call({ state: 'Done' })
    expect(pages).toEqual([
      { limit: TICKETS_LIST_MAX_LIMIT, offset: 3, order: 'completed' },
      undefined,
    ])
  })

  test('a range too broad surfaces as a completion-range-too-broad refusal', async () => {
    const { call } = registry(
      source({
        listPage: async () => {
          throw new TicketCompletionRangeTooBroad('hosted', TICKET_COMPLETION_SCAN_LIMIT)
        },
      }).value,
    )
    const refusal = await call({ since: '2020-01-01T00:00:00Z' }).then(
      () => {
        throw new Error('expected a refusal')
      },
      (error: RegistryError) => error,
    )
    expect(refusal).toBeInstanceOf(RegistryError)
    expect(refusal.body).toMatchObject({ kind: 'refusal', code: 'completion-range-too-broad' })
    expect(refusal.message).toContain('narrow since/until')
  })
})
