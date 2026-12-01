import { describe, expect, test } from 'bun:test'
import { parseConfig } from '../../config/load'
import { KERNEL, humanActor } from '../../events/envelope'
import {
  BUILD_EFFECTIVE_CONFIG_ARTIFACT,
  effectiveBuildConfigContent,
} from '../../processes/build-execution-state'
import { reduceBuild } from '../../kernel/reducer'
import { steppingClock } from '../../testing/fixed'
import { MemoryBuildStore } from '../../store/memory'
import type { BuildRecord } from '../../store/types'
import { DashboardBuildPollCache, hasActiveBuilds, type DashboardBuildReader } from './poll'
import { projectBuild } from './model'

const REPO = '/repos/dashboard-cache'
const CONFIG = parseConfig(`
[tickets]
source = "file"
readyState = "ready"
`)

class CountingReader implements DashboardBuildReader {
  listCalls = 0
  eventCalls: Array<{ slug: string; since: number }> = []
  hidden = new Set<string>()
  failNextFor: string | undefined
  activeLists = 0
  maxActiveLists = 0

  constructor(private readonly store: MemoryBuildStore) {}

  async listBuildsForRepo(repo: string): Promise<BuildRecord[]> {
    this.listCalls += 1
    this.activeLists += 1
    this.maxActiveLists = Math.max(this.maxActiveLists, this.activeLists)
    try {
      // Make concurrent callers overlap here if the cache does not serialize
      // refreshes itself.
      await Promise.resolve()
      return (await this.store.listBuildsForRepo(repo)).filter(
        (record) => !this.hidden.has(record.slug),
      )
    } finally {
      this.activeLists -= 1
    }
  }

  async getEvents(slug: string, sinceSeq = 0): ReturnType<MemoryBuildStore['getEvents']> {
    this.eventCalls.push({ slug, since: sinceSeq })
    if (this.failNextFor === slug) {
      this.failNextFor = undefined
      throw new Error(`scripted read failure for ${slug}`)
    }
    return this.store.getEvents(slug, sinceSeq)
  }

  async getArtifact(slug: string, kind: string) {
    return this.store.getArtifact(slug, kind)
  }

  resetCalls(): void {
    this.listCalls = 0
    this.eventCalls = []
    this.maxActiveLists = 0
  }
}

async function addRunning(store: MemoryBuildStore, slug: string): Promise<void> {
  await store.createBuild({ slug, repo: REPO })
  await store.append(slug, {
    actor: KERNEL,
    type: 'runner.attached',
    payload: { instance: `runner-${slug}`, host: 'test' },
  })
}

async function addTerminal(
  store: MemoryBuildStore,
  slug: string,
  terminal: 'done' | 'aborted',
): Promise<void> {
  await addRunning(store, slug)
  if (terminal === 'done') {
    await store.append(slug, {
      actor: { kind: 'dispatcher' },
      type: 'build.completed',
      payload: { outcome: 'merged' },
    })
  } else {
    await store.append(slug, {
      actor: KERNEL,
      type: 'build.aborted',
      payload: {},
    })
    await store.append(slug, {
      actor: { kind: 'dispatcher' },
      type: 'build.completed',
      payload: { outcome: 'abandoned' },
    })
  }
}

function row(snapshot: Awaited<ReturnType<DashboardBuildPollCache['refresh']>>, slug: string) {
  return snapshot.builds.find((build) => build.slug === slug)
}

