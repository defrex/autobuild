import { describe, expect, test } from 'bun:test'
import type { Ticket } from '../types'
import { describeTicketSourceContract } from './contract'
import { FakeTicketSource } from './fake'

function ticket(id: string, over: Partial<Omit<Ticket, 'ref'>> = {}): Ticket {
  return {
    revision: 'fixture',
    ref: { source: 'fake', id },
    title: over.title ?? `Ticket ${id}`,
    body: over.body ?? `Body of ${id}`,
    state: over.state ?? 'Ready',
    resolved: over.resolved ?? over.state === 'Done',
    labels: over.labels ?? [],
    ...(over.blockedBy !== undefined ? { blockedBy: over.blockedBy } : {}),
  }
}

describeTicketSourceContract('FakeTicketSource', async () => ({
  source: new FakeTicketSource([], {
    createState: 'Triage',
    doneState: 'Done',
  }),
  states: { ready: 'Ready', claimed: 'Doing', completed: 'Done' },
  editableLabel: 'contract-editable',
}))

// The contract suite must accept a source that does not declare search.
describeTicketSourceContract('FakeTicketSource without search', async () => ({
  source: Object.assign(new FakeTicketSource([], { createState: 'Triage', doneState: 'Done' }), {
    search: undefined,
  }),
  states: { ready: 'Ready', claimed: 'Doing', completed: 'Done' },
  editableLabel: 'contract-editable',
}))

// Without native priority, the contract exercises the label fallback.
describeTicketSourceContract('FakeTicketSource without priority', async () => ({
  source: Object.assign(new FakeTicketSource([], { createState: 'Triage', doneState: 'Done' }), {
    priority: false,
  }),
  states: { ready: 'Ready', claimed: 'Doing', completed: 'Done' },
  editableLabel: 'contract-editable',
}))

