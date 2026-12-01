import { describe, expect, test } from 'bun:test'
import { ticketPriorityLabelReadBudget } from '../../testing/dispatch-read-budget'
import type { Ticket, TicketPriority, TicketSource, TicketUpdate } from '../types'
import { FakeTicketSource } from './fake'
import { FakeGitHubIssues } from './github-fake'
import { GitHubTicketSource } from './github'
import { MemoryGitHubValidatorStore } from './github-validators'
import {
  byPriority,
  byPriorityBy,
  createdPriorityFields,
  dispatchPriority,
  parseBuildPriorityFlag,
  parsePriorityFlag,
  parseStartPriorityFlag,
  prioritySetPayload,
  refuseUnsupportedPriority,
  START_TIERS,
  startTierFields,
  startTierOf,
  ticketPriority,
  TicketPriorityUnsupported,
  withoutUnsupportedPriority,
} from './priority'
import { ticketRevision, TicketRevisionConflict } from './revision'
import { compatibleTicketSource, normalizeSourceTicket, normalizeTicket } from './tree'
import { validateTicketUpdate } from './update'

const supported = { name: 'file', priority: true }
const unsupported = { name: 'linear' }

describe('ticket priority', () => {
  test('levels read as stored, and each dispatches at its own level', () => {
    for (const level of ['urgent', 'high', 'normal', 'low'] as const) {
      expect(ticketPriority({ priority: level })).toBe(level)
      expect(dispatchPriority({ priority: level })).toBe(level)
    }
    for (const garbage of [undefined, 'medium', 3]) {
      expect(ticketPriority({ priority: garbage })).toBe('normal')
      expect(dispatchPriority({ priority: garbage })).toBe('normal')
    }
  })

  test('byPriority is a stable four-tier sort that leaves its input alone', () => {
    const input = [
      { id: 'l1', priority: 'low' as const },
      { id: 'n1' },
      { id: 'h1', priority: 'high' as const },
      { id: 'u1', priority: 'urgent' as const },
      { id: 'n2', priority: 'normal' as const },
      { id: 'h2', priority: 'high' as const },
      { id: 'l2', priority: 'low' as const },
      { id: 'u2', priority: 'urgent' as const },
    ]
    const before = [...input]
    expect(byPriority(input).map((t) => t.id)).toEqual([
      'u1',
      'u2',
      'h1',
      'h2',
      'n1',
      'n2',
      'l1',
      'l2',
    ])
    expect(input).toEqual(before)
  })

  test('a source without the capability refuses every level but normal', () => {
    for (const level of ['urgent', 'high', 'low'] as const) {
      expect(() => refuseUnsupportedPriority(unsupported, { priority: level })).toThrow(
        TicketPriorityUnsupported,
      )
      refuseUnsupportedPriority(supported, { priority: level })
    }
    expect(() => refuseUnsupportedPriority(unsupported, { priority: 'high' })).toThrow(
      'linear ticket source cannot store ticket priority; nothing was written',
    )
    refuseUnsupportedPriority(unsupported, { priority: 'normal' })
    refuseUnsupportedPriority(unsupported, {})
    expect(
      withoutUnsupportedPriority<{ title: string; priority?: string }>(unsupported, {
        title: 'T',
        priority: 'normal',
      }),
    ).toEqual({ title: 'T' })
    expect(withoutUnsupportedPriority(supported, { priority: 'normal' })).toEqual({
      priority: 'normal',
    })
  })

  test('the flag parsers name their levels', () => {
    for (const level of ['urgent', 'high', 'normal', 'low'] as const)
      expect(parsePriorityFlag(level)).toBe(level)
    expect(() => parsePriorityFlag('medium')).toThrow(
      '--priority: expected urgent, high, normal or low, got "medium"',
    )
    for (const level of ['urgent', 'high', 'normal', 'low'] as const)
      expect(parseBuildPriorityFlag(level)).toBe(level)
    expect(() => parseBuildPriorityFlag('medium')).toThrow(
      'priority: expected urgent, high, normal or low',
    )
    for (const tier of START_TIERS) expect(parseStartPriorityFlag(tier)).toBe(tier)
    expect(() => parseStartPriorityFlag('medium')).toThrow(
      '--priority: expected manual, urgent, high, normal or low',
    )
  })

  test('persisted encodings keep the old fields and round-trip every level', () => {
    expect(createdPriorityFields('urgent')).toEqual({ priority: 'urgent' })
    expect(createdPriorityFields('high')).toEqual({ level: 'high' })
    expect(createdPriorityFields('normal')).toEqual({})
    expect(createdPriorityFields('low')).toEqual({ level: 'low' })
    expect(prioritySetPayload('urgent')).toEqual({ priority: 'urgent' })
    expect(prioritySetPayload('high')).toEqual({ priority: 'normal', level: 'high' })
    expect(prioritySetPayload('normal')).toEqual({ priority: 'normal' })
    expect(prioritySetPayload('low')).toEqual({ priority: 'normal', level: 'low' })
    for (const tier of START_TIERS) expect(startTierOf(startTierFields(tier))).toBe(tier)
    expect(startTierFields('low')).toEqual({ priority: 'normal', level: 'low' })
    expect(startTierFields('manual')).toEqual({ priority: 'manual' })
  })

  test('byPriorityBy sorts by a caller level, stably', () => {
    const items = ['n1', 'l1', 'h1', 'u1', 'n2'] as const
    const level = (id: string) =>
      ({ n: 'normal', l: 'low', h: 'high', u: 'urgent' })[id[0]!] as TicketPriority
    expect(byPriorityBy(items, level)).toEqual(['u1', 'h1', 'n1', 'n2', 'l1'])
  })

  test('updates validate priority', () => {
    expect(validateTicketUpdate({ priority: 'low' })).toEqual({ priority: 'low' })
    expect(() => validateTicketUpdate({ priority: 'medium' as never })).toThrow(
      /invalid ticket update — priority/,
    )
  })

  test('revisions keep normal and urgent unchanged and distinguish every level', () => {
    const base = { title: 'T', body: 'B', labels: [], state: 'Ready' }
    const plain = ticketRevision(base)
    expect(ticketRevision({ ...base, priority: 'normal' })).toBe(plain)
    // The pre-four-level encoding of an urgent ticket.
    const legacyUrgent = new Bun.CryptoHasher('sha256')
      .update(JSON.stringify(['work', null, 'T', 'B', [], 'Ready', [], ['priority', 'urgent']]))
      .digest('hex')
    expect(ticketRevision({ ...base, priority: 'urgent' })).toBe(legacyUrgent)
    const levels = (['urgent', 'high', 'low'] as const).map((priority) =>
      ticketRevision({ ...base, priority }),
    )
    expect(new Set([plain, ...levels]).size).toBe(4)
  })
})