describe('DashboardBuildPollCache', () => {
  test('the incremental reduction equals reducing the whole log after every refresh', async () => {
    const store = new MemoryBuildStore({ clock: steppingClock() })
    await addRunning(store, 'inc')
    const cache = new DashboardBuildPollCache(new CountingReader(store), REPO, CONFIG)
    const batches: Array<Parameters<MemoryBuildStore['append']>[1][]> = [
      [],
      [{ actor: KERNEL, type: 'plan.started', payload: { round: 1 } }],
      [],
      [
        {
          actor: { kind: 'agent', role: 'plan', session: 's_plan' },
          type: 'plan.completed',
          payload: { round: 1, artifact: { kind: 'plan', rev: 0 } },
        },
        { actor: KERNEL, type: 'plan-review.started', payload: { round: 1 } },
        { actor: humanActor('aron'), type: 'build.pause-requested', payload: {} },
      ],
      [{ actor: KERNEL, type: 'build.paused', payload: {} }],
      [],
    ]
    for (const batch of batches) {
      for (const write of batch) await store.append('inc', write)
      const snapshot = await cache.refresh()
      expect(snapshot.states.get('inc')).toEqual(reduceBuild(await store.getEvents('inc')))
    }
  })

  test('reuses the row when heartbeat and lease advance without an event delta', async () => {
    let now = Date.parse('2026-07-14T21:00:00.000Z')
    const store = new MemoryBuildStore({ clock: () => new Date(now) })
    await addRunning(store, 'silent')
    await store.claimLease('silent', 'runner-silent', 24 * 60 * 60 * 1000)
    const reader = new CountingReader(store)
    const cache = new DashboardBuildPollCache(reader, REPO, CONFIG)
    const first = await cache.refresh()
    const firstRow = row(first, 'silent')!
    const firstRecord = (await store.listBuilds()).find((record) => record.slug === 'silent')!

    now += 15 * 60 * 60 * 1000
    await store.heartbeat('silent', 'runner-silent')
    const renewedRecord = (await store.listBuilds()).find((record) => record.slug === 'silent')!
    expect(renewedRecord.heartbeatAt).not.toBe(firstRecord.heartbeatAt)
    expect(renewedRecord.lease?.expiresAt).not.toBe(firstRecord.lease?.expiresAt)

    reader.resetCalls()
    const second = await cache.refresh()
    const secondRow = row(second, 'silent')!

    expect(reader.eventCalls).toEqual([{ slug: 'silent', since: 1 }])
    expect(secondRow).toBe(firstRow)
    expect(secondRow).toEqual(firstRow)
    expect((await store.getEvents('silent')).map((event) => event.seq)).toEqual([1])
  })

  test('decorates a row with the pinned pipeline source and effective-config revision', async () => {
    const store = new MemoryBuildStore({ clock: () => new Date('2026-07-14T21:00:00.000Z') })
    await addRunning(store, 'pinned')
    await store.putArtifact('pinned', {
      kind: BUILD_EFFECTIVE_CONFIG_ARTIFACT,
      content: '{}',
      metadata: {
        revision: 2,
        pipelineSource: { ref: 'base', commit: 'deadbeefdeadbeefdeadbeefdeadbeefdeadbeef' },
      },
    })
    const cache = new DashboardBuildPollCache(new CountingReader(store), REPO, CONFIG)
    const snapshot = await cache.refresh()
    const pinned = row(snapshot, 'pinned')!
    expect(pinned.pipelineSource).toEqual({
      ref: 'base',
      commit: 'deadbeefdeadbeefdeadbeefdeadbeefdeadbeef',
    })
    expect(pinned.effectiveConfigRev).toBe(2)
  })

  test('projects a pinned build from its artifact pipeline, not the live snapshot', async () => {
    // The artifact pins a verify universe the live dispatcher snapshot (the
    // base branch) does not carry — the AUT-366 divergence. The row's steps
    // must come from the pinned pipeline; deployment-owned sections (policy)
    // still come from the live snapshot.
    const store = new MemoryBuildStore()
    await addRunning(store, 'pinned')
    await addRunning(store, 'fresh')
    const pinnedConfig = parseConfig(`
[tickets]
source = "file"
readyState = "ready"

[commands]
postgres = "pg-ready"

[verify]
steps = ["postgres"]

[verify.postgres]
kind = "check"
command = "postgres"

[policy]
stallRounds = 9
`)
    await store.putArtifact('pinned', {
      kind: BUILD_EFFECTIVE_CONFIG_ARTIFACT,
      content: effectiveBuildConfigContent(pinnedConfig),
      metadata: {
        revision: 1,
        pipelineSource: { ref: 'branch-head', commit: 'a'.repeat(40) },
      },
    })
    const cache = new DashboardBuildPollCache(new CountingReader(store), REPO, CONFIG)
    const snapshot = await cache.refresh()
    // The pinned build renders its own verify step; the unpinned build — same
    // lifecycle, no artifact — renders the live config's (empty) universe.
    expect(row(snapshot, 'pinned')!.steps.map((step) => step.label)).toContain('verify:postgres')
    expect(row(snapshot, 'fresh')!.steps.map((step) => step.label)).not.toContain('verify:postgres')
  })

  test('a config-only revision reprojects unchanged live streams', async () => {
    const store = new MemoryBuildStore()
    await addRunning(store, 'live')
    const reader = new CountingReader(store)
    const cache = new DashboardBuildPollCache(reader, REPO, CONFIG)
    const first = await cache.refresh(CONFIG, 0)
    const firstRow = row(first, 'live')
    expect(firstRow).toBeDefined()

    reader.resetCalls()
    const changed = parseConfig(`
capacity = 3
[tickets]
source = "file"
readyState = "ready"
`)
    const second = await cache.refresh(changed, 1)
    expect(reader.eventCalls).toEqual([{ slug: 'live', since: 1 }])
    expect(row(second, 'live')).not.toBe(firstRow)
  })

  test('steady-state event reads scale with nonterminal builds, not terminal history', async () => {
    const store = new MemoryBuildStore()
    for (let index = 0; index < 40; index += 1) {
      await addTerminal(
        store,
        `history-${String(index).padStart(2, '0')}`,
        index % 2 === 0 ? 'done' : 'aborted',
      )
    }
    await addRunning(store, 'live-alpha')
    await addRunning(store, 'live-beta')
    await store.append('live-beta', {
      actor: KERNEL,
      type: 'plan.started',
      payload: { round: 1 },
    })

    const records = await store.listBuilds()
    const before = new Map<string, Awaited<ReturnType<typeof store.getEvents>>>()
    for (const record of records) {
      before.set(record.slug, await store.getEvents(record.slug))
    }

    const reader = new CountingReader(store)
    const cache = new DashboardBuildPollCache(reader, REPO, CONFIG)
    const cold = await cache.refresh()
    expect(reader.listCalls).toBe(1)
    expect(reader.eventCalls).toHaveLength(42)
    expect(cold.builds.map((build) => build.slug)).toEqual(['live-alpha', 'live-beta'])

    const alphaRow = row(cold, 'live-alpha')
    const betaRow = row(cold, 'live-beta')
    const alphaState = cold.states.get('live-alpha')
    const betaState = cold.states.get('live-beta')
    reader.resetCalls()

    const steady = await cache.refresh()
    expect(reader.listCalls).toBe(1)
    expect(reader.eventCalls).toEqual([
      { slug: 'live-alpha', since: 1 },
      { slug: 'live-beta', since: 2 },
    ])
    expect(row(steady, 'live-alpha')).toBe(alphaRow)
    expect(row(steady, 'live-beta')).toBe(betaRow)
    expect(steady.states.get('live-alpha')).toBe(alphaState)
    expect(steady.states.get('live-beta')).toBe(betaState)

    // The cache receives only the narrow reader and polling changes no stream.
    for (const record of records) {
      expect(await store.getEvents(record.slug)).toEqual(before.get(record.slug)!)
    }
    await store.close()
  })

  test('reflects deltas, new builds, terminalization, and listing removal on the next refresh', async () => {
    const store = new MemoryBuildStore()
    await addRunning(store, 'alpha')
    await store.append('alpha', {
      actor: KERNEL,
      type: 'plan.started',
      payload: { round: 1 },
    })
    const reader = new CountingReader(store)
    const cache = new DashboardBuildPollCache(reader, REPO, CONFIG)

    const initial = await cache.refresh()
    const initialAlpha = row(initial, 'alpha')
    const initialPlan = initialAlpha?.steps.find((step) => step.label === 'plan')
    expect(initialPlan?.state).toBe('current')
    expect(initialPlan?.timing?.runningSince).toBeDefined()

    await store.append('alpha', {
      actor: KERNEL,
      type: 'escalation.raised',
      payload: {
        id: 'esc-cache',
        phase: 'plan',
        round: 1,
        source: 'policy',
        policyCause: 'phase-attempt-limit',
        question: 'Which cached behavior should be used?',
      },
    })
    reader.resetCalls()
    const blocked = await cache.refresh()
    const blockedAlpha = row(blocked, 'alpha')
    expect(reader.eventCalls).toEqual([{ slug: 'alpha', since: 2 }])
    expect(blockedAlpha).not.toBe(initialAlpha)
    expect(blockedAlpha?.status).toBe('blocked')
    expect(blockedAlpha?.blockers).toEqual(['Which cached behavior should be used?'])
    expect(
      blockedAlpha?.steps.find((step) => step.label === 'plan')?.timing?.runningSince,
    ).toBeUndefined()

    await addRunning(store, 'beta')
    reader.resetCalls()
    const discovered = await cache.refresh()
    expect(discovered.builds.map((build) => build.slug)).toEqual(['alpha', 'beta'])
    expect(reader.eventCalls).toEqual([
      { slug: 'alpha', since: 3 },
      { slug: 'beta', since: 0 },
    ])

    await store.append('alpha', {
      actor: humanActor('op'),
      type: 'escalation.answered',
      payload: { id: 'esc-cache', answer: 'continue', resolution: 'guidance' },
    })
    await store.append('alpha', {
      actor: { kind: 'dispatcher' },
      type: 'build.completed',
      payload: { outcome: 'merged' },
    })
    reader.resetCalls()
    const terminal = await cache.refresh()
    expect(terminal.builds.map((build) => build.slug)).toEqual(['beta'])
    expect(terminal.states.has('alpha')).toBe(false)
    expect(reader.eventCalls).toEqual([
      { slug: 'alpha', since: 3 },
      { slug: 'beta', since: 1 },
    ])

    reader.resetCalls()
    await cache.refresh()
    expect(reader.eventCalls).toEqual([{ slug: 'beta', since: 1 }])

    reader.hidden.add('beta')
    reader.resetCalls()
    const pruned = await cache.refresh()
    expect(pruned.builds).toEqual([])
    expect(pruned.states.size).toBe(0)
    expect(reader.eventCalls).toEqual([])
    await store.close()
  })

  test('retains abort request, acknowledgement, and cleanup checkpoints until completion', async () => {
    const store = new MemoryBuildStore()
    await addRunning(store, 'aborting')
    const reader = new CountingReader(store)
    const cache = new DashboardBuildPollCache(reader, REPO, CONFIG)
    await cache.refresh()

    await store.append('aborting', {
      actor: { kind: 'human', user: 'cli-operator' },
      type: 'build.abort-requested',
      payload: {},
    })
    let snapshot = await cache.refresh()
    expect(row(snapshot, 'aborting')?.status).toBe('aborting')
    expect(snapshot.states.get('aborting')?.status).toBe('running')

    await store.append('aborting', { actor: KERNEL, type: 'build.aborted', payload: {} })
    snapshot = await cache.refresh()
    expect(row(snapshot, 'aborting')?.status).toBe('cleaning')
    expect(snapshot.states.get('aborting')?.status).toBe('aborted')

    // A directly appended post-terminal command remains an accepted audit fact,
    // but cannot make the incremental projection active or acknowledgement-bound.
    await store.append('aborting', {
      actor: { kind: 'human', user: 'racing-operator' },
      type: 'build.abort-requested',
      payload: {},
    })
    snapshot = await cache.refresh()
    expect(snapshot.states.get('aborting')?.status).toBe('aborted')
    expect(
      snapshot.states
        .get('aborting')
        ?.pendingCommands.some((command) => command.command === 'abort'),
    ).toBe(true)
    expect(row(snapshot, 'aborting')?.status).toBe('cleaning')
    expect(row(snapshot, 'aborting')?.abortProgress).not.toContain('waiting')
    expect(
      [...snapshot.states.values()].filter(
        (state) => state.status !== 'done' && state.status !== 'aborted',
      ),
    ).toEqual([])

    await store.append('aborting', {
      actor: { kind: 'dispatcher' },
      type: 'abort.remote-branch-deleted',
      payload: { branch: 'ab/aborting' },
    })
    reader.resetCalls()
    snapshot = await cache.refresh()
    expect(reader.eventCalls).toEqual([{ slug: 'aborting', since: 4 }])
    expect(row(snapshot, 'aborting')?.status).toBe('cleaning')

    await store.append('aborting', {
      actor: { kind: 'dispatcher' },
      type: 'build.completed',
      payload: { outcome: 'abandoned' },
    })
    snapshot = await cache.refresh()
    expect(snapshot.builds).toEqual([])
    expect(snapshot.states.size).toBe(0)

    reader.resetCalls()
    await cache.refresh()
    expect(reader.eventCalls).toEqual([])
    await store.close()
  })

  test('failed and overlapping refreshes cannot partially advance or regress the cache', async () => {
    const store = new MemoryBuildStore()
    await addRunning(store, 'alpha')
    await addRunning(store, 'beta')
    const reader = new CountingReader(store)
    const cache = new DashboardBuildPollCache(reader, REPO, CONFIG)
    const cold = await cache.refresh()

    await store.append('alpha', {
      actor: KERNEL,
      type: 'plan.started',
      payload: { round: 1 },
    })
    await store.append('beta', {
      actor: KERNEL,
      type: 'plan.started',
      payload: { round: 1 },
    })
    reader.failNextFor = 'beta'
    reader.resetCalls()
    await expect(cache.refresh()).rejects.toThrow('scripted read failure for beta')
    expect(reader.eventCalls).toEqual([
      { slug: 'alpha', since: 1 },
      { slug: 'beta', since: 1 },
    ])

    // Alpha's successful read from the failed transaction was not committed;
    // both streams retry from their prior lastSeq.
    reader.resetCalls()
    const recovered = await cache.refresh()
    expect(recovered.revision).toBe(cold.revision + 1)
    expect(reader.eventCalls).toEqual([
      { slug: 'alpha', since: 1 },
      { slug: 'beta', since: 1 },
    ])
    expect(
      recovered.builds.every(
        (build) => build.steps.find((step) => step.label === 'plan')?.state === 'current',
      ),
    ).toBe(true)

    reader.resetCalls()
    const [older, newer] = await Promise.all([cache.refresh(), cache.refresh()])
    expect(reader.maxActiveLists).toBe(1)
    expect(newer.revision).toBe(older.revision + 1)
    expect(cache.isCurrent(older)).toBe(false)
    expect(cache.isCurrent(newer)).toBe(true)
    await store.close()
  })
})

