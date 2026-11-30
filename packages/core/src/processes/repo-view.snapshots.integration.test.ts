/** The former work-bundle cache is replaced by adapter-owned persisted values. */
import { expect, test } from 'bun:test'
import { Database } from 'bun:sqlite'
import { SqliteBuildStore } from '../store/local/store'
import { MemoryBlobStore } from '../store/memory'
import {
  reducedReadBudget,
  targetLineageReadBudget,
  replacedHeadsReadBudget,
  headPathsStateReadBudget,
  finalizePrRejectionReadBudget,
  summaryHandoffReadBudget,
  countHistoricalRows,
  type ReducedReadCosts,
} from '../testing/reduced-read-budget'
import { readBuildFacts } from '../store/reduced-reads'
import { KERNEL, humanActor } from '../events/envelope'
import { reduceBuild } from '../kernel/reducer'

test('local SQL row budgets include adapter-internal persisted reads on fresh consumers', async () => {
  const database = new Database(':memory:')
  const blobs = new MemoryBlobStore()
  const store = new SqliteBuildStore({ database, blobs })
  const costs: ReducedReadCosts = { events: 0, metadata: 0, bytes: 0, historicalEvents: 0 }
  const wrapped = new WeakSet<object>()
  for (const name of ['query', 'prepare'] as const) {
    const original = database[name].bind(database)
    Reflect.set(database, name, (sql: string, ...params: unknown[]) => {
      const statement = Reflect.apply(original, database, [sql, ...params])
      if (wrapped.has(statement)) return statement
      const proxy = new Proxy(statement, {
        get(target, key) {
          const method = Reflect.get(target, key, target)
          if (typeof method !== 'function') return method
          return (...args: unknown[]) => {
            const result = Reflect.apply(method, target, args)
            if (key === 'all' || key === 'get' || key === 'values') {
              const rows =
                key === 'get' ? (result == null ? 0 : 1) : Array.isArray(result) ? result.length : 0
              const events =
                /\bFROM\s+["`]?(?:repo_)?events\b/i.test(sql) && !/\b(?:max|count)\s*\(/i.test(sql)
              costs[events ? 'events' : 'metadata'] += rows
              if (events)
                costs.historicalEvents += countHistoricalRows(
                  costs,
                  key === 'get' ? [result] : result,
                )
              costs.bytes += Buffer.byteLength(JSON.stringify(result) ?? '')
            }
            return result
          }
        },
      })
      wrapped.add(proxy)
      return proxy
    })
  }
  try {
    // A deliberate full-log read through Drizzle must trip the same budget.
    await store.ensureRepo('probe')
    await store.createBuild({ slug: 'probe', repo: 'probe' })
    for (let i = 0; i < 50; i++) {
      await store.append('probe', { actor: KERNEL, type: 'build.paused', payload: {} })
      await store.appendRepo('probe', {
        actor: humanActor('probe'),
        type: 'dispatcher.intake-set',
        payload: { enabled: true },
      })
    }
    costs.events = 0
    await store.getEvents('probe')
    expect(costs.events).toBe(50)
    await store.getRepoEvents('probe')
    expect(costs.events).toBe(100)
    expect(() => expect(costs.events).toBeLessThanOrEqual(6)).toThrow()
    const harness = {
      store,
      costs,
      fresh: async () => new SqliteBuildStore({ database, blobs }),
    }
    await reducedReadBudget(harness)
    await targetLineageReadBudget(harness)
    await replacedHeadsReadBudget(harness)
    await headPathsStateReadBudget(harness)
    await finalizePrRejectionReadBudget(harness)
    await summaryHandoffReadBudget(harness)
  } finally {
    database.close()
  }
})

test('cache loss and corrupt private cache rows recover output parity', async () => {
  const database = new Database(':memory:')
  const store = new SqliteBuildStore({ database, blobs: new MemoryBlobStore() })
  try {
    await store.ensureRepo('repo')
    const cadence = {
      scanSeq: 1,
      startedAt: '2026-07-15T12:00:00.000Z',
      mode: 'admission' as const,
      readinessFingerprint: 'ready',
      criteriaFingerprint: 'criteria',
    }
    await store.putScanCadence('repo', cadence)
    for (const corrupt of ['{}', 'invalid json']) {
      database.query('UPDATE scan_cadence SET value=?1').run(corrupt)
      expect(await store.getScanCadence('repo')).toBeNull()
      await store.putScanCadence('repo', cadence)
      expect(await store.getScanCadence('repo')).toEqual(cadence)
    }
    database.query('DELETE FROM repo_streams WHERE repo=?1').run('repo')
    expect(await store.getScanCadence('repo')).toBeNull()
    await store.createBuild({ slug: 'build', repo: 'repo' })
    await store.append('build', { actor: KERNEL, type: 'build.paused', payload: {} })
    const expected = reduceBuild(await store.getEvents('build'))
    expect((await readBuildFacts(store, 'build')).value.state).toEqual(expected)
    database.run("UPDATE reducer_snapshots SET state='{}'")
    expect((await readBuildFacts(store, 'build')).value.state).toEqual(expected)
    database.run('DELETE FROM reducer_snapshots')
    expect((await readBuildFacts(store, 'build')).value.state).toEqual(expected)
  } finally {
    database.close()
  }
})

test('cold presence reads consume canonical probed values with zero idle event rows', async () => {
  const { MemoryBuildStore } = await import('../store/memory')
  const { memoryRepositoryReadCounter, syntheticPresenceObservation } = await import(
    '../testing/reduced-read-budget'
  )
  const { DISPATCHER } = await import('../events/envelope')
  const { RepoViewStore } = await import('./repo-view')
  const { readRepositoryFacts } = await import('../store/reduced-reads')
  const sizes = new Set<number>()
  for (const commits of [10, 10_000])
    for (const count of [10, 1000]) {
      const store = new MemoryBuildStore()
      await store.ensureRepo('repo')
      for (let i = 0; i < count; i++) {
        await store.createBuild({ slug: `historical-${i}`, repo: 'repo' })
        await store.append(`historical-${i}`, {
          actor: DISPATCHER,
          type: 'pr.merged',
          payload: { sha: (i + 100).toString(16).padStart(40, '0') },
        })
      }
      // Matched fixtures: only unrelated history and build count vary.
      const payload = await syntheticPresenceObservation(commits)
      await store.appendRepo('repo', {
        actor: DISPATCHER,
        type: 'change-presence.observed',
        payload,
      })
      await readRepositoryFacts(store, 'repo')
      const { readBuildDigests } = await import('../store/reduced-reads')
      await readBuildDigests(store, 'repo')
      const counter = memoryRepositoryReadCounter(store, 'repo')
      for (let i = 0; i < 3; i++) {
        const cold = new RepoViewStore(store, { repo: 'repo' })
        await cold.startJournal()
        const presence = cold.repositoryFacts().presence['root:main']
        expect(presence).toEqual(payload)
        sizes.add(JSON.stringify(presence).length)
      }
      expect(counter.rows).toBe(0)
      expect(counter.buildRows).toBe(0)
      expect(counter.buildFactsCalls).toBe(0)
      expect(counter.reducedCalls).toBe(3)
    }
  expect(sizes.size).toBe(1)
})

// The bound is the row count; 100,000 events take seconds to seed in a loaded
// sandbox, like the node-polling budget, so the default 5 s deadline is not the claim.
test('expired prior watch owners and abandoned preparations have bounded reads at 100 and 100000 events', async () => {
  const { stoppedOwnerWatchReadBudget } = await import('../testing/reduced-read-budget')
  await stoppedOwnerWatchReadBudget()
  // Seeding 100,000 validated events can exceed Bun's default timeout on shared runners.
}, 30_000)

test('a no-slug CLI watch follows announced builds with bounded reads at 100 and 100000 events', async () => {
  const { cliWatchDiscoveryReadBudget } = await import('../testing/reduced-read-budget')
  await cliWatchDiscoveryReadBudget()
}, 60_000)

test('a re-armed watch retires settled builds and reads nothing for them at 100 and 100000 events', async () => {
  const { cliWatchSettledRetirementReadBudget } = await import('../testing/reduced-read-budget')
  await cliWatchSettledRetirementReadBudget()
}, 60_000)

test('hosted exact seeds have one canonical rebuild and gap-proportional warm reads', async () => {
  const { hostedSeedReadBudget } = await import('../testing/reduced-read-budget')
  await hostedSeedReadBudget()
}, 30_000)
