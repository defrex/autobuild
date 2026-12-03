import type { BuildStore } from '../store/types'
import { expect, test } from 'bun:test'
import { RepoViewStore } from './repo-view'
import { MemoryBuildStore } from '../store/memory'
import { KERNEL, DISPATCHER, humanActor } from '../events/envelope'
import { reduceBuild } from '../kernel/reducer'
import { nodeLookupReadBudget } from '../testing/reduced-read-budget'

async function setup() {
  const store = new MemoryBuildStore()
  await store.ensureRepo('repo')
  await store.createBuild({ slug: 'build', repo: 'repo' })
  const view = new RepoViewStore(store, { repo: 'repo', resident: true })
  return { store, view }
}

test('current facts use persisted values without hydrating raw windows', async () => {
  const { store, view } = await setup()
  await store.append('build', {
    actor: KERNEL,
    type: 'runner.attached',
    payload: { instance: 'runner', host: 'host' },
  })
  const expected = reduceBuild(await store.getEvents('build'))
  store.getEvents = async () => {
    throw new Error('raw build read')
  }
  store.getRepoEvents = async () => {
    throw new Error('raw journal read')
  }
  store.getRepoStateEvents = async () => {
    throw new Error('raw journal subset')
  }
  await view.refresh()
  expect(await view.buildState('build')).toEqual(expected)
  expect((await view.buildFacts('build')).state).toEqual(expected)
  expect(view.repositoryFacts().settings.intake).toBe(true)
})

test('an own append and a lost conditional append never hide the next delta', async () => {
  const { store, view } = await setup()
  await view.refresh()
  await view.buildFacts('build')
  await view.append('build', { actor: KERNEL, type: 'build.paused', payload: {} })
  expect((await view.buildState('build')).status).toBe('paused')
  await store.append('build', { actor: KERNEL, type: 'build.resumed', payload: {} })
  expect(
    await view.appendIfCurrent('build', 0, { actor: KERNEL, type: 'build.paused', payload: {} }),
  ).toBeNull()
  expect(await view.buildState('build')).toEqual(reduceBuild(await store.getEvents('build')))
})

test('source chains order a concurrent fact read before an append', async () => {
  const { store, view } = await setup()
  let release!: () => void
  let entered!: () => void
  const gate = new Promise<void>((resolve) => {
    release = resolve
  })
  const started = new Promise<void>((resolve) => {
    entered = resolve
  })
  const read = store.getReducerValue.bind(store)
  let hold = true
  store.getReducerValue = async (...args) => {
    const result = await read(...args)
    if (hold && args[0].kind === 'build') {
      hold = false
      entered()
      await gate
    }
    return result
  }
  const before = view.buildState('build')
  await started
  const write = view.append('build', { actor: KERNEL, type: 'build.paused', payload: {} })
  release()
  expect((await before).status).toBe('queued')
  await write
  expect((await view.buildState('build')).status).toBe('paused')
})

test('journal facts follow own writes, foreign writes on refresh, and absent repositories', async () => {
  const store = new MemoryBuildStore()
  const view = new RepoViewStore(store, { repo: 'repo' })
  await view.startJournal()
  expect(view.journalRecorded()).toBe(false)
  expect(await store.getRepo('repo')).toBeNull()
  await view.ensureRepo('repo')
  await view.appendRepo('repo', {
    actor: humanActor('human'),
    type: 'dispatcher.intake-set',
    payload: { enabled: false },
  })
  expect(view.repositoryFacts().settings.intake).toBe(false)
  await store.appendRepo('repo', {
    actor: humanActor('human'),
    type: 'dispatcher.intake-set',
    payload: { enabled: true },
  })
  await view.refreshJournal()
  expect(view.repositoryFacts().settings.intake).toBe(true)
})