test('a canonical ticket identity change refreshes a cached row without changing its event stream', async () => {
  const store = new MemoryBuildStore()
  await addRunning(store, 'aliased')
  let id = 'ticket-legacy'
  const reader = new CountingReader(store)
  const list = reader.listBuildsForRepo.bind(reader)
  reader.listBuildsForRepo = async (repo) =>
    (await list(repo)).map((record) => ({ ...record, ticket: { source: 'hosted', id } }))
  const cache = new DashboardBuildPollCache(reader, REPO, CONFIG)
  expect(row(await cache.refresh(), 'aliased')?.ticketId).toBe('ticket-legacy')
  const events = await store.getEvents('aliased')
  id = 'ENG-1'
  expect(row(await cache.refresh(), 'aliased')?.ticketId).toBe('ENG-1')
  expect(await store.getEvents('aliased')).toEqual(events)
})

test('full enrichment refresh sees standalone artifacts at an unchanged repository position', async () => {
  const store = new MemoryBuildStore()
  await addRunning(store, 'metadata')
  const cache = new DashboardBuildPollCache(new CountingReader(store), REPO, CONFIG)
  const first = await cache.refresh()
  const position = await store.getRepoChangePosition(REPO)
  expect(row(first, 'metadata')?.effectiveConfigRev).toBeUndefined()
  await store.putArtifact('metadata', {
    kind: BUILD_EFFECTIVE_CONFIG_ARTIFACT,
    content: effectiveBuildConfigContent(CONFIG),
    metadata: { revision: 42 },
  })
  expect(await store.getRepoChangePosition(REPO)).toBe(position)
  expect(row(await cache.refresh(), 'metadata')?.effectiveConfigRev).toBeUndefined()
  expect(row(await cache.refresh(CONFIG, 0, true), 'metadata')?.effectiveConfigRev).toBe(42)
})