function ticket(overrides: Partial<Ticket> = {}): Ticket {
  return {
    ref: { source: 'stub', id: 't1', title: 'T' },
    revision: 'r1',
    title: 'T',
    body: 'B',
    state: 'Ready',
    resolved: false,
    labels: [],
    ...overrides,
  }
}

describe('priority normalization', () => {
  test('normal is never emitted and a source without priority reads normal', () => {
    expect('priority' in normalizeTicket(ticket({ priority: 'normal' }))).toBe(false)
    expect(normalizeTicket(ticket({ priority: 'low' })).priority).toBe('low')
    const source = { name: 'stub' } as TicketSource
    expect('priority' in normalizeSourceTicket(source, ticket({ priority: 'urgent' }))).toBe(false)
  })

  test('the fake round-trips every level and clears it with normal', async () => {
    const fake = new FakeTicketSource([ticket({ ref: { source: 'fake', id: 'a', title: 'T' } })])
    const before = (await fake.get('a'))!.revision
    for (const level of ['urgent', 'high', 'low'] as const) {
      await fake.update('a', { priority: level })
      const read = (await fake.get('a'))!
      expect(read.priority).toBe(level)
      expect(read.revision).not.toBe(before)
    }
    await fake.update('a', { priority: 'normal' })
    const normal = (await fake.get('a'))!
    expect('priority' in normal).toBe(false)
    expect(normal.revision).toBe(before)
  })
})

/** A fake without native priority: the facade gives it the label fallback. */
function labelled(tickets: Ticket[]) {
  const fake = new FakeTicketSource(tickets)
  const raw = Object.assign(Object.create(fake) as FakeTicketSource, { priority: false })
  return { fake, raw, facade: compatibleTicketSource(raw) }
}

