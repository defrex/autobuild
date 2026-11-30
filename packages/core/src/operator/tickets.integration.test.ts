import { describe, expect, test } from 'bun:test'
import { parseConfig } from '../config/load'
import { DISPATCHER } from '../events/envelope'
import { FakeTicketSource } from '../ports/tickets/fake'
import { MemoryBuildStore } from '../store/memory'
import {
  getOperatorTicket,
  listOperatorTickets,
  mutateOperatorTicket,
  searchOperatorTickets,
} from './tickets'

const repo = 'acme/widgets'
const clock = () => new Date('2026-09-02T00:00:00Z')
const config = parseConfig(`
[tickets]
source = "hosted"
teamKey = "AUT"
triageState = "Backlog"
readyState = "Todo"
readyLabels = ["autobuild"]
[verify]
steps = []
[finalize]
steps = []
`)

async function configuredStore(effective = config) {
  const store = new MemoryBuildStore({ clock })
  await store.ensureRepo(repo)
  const { verify, finalize, ...root } = effective
  const artifact = await store.putRepoArtifact(repo, {
    kind: 'dispatcher-effective-config',
    content: JSON.stringify({
      ...root,
      verify: { steps: verify.steps, ...verify.stepConfigs },
      finalize: { steps: finalize.steps, ...finalize.stepConfigs },
    }),
  })
  await store.appendRepo(repo, {
    actor: DISPATCHER,
    type: 'dispatcher.run-started',
    payload: {
      run: 'run-1',
      pid: 1,
      effectiveConfig: { kind: artifact.kind, rev: artifact.revision },
      roleWarnings: [],
    },
  })
  return store
}

const seed = {
  revision: 'fixture',
  ref: { source: 'fake', id: 'AUT-1', title: 'Ticket' },
  title: 'Ticket',
  body: 'body\r\nwithout-final-newline',
  comments: [{ body: '  note\r\n☃\n', createdAt: '2026-01-01T00:00:00.000Z', author: 'Ada' }],
  state: 'Backlog',
  resolved: false,
  labels: ['autobuild'],
  blockedBy: ['AUT-2', 'AUT-404'],
}
const blocker = {
  revision: 'fixture',
  ref: { source: 'fake', id: 'AUT-2', title: 'Done' },
  title: 'Done',
  body: 'done',
  state: 'Done',
  resolved: true,
  labels: [],
}

function backend(source: FakeTicketSource) {
  return {
    sourceFor: async () => source,
    statesFor: async () => ['Backlog', 'Todo', 'In Progress', 'Done'],
  }
}