describe('FakeTicketSource', () => {
  test('claim returns true exactly once per ticket (§12 claim-before-launch)', async () => {
    const source = new FakeTicketSource([ticket('t-1'), ticket('t-2')])

    expect(await source.claim('t-1')).toBe(true)
    expect(await source.claim('t-1')).toBe(false)
    expect(await source.claim('t-2')).toBe(true)
  })

  test('any state transition releases a claim, including custom Ready names', async () => {
    const source = new FakeTicketSource([ticket('t-1')])

    expect(await source.claim('t-1')).toBe(true)
    expect(await source.claim('t-1')).toBe(false)
    await source.transition('t-1', 'Selected')
    expect(await source.claim('t-1')).toBe(true)
  })

  test('claim returns false for unknown ids', async () => {
    const source = new FakeTicketSource([ticket('t-1')])
    expect(await source.claim('nope')).toBe(false)
  })

  test('listReady requires every requested label to be present', async () => {
    const source = new FakeTicketSource([
      ticket('t-1', { labels: ['autobuild', 'bug'] }),
      ticket('t-2', { labels: ['autobuild'] }),
      ticket('t-3', { labels: ['bug'] }),
    ])

    const ready = await source.listReady({ labels: ['autobuild', 'bug'] })
    expect(ready.tickets.map((t) => t.ref.id)).toEqual(['t-1'])
    expect(ready.diagnostics).toEqual([])
  })

  test('listReady filters by state', async () => {
    const source = new FakeTicketSource([
      ticket('t-1', { state: 'Ready' }),
      ticket('t-2', { state: 'Triage' }),
    ])

    const ready = await source.listReady({ state: 'Ready' })
    expect(ready.tickets.map((t) => t.ref.id)).toEqual(['t-1'])
    expect(ready.diagnostics).toEqual([])
  })

  test('listReady combines label and state criteria; empty criteria match all', async () => {
    const source = new FakeTicketSource([
      ticket('t-1', { state: 'Ready', labels: ['autobuild'] }),
      ticket('t-2', { state: 'Triage', labels: ['autobuild'] }),
      ticket('t-3', { state: 'Ready', labels: [] }),
    ])

    const ready = await source.listReady({ state: 'Ready', labels: ['autobuild'] })
    expect(ready.tickets.map((t) => t.ref.id)).toEqual(['t-1'])
    expect(ready.diagnostics).toEqual([])
    expect((await source.listReady({})).tickets).toHaveLength(3)
  })

  test('journals record every comment and transition, in order', async () => {
    const source = new FakeTicketSource([ticket('t-1'), ticket('t-2')])

    await source.comment('t-1', 'spec imported')
    await source.transition('t-1', 'In Progress')
    await source.comment('t-2', 'bounced: spec below standard')
    await source.transition('t-2', 'Triage')

    expect(source.comments).toEqual([
      { id: 't-1', body: 'spec imported' },
      { id: 't-2', body: 'bounced: spec below standard' },
    ])
    expect(source.transitions).toEqual([
      { id: 't-1', state: 'In Progress' },
      { id: 't-2', state: 'Triage' },
    ])
  })

  test('transition updates the state that get and listReady see', async () => {
    const source = new FakeTicketSource([ticket('t-1', { state: 'Triage' })])

    await source.transition('t-1', 'Ready')

    expect((await source.get('t-1'))?.state).toBe('Ready')
    expect((await source.listReady({ state: 'Ready' })).tickets).toHaveLength(1)
  })

  test('comment and transition throw on unknown tickets', async () => {
    const source = new FakeTicketSource()
    await expect(source.comment('nope', 'hi')).rejects.toThrow('nope')
    await expect(source.transition('nope', 'Ready')).rejects.toThrow('nope')
  })

  test('create state override and idempotency key adopt one ticket', async () => {
    const source = new FakeTicketSource([], { createState: 'Ready' })
    const first = await source.create(
      { title: 'A', body: 'one' },
      { state: 'Triage', idempotencyKey: 'cluster-a' },
    )
    const retry = await source.create(
      { title: 'changed', body: 'two' },
      { state: 'Ready', idempotencyKey: 'cluster-a' },
    )
    expect(first.creationKey).toBe('cluster-a')
    expect(retry.ref.id).toBe(first.ref.id)
    expect(retry.creationKey).toBe('cluster-a')
    expect(retry.title).toBe('A')
    expect(retry.state).toBe('Triage')
    expect((await source.get(first.ref.id))?.creationKey).toBe('cluster-a')
    expect((await source.listReady({ state: 'Triage' })).tickets[0]?.creationKey).toBe('cluster-a')
  })

  test('create assigns ids fake-1, fake-2, … and stores the ticket', async () => {
    const source = new FakeTicketSource()

    const first = await source.create({ title: 'A', body: 'a-body' })
    const second = await source.create({ title: 'B', body: 'b-body', labels: ['autobuild'] })

    expect(first.ref).toEqual({ source: 'fake', id: 'fake-1', title: 'A' })
    expect(second.ref.id).toBe('fake-2')
    expect(second.labels).toEqual(['autobuild'])
    expect((await source.get('fake-1'))?.body).toBe('a-body')
  })

  // ── Editable fields and blocker writes ─────────────────────────────────────

  test('update keeps title/ref consistent and defensively copies labels and journals', async () => {
    const source = new FakeTicketSource([ticket('t-1', { labels: ['old'] })])
    const labels = ['new']

    await source.update('t-1', { title: 'Renamed', labels })
    labels.push('mutated-after-call')

    expect(await source.get('t-1')).toMatchObject({
      ref: { title: 'Renamed' },
      title: 'Renamed',
      labels: ['new'],
      state: 'Ready',
    })
    expect(source.updates).toEqual([{ id: 't-1', patch: { title: 'Renamed', labels: ['new'] } }])
  })

  test('blocker journals include idempotent retries but rejected calls are absent', async () => {
    const source = new FakeTicketSource([ticket('t-1'), ticket('t-2')])

    await source.addBlocker('t-1', 't-2')
    await source.addBlocker('t-1', 't-2')
    await source.removeBlocker('t-1', 'missing')
    await source.removeBlocker('t-1', 't-2')
    await expect(source.addBlocker('t-1', 'unknown')).rejects.toThrow('unknown')

    expect(source.blockerAdds).toEqual([
      { id: 't-1', blockerId: 't-2' },
      { id: 't-1', blockerId: 't-2' },
    ])
    expect(source.blockerRemovals).toEqual([
      { id: 't-1', blockerId: 'missing' },
      { id: 't-1', blockerId: 't-2' },
    ])
    expect((await source.get('t-1'))?.blockedBy).toBeUndefined()
  })

  // ── Dependencies (§13) ─────────────────────────────────────────────────────

  test('create preserves blockedBy verbatim — the fake discards nothing either', async () => {
    const source = new FakeTicketSource()

    const created = await source.create({
      title: 'A',
      body: 'b',
      blockedBy: ['fake-9'],
    })

    expect(created.blockedBy).toEqual(['fake-9'])
    expect((await source.get(created.ref.id))?.blockedBy).toEqual(['fake-9'])
  })

  test('create without blockedBy reports none at all', async () => {
    const source = new FakeTicketSource()
    expect((await source.create({ title: 'A', body: 'b' })).blockedBy).toBeUndefined()
  })

  test('dependencyStates resolves only the done state and echoes declared blockers', async () => {
    const source = new FakeTicketSource([
      ticket('t-1', { state: 'Done' }),
      ticket('t-2', { state: 'Ready', blockedBy: ['t-1'] }),
    ])

    expect(await source.dependencyStates(['t-1', 't-2', 't-404'])).toEqual([
      { id: 't-1', exists: true, resolved: true, state: 'Done', blockedBy: [] },
      { id: 't-2', exists: true, resolved: false, state: 'Ready', blockedBy: ['t-1'] },
      { id: 't-404', exists: false, resolved: false, blockedBy: [] },
    ])
  })

  test('custom doneState controls dependency resolution and terminal claim refusal', async () => {
    const source = new FakeTicketSource([ticket('t-1', { state: 'Shipped' })], {
      doneState: 'Shipped',
    })

    expect((await source.dependencyStates(['t-1']))[0]?.resolved).toBe(true)
    expect(source.dependencyQueries).toEqual([['t-1']])
    expect(await source.claim('t-1')).toBe(false)
    expect((await source.get('t-1'))?.state).toBe('Shipped')
  })

  test('created tickets land in Triage by default (§12: humans groom to Ready)', async () => {
    const source = new FakeTicketSource()
    const created = await source.create({ title: 'A', body: 'b' })

    expect(created.state).toBe('Triage')
    expect((await source.listReady({ state: 'Ready' })).tickets).toHaveLength(0)
  })

  test('get returns a copy — mutating the result does not corrupt the source', async () => {
    const source = new FakeTicketSource([ticket('t-1', { labels: ['a'] })])

    const got = await source.get('t-1')
    got?.labels.push('b')

    expect((await source.get('t-1'))?.labels).toEqual(['a'])
  })

  test('get returns null for unknown ids', async () => {
    const source = new FakeTicketSource()
    expect(await source.get('nope')).toBeNull()
  })
})

test('fake completion follows a custom lifecycle after transitions', async () => {
  const source = new FakeTicketSource([ticket('custom', { state: 'Ready' })], {
    doneState: 'Shipped',
  })
  expect((await source.get('custom'))?.resolved).toBe(false)
  await source.transition('custom', 'Shipped')
  expect((await source.get('custom'))?.resolved).toBe(true)
  expect((await source.listReady({ state: 'Shipped' })).tickets[0]?.resolved).toBe(true)
  await source.transition('custom', 'Ready')
  expect((await source.get('custom'))?.resolved).toBe(false)
})