describe('priority label fallback', () => {
  const seeded = (labels: string[]) =>
    labelled([ticket({ ref: { source: 'fake', id: 'a', title: 'T' }, labels })])

  test('reads move priority labels into priority; the highest wins, case-insensitively', async () => {
    const { facade } = seeded(['web', 'Priority:Low', 'PRIORITY:HIGH'])
    expect(facade.priority).toBe(true)
    const read = (await facade.get('a'))!
    expect(read.priority).toBe('high')
    expect(read.labels).toEqual(['web'])
    const listed = (await facade.listReady({})).tickets[0]!
    expect(listed).toMatchObject({ priority: 'high', labels: ['web'] })
    expect('priority' in (await seeded(['web']).facade.get('a'))!).toBe(false)
  })

  test('writes rebuild the full label set around exactly one priority label', async () => {
    const { fake, facade } = seeded(['web', 'priority:low', 'priority:high'])
    await facade.update('a', { priority: 'urgent' })
    expect((await fake.get('a'))!.labels).toEqual(['web', 'priority:urgent'])
    await facade.update('a', { labels: ['api', 'docs'] })
    expect((await fake.get('a'))!.labels).toEqual(['api', 'docs', 'priority:urgent'])
    await facade.update('a', { priority: 'normal' })
    expect((await fake.get('a'))!.labels).toEqual(['api', 'docs'])
    const writes = fake.updates.length
    await facade.update('a', { priority: 'normal' })
    expect(fake.updates).toHaveLength(writes)
    const created = await facade.create({ title: 'N', body: 'b', labels: ['x'], priority: 'low' })
    expect(created).toMatchObject({ priority: 'low', labels: ['x'] })
    expect((await fake.get(created.ref.id))!.labels).toEqual(['x', 'priority:low'])
  })

  test('labels and criteria naming a priority label are refused before any request', async () => {
    const { fake, facade } = seeded(['web'])
    const refusal = /how the fake ticket source stores ticket priority/
    await expect(facade.update('a', { labels: ['priority:high'] })).rejects.toThrow(refusal)
    await expect(
      facade.create({ title: 'N', body: 'b', labels: ['Priority:Urgent'] }),
    ).rejects.toThrow(refusal)
    await expect(facade.listReady({ labels: ['priority:low'] })).rejects.toThrow(refusal)
    await expect(facade.search!({ text: 'T', labels: ['priority:low'], limit: 5 })).rejects.toThrow(
      refusal,
    )
    expect(fake.updates).toEqual([])
  })

  test('a guarded priority write refuses a stale revision and writes nothing', async () => {
    const { fake, facade } = seeded(['web'])
    const current = (await facade.get('a'))!.revision
    await expect(
      facade.mutateIfRevision!('a', 'stale', { kind: 'update', patch: { priority: 'high' } }),
    ).rejects.toBeInstanceOf(TicketRevisionConflict)
    expect((await fake.get('a'))!.labels).toEqual(['web'])
    await facade.mutateIfRevision!('a', current, { kind: 'update', patch: { priority: 'high' } })
    const read = (await facade.get('a'))!
    expect(read.priority).toBe('high')
    expect(read.revision).not.toBe(current)
  })

  test('a kind change beside a priority write moves only a declared kind label', async () => {
    // Kind stored natively: an ordinary `node` label means nothing and stays.
    const native = seeded(['web', 'node'])
    await native.facade.update('a', { kind: 'node', priority: 'high' } as TicketUpdate)
    await native.facade.update('a', { kind: 'work', priority: 'low' } as TicketUpdate)
    expect((await native.fake.get('a'))!.labels).toEqual(['web', 'node', 'priority:low'])
    // Kind recorded as a label: the label follows the kind.
    const fake = new FakeTicketSource([
      ticket({ ref: { source: 'fake', id: 'a', title: 'T' }, labels: ['web'] }),
    ])
    const raw = Object.assign(Object.create(fake) as FakeTicketSource, {
      priority: false,
      kindLabel: 'node',
    })
    const facade = compatibleTicketSource(raw)
    await facade.update('a', { kind: 'node', priority: 'high' } as TicketUpdate)
    expect((await fake.get('a'))!.labels).toEqual(['web', 'node', 'priority:high'])
    await facade.update('a', { kind: 'work', priority: 'high' } as TicketUpdate)
    expect((await fake.get('a'))!.labels).toEqual(['web', 'priority:high'])
  })

  test('reading priority labels adds no request to any recurring read', async () => {
    const lifecycle = {
      triage: 'triage',
      ready: 'ready',
      doing: 'doing',
      done: 'done',
      create: 'triage',
      proposal: 'triage',
    }
    await ticketPriorityLabelReadBudget(async (population) => {
      const github = new FakeGitHubIssues()
      let highId = ''
      for (let i = 0; i < population; i++) {
        const number = github.fileIssue({
          title: `T${i}`,
          labels: ['autobuild:ready', ...(i === 0 ? ['priority:high'] : [])],
        })
        if (i === 0) highId = String(number)
      }
      const source = new GitHubTicketSource({
        transport: github.transport,
        repository: github.repository,
        lifecycle,
        readyLabels: [],
        validators: new MemoryGitHubValidatorStore(),
      })
      return {
        source,
        criteria: { state: 'ready' },
        highId,
        reset: () => github.resetRequests(),
        requests: () => github.requests.map((request) => request.kind),
      }
    })
  })
})