describe('operator ticket projections', () => {
  test('uses configured triage by default and exact explicit filters', async () => {
    const store = await configuredStore()
    const source = new FakeTicketSource([seed, blocker], { doneState: 'Done' })
    const backlog = await listOperatorTickets({ store, repo, backend: backend(source) })
    expect(backlog.criteria).toEqual({ state: 'Backlog' })
    expect(backlog.triageState).toBe('Backlog')
    expect(backlog.readyState).toBe('Todo')
    expect(backlog.tickets.map((ticket) => ticket.ref.id)).toEqual(['AUT-1'])
    expect(backlog.states).toEqual(['Backlog', 'Todo', 'In Progress', 'Done'])
    const labelled = await listOperatorTickets({
      store,
      repo,
      backend: backend(source),
      labels: ['autobuild'],
    })
    expect(labelled.criteria).toEqual({ state: 'Backlog', labels: ['autobuild'] })
    const done = await listOperatorTickets({ store, repo, backend: backend(source), state: 'Done' })
    expect(done.criteria).toEqual({ state: 'Done' })
  })

  test('projects blockers and prefers an active matching repository build', async () => {
    const store = await configuredStore()
    await store.createBuild({ slug: 'old', repo, ticket: { source: 'fake', id: 'AUT-1' } })
    await store.append('old', {
      actor: DISPATCHER,
      type: 'build.completed',
      payload: { outcome: 'merged' },
    })
    await store.createBuild({ slug: 'active', repo, ticket: { source: 'fake', id: 'AUT-1' } })
    const detail = await getOperatorTicket({
      store,
      repo,
      backend: backend(new FakeTicketSource([seed, blocker], { doneState: 'Done' })),
      id: 'AUT-1',
    })
    expect(detail.blockers).toEqual([
      { id: 'AUT-2', exists: true, resolved: true, state: 'Done', blockedBy: [] },
      { id: 'AUT-404', exists: false, resolved: false, blockedBy: [] },
    ])
    expect(detail.build?.slug).toBe('active')
  })

  test('round-trips exact update bodies and refuses invented states verbatim', async () => {
    const store = await configuredStore()
    const source = new FakeTicketSource([seed, blocker], { doneState: 'Done' })
    const body = 'changed\r\ntrailing  \nno-final-newline'
    const updated = await mutateOperatorTicket({
      store,
      repo,
      backend: backend(source),
      operation: { kind: 'update', id: 'AUT-1', patch: { body } },
    })
    expect(updated.ticket.body).toBe(body)
    source.transition = async () => {
      throw new Error('provider says transition is forbidden')
    }
    await expect(
      mutateOperatorTicket({
        store,
        repo,
        backend: backend(source),
        operation: { kind: 'move', id: 'AUT-1', state: 'Invented' },
      }),
    ).rejects.toThrow('provider says transition is forbidden')
  })
})

test('canonical ticket detail finds historical build aliases and keeps sources separate', async () => {
  const store = await configuredStore()
  const source = new FakeTicketSource([seed])
  Object.defineProperty(source, 'name', { value: 'hosted' })
  const get = source.get.bind(source)
  source.get = async (id) => {
    const ticket = await get(
      id === 'ticket-11111111-1111-1111-1111-111111111111' || id === 'aut-1' ? 'AUT-1' : id,
    )
    return ticket ? { ...ticket, ref: { ...ticket.ref, source: 'hosted' } } : null
  }
  await store.createBuild({
    slug: 'legacy',
    repo,
    ticket: { source: 'hosted', id: 'ticket-11111111-1111-1111-1111-111111111111' },
  })
  await store.createBuild({
    slug: 'foreign-source',
    repo,
    ticket: { source: 'linear', id: 'AUT-1' },
  })
  for (const id of ['AUT-1', 'aut-1', 'ticket-11111111-1111-1111-1111-111111111111']) {
    const detail = await getOperatorTicket({ store, repo, backend: backend(source), id })
    expect(detail.ticket.ref.id).toBe('AUT-1')
    expect(detail.build?.slug).toBe('legacy')
  }
})

for (const provider of ['linear', 'file', 'hosted', 'database']) {
  test(`${provider} exact build association never looks up unrelated historical tickets`, async () => {
    const store = await configuredStore()
    const source = new FakeTicketSource([
      { ...seed, ref: { ...seed.ref, source: provider }, blockedBy: [] },
    ])
    Object.defineProperty(source, 'name', { value: provider })
    const get = source.get.bind(source)
    const gets: string[] = []
    source.get = async (id) => {
      gets.push(id)
      if (id !== 'AUT-1') throw new Error('historical provider unavailable')
      return get(id)
    }
    for (let i = 0; i < 20; i++)
      await store.createBuild({
        slug: `old-${i}`,
        repo,
        ticket: {
          source: provider,
          id: `ticket-00000000-0000-0000-0000-${String(i).padStart(12, '0')}`,
        },
      })
    await store.createBuild({
      slug: 'matching',
      repo,
      ticket: { source: provider === 'database' ? 'hosted' : provider, id: 'AUT-1' },
    })
    expect(
      (await getOperatorTicket({ store, repo, backend: backend(source), id: 'AUT-1' })).build?.slug,
    ).toBe('matching')
    expect(
      (
        await mutateOperatorTicket({
          store,
          repo,
          backend: backend(source),
          operation: { kind: 'update', id: 'AUT-1', patch: { title: 'Updated' } },
        })
      ).ticket.title,
    ).toBe('Updated')
    expect(gets.every((id) => id === 'AUT-1')).toBe(true)
  })
}