test('integration split follows child transitions with no parent delta and immutable snapshots', async () => {
  const store = new MemoryBuildStore({ clock: steppingClock() })
  const ticket = { source: 'file', id: 'NODE' }
  await store.createBuild({
    slug: 'node',
    repo: REPO,
    ticket,
    created: {
      actor: { kind: 'dispatcher' },
      type: 'build.created',
      payload: { repo: REPO, ticket, kind: 'node', baseBranch: 'main' },
    },
  })
  await store.append('node', {
    actor: { kind: 'dispatcher' },
    type: 'integration.observed',
    payload: { openChildren: ['CHILD'], contributions: ['landed'], diagnostics: [] },
  })
  await store.createBuild({
    slug: 'child',
    repo: REPO,
    ticket: { source: 'file', id: 'CHILD' },
    created: {
      actor: { kind: 'dispatcher' },
      type: 'build.created',
      payload: {
        repo: REPO,
        ticket: { source: 'file', id: 'CHILD' },
        kind: 'work',
        baseBranch: 'ab-node/node',
        target: { ticket, build: 'node' },
      },
    },
  })
  const reader = new CountingReader(store)
  const cache = new DashboardBuildPollCache(reader, REPO, CONFIG)
  const initial = await cache.refresh()
  const counts = (snapshot: typeof initial) =>
    snapshot.builds.find((b) => b.slug === 'node')!.integrationRow!.children
  expect(counts(initial)).toMatchObject({ known: true, building: 0, queued: 1 })
  const parentSeq = initial.states.get('node')!.lastSeq
  await store.append('child', {
    actor: KERNEL,
    type: 'runner.attached',
    payload: { instance: 'test', host: 'test' },
  })
  reader.resetCalls()
  const running = await cache.refresh()
  expect(counts(running)).toMatchObject({ building: 1, queued: 0 })
  expect(counts(initial)).toMatchObject({ building: 0, queued: 1 })
  expect(reader.eventCalls.find((c) => c.slug === 'node')!.since).toBe(parentSeq)
  reader.hidden.add('child')
  expect(counts(await cache.refresh())).toMatchObject({ building: 0, queued: 1 })
  reader.hidden.clear()
  await store.append('child', {
    actor: { kind: 'dispatcher' },
    type: 'build.completed',
    payload: { outcome: 'merged' },
  })
  expect(counts(await cache.refresh())).toMatchObject({ building: 0, queued: 1 })
  reader.resetCalls()
  await cache.refresh()
  expect(reader.eventCalls.some((c) => c.slug === 'child')).toBe(false)
  const reconfigured = structuredClone(CONFIG)
  reconfigured.landing = [{ from: 'node', into: 'root', mode: 'auto' }]
  const refreshed = await cache.refresh(reconfigured, 1)
  expect(refreshed.builds.find((b) => b.slug === 'node')!.integrationRow!.steps[4]!.qualifier).toBe(
    'auto',
  )
})