test('refreshJournalIfChanged reads only getRepoHighWater when unchanged and refreshes on new repo events', async () => {
  const { store, view } = await setup()
  await view.refreshJournal()
  let highWaterReads = 0
  let getRepoReads = 0
  let reducerReads = 0
  const origHighWater = store.getRepoHighWater.bind(store)
  const origGetRepo = store.getRepo.bind(store)
  const origGetReducerValue = store.getReducerValue.bind(store)
  store.getRepoHighWater = async (repo) => {
    highWaterReads++
    return origHighWater(repo)
  }
  store.getRepo = async (repo) => {
    getRepoReads++
    return origGetRepo(repo)
  }
  store.getReducerValue = async (...args) => {
    reducerReads++
    return origGetReducerValue(...args)
  }

  expect(await view.refreshJournalIfChanged()).toBe(false)
  expect(highWaterReads).toBe(1)
  expect(getRepoReads).toBe(0)
  expect(reducerReads).toBe(0)

  await store.appendRepo('repo', {
    actor: humanActor('ops'),
    type: 'dispatcher.pause-set',
    payload: { enabled: true },
  })
  expect(await view.refreshJournalIfChanged()).toBe(true)
  expect(highWaterReads).toBe(2)
  expect(getRepoReads).toBe(1)
  expect(reducerReads).toBe(1)
  expect(view.repositoryFacts().settings.paused).toBe(true)

  // Calling again without further repo events does only getRepoHighWater.
  expect(await view.refreshJournalIfChanged()).toBe(false)
  expect(highWaterReads).toBe(3)
  expect(getRepoReads).toBe(1)
  expect(reducerReads).toBe(1)
})

test('metadata invalidates on writes and refresh detects foreign completion', async () => {
  const { store, view } = await setup()
  await view.refresh()
  await view.createBuild({ slug: 'new', repo: 'repo' })
  expect((await view.listBuilds()).map((record) => record.slug)).toContain('new')
  await view.append('new', { actor: KERNEL, type: 'build.aborted', payload: {} })
  expect((await view.getRepoBuildDigests('repo')).get('new')?.terminal).toBe('aborted')
  await store.append('build', {
    actor: DISPATCHER,
    type: 'build.completed',
    payload: { outcome: 'merged' },
  })
  await view.refresh()
  expect((await view.getRepoBuildDigests('repo')).get('build')?.terminal).toBe('done')
})

test('the open listing is read once an epoch, then re-reads only changed builds (#1510)', async () => {
  // Each read of the clock is a later instant: creation order is listing order.
  let now = Date.parse('2026-12-01T00:00:00.000Z')
  const store = new MemoryBuildStore({ clock: () => new Date(now++) })
  await store.ensureRepo('repo')
  // Quiet open builds keep a few changed ones cheaper to re-read than the listing.
  const quiet = ['q1', 'q2', 'q3', 'q4']
  for (const slug of [...quiet, 'build', 'other']) await store.createBuild({ slug, repo: 'repo' })
  const view = new RepoViewStore(store, { repo: 'repo', resident: true })
  const calls: string[] = []
  const counted = (key: 'listOpenBuilds' | 'getBuild') => {
    const original = store[key].bind(store) as (arg: string) => Promise<unknown>
    Reflect.set(store, key, async (arg: string) => {
      calls.push(`${key}:${arg}`)
      return original(arg)
    })
  }
  counted('listOpenBuilds')
  counted('getBuild')
  const listed = async () =>
    (await view.listOpenBuilds('repo'))
      .filter(({ record }) => !quiet.includes(record.slug))
      .map(({ record, digest }) =>
        digest.terminal ? `${record.slug}:${digest.terminal}` : record.slug,
      )
  await view.refreshOpen()
  expect(await listed()).toEqual(['build', 'other'])
  expect(calls).toEqual(['listOpenBuilds:repo'])
  // A write through the view re-reads that build alone; a completed build
  // stays listed with its terminal digest until the listing is read again.
  calls.length = 0
  await view.append('build', {
    actor: DISPATCHER,
    type: 'build.completed',
    payload: { outcome: 'merged' },
  })
  await view.createBuild({ slug: 'new', repo: 'repo' })
  expect(await listed()).toEqual(['build:done', 'other', 'new'])
  expect(calls.toSorted()).toEqual(['getBuild:build', 'getBuild:new'])
  // A reopen another writer announced joins it; an unannounced change does not.
  calls.length = 0
  await store.createBuild({ slug: 'foreign', repo: 'repo' })
  await store.createBuild({ slug: 'unseen', repo: 'repo' })
  view.noteChanged(['foreign'])
  expect(await listed()).toEqual(['build:done', 'other', 'new', 'foreign'])
  expect(calls).toEqual(['getBuild:foreign'])
  // A failed re-read keeps the build changed for the next call.
  calls.length = 0
  const getBuild = store.getBuild
  store.getBuild = async () => {
    throw new Error('unavailable')
  }
  await view.claimLease('other', 'holder', 60_000)
  await expect(view.listOpenBuilds('repo')).rejects.toThrow('unavailable')
  store.getBuild = getBuild
  const other = (await view.listOpenBuilds('repo')).find(({ record }) => record.slug === 'other')
  expect(other?.record.lease?.holder).toBe('holder')
  // More changed builds than the listing costs read the listing again.
  calls.length = 0
  view.noteChanged([...quiet, 'other', 'new'])
  expect(await listed()).toEqual(['other', 'new', 'foreign', 'unseen'])
  expect(calls).toEqual(['listOpenBuilds:repo'])
  // A new epoch reads the listing again.
  calls.length = 0
  await view.refreshOpen()
  expect(await listed()).toEqual(['other', 'new', 'foreign', 'unseen'])
  expect(calls).toEqual(['listOpenBuilds:repo'])
})

