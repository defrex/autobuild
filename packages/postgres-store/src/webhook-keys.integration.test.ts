import { expect, test } from 'bun:test'
import { SQL } from 'bun'
import { WEBHOOK_PREVIOUS_KEY_GRACE_MS } from '@defrex/autobuild/forge-signals'
import { PostgresProjectDeletion } from './project-deletion'
import { PostgresProjectSecrets } from './project-secrets'
import { PostgresProjectRegistry } from './projects'
import { migratePostgres } from './schema'
import { PostgresWebhookKeys } from './webhook-keys'

const testURL = process.env.AB_POSTGRES_TEST_URL
const live = testURL ? test : test.skip
const repo = 'https://github.com/example/hooked'
const key = Buffer.alloc(32, 1).toString('base64')

async function fixture(
  work: (sql: SQL, projects: PostgresProjectRegistry, url: URL) => Promise<void>,
) {
  const admin = new SQL(testURL!)
  const schema = `webhooks_${crypto.randomUUID().replaceAll('-', '')}`
  await admin.unsafe(`CREATE SCHEMA ${schema}`)
  const url = new URL(testURL!)
  url.searchParams.set('options', `-csearch_path=${schema}`)
  let sql: SQL | undefined
  try {
    await migratePostgres(url.href)
    sql = new SQL(url.href)
    const projects = new PostgresProjectRegistry(sql)
    await projects.add(repo, 'owner')
    await work(sql, projects, url)
  } finally {
    await sql?.close()
    await admin.unsafe(`DROP SCHEMA ${schema} CASCADE`)
    await admin.close()
  }
}

/** `sql` that holds the first query matching `pattern` until `hold` settles. */
function pausing(sql: SQL, pattern: string, hold: () => Promise<void>): SQL {
  let held = false
  return new Proxy(sql, {
    apply(target, _self, args: [TemplateStringsArray, ...unknown[]]) {
      const query = Reflect.apply(target, target, args) as Promise<unknown>
      if (held || !args[0]?.join?.('?').includes(pattern)) return query
      held = true
      return Promise.resolve(query).then(async (rows) => {
        await hold()
        return rows
      })
    },
    get(target, key) {
      const value = Reflect.get(target, key, target)
      return typeof value === 'function' ? value.bind(target) : value
    },
  })
}

live('the signing key is revealed once per generation, even to concurrent first fetches', () =>
  fixture(async (sql, projects) => {
    const keys = new PostgresWebhookKeys(sql, projects, () => key)
    const first = await Promise.all([keys.fetch(repo), keys.fetch(repo), keys.fetch(repo)])
    const revealed = first.filter((answer) => answer.key !== undefined)
    expect(revealed).toHaveLength(1)
    expect(revealed[0]!.key).toMatch(/^[0-9a-f]{64}$/)
    expect(new Set(first.map((answer) => answer.endpoint)).size).toBe(1)
    const later = await keys.fetch(repo)
    expect(later.key).toBeUndefined()
    expect(later.revealedAt).not.toBeNull()
    expect(await keys.resolve(later.endpoint)).toEqual({ repo, keys: [revealed[0]!.key!] })
    // The stored row never holds the plaintext, and it is never a project secret.
    expect(JSON.stringify(await sql`SELECT * FROM project_webhook_keys`)).not.toContain(
      revealed[0]!.key!,
    )
    expect(await new PostgresProjectSecrets(sql, projects, () => key).list(repo)).toEqual([])
    // A wrong deployment key decrypts nothing.
    await expect(
      new PostgresWebhookKeys(sql, projects, () => Buffer.alloc(32, 2).toString('base64')).resolve(
        later.endpoint,
      ),
    ).rejects.toThrow('key-unavailable')
  }),
)

live('rotation keeps the endpoint and verifies the previous key only within its window', () =>
  fixture(async (sql, projects) => {
    let now = Date.parse('2026-12-01T00:00:00.000Z')
    const keys = new PostgresWebhookKeys(
      sql,
      projects,
      () => key,
      () => now,
    )
    const first = await keys.fetch(repo)
    const rotated = await keys.fetch(repo, { rotate: true })
    expect(rotated).toMatchObject({ endpoint: first.endpoint, generation: 2 })
    expect(rotated.key).toMatch(/^[0-9a-f]{64}$/)
    expect(rotated.key).not.toBe(first.key)
    expect((await keys.fetch(repo)).key).toBeUndefined()
    expect((await keys.resolve(first.endpoint))?.keys).toEqual([rotated.key!, first.key!])
    now += WEBHOOK_PREVIOUS_KEY_GRACE_MS
    expect((await keys.resolve(first.endpoint))?.keys).toEqual([rotated.key!])

    await keys.refuse(first.endpoint)
    await keys.refuse(first.endpoint)
    expect((await keys.fetch(repo)).refused).toEqual({
      count: 2,
      lastAt: new Date(now).toISOString(),
    })
    expect(await keys.resolve('unknown')).toBeNull()

    const deletion = new PostgresProjectDeletion(sql, { delete: async () => {} })
    const actor = { email: 'operator@example.com', isSuperUser: () => true }
    await deletion.delete(actor, repo, (await deletion.preview(actor, repo)).token)
    expect((await sql`SELECT * FROM project_webhook_keys`) as unknown[]).toEqual([])
  }),
)