test('completed contribution metadata refreshes without rereading terminal history', async () => {
  const store = new MemoryBuildStore()
  const ticket = { source: 'file', id: 'NODE' }
  await store.createBuild({
    slug: 'node',
    repo: REPO,
    ticket,
    created: {
      actor: { kind: 'dispatcher' },
      type: 'build.created',
      payload: { repo: REPO, ticket, kind: 'node', baseBranch: 'main' },
    },
  })
  await store.append('node', {
    actor: { kind: 'dispatcher' },
    type: 'integration.observed',
    payload: { openChildren: [], contributions: ['landed'], diagnostics: [] },
  })
  await addTerminal(store, 'landed', 'done')
  const reader = new CountingReader(store)
  const list = reader.listBuildsForRepo.bind(reader)
  let title = 'Original title'
  reader.listBuildsForRepo = async (repo) =>
    (await list(repo)).map((record) =>
      record.slug === 'landed'
        ? { ...record, ticket: { source: 'file', id: 'LANDED', title } }
        : record,
    )
  const cache = new DashboardBuildPollCache(reader, REPO, CONFIG)
  const initial = await cache.refresh()
  const child = (snapshot: typeof initial) => snapshot.builds[0]!.integrationDetail!.children[0]!
  expect(child(initial).title).toBe('Original title')
  title = 'Current title'
  reader.resetCalls()
  const refreshed = await cache.refresh()
  expect(child(refreshed)).toMatchObject({ id: 'LANDED', title: 'Current title', state: 'merged' })
  expect(child(initial).title).toBe('Original title')
  expect(reader.eventCalls.some((call) => call.slug === 'landed')).toBe(false)
})