test('hosted alias association failure preserves a completed mutation', async () => {
  const store = await configuredStore()
  const source = new FakeTicketSource([
    { ...seed, ref: { ...seed.ref, source: 'hosted' }, blockedBy: [] },
  ])
  Object.defineProperty(source, 'name', { value: 'hosted' })
  const get = source.get.bind(source)
  const reads: string[] = []
  source.get = async (id) => {
    reads.push(id)
    if (id === 'ticket-22222222-2222-2222-2222-222222222222')
      throw new Error('provider unavailable')
    return get(id)
  }
  await store.createBuild({
    slug: 'old',
    repo,
    ticket: {
      source: 'hosted',
      id: 'ticket-22222222-2222-2222-2222-222222222222',
    },
  })
  const detail = await mutateOperatorTicket({
    store,
    repo,
    backend: backend(source),
    operation: { kind: 'move', id: 'AUT-1', state: 'Todo' },
  })
  expect(detail.ticket.state).toBe('Todo')
  expect(detail.build).toBeNull()
  expect(reads).toContain('ticket-22222222-2222-2222-2222-222222222222')
  expect((await get('AUT-1'))?.state).toBe('Todo')
  expect(source.transitions).toEqual([{ id: 'AUT-1', state: 'Todo' }])
})

test('the service database backend never looks up historical refs for an undispatched ticket', async () => {
  const store = await configuredStore()
  const source = new FakeTicketSource([
    { ...seed, ref: { ...seed.ref, source: 'database' }, blockedBy: [] },
  ])
  Object.defineProperty(source, 'name', { value: 'database' })
  const get = source.get.bind(source)
  const reads: string[] = []
  source.get = async (id) => {
    reads.push(id)
    if (id !== 'AUT-1') throw new Error('unrelated ticket read')
    return get(id)
  }
  for (let i = 0; i < 20; i++)
    await store.createBuild({
      slug: `unrelated-${i}`,
      repo,
      ticket: { source: 'hosted', id: `AUT-${i + 2}` },
    })
  const detail = await getOperatorTicket({ store, repo, backend: backend(source), id: 'AUT-1' })
  expect(detail.build).toBeNull()
  expect(reads).toEqual(['AUT-1'])
})

test('operator detail retains recorded comment bodies and authors', async () => {
  const store = await configuredStore()
  const source = new FakeTicketSource([seed])
  source.get = async () => seed
  const detail = await getOperatorTicket({ store, repo, backend: backend(source), id: seed.ref.id })
  expect(detail.ticket.comments).toEqual(seed.comments)
})

test('operator re-pin opens a configured native file source and snapshots its bytes', async () => {
  const { FileTicketSource } = await import('../ports/tickets/file')
  const { prepareOperatorTicketAssets } = await import('./tickets')
  const { readAssetSnapshot } = await import('../store/ticket-asset-snapshots')
  const { mkdtemp, rm } = await import('node:fs/promises')
  const { tmpdir } = await import('node:os')
  const { join } = await import('node:path')
  const dir = await mkdtemp(join(tmpdir(), 'operator-native-'))
  try {
    const source = new FileTicketSource({ dir })
    const ticket = await source.create({ title: 'Native', body: 'body' })
    await source.assets.putTicketAsset(repo, ticket.ref.id, {
      kind: 'design',
      name: 'reference',
      layout: 'file',
      entries: [{ type: 'file', path: 'image', content: new Uint8Array([0, 255]) }],
    })
    const store = new MemoryBuildStore()
    const fileConfig = parseConfig('[tickets]\nsource = "file"\nreadyState = "ready"\n')
    let opens = 0
    const pins = await prepareOperatorTicketAssets({
      store,
      repo,
      ref: ticket.ref,
      backend: {
        contextFor: async () => ({ repo, tickets: fileConfig.tickets, teamKey: '' }),
        sourceFor: () => {
          opens++
          return source
        },
        statesFor: () => [],
      },
    })
    expect(opens).toBe(1)
    await source.assets.removeTicketAsset(repo, ticket.ref.id, 'design', 'reference')
    expect((await readAssetSnapshot(store, repo, ticket.ref.id, pins[0]!)).entries).toEqual([
      { type: 'file', path: 'image', content: new Uint8Array([0, 255]) },
    ])
  } finally {
    await rm(dir, { recursive: true, force: true })
  }
})