test('raw cursor reads pass through event output, independently of facts', async () => {
  const { store, view } = await setup()
  const first = await store.append('build', { actor: KERNEL, type: 'build.paused', payload: {} })
  const second = await store.append('build', { actor: KERNEL, type: 'build.resumed', payload: {} })
  await view.buildFacts('build')
  expect(await view.getEvents('build', first.seq)).toEqual([second])
})

test('own appends refresh only the changed digest; leases do not repeat discovery', async () => {
  const store = new MemoryBuildStore()
  await store.ensureRepo('repo')
  await store.createBuild({ slug: 'a', repo: 'repo' })
  await store.createBuild({ slug: 'b', repo: 'repo' })
  let batches = 0
  const singles: string[] = []
  const counted = new Proxy(store, {
    get(target, key) {
      if (key === 'getRepoBuildDigests')
        return async (repo: string) => {
          batches++
          return target.getRepoBuildDigests(repo)
        }
      if (key === 'getReducerValue')
        return async (...args: Parameters<BuildStore['getReducerValue']>) => {
          if (args[1].reducer === 'buildDigest' && args[0].kind === 'build')
            singles.push(args[0].slug)
          return target.getReducerValue(...args)
        }
      const value = Reflect.get(target, key, target)
      return typeof value === 'function' ? value.bind(target) : value
    },
  })
  const view = new RepoViewStore(counted, { repo: 'repo' })
  await view.refresh()
  await view.append('a', { actor: KERNEL, type: 'build.aborted', payload: {} })
  expect((await view.getRepoBuildDigests('repo')).get('a')?.terminal).toBe('aborted')
  await view.claimLease('a', 'holder', 60000)
  await view.heartbeat('a', 'holder')
  await view.releaseLease('a', 'holder')
  await view.getRepoBuildDigests('repo')
  expect(batches).toBe(1)
  expect(singles).toEqual(['a'])
})

test('own writes re-read only the changed records, never the roster', async () => {
  const store = new MemoryBuildStore()
  await store.ensureRepo('repo')
  for (const slug of ['a', 'c']) await store.createBuild({ slug, repo: 'repo' })
  const calls: string[] = []
  const counted = new Proxy(store, {
    get(target, key) {
      const value = Reflect.get(target, key, target)
      if (key !== 'listBuilds' && key !== 'getBuild')
        return typeof value === 'function' ? value.bind(target) : value
      return async (...args: unknown[]) => {
        calls.push(args.length ? `${String(key)}:${String(args[0])}` : String(key))
        return (value as (...args: unknown[]) => unknown).apply(target, args)
      }
    },
  })
  const view = new RepoViewStore(counted, { repo: 'repo' })
  await view.refresh()
  await view.listBuilds()
  calls.length = 0
  await view.append('c', { actor: KERNEL, type: 'build.paused', payload: {} })
  await view.claimLease('a', 'holder', 60000)
  await view.createBuild({ slug: 'b', repo: 'repo' })
  const listed = await view.listBuilds()
  expect(calls.sort()).toEqual(['getBuild:a', 'getBuild:b', 'getBuild:c'])
  expect(listed).toEqual(await store.listBuilds())
  calls.length = 0
  await view.listBuilds()
  expect(calls).toEqual([])
})