test('persisted dashboard facts render large builds without raw history on cold or later polls', async () => {
  const store = new MemoryBuildStore({ clock: steppingClock() })
  await addRunning(store, 'large')
  for (let i = 0; i < 300; i++) {
    await store.append('large', {
      actor: KERNEL,
      type: 'runner.attached',
      payload: { instance: `runner-${i}`, host: 'test' },
    })
  }
  let reads = 0
  const reader: DashboardBuildReader = {
    listBuildsForRepo: store.listBuildsForRepo.bind(store),
    getReducerValue: (...args) => {
      reads++
      return store.getReducerValue(...args)
    },
    getEvents: async () => {
      throw new Error('dashboard must not request raw history')
    },
  }
  const cache = new DashboardBuildPollCache(reader, REPO, CONFIG)
  const first = await cache.refresh()
  expect(first.states.get('large')).toEqual(reduceBuild(await store.getEvents('large')))
  expect(row(first, 'large')).toEqual(
    projectBuild(
      (await store.listBuildsForRepo(REPO))[0]!,
      reduceBuild(await store.getEvents('large')),
      CONFIG,
      await store.getEvents('large'),
    ) ?? undefined,
  )
  expect((await cache.refresh()).builds).toEqual(first.builds)
  await store.append('large', {
    actor: { kind: 'dispatcher' },
    type: 'build.completed',
    payload: { outcome: 'merged' },
  })
  expect((await cache.refresh()).builds).toEqual([])
  await cache.refresh()
  expect(reads).toBe(3)
})