test('operator create and metadata-only patches preserve ticket kind, target and revision guards', async () => {
  const store = await configuredStore()
  const source = new FakeTicketSource()
  const common = { store, repo, backend: backend(source) }
  const node = await mutateOperatorTicket({
    ...common,
    operation: { kind: 'create', ticketKind: 'node', title: 'Node', body: 'spec' },
  })
  const child = await mutateOperatorTicket({
    ...common,
    operation: { kind: 'create', title: 'Child', body: 'spec', target: node.ticket.ref.id },
  })
  expect(node.ticket.kind).toBe('node')
  expect(child.ticket.target).toBe(node.ticket.ref.id)
  const cleared = await mutateOperatorTicket({
    ...common,
    operation: {
      kind: 'update',
      id: child.ticket.ref.id,
      patch: { target: null },
      expectedRevision: child.ticket.revision,
    },
  })
  expect(cleared.ticket.target).toBeUndefined()
  await expect(
    mutateOperatorTicket({
      ...common,
      operation: {
        kind: 'update',
        id: child.ticket.ref.id,
        patch: { kind: 'node' },
        expectedRevision: child.ticket.revision,
      },
    }),
  ).rejects.toThrow('changed')
  const listed = await listOperatorTickets({ ...common, state: 'Triage' })
  expect(listed.tickets.every((ticket) => ticket.kind !== undefined)).toBe(true)
})

test('tree service retains completed source tickets, diagnostics and invalid graph refusal', async () => {
  const { readTicketTree, getOperatorTicketTree } = await import('./tickets')
  const source = new FakeTicketSource()
  const node = await source.create({ title: 'Node', body: 'spec', kind: 'node' })
  const child = await source.create({
    title: 'Child',
    body: 'spec',
    target: node.ref.id,
    priority: 'low',
  })
  await source.transition(child.ref.id, 'Done')
  const listAll = source.listAll.bind(source)
  source.listAll = async () => ({ ...(await listAll()), diagnostics: ['provider diagnostic'] })
  const direct = await readTicketTree(source, config.baseBranch)
  const operator = await getOperatorTicketTree({
    store: await configuredStore(),
    repo,
    backend: backend(source),
  })
  expect(operator).toEqual(direct)
  expect(direct.children[0]!.children[0]!.ticket.state).toBe('Done')
  // Tree output names every level, normal included, at every depth.
  expect(direct.children[0]!.ticket.priority).toBe('normal')
  expect(direct.children[0]!.children[0]!.ticket.priority).toBe('low')
  expect(direct.diagnostics).toEqual(['provider diagnostic'])
  source.listAll = async () => ({ tickets: [{ ...node, target: node.ref.id }], diagnostics: [] })
  await expect(readTicketTree(source, 'main')).rejects.toThrow('cyclic')
})