test('a noted external change re-reads exactly that record and digest (#1493)', async () => {
  const store = new MemoryBuildStore()
  await store.ensureRepo('repo')
  await store.createBuild({ slug: 'a', repo: 'repo' })
  const records: string[] = []
  const digests: string[] = []
  const counted = new Proxy(store, {
    get(target, key) {
      if (key === 'getBuild')
        return async (slug: string) => {
          records.push(slug)
          return target.getBuild(slug)
        }
      if (key === 'getReducerValue')
        return async (...args: Parameters<BuildStore['getReducerValue']>) => {
          if (args[1].reducer === 'buildDigest' && args[0].kind === 'build')
            digests.push(args[0].slug)
          return target.getReducerValue(...args)
        }
      const value = Reflect.get(target, key, target)
      return typeof value === 'function' ? value.bind(target) : value
    },
  })
  const view = new RepoViewStore(counted, { repo: 'repo' })
  await view.refresh()
  await view.getRepoBuildDigests('repo')
  // Writes made directly on the backing store, after the view's snapshot.
  await store.createBuild({ slug: 'late', repo: 'repo' })
  await store.append('a', { actor: KERNEL, type: 'build.aborted', payload: {} })
  records.length = digests.length = 0
  // Without a note, the cached snapshot is served.
  expect([...(await view.getRepoBuildDigests('repo')).keys()]).toEqual(['a'])
  expect((await view.getRepoBuildDigests('repo')).get('a')?.terminal).toBeUndefined()
  expect([records, digests]).toEqual([[], []])
  view.noteChanged(['late', 'a'])
  const served = await view.getRepoBuildDigests('repo')
  expect([...served.keys()].toSorted()).toEqual(['a', 'late'])
  expect(served.get('a')?.terminal).toBe('aborted')
  expect(records.toSorted()).toEqual(['a', 'late'])
  expect(digests.toSorted()).toEqual(['a', 'late'])
  records.length = digests.length = 0
  await view.getRepoBuildDigests('repo')
  expect([records, digests]).toEqual([[], []])
})

test('journal refresh samples metadata once and publishes facts atomically', async () => {
  const { store, view } = await setup()
  const calls: string[] = []
  const backing = new Proxy(store, {
    get(target, key) {
      const value = Reflect.get(target, key)
      if (typeof value !== 'function') return value
      return (...args: unknown[]) => {
        calls.push(String(key))
        return value.apply(target, args)
      }
    },
  })
  const counted = new RepoViewStore(backing, { repo: 'repo' })
  await counted.refreshJournal()
  expect(calls).toEqual(['getRepo', 'getReducerValue'])
  await view.appendRepo('repo', {
    actor: humanActor('human'),
    type: 'dispatcher.intake-set',
    payload: { enabled: false },
  })
  expect(counted.repositoryFacts().settings.intake).toBe(true)
  const read = store.getReducerValue.bind(store)
  store.getReducerValue = async () => {
    throw new Error('unavailable')
  }
  await expect(counted.refreshJournal()).rejects.toThrow('unavailable')
  expect(counted.journalRecorded()).toBe(true)
  expect(counted.repositoryFacts().settings.intake).toBe(true)
  store.getReducerValue = read
  await counted.refreshJournal()
  expect(counted.repositoryFacts().settings.intake).toBe(false)
})