describe('DashboardBuildPollCache bounded path', () => {
  /** A full store whose history reads fail the test, with per-method counts. */
  function boundedReader(store: MemoryBuildStore, reset: { now: boolean }) {
    const calls: Record<string, number> = {}
    const reader = new Proxy(store, {
      get(target, key) {
        const value = Reflect.get(target, key, target)
        if (typeof value !== 'function') return value
        return (...args: unknown[]) => {
          const name = String(key)
          if (name === 'listBuildsForRepo' || name === 'getEvents')
            throw new Error(`bounded dashboard must not call ${name}`)
          calls[name] = (calls[name] ?? 0) + 1
          if (name === 'listBuildsChangedSince' && reset.now) {
            reset.now = false
            return Promise.resolve({ position: '0', builds: [] })
          }
          return Reflect.apply(value, target, args)
        }
      },
    })
    return { reader, calls }
  }
  const raise = (store: MemoryBuildStore, slug: string, id: string) =>
    store.append(slug, {
      actor: KERNEL,
      type: 'escalation.raised',
      payload: { id, phase: 'verify:integration', source: 'agent', question: `audit ${slug}` },
    })
  const answer = (store: MemoryBuildStore, slug: string, id: string) =>
    store.append(slug, {
      actor: humanActor('op'),
      type: 'escalation.answered',
      payload: { id, answer: 'ack', resolution: 'retry' },
    })
  const complete = (store: MemoryBuildStore, slug: string) =>
    store.append(slug, {
      actor: { kind: 'dispatcher' },
      type: 'build.completed',
      payload: { outcome: 'merged' },
    })
  const slugs = (snapshot: Awaited<ReturnType<DashboardBuildPollCache['refresh']>>) =>
    snapshot.builds.map((build) => build.slug)

  test('shows done builds with open escalations until acknowledged, from the feed alone', async () => {
    // One timestamp for every write: visibility never compares times.
    const at = new Date('2026-11-30T00:00:00.000Z')
    const store = new MemoryBuildStore({ clock: () => at })
    await addRunning(store, 'live')
    await store.createBuild({ slug: 'cleanup', repo: REPO })
    await store.append('cleanup', { actor: KERNEL, type: 'build.aborted', payload: {} })
    await addTerminal(store, 'plain', 'done')
    await addTerminal(store, 'acked', 'done')
    await raise(store, 'acked', 'a1')
    await answer(store, 'acked', 'a1')
    await addTerminal(store, 'escalated', 'done')
    await raise(store, 'escalated', 'e1')
    const reset = { now: false }
    const { reader, calls } = boundedReader(store, reset)
    const cache = new DashboardBuildPollCache(reader, REPO, CONFIG)

    const cold = await cache.refresh()
    expect(slugs(cold)).toEqual(['cleanup', 'escalated', 'live'])
    expect(row(cold, 'escalated')).toMatchObject({
      status: 'blocked',
      blockers: ['audit escalated'],
    })
    expect(cold.capacityBuilds?.map((build) => build.record.slug).sort()).toEqual([
      'cleanup',
      'live',
    ])

    // Idle: the feed only.
    for (const name of Object.keys(calls)) delete calls[name]
    await cache.refresh()
    expect(calls).toEqual({ listBuildsChangedSince: 1 })

    // A build completed while visible leaves; a post-completion raise at the
    // same timestamp brings it back; an acknowledgement removes it.
    await complete(store, 'live')
    expect(slugs(await cache.refresh())).toEqual(['cleanup', 'escalated'])
    await raise(store, 'live', 'l1')
    expect(slugs(await cache.refresh())).toEqual(['cleanup', 'escalated', 'live'])
    await answer(store, 'live', 'l1')
    await answer(store, 'escalated', 'e1')
    await store.append('cleanup', {
      actor: { kind: 'dispatcher' },
      type: 'build.completed',
      payload: { outcome: 'abandoned' },
    })
    const settled = await cache.refresh()
    expect(slugs(settled)).toEqual([])
    expect(hasActiveBuilds(settled)).toBe(false)

    // A reset feed cold-starts from the open builds and the rollup again.
    await raise(store, 'plain', 'p1')
    reset.now = true
    await cache.refresh()
    const restarted = await cache.refresh()
    expect(slugs(restarted)).toEqual(['plain'])
    expect(restarted.capacityBuilds).toEqual([])
    expect(hasActiveBuilds(restarted)).toBe(false)
  })
})