test('native pages forward criteria and window without a full read or double slicing', async () => {
  const store = await configuredStore()
  const source = new FakeTicketSource([seed])
  const calls: unknown[] = []
  const native = Object.assign(source, {
    async listPage(criteria: unknown, page: unknown) {
      expect(this as unknown).toBe(source)
      calls.push({ criteria, page })
      return { tickets: [seed], diagnostics: ['native diagnostic'], total: 99 }
    },
  })
  const full = source.listReady.bind(source)
  source.listReady = async () => {
    throw new Error('full read')
  }
  const page = { limit: 1, offset: 40, order: 'newest' as const }
  const result = await listOperatorTickets({
    store,
    repo,
    backend: backend(native),
    labels: ['x'],
    page,
  })
  expect(result.tickets.map((t) => t.ref.id)).toEqual([seed.ref.id])
  expect(result.total).toBe(99)
  expect(result.diagnostics).toEqual(['native diagnostic'])
  expect(calls).toEqual([{ criteria: { state: 'Backlog', labels: ['x'] }, page }])
  await expect(listOperatorTickets({ store, repo, backend: backend(native) })).rejects.toThrow(
    'full read',
  )
  native.listPage = async () => {
    throw new Error('native failure')
  }
  await expect(
    listOperatorTickets({ store, repo, backend: backend(native), page: { limit: 0 } }),
  ).rejects.toThrow('native failure')
  source.listReady = full
  expect((await listOperatorTickets({ store, repo, backend: backend(native) })).total).toBe(1)
})

test('fallback pages list in priority order and newest filed first', async () => {
  const store = await configuredStore()
  const queued = (id: string, priority?: 'urgent' | 'high' | 'low') => ({
    ...seed,
    ref: { ...seed.ref, id },
    blockedBy: [],
    ...(priority ? { priority } : {}),
  })
  const source = new FakeTicketSource([
    queued('AUT-1', 'low'),
    queued('AUT-2', 'urgent'),
    queued('AUT-3'),
    queued('AUT-4', 'high'),
  ])
  const ids = async (page?: { limit: number; offset?: number; order?: 'oldest' | 'newest' }) => {
    const result = await listOperatorTickets({
      store,
      repo,
      backend: backend(source),
      ...(page ? { page } : {}),
    })
    return { ids: result.tickets.map((t) => t.ref.id), total: result.total }
  }
  expect(await ids()).toEqual({ ids: ['AUT-2', 'AUT-4', 'AUT-3', 'AUT-1'], total: 4 })
  const named = await listOperatorTickets({ store, repo, backend: backend(source) })
  expect(named.tickets.map((t) => t.priority)).toEqual(['urgent', 'high', 'normal', 'low'])
  expect(await ids({ limit: 2 })).toEqual({ ids: ['AUT-2', 'AUT-4'], total: 4 })
  expect(await ids({ limit: 2, offset: 2 })).toEqual({ ids: ['AUT-3', 'AUT-1'], total: 4 })
  // Newest filed first, not reversed priority order (AUT-1, AUT-3, AUT-4, AUT-2).
  expect(await ids({ limit: 4, order: 'newest' })).toEqual({
    ids: ['AUT-4', 'AUT-3', 'AUT-2', 'AUT-1'],
    total: 4,
  })
  expect(await ids({ limit: 1, offset: 1, order: 'newest' })).toEqual({ ids: ['AUT-3'], total: 4 })
  expect(await ids({ limit: 2, offset: 1, order: 'newest' })).toEqual({
    ids: ['AUT-3', 'AUT-2'],
    total: 4,
  })
  const native = Object.assign(source, {
    async listPage() {
      return { tickets: [queued('AUT-1'), queued('AUT-2', 'urgent')], diagnostics: [], total: 2 }
    },
  })
  const passed = await listOperatorTickets({
    store,
    repo,
    backend: backend(native),
    page: { limit: 2 },
  })
  expect(passed.tickets.map((t) => t.ref.id)).toEqual(['AUT-1', 'AUT-2'])
})