for (const operation of ['append', 'artifact', 'tick'] as const) {
  test(`committed ${operation} retains its result when facts refresh fails`, async () => {
    const { store, view } = await setup()
    await view.refresh()
    const snapshot = view.repositoryFacts()
    const original = store.getReducerValue.bind(store)
    store.getReducerValue = async () => {
      throw new Error('read unavailable')
    }
    const event = {
      actor: DISPATCHER,
      type: 'dispatcher.tick-failed' as const,
      payload: { run: 'r', error: 'failure' },
    }
    if (operation === 'tick') {
      await store.claimRepoLease('repo', 'r', 60_000)
      await store.beginRepoTick('repo', 'r')
    }
    const write = async () =>
      operation === 'append'
        ? view.appendRepo('repo', event)
        : operation === 'artifact'
          ? view.appendRepoWithArtifacts('repo', [], () => event)
          : view.finishRepoTick('repo', 'r', { outcome: 'failed', error: 'failure' }, [
              {
                actor: DISPATCHER,
                type: 'dispatcher.tick-started',
                payload: {
                  run: 'r',
                  startedAt: (await store.getRepo('repo'))!.tick!.open!.startedAt,
                },
              },
              event,
            ])
    const error = await write().catch((error) => error)
    expect(error.name).toBe('CommittedRefreshError')
    expect(error.result).toBeDefined()
    expect(view.repositoryFacts()).toEqual(snapshot)
    await expect(view.refreshJournal()).rejects.toThrow('read unavailable')
    store.getReducerValue = original
    await view.refreshJournal()
    expect(await store.getRepoHighWater('repo')).toBeGreaterThan(0)
    store.appendRepo = async () => {
      throw new Error('write unavailable')
    }
    await expect(view.appendRepo('repo', event)).rejects.toThrow('write unavailable')
  })
}

test('the retained tick sample tracks the journal refresh read and committed finishes', async () => {
  const { store, view } = await setup()
  await view.startJournal()
  expect(view.lastTickSample()).toBeUndefined()
  await store.claimRepoLease('repo', 'run', 60_000)
  await store.beginRepoTick('repo', 'run')
  const forgeRequests = { total: 0, unattributed: 0, builds: [], complete: false }
  const boundaries = (error: string) => [
    { actor: DISPATCHER, type: 'dispatcher.tick-started' as const, payload: { run: 'run' } },
    { actor: DISPATCHER, type: 'dispatcher.tick-failed' as const, payload: { run: 'run', error } },
  ]
  await store.finishRepoTick(
    'repo',
    'run',
    { outcome: 'failed', error: 'a', forgeRequests },
    boundaries('a'),
  )
  let getRepo = 0
  const read = store.getRepo.bind(store)
  store.getRepo = async (...args) => {
    getRepo++
    return read(...args)
  }
  await view.refreshJournal()
  expect(getRepo).toBe(1)
  expect(view.lastTickSample()).toMatchObject({ outcome: 'failed', error: 'a', forgeRequests })
  const sample = view.lastTickSample()!
  if (sample.outcome === 'failed') sample.error = 'mutated'
  expect(view.lastTickSample()).toMatchObject({ error: 'a' })
  await view.beginRepoTick('repo', 'run')
  await view.finishRepoTick('repo', 'run', { outcome: 'failed', error: 'b' }, boundaries('b'))
  expect(view.lastTickSample()).toMatchObject({ outcome: 'failed', error: 'b' })
})

test('served facts reuse this epoch’s retained read until a write or refresh', async () => {
  const { store, view } = await setup()
  let reads = 0
  const read = store.getReducerValue.bind(store)
  store.getReducerValue = async (...args) => {
    if (args[1].reducer === 'buildReadFacts') reads++
    return read(...args)
  }
  await view.refresh()
  // Not retained: every served read reads.
  await view.buildFacts('build')
  await view.servedBuildFacts('build')
  expect(reads).toBe(2)
  view.retainBuildFacts(true)
  const first = await view.buildFacts('build')
  expect(await view.servedBuildFacts('build')).toBe(first)
  expect(reads).toBe(3)
  // An own append ends serving; the retained read stays available.
  await view.append('build', { actor: KERNEL, type: 'build.paused', payload: {} })
  expect(view.retainedBuildFacts('build')).toBe(first)
  expect((await view.servedBuildFacts('build')).state.status).toBe('paused')
  expect(reads).toBe(4)
  await view.servedBuildFacts('build')
  expect(reads).toBe(4)
  // A foreign write surfaces on the next epoch, never through a served read.
  await store.append('build', { actor: KERNEL, type: 'build.resumed', payload: {} })
  await view.refresh()
  expect(view.retainedBuildFacts('build')).toBeUndefined()
  expect((await view.servedBuildFacts('build')).state.status).not.toBe('paused')
  expect(reads).toBe(5)
  view.retainBuildFacts(false)
  expect(view.retainedBuildFacts('build')).toBeUndefined()
})