live('a delivery held across project deletion recreates nothing, even after re-registration', () =>
  fixture(async (sql, projects) => {
    const { PostgresBuildStore } = await import('./store')
    const { withHostedProjectContext } = await import('./request-context')
    const { signalGitHubDelivery } = await import('@defrex/autobuild/forge-signals')
    const keys = new PostgresWebhookKeys(sql, projects, () => key)
    const { endpoint } = await keys.fetch(repo)
    const store = new PostgresBuildStore(sql, {
      blobs: { put: async () => {}, get: async () => null },
    })
    const deletion = new PostgresProjectDeletion(sql, { delete: async () => {} })
    const actor = { email: 'operator@example.com', isSuperUser: () => true }
    await withHostedProjectContext(async () => {
      expect(await keys.resolve(endpoint)).not.toBeNull()
      // The body is still arriving when the project is deleted and re-added.
      await deletion.delete(actor, repo, (await deletion.preview(actor, repo)).token)
      await projects.add(repo, 'owner')
      await expect(keys.refuse(endpoint)).rejects.toThrow('project not registered')
      await expect(
        signalGitHubDelivery(store, repo, { event: 'ping', deliveryId: 'd-1', payload: {} }),
      ).rejects.toThrow('project not registered')
    })
    expect(await sql`SELECT * FROM repo_events WHERE repo = ${repo}`).toHaveLength(0)
    expect(await sql`SELECT * FROM repo_streams WHERE repo = ${repo}`).toHaveLength(0)
    // The deleted generation's endpoint is gone; the new registration has none yet.
    expect(await withHostedProjectContext(() => keys.resolve(endpoint))).toBeNull()

    // Deletion and re-registration between reading the endpoint and capturing
    // the project never bind the deleted key to the fresh registration.
    const { endpoint: renewed } = await keys.fetch(repo)
    const racing = new PostgresWebhookKeys(
      pausing(sql, 'WHERE endpoint', async () => {
        await deletion.delete(actor, repo, (await deletion.preview(actor, repo)).token)
        await projects.add(repo, 'owner')
        await keys.fetch(repo)
      }),
      projects,
      () => key,
    )
    expect(await withHostedProjectContext(() => racing.resolve(renewed))).toBeNull()
  }),
)

live('claimDispatchTrigger enforces a durable 10 s window across concurrent connections', () =>
  fixture(async (sql, projects, url) => {
    // Re-running migratePostgres is idempotent and keeps triggered_at.
    await migratePostgres(url.href)
    const cols: Array<{ column_name: string }> = await sql`
      SELECT column_name FROM information_schema.columns
      WHERE table_name = 'project_webhook_keys' AND column_name = 'triggered_at'`
    expect(cols.map((c) => c.column_name)).toContain('triggered_at')

    const keys = new PostgresWebhookKeys(sql, projects, () => key)
    // A project with no key row cannot claim a trigger.
    expect(await keys.claimDispatchTrigger(repo, 10_000)).toBe(false)

    await keys.fetch(repo)
    expect(await keys.claimDispatchTrigger(repo, 10_000)).toBe(true)
    expect(await keys.claimDispatchTrigger(repo, 10_000)).toBe(false)

    // Backdating triggered_at past the 10 s window lets a new claim win.
    await sql`UPDATE project_webhook_keys
      SET triggered_at = now() - interval '11 seconds'
      WHERE repo = ${repo}`
    expect(await keys.claimDispatchTrigger(repo, 10_000)).toBe(true)

    // 20 concurrent claims over separate connections yield exactly one winner.
    await sql`UPDATE project_webhook_keys
      SET triggered_at = now() - interval '11 seconds'
      WHERE repo = ${repo}`
    const clients = Array.from({ length: 20 }, () => new SQL({ url: url.href, max: 1 }))
    try {
      const results = await Promise.all(
        clients.map((client) =>
          new PostgresWebhookKeys(
            client,
            new PostgresProjectRegistry(client),
            () => key,
          ).claimDispatchTrigger(repo, 10_000),
        ),
      )
      expect(results.filter(Boolean)).toHaveLength(1)
    } finally {
      await Promise.all(clients.map((client) => client.close()))
    }
  }),
)