test('operator search and detail name every ticket priority level', async () => {
  const store = await configuredStore()
  const source = new FakeTicketSource()
  for (const priority of ['urgent', 'high', 'low', undefined] as const)
    await source.create({
      title: `needle ${priority ?? 'plain'}`,
      body: 'b',
      ...(priority ? { priority } : {}),
    })
  const page = await searchOperatorTickets({
    store,
    repo,
    backend: backend(source),
    query: 'needle',
  })
  expect(Object.fromEntries(page.tickets.map((hit) => [hit.title, hit.priority]))).toEqual({
    'needle urgent': 'urgent',
    'needle high': 'high',
    'needle low': 'low',
    'needle plain': 'normal',
  })
  const plain = page.tickets.find((hit) => hit.title === 'needle plain')!
  const detail = await getOperatorTicket({ store, repo, backend: backend(source), id: plain.id })
  expect(detail.ticket.priority).toBe('normal')
})

test('operator association request budget stays fixed across canonical history and fresh backends', async () => {
  const { operatorTicketAssociationBudget } = await import('../testing/reduced-read-budget')
  await operatorTicketAssociationBudget()
})

test('optional alias failure retains prior matches after an update', async () => {
  const store = await configuredStore()
  const alias = 'ticket-aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa'
  const unavailable = 'ticket-bbbbbbbb-bbbb-bbbb-bbbb-bbbbbbbbbbbb'
  await store.createBuild({ slug: 'alias', repo, ticket: { source: 'hosted', id: alias } })
  await store.createBuild({ slug: 'failure', repo, ticket: { source: 'hosted', id: unavailable } })
  const records = await store.listBuildsForRepo(repo)
  store.listBuildsForRepo = async () => records.sort((a) => (a.slug === 'alias' ? -1 : 1))
  const source = new FakeTicketSource([{ ...seed, blockedBy: [] }])
  Object.defineProperty(source, 'name', { value: 'hosted' })
  const get = source.get.bind(source)
  const reads: string[] = []
  source.get = async (id) => {
    reads.push(id)
    if (id === unavailable) throw new Error('unavailable')
    return get(id === alias ? 'AUT-1' : id)
  }
  const detail = await mutateOperatorTicket({
    store,
    repo,
    backend: backend(source),
    operation: { kind: 'update', id: 'AUT-1', patch: { title: 'Persisted' } },
  })
  expect(detail.build?.slug).toBe('alias')
  expect((await get('AUT-1'))?.title).toBe('Persisted')
  expect(reads.slice(-2)).toEqual([alias, unavailable])
})

test('a move by role resolves through the repository configuration', async () => {
  const source = new FakeTicketSource([seed, blocker], { doneState: 'Done' })
  const plain = await configuredStore()
  const ready = await mutateOperatorTicket({
    store: plain,
    repo,
    backend: backend(source),
    operation: { kind: 'move', id: 'AUT-1', role: 'ready' },
  })
  expect(ready.ticket.state).toBe('Todo')
  await expect(
    mutateOperatorTicket({
      store: plain,
      repo,
      backend: backend(source),
      operation: { kind: 'move', id: 'AUT-1', role: 'backlog' },
    }),
  ).rejects.toThrow('set [tickets].backlogState')
  expect((await source.get('AUT-1'))?.state).toBe('Todo')

  const roles = await configuredStore({
    ...config,
    tickets: { ...config.tickets, backlogState: 'Icebox', rejectedState: 'Canceled' },
  })
  const iced = await mutateOperatorTicket({
    store: roles,
    repo,
    backend: backend(source),
    operation: { kind: 'move', id: 'AUT-1', role: 'backlog' },
  })
  expect(iced.ticket.state).toBe('Icebox')
  const rejected = await mutateOperatorTicket({
    store: roles,
    repo,
    backend: backend(source),
    operation: { kind: 'move', id: 'AUT-1', role: 'rejected' },
  })
  expect(rejected.ticket.state).toBe('Canceled')
})