test('buildEntries serves named builds without listing the roster (#1512)', async () => {
  const store = new MemoryBuildStore()
  await store.ensureRepo('repo')
  await store.ensureRepo('other')
  for (const slug of ['b', 'a', 'c']) await store.createBuild({ slug, repo: 'repo' })
  await store.createBuild({ slug: 'foreign', repo: 'other' })
  const calls: string[] = []
  let failGet = false
  const counted = new Proxy(store, {
    get(target, key) {
      if (key === 'getReducerValue')
        return async (...args: Parameters<BuildStore['getReducerValue']>) => {
          if (args[1].reducer === 'buildDigest' && args[0].kind === 'build')
            calls.push(`digest:${args[0].slug}`)
          return target.getReducerValue(...args)
        }
      const value = Reflect.get(target, key, target)
      if (key !== 'listBuilds' && key !== 'getBuild' && key !== 'getRepoBuildDigests')
        return typeof value === 'function' ? value.bind(target) : value
      return async (...args: unknown[]) => {
        calls.push(`${String(key)}:${String(args[0])}`)
        if (key === 'getBuild' && failGet) throw new Error('read failed')
        return (value as (...args: unknown[]) => unknown).apply(target, args)
      }
    },
  })
  const slugsOf = (entries: { record: { slug: string } }[]) => entries.map((e) => e.record.slug)
  // A cold view: one record and one digest read per named build, in listing order.
  const cold = new RepoViewStore(counted, { repo: 'repo' })
  expect(slugsOf(await cold.buildEntries(['c', 'gone', 'a', 'foreign', 'a']))).toEqual(['a', 'c'])
  expect(calls.toSorted()).toEqual([
    'digest:a',
    'digest:c',
    'getBuild:a',
    'getBuild:c',
    'getBuild:foreign',
    'getBuild:gone',
  ])
  // Cached until a write or change note names the build.
  calls.length = 0
  expect(slugsOf(await cold.buildEntries(['a', 'c']))).toEqual(['a', 'c'])
  expect(calls).toEqual([])
  await cold.append('a', { actor: KERNEL, type: 'build.aborted', payload: {} })
  const [a] = await cold.buildEntries(['a', 'c'])
  expect(a!.digest.terminal).toBe('aborted')
  expect(calls).toEqual(['getBuild:a', 'digest:a'])
  calls.length = 0
  await store.append('c', { actor: KERNEL, type: 'build.aborted', payload: {} })
  cold.noteChanged(['c'])
  failGet = true
  await expect(cold.buildEntries(['c'])).rejects.toThrow('read failed')
  failGet = false
  expect((await cold.buildEntries(['c']))[0]!.digest.terminal).toBe('aborted')
  expect(calls).toEqual(['getBuild:c', 'getBuild:c', 'digest:c'])
  // Refresh starts a lazy epoch; only named entries are resolved.
  const warm = new RepoViewStore(counted, { repo: 'repo' })
  calls.length = 0
  await warm.refresh()
  expect(calls).toEqual([])
  expect(await warm.buildEntries([])).toEqual([])
  expect(calls).toEqual([])
  expect(slugsOf(await warm.buildEntries(['c', 'b', 'a']))).toEqual(
    (await store.listBuildsForRepo('repo')).map((r) => r.slug),
  )
  expect(calls).toEqual([
    'getBuild:c',
    'digest:c',
    'getBuild:b',
    'digest:b',
    'getBuild:a',
    'digest:a',
  ])
  calls.length = 0
  await warm.refresh()
  await store.append('b', { actor: KERNEL, type: 'build.aborted', payload: {} })
  expect((await warm.buildEntries(['b']))[0]!.digest.terminal).toBe('aborted')
  expect(calls).toEqual(['getBuild:b', 'digest:b'])
})

test('node child, target-node and attempt lookups never list the repository (#1512)', async () => {
  await nodeLookupReadBudget()
}, 60_000)
