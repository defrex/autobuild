import { expect, test } from 'bun:test'
import { SQL } from 'bun'
import { openPostgresCredentialStoreFromEnv } from './credentials'
import { sharedPostgresPool, sharedPostgresPoolStats } from './pool'
import { openPostgresProjectRegistryFromEnv } from './projects'
import { migratePostgres } from './schema'

const testURL = process.env.AB_POSTGRES_TEST_URL
const live = testURL ? test : test.skip

live('stores on one URL share one capped pool that closes with its last lease', async () => {
  const admin = new SQL(testURL!)
  const schema = `pool_${crypto.randomUUID().replaceAll('-', '')}`
  await admin.unsafe(`CREATE SCHEMA ${schema}`)
  const url = new URL(testURL!)
  url.searchParams.set('options', `-csearch_path=${schema}`)
  const env = { AB_POSTGRES_URL: url.href, AB_POSTGRES_POOL_MAX: '2' }
  try {
    await migratePostgres(url.href)
    const before = sharedPostgresPoolStats()
    const registry = await openPostgresProjectRegistryFromEnv(env)
    const leases = () => sharedPostgresPoolStats().pools.reduce((sum, p) => sum + p.leases, 0)
    const baseline = before.pools.reduce((sum, pool) => sum + pool.leases, 0)

    // Per-tick credential stores lease the registry's pool; none opens another.
    for (let cycle = 0; cycle < 3; cycle += 1) {
      const credentials = await openPostgresCredentialStoreFromEnv(env)
      expect(leases()).toBe(baseline + 2)
      await credentials.close()
      expect(await registry.list()).toEqual([])
    }
    expect(sharedPostgresPoolStats().opens).toBe(before.opens + 1)

    // The cap bounds connections; queries beyond it queue.
    const lease = sharedPostgresPool(url.href, env)
    const rows = await Promise.all(
      [1, 2, 3, 4].map(() => lease`SELECT pg_backend_pid() AS pid, pg_sleep(0.2)`),
    )
    expect(new Set(rows.map(([row]) => row.pid)).size).toBeLessThanOrEqual(2)

    await lease.close()
    await registry.close()
    expect(leases()).toBe(baseline)
    expect(sharedPostgresPoolStats().pools).toHaveLength(before.pools.length)
  } finally {
    await admin.unsafe(`DROP SCHEMA ${schema} CASCADE`)
    await admin.close()
  }
})