describe('operator tickets.create applies [tickets].createLabels', () => {
  const LIFECYCLE = {
    triage: 'triage',
    ready: 'ready',
    doing: 'doing',
    done: 'done',
    create: 'triage',
    proposal: 'triage',
  }

  async function createBoth(
    tickets: ReturnType<typeof parseConfig>['tickets'],
    source: import('../ports/types').TicketSource,
  ) {
    const common = {
      store: new MemoryBuildStore(),
      repo,
      backend: {
        contextFor: async () => ({ repo, tickets, teamKey: tickets.teamKey ?? '' }),
        sourceFor: () => source,
        statesFor: () => [],
      },
    }
    const configured = await mutateOperatorTicket({
      ...common,
      operation: { kind: 'create', title: 'Configured', body: 'spec' },
    })
    const union = await mutateOperatorTicket({
      ...common,
      operation: { kind: 'create', title: 'Union', body: 'spec', labels: ['bug'] },
    })
    return { configured: configured.ticket.ref.id, union: union.ticket.ref.id }
  }

  test('file: configured-only and union, read back from the files', async () => {
    const { FileTicketSource } = await import('../ports/tickets/file')
    const { mkdtemp, rm } = await import('node:fs/promises')
    const { tmpdir } = await import('node:os')
    const { join } = await import('node:path')
    const dir = await mkdtemp(join(tmpdir(), 'operator-create-labels-'))
    try {
      const tickets = parseConfig(
        '[tickets]\nsource = "file"\nreadyState = "ready"\ncreateLabels = ["autobuild"]\n',
      ).tickets
      const ids = await createBoth(tickets, new FileTicketSource({ dir }))
      const reread = new FileTicketSource({ dir })
      expect((await reread.get(ids.configured))?.labels).toEqual(['autobuild'])
      expect((await reread.get(ids.union))?.labels).toEqual(['bug', 'autobuild'])
    } finally {
      await rm(dir, { recursive: true, force: true })
    }
  })

  test('github: configured-only and union, missing labels created on demand', async () => {
    const { FakeGitHubIssues } = await import('../ports/tickets/github-fake')
    const { GitHubTicketSource } = await import('../ports/tickets/github')
    const github = new FakeGitHubIssues()
    const source = new GitHubTicketSource({
      transport: github.transport,
      repository: github.repository,
      lifecycle: LIFECYCLE,
      readyLabels: [],
    })
    const tickets = parseConfig(
      '[tickets]\nsource = "github"\ncreateLabels = ["autobuild"]\n',
    ).tickets
    const ids = await createBoth(tickets, source)
    expect(github.label('autobuild')).toBeDefined()
    expect(github.issue(Number(ids.configured))?.labels).toEqual(['autobuild'])
    expect([...github.issue(Number(ids.union))!.labels].sort()).toEqual(['autobuild', 'bug'])
  })

  test('hosted service context: the published policy carries the creation labels', async () => {
    const { hostedTicketPolicy } = await import('../ports/tickets/remote')
    const policy = hostedTicketPolicy(
      parseConfig('[tickets]\nsource = "hosted"\nteamKey = "AUT"\ncreateLabels = ["autobuild"]\n')
        .tickets,
    )
    // Exactly the context the hosted service builds from a saved policy.
    const source = new FakeTicketSource()
    const ids = await createBoth(policy.tickets, source)
    expect((await source.get(ids.configured))?.labels).toEqual(['autobuild'])
    expect((await source.get(ids.union))?.labels).toEqual(['bug', 'autobuild'])
  })

  test('no configured creation labels leaves operator creates unchanged', async () => {
    const source = new FakeTicketSource()
    const ids = await createBoth(
      parseConfig('[tickets]\nsource = "file"\nreadyState = "ready"\n').tickets,
      source,
    )
    expect((await source.get(ids.configured))?.labels).toEqual([])
    expect((await source.get(ids.union))?.labels).toEqual(['bug'])
  })
})
