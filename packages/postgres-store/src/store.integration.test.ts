import { describe, expect, test } from 'bun:test'
import { SQL } from 'bun'
import {
  MemoryBlobStore,
  StreamBatchTooLargeError,
  describeBuildStoreContract,
  harvestStartedWrite,
  messagePostedWrite,
  sampleBuildInput,
  sampleEventWrite,
  type BlobStore,
  type StreamPart,
} from '@defrex/autobuild/plugin-sdk'
import { BUILD_LISTING_DDL, migratePostgres } from './schema'
import {
  EVENT_WAIT_POLL_MS,
  PostgresBuildStore,
  filteredBuildPageQuery,
  mergedBuildPageQuery,
  openPostgresBuildStore,
} from './store'

const testUrl = process.env.AB_POSTGRES_TEST_URL?.trim()

async function isolatedDatabase(): Promise<{ url: string; cleanup: () => Promise<void> }> {
  if (!testUrl) throw new Error('AB_POSTGRES_TEST_URL is required')
  const schema = `ab_test_${crypto.randomUUID().replaceAll('-', '')}`
  const admin = new SQL(testUrl)
  await admin.unsafe(`CREATE SCHEMA ${schema}`)
  await admin.close()
  const scoped = new URL(testUrl)
  scoped.searchParams.set('options', `-csearch_path=${schema}`)
  const url = scoped.toString()
  await migratePostgres(url)
  return {
    url,
    cleanup: async () => {
      const cleanupSql = new SQL(testUrl)
      try {
        await cleanupSql.unsafe(`DROP SCHEMA ${schema} CASCADE`)
      } finally {
        await cleanupSql.close()
      }
    },
  }
}

async function runWorker(
  url: string,
  mode: 'build' | 'repo' | 'conditional',
  resource: string,
  count: number,
): Promise<string> {
  const child = Bun.spawn(
    [
      process.execPath,
      `${import.meta.dir}/testing/concurrent-worker.ts`,
      url,
      mode,
      resource,
      String(count),
    ],
    { stdout: 'pipe', stderr: 'pipe' },
  )
  const [exitCode, stdout, stderr] = await Promise.all([
    child.exited,
    new Response(child.stdout).text(),
    new Response(child.stderr).text(),
  ])
  if (exitCode !== 0) throw new Error(`concurrency worker failed (${exitCode}): ${stderr}`)
  return stdout.trim()
}

if (testUrl) {
  describeBuildStoreContract('PostgreSQL', async (options) => {
    const database = await isolatedDatabase()
    const store = await openPostgresBuildStore(database.url, new MemoryBlobStore(), {
      ...(options?.clock ? { clock: options.clock } : {}),
      ...(options?.retention ? { retention: options.retention } : {}),
    })
    return { store, cleanup: database.cleanup }
  })

  describe('PostgreSQL durability and concurrency', () => {
    test('scan cadence is visible through fresh connections without journal writes', async () => {
      const database = await isolatedDatabase()
      const first = await openPostgresBuildStore(database.url, new MemoryBlobStore())
      try {
        await first.ensureRepo('cadence')
        const cadence = {
          scanSeq: 1,
          startedAt: new Date().toISOString(),
          mode: 'admission' as const,
          readinessFingerprint: 'a',
          criteriaFingerprint: 'b',
        }
        await first.putScanCadence('cadence', cadence)
        const second = await openPostgresBuildStore(database.url, new MemoryBlobStore())
        try {
          expect(await second.getScanCadence('cadence')).toEqual(cadence)
          expect(await second.getRepoEvents('cadence')).toEqual([])
          const sql = new SQL(database.url)
          try {
            await sql`UPDATE scan_cadence SET value=to_jsonb(${'broken'}::text) WHERE repo='cadence'`
            expect(await second.getScanCadence('cadence')).toBeNull()
            await second.putScanCadence('cadence', cadence)
            expect(await second.getScanCadence('cadence')).toEqual(cadence)
          } finally {
            await sql.close()
          }
        } finally {
          await second.close()
        }
      } finally {
        await first.close()
        await database.cleanup()
      }
    })

    test('latest artifact metadata never reads blob content', async () => {
      const database = await isolatedDatabase()
      const blobs = new MemoryBlobStore()
      let reads = 0
      const get = blobs.get.bind(blobs)
      blobs.get = async (ref) => {
        reads++
        return get(ref)
      }
      const store = await openPostgresBuildStore(database.url, blobs)
      try {
        await store.createBuild(sampleBuildInput('meta-only'))
        const meta = await store.putArtifact('meta-only', { kind: 'pin', content: 'content' })
        expect(await store.getLatestArtifactMeta('meta-only', 'pin')).toEqual(meta)
        expect(await store.getLatestArtifactMeta('meta-only', 'absent')).toBeNull()
        expect(reads).toBe(0)
        await store.getArtifact('meta-only', 'pin')
        expect(reads).toBe(1)
      } finally {
        await store.close()
        await database.cleanup()
      }
    })

    test('concurrent repository ensures create one absent row and return the winning record', async () => {
      const database = await isolatedDatabase()
      // Each independent contender needs one connection, not a default pool.
      // The schema was migrated above; keep the eight-way database race bounded
      // even on PostgreSQL instances with the default max_connections limit.
      const stores = Array.from(
        { length: 8 },
        () =>
          new PostgresBuildStore(new SQL(database.url, { max: 1 }), {
            blobs: new MemoryBlobStore(),
          }),
      )
      const assertionSql = new SQL(database.url, { max: 1 })
      try {
        const records = await Promise.all(stores.map((store) => store.ensureRepo('acme/new-repo')))
        expect(records).toHaveLength(stores.length)
        expect(
          records.every((record) => JSON.stringify(record) === JSON.stringify(records[0])),
        ).toBe(true)

        const rows = await assertionSql`SELECT * FROM repo_streams WHERE repo = ${'acme/new-repo'}`
        expect(rows).toHaveLength(1)
        const createdAt = rows[0]?.created_at
        const updatedAt = rows[0]?.updated_at
        expect(records[0]).toEqual({
          repo: 'acme/new-repo',
          createdAt:
            createdAt instanceof Date
              ? createdAt.toISOString()
              : new Date(String(createdAt)).toISOString(),
          updatedAt:
            updatedAt instanceof Date
              ? updatedAt.toISOString()
              : new Date(String(updatedAt)).toISOString(),
        })
      } finally {
        await assertionSql.close()
        await Promise.all(stores.map((store) => store.close()))
        await database.cleanup()
      }
    })

    test('concurrent creation of one absent build has one winner and normalized losers', async () => {
      const database = await isolatedDatabase()
      // Each independent contender needs one connection, not a default pool.
      // The schema was migrated above; keep the eight-way database race bounded
      // even on PostgreSQL instances with the default max_connections limit.
      const stores = Array.from(
        { length: 8 },
        () =>
          new PostgresBuildStore(new SQL(database.url, { max: 1 }), {
            blobs: new MemoryBlobStore(),
          }),
      )
      const assertionSql = new SQL(database.url, { max: 1 })
      try {
        const results = await Promise.allSettled(
          stores.map((store) => store.createBuild(sampleBuildInput('new-shared-build'))),
        )
        const fulfilled = results.filter((result) => result.status === 'fulfilled')
        const rejected = results.filter((result) => result.status === 'rejected')
        expect(fulfilled).toHaveLength(1)
        expect(rejected).toHaveLength(stores.length - 1)
        expect(rejected.map((result) => result.reason?.message)).toEqual(
          Array.from(
            { length: stores.length - 1 },
            () => 'build "new-shared-build" already exists',
          ),
        )

        const rows = await assertionSql`SELECT * FROM builds WHERE slug = ${'new-shared-build'}`
        expect(rows).toHaveLength(1)
        expect(rows[0]?.slug).toBe('new-shared-build')
        expect(rows[0]?.repo).toBe(sampleBuildInput('new-shared-build').repo)
      } finally {
        await assertionSql.close()
        await Promise.all(stores.map((store) => store.close()))
        await database.cleanup()
      }
    })

    test('fresh independent instances see prior writes and serialize streams', async () => {
      const database = await isolatedDatabase()
      const blobs = new MemoryBlobStore()
      const first = await openPostgresBuildStore(database.url, blobs)
      const second = await openPostgresBuildStore(database.url, blobs)
      try {
        await first.createBuild(sampleBuildInput('shared'))
        await first.ensureRepo('acme/shared')
        await Promise.all(
          Array.from({ length: 20 }, (_, index) =>
            (index % 2 ? first : second).append('shared', sampleEventWrite(String(index))),
          ),
        )
        await Promise.all(
          Array.from({ length: 20 }, (_, index) =>
            (index % 2 ? first : second).appendRepo('acme/shared', {
              actor: { kind: 'human', user: 'operator' },
              type: 'dispatcher.pause-set',
              payload: { enabled: index % 2 === 0 },
            }),
          ),
        )
        const contenders = await Promise.all([
          first.appendIfCurrent('shared', 20, sampleEventWrite('winner-a')),
          second.appendIfCurrent('shared', 20, sampleEventWrite('winner-b')),
        ])
        expect(contenders.filter(Boolean)).toHaveLength(1)
        expect((await second.getEvents('shared')).map((event) => event.seq)).toEqual(
          Array.from({ length: 21 }, (_, index) => index + 1),
        )
        expect((await first.getRepoEvents('acme/shared')).map((event) => event.seq)).toEqual(
          Array.from({ length: 20 }, (_, index) => index + 1),
        )
        await first.close()
        const fresh = await openPostgresBuildStore(database.url, blobs)
        try {
          expect(await fresh.getBuild('shared')).not.toBeNull()
        } finally {
          await fresh.close()
        }
      } finally {
        await second.close()
        await database.cleanup()
      }
    })

    test('separate processes serialize build/repository appends and conditional races', async () => {
      const database = await isolatedDatabase()
      const store = await openPostgresBuildStore(database.url, new MemoryBlobStore())
      try {
        await store.createBuild(sampleBuildInput('process-shared'))
        await store.ensureRepo('acme/process-shared')
        await Promise.all([
          runWorker(database.url, 'build', 'process-shared', 15),
          runWorker(database.url, 'build', 'process-shared', 15),
          runWorker(database.url, 'repo', 'acme/process-shared', 15),
          runWorker(database.url, 'repo', 'acme/process-shared', 15),
        ])
        expect((await store.getEvents('process-shared')).map((event) => event.seq)).toEqual(
          Array.from({ length: 30 }, (_, index) => index + 1),
        )
        expect(
          (await store.getRepoEvents('acme/process-shared')).map((event) => event.seq),
        ).toEqual(Array.from({ length: 30 }, (_, index) => index + 1))
        const conditional = await Promise.all([
          runWorker(database.url, 'conditional', 'process-shared', 30),
          runWorker(database.url, 'conditional', 'process-shared', 30),
        ])
        expect(conditional.sort()).toEqual(['stale', 'winner'])
      } finally {
        await store.close()
        await database.cleanup()
      }
    })

    // Nominal bound (AUT-334): the 2 s assertion covers the poll-interval
    // worst case — the 1 s EVENT_WAIT_POLL_MS poll plus up to ~1 s of query
    // and CI scheduler slack — not a hard one-second delivery guarantee.
    test('a held event read observes a cross-connection append within the one-poll worst-case budget (AUT-334)', async () => {
      const database = await isolatedDatabase()
      const blobs = new MemoryBlobStore()
      const reader = await openPostgresBuildStore(database.url, blobs)
      const writer = await openPostgresBuildStore(database.url, blobs)
      try {
        await reader.createBuild(sampleBuildInput('evt-wait-x'))
        await reader.ensureRepo('acme/evt-wait-x')

        // Build events: instance A holds, instance B appends; A resolves with
        // the event well under the bound (the 1 s poll plus query slack).
        const pendingBuild = reader.getEvents('evt-wait-x', 0, { waitSeconds: 5 })
        await Bun.sleep(200)
        const event = await writer.append('evt-wait-x', sampleEventWrite('cross'))
        const started = Date.now()
        expect(await pendingBuild).toEqual([event])
        expect(Date.now() - started).toBeLessThan(2_000)

        // Repository journal, symmetric.
        const pendingRepo = reader.getRepoEvents('acme/evt-wait-x', 0, { waitSeconds: 5 })
        await Bun.sleep(200)
        const repoEvent = await writer.appendRepo('acme/evt-wait-x', harvestStartedWrite('h_x'))
        const repoStarted = Date.now()
        expect(await pendingRepo).toEqual([repoEvent])
        expect(Date.now() - repoStarted).toBeLessThan(2_000)
      } finally {
        await reader.close()
        await writer.close()
        await database.cleanup()
      }
    })

    test('EVENT_WAIT_POLL_MS pins the one-second hosted poll interval (AUT-334)', () => {
      expect(EVENT_WAIT_POLL_MS).toBe(1000)
    })

    // Session events, same budget (AUT-381): the held read starts with an
    // empty initial poll (sinceSeq past session.created), the writer appends
    // at ~500 ms, and a 1 s poll first observes it at ~1000 ms. The ≥ 900 ms
    // lower bound fails a regression to the 25 ms stream default (which
    // resolves at ~525 ms); the < 2 s upper bound is the same one-poll
    // worst-case convention as the AUT-334 test above (1 s poll plus query
    // and CI scheduler slack), not a hard delivery guarantee.
    test('a held session-event read observes a cross-connection append within the one-poll worst-case budget (AUT-381)', async () => {
      const database = await isolatedDatabase()
      const blobs = new MemoryBlobStore()
      const reader = await openPostgresBuildStore(database.url, blobs)
      const writer = await openPostgresBuildStore(database.url, blobs)
      try {
        const session = await reader.createSession({
          repo: 'acme/evt-wait-x',
          operator: 'operator',
          title: 'sess-wait-x',
        })
        // session.created (seq 1) auto-appends; warm the path once so the
        // held read's initial poll hits a pooled connection.
        expect((await reader.getSessionEvents(session.id)).map((event) => event.seq)).toEqual([1])

        const started = Date.now()
        const pendingSession = reader.getSessionEvents(session.id, 1, { waitSeconds: 5 })
        await Bun.sleep(500)
        const event = await writer.appendSessionEvent(session.id, messagePostedWrite('cross'))
        expect(await pendingSession).toEqual([event])
        expect(Date.now() - started).toBeGreaterThanOrEqual(900)
        expect(Date.now() - started).toBeLessThan(2_000)
      } finally {
        await reader.close()
        await writer.close()
        await database.cleanup()
      }
    })

    test('a cross-connection append inside a close prepare window is included in the finalized artifact (AUT-348)', async () => {
      const database = await isolatedDatabase()
      // A shared gated blob store: instance A's close suspends inside its
      // prepare-phase blobs.put until instance B's append has committed —
      // forced ordering, no timing (AUT-348).
      const backing = new MemoryBlobStore()
      let signalEntered!: () => void
      let release!: () => void
      const entered = new Promise<void>((resolve) => {
        signalEntered = resolve
      })
      const gateOpen = new Promise<void>((resolve) => {
        release = resolve
      })
      let armed = true
      const blobs: BlobStore = {
        put: async (hash, bytes) => {
          if (armed) {
            armed = false
            signalEntered()
            await gateOpen
          }
          await backing.put(hash, bytes)
        },
        get: (hash) => backing.get(hash),
      }
      const a = await openPostgresBuildStore(database.url, blobs)
      const b = await openPostgresBuildStore(database.url, blobs)
      try {
        await a.createBuild(sampleBuildInput('st-pg-close-race'))
        const stream = await a.createStream({ kind: 'build', build: 'st-pg-close-race' }, 'turn')
        await a.appendStreamParts(stream.id, [{ type: 'start', messageId: 'm' }])
        await a.appendStreamParts(stream.id, [{ type: 'text-start', id: 't' }])

        const closing = a.closeStream(stream.id, 'completed')
        await entered
        const chunk = await b.appendStreamParts(stream.id, [
          { type: 'text-delta', id: 't', delta: 'late' },
        ])
        expect(chunk.seq).toBe(3) // B's append was acknowledged before the close commits
        release()
        const record = await closing
        expect(record.status).toBe('closed')

        // The commit's re-read-under-lock re-assembled from the newer chunk
        // set: all three acknowledged appends are in chunkCount and the doc.
        const artifact = await a.getArtifact('st-pg-close-race', `stream:${stream.id}`)
        expect(artifact?.meta.metadata).toMatchObject({ chunkCount: 3 })
        const document = JSON.parse(new TextDecoder().decode(artifact!.content)) as Array<{
          parts: Array<{ type: string; text?: string; state?: string }>
        }>
        expect(document[0]?.parts).toContainEqual({
          type: 'text',
          text: 'late',
          state: 'streaming',
        })
      } finally {
        await a.close()
        await b.close()
        await database.cleanup()
      }
    })

    test('a close held on stream A does not serialize an append on stream B (AUT-348)', async () => {
      const database = await isolatedDatabase()
      const backing = new MemoryBlobStore()
      let signalEntered!: () => void
      let release!: () => void
      const entered = new Promise<void>((resolve) => {
        signalEntered = resolve
      })
      const gateOpen = new Promise<void>((resolve) => {
        release = resolve
      })
      let armed = true
      const blobs: BlobStore = {
        put: async (hash, bytes) => {
          if (armed) {
            armed = false
            signalEntered()
            await gateOpen
          }
          await backing.put(hash, bytes)
        },
        get: (hash) => backing.get(hash),
      }
      const store = await openPostgresBuildStore(database.url, blobs)
      try {
        await store.createBuild(sampleBuildInput('st-pg-two-streams'))
        const a = await store.createStream({ kind: 'build', build: 'st-pg-two-streams' }, 'a')
        const b = await store.createStream({ kind: 'build', build: 'st-pg-two-streams' }, 'b')
        await store.appendStreamParts(a.id, [{ type: 'start', messageId: 'am' }])

        const closing = store.closeStream(a.id, 'completed')
        await entered // A's close is suspended inside its prepare-phase put
        const chunk = await store.appendStreamParts(b.id, [{ type: 'start', messageId: 'bm' }])
        expect(chunk.seq).toBe(1)
        release()
        const record = await closing
        expect(record.status).toBe('closed')
        expect((await store.readStream(b.id)).chunks).toHaveLength(1)
      } finally {
        await store.close()
        await database.cleanup()
      }
    })

    // Local-side adapters validate the batch and check the ceiling BEFORE
    // resolving the stream, so an invalid batch on an unknown stream reports
    // the validation or ceiling error — not unknown-stream. The remote server
    // deliberately runs the opposite order (SPEC §7.6); that side is pinned
    // in core's remote.integration.test.ts. Both orders must write nothing. Runs only
    // in the integration step, with AB_POSTGRES_TEST_URL set — unit tests do
    // not exercise it; the order here is otherwise fixed by the SPEC §7.6 text.
    test('append rejection precedence: an invalid or oversized batch on an unknown stream rejects before any lookup and writes nothing', async () => {
      const database = await isolatedDatabase()
      const store = await openPostgresBuildStore(database.url, new MemoryBlobStore())
      try {
        await store.createBuild(sampleBuildInput('st-pg-ghost'))

        const empty = await store.appendStreamParts('st_ghost', []).catch((e: unknown) => e)
        expect(empty).toBeInstanceOf(Error)
        expect((empty as Error).message).toContain('stream parts must be a nonempty array')

        const noType = await store
          .appendStreamParts('st_ghost', [{ delta: 'x' } as unknown as StreamPart])
          .catch((e: unknown) => e)
        expect(noType).toBeInstanceOf(Error)
        expect((noType as Error).message).toContain('must carry a nonempty string "type"')
        expect((noType as Error).message).not.toContain('unknown stream')

        // Shape-valid (a text-delta with a long delta) so the ceiling — not
        // part validation — is the rejection observed.
        const oversized = await store
          .appendStreamParts('st_ghost', [
            { type: 'text-delta', id: 't', delta: 'x'.repeat(1_048_600) },
          ])
          .catch((e: unknown) => e)
        expect(oversized).toBeInstanceOf(StreamBatchTooLargeError)
        expect((oversized as Error).message).toContain('1048576')
        expect((oversized as Error).message).not.toContain('unknown stream')

        expect(await store.getStream('st_ghost')).toBeNull()
      } finally {
        await store.close()
        await database.cleanup()
      }
    })
  })

  describe('PostgreSQL reducer snapshots: additive table', () => {
    const scope = { kind: 'build', slug: 'snap-live' } as const

    test('a database without the snapshot table serves full replay with no errors, then gains it on migrate', async () => {
      const database = await isolatedDatabase()
      const raw = new SQL(database.url)
      const store = await openPostgresBuildStore(database.url, new MemoryBlobStore())
      try {
        await store.createBuild(sampleBuildInput('snap-live'))
        await store.append('snap-live', sampleEventWrite('one'))
        await raw.unsafe('DROP TABLE reducer_snapshots')
        // The frozen-schema assertion does not know the table: a store opens
        // against a database that lacks it.
        const second = await openPostgresBuildStore(database.url, new MemoryBlobStore())
        expect(await second.getReducerSnapshot(scope, 'build', 1)).toBeNull()
        expect(
          await second.putReducerSnapshot(scope, 'build', { version: 1, cursor: 1, state: {} }),
        ).toBe(false)
        expect((await second.getEvents('snap-live')).length).toBe(1)
        await second.close()
        // The failure is not cached: once the table exists the same store works.
        await migratePostgres(database.url)
        expect(
          await store.putReducerSnapshot(scope, 'build', {
            version: 1,
            cursor: 1,
            state: { a: 1 },
          }),
        ).toBe(true)
        expect(await store.getReducerSnapshot(scope, 'build', 1)).toEqual({
          version: 1,
          cursor: 1,
          state: { a: 1 },
        })
        await migratePostgres(database.url)
        await migratePostgres(database.url)
        expect(await store.getReducerSnapshot(scope, 'build', 1)).toEqual({
          version: 1,
          cursor: 1,
          state: { a: 1 },
        })
      } finally {
        await store.close()
        await raw.close()
        await database.cleanup()
      }
    })
  })
} else {
  describe('PostgreSQL live contract', () => {
    test.skip('set AB_POSTGRES_TEST_URL to run the PostgreSQL contract and concurrency suite', () => {})
  })
}

if (testUrl)
  test('current ticket projections preserve missing-source refs and arbitrary asset keys without ticket tables', async () => {
    const database = await isolatedDatabase()
    const sql = new SQL(database.url)
    const store = await openPostgresBuildStore(database.url, new MemoryBlobStore())
    try {
      await sql.unsafe(
        'DROP TABLE ab_ticket_blockers, ab_ticket_comments, ab_tickets, ab_ticket_counters, ab_ticket_schema_migrations',
      )
      await store.createBuild({
        slug: 'missing-source',
        repo: 'one',
        ticket: { source: 'hosted', id: 'ticket-legacy' },
      })
      expect((await store.getBuild('missing-source'))?.ticket?.id).toBe('ticket-legacy')
      expect(await store.listBuildsForRepo('one')).toEqual(await store.listBuilds())
      const rawOwn = await store.listBuildsForRepo('one')
      await store.createBuild({ slug: 'legacy-foreign', repo: 'two' })
      expect(await store.listBuildsForRepo('one')).toEqual(rawOwn)
      expect(await store.listBuildsForRepo("quote'repo")).toEqual([])

      expect((await store.listBuildsForRepo('one'))[0]?.ticket?.id).toBe('ticket-legacy')
      expect(await store.listBuildsForRepo('empty')).toEqual([])

      const asset = await store.putTicketAsset('one', 'file-1', {
        kind: 'reference',
        name: 'proof',
        layout: 'file',
        entries: [{ type: 'file', path: 'proof', content: new TextEncoder().encode('proof') }],
      })
      expect(asset.ticketId).toBe('file-1')
      expect(
        (await store.getTicketAsset('one', 'file-1', 'reference', 'proof'))?.meta.ticketId,
      ).toBe('file-1')
      expect(await store.listTicketAssets('one', 'file-1')).toHaveLength(1)
      expect((await store.removeTicketAsset('one', 'file-1', 'reference', 'proof'))?.ticketId).toBe(
        'file-1',
      )
    } finally {
      await store.close()
      await sql.close()
      await database.cleanup()
    }
  })

if (testUrl)
  test('listing hosted build refs uses a bounded query count across projects and exact raw history remains intact', async () => {
    const database = await isolatedDatabase()
    const sql = new SQL(database.url)
    const statements: string[] = []
    const returned: { statement: string; rows: Record<string, unknown>[]; args: unknown[] }[] = []
    function tracked<T extends SQL>(connection: T): T {
      return new Proxy(connection, {
        apply(target, _receiver, args) {
          const statement = (args[0] as TemplateStringsArray).join('?')
          statements.push(statement)
          const query = Reflect.apply(target, target, args)
          if (!statement.includes('projected_ticket_id')) return query
          return query.then((rows: Record<string, unknown>[]) => {
            returned.push({ statement, rows, args })
            return rows
          })
        },
        get(target, key) {
          if (key === 'reserve') return async () => tracked(await target.reserve())
          const value = Reflect.get(target, key, target)
          return typeof value === 'function' ? value.bind(target) : value
        },
      })
    }
    const store = new PostgresBuildStore(tracked(sql), { blobs: new MemoryBlobStore() })
    try {
      const now = new Date().toISOString()
      for (const repo of ['one', 'two']) {
        await sql`INSERT INTO ab_tickets (repo,id,readable_id,ticket_number,title,body,state,created_at,updated_at)
        VALUES (${repo},'ticket-legacy',${repo === 'one' ? 'ENG-1' : 'OTHER-1'},1,'Title','Body','Ready',${now},${now})`
        for (let i = 19; i >= 0; i--) {
          const ticket = {
            source: 'hosted',
            id: i % 2 ? (repo === 'one' ? 'eng-1' : 'other-1') : 'ticket-legacy',
          }
          const created = i < 10 ? new Date(Date.parse(now) - 1000).toISOString() : now
          await sql`INSERT INTO builds (slug,repo,ticket,created_at,updated_at) VALUES (${`${repo}-${i}`},${repo},${ticket},${created},${created})`
        }
      }
      await sql`INSERT INTO builds (slug,repo,ticket,created_at,updated_at) VALUES ('foreign-source','one',${{ source: 'linear', id: 'ticket-legacy' }},${now},${now}), ('missing','one',${{ source: 'hosted', id: 'missing' }},${now},${now})`
      const before = await sql`SELECT slug,ticket FROM builds ORDER BY slug`
      statements.length = 0
      const first = await store.listBuilds()
      expect(statements.length).toBe(3) // optional schema discovery + one joined listing
      expect(first.map((r) => r.slug)).toEqual(
        [...first]
          .sort((a, b) => a.createdAt.localeCompare(b.createdAt) || a.slug.localeCompare(b.slug))
          .map((r) => r.slug),
      )
      expect(
        first.filter((r) => r.slug.startsWith('one-')).every((r) => r.ticket?.id === 'ENG-1'),
      ).toBe(true)
      expect(
        first.filter((r) => r.slug.startsWith('two-')).every((r) => r.ticket?.id === 'OTHER-1'),
      ).toBe(true)
      expect(first.find((r) => r.slug === 'foreign-source')?.ticket?.id).toBe('ticket-legacy')
      expect(first.find((r) => r.slug === 'missing')?.ticket?.id).toBe('missing')
      statements.length = 0
      expect(await store.listBuilds()).toEqual(first)
      expect(statements.length).toBe(1)
      for (const repo of ['empty', 'one', 'two', "quote'repo"]) {
        returned.length = 0
        statements.length = 0
        expect(await store.listBuildsForRepo(repo)).toEqual(first.filter((r) => r.repo === repo))
        expect(statements).toHaveLength(1)
        expect(returned).toHaveLength(1)
        const observation = returned[0]!
        expect(observation.rows.map((r) => r.slug)).toEqual(
          first.filter((r) => r.repo === repo).map((r) => r.slug),
        )
        expect(observation.rows.every((r) => r.repo === repo)).toBe(true)
        // Explain the exact parameterized query executed by the adapter.
        const parts = observation.args[0] as TemplateStringsArray
        const query = parts.reduce((text, part, i) => text + (i ? `$${i}` : '') + part, '')
        const plan = await sql.unsafe(
          `EXPLAIN (ANALYZE, FORMAT JSON) ${query}`,
          observation.args.slice(1) as string[],
        )
        const limits: number[] = []
        const visit = (node: Record<string, unknown>) => {
          if (node['Node Type'] === 'Limit') limits.push(Number(node['Actual Loops']))
          for (const child of (node.Plans ?? []) as Record<string, unknown>[]) visit(child)
        }
        visit(plan[0]['QUERY PLAN'][0].Plan)
        expect(limits.length).toBeGreaterThan(0)
        expect(limits.every((loops) => loops <= observation.rows.length)).toBe(true)
      }
      expect(await store.listBuilds()).toEqual(first)
      expect(await sql`SELECT slug,ticket FROM builds ORDER BY slug`).toEqual(before)
    } finally {
      await store.close()
      await database.cleanup()
    }
  })

if (testUrl)
  test('fresh Postgres connections read only value deltas and repair corrupt or ahead rows', async () => {
    const database = await isolatedDatabase()
    const blobs = new MemoryBlobStore()
    const writer = await openPostgresBuildStore(database.url, blobs)
    const reader = await openPostgresBuildStore(database.url, blobs)
    const sql = new SQL(database.url)
    try {
      await writer.createBuild(sampleBuildInput('value-cost'))
      await writer.ensureRepo('value-cost')
      const event = sampleEventWrite()
      // Repeat valid facts at the SQL boundary so seeding does not dominate the test.
      await sql`INSERT INTO events(build,seq,ts,actor,type,payload) SELECT 'value-cost',n,now(),${JSON.stringify(event.actor)}::jsonb,${event.type},${JSON.stringify(event.payload)}::jsonb FROM generate_series(1,3000) n`
      await sql`INSERT INTO repo_events(repo,seq,ts,actor,type,payload) SELECT 'value-cost',n,now(),' {"kind":"human","user":"operator"}'::jsonb,'dispatcher.intake-set','{"enabled":true}'::jsonb FROM generate_series(1,3000) n`
      const scopes = [
        { kind: 'build' as const, slug: 'value-cost' },
        { kind: 'repo' as const, repo: 'value-cost' },
      ]
      for (const scope of scopes)
        await writer.getReducerValue(scope, {
          reducer: scope.kind === 'build' ? 'setupStreak' : 'effectiveConfig',
        })
      const costs = { events: 0, metadata: 0 }
      const run = Reflect.get(reader, 'run').bind(reader)
      Reflect.set(reader, 'run', (body: (query: unknown) => Promise<unknown>) =>
        run((q: unknown) =>
          body(
            new Proxy(q as object, {
              get(target, key) {
                const method = Reflect.get(target, key)
                if (key === 'unsafe' && typeof method === 'function')
                  return (...args: unknown[]) =>
                    Promise.resolve(Reflect.apply(method, target, args)).then((rows) => {
                      const events = /SELECT \* FROM (?:repo_)?events\b/i.test(String(args[0]))
                      costs[events ? 'events' : 'metadata'] += Array.isArray(rows) ? rows.length : 0
                      return rows
                    })
                return typeof method === 'function' ? method.bind(target) : method
              },
              apply(target, thisArg, args) {
                const result = Reflect.apply(target as CallableFunction, thisArg, args)
                const eventQuery = /SELECT \* FROM (?:repo_)?events\b/i.test(args[0].join(' '))
                return Promise.resolve(result).then((rows) => {
                  costs[eventQuery ? 'events' : 'metadata'] += Array.isArray(rows) ? rows.length : 0
                  return rows
                })
              },
            }),
          ),
        ),
      )
      const { resolveReducerValue } = await import('@defrex/autobuild/store-adapter')
      for (const scope of scopes) {
        const request = { reducer: scope.kind === 'build' ? 'setupStreak' : 'effectiveConfig' }
        costs.events = 0
        costs.metadata = 0
        await reader.getReducerValue(scope, request)
        expect(costs.events).toBe(0)
        expect(costs.metadata).toBeLessThanOrEqual(4)
        if (scope.kind === 'build') await writer.append(scope.slug, sampleEventWrite())
        else
          await writer.appendRepo(scope.repo, {
            actor: { kind: 'human', user: 'operator' },
            type: 'dispatcher.intake-set',
            payload: { enabled: true },
          })
        costs.events = 0
        costs.metadata = 0
        const advanced = await reader.getReducerValue(scope, request)
        expect(advanced.cursor).toBe(3001)
        expect(costs.events).toBe(1)
        expect(costs.metadata).toBeLessThanOrEqual(5)
        const { key } = resolveReducerValue(scope, request)
        for (const cursor of [3001, 99999]) {
          await sql`UPDATE reducer_snapshots SET cursor=${cursor},state='{"invalid":true}'::jsonb WHERE reducer=${key}`
          expect(await reader.getReducerValue(scope, request)).toEqual(advanced)
          costs.events = 0
          expect(await reader.getReducerValue(scope, request)).toEqual(advanced)
          expect(costs.events).toBe(0)
        }
        await sql`DELETE FROM reducer_snapshots WHERE reducer=${key}`
        expect(await reader.getReducerValue(scope, request)).toEqual(advanced)
        await sql`UPDATE reducer_snapshots SET state='"not JSON"'::jsonb WHERE reducer=${key}`
        expect(await reader.getReducerValue(scope, request)).toEqual(advanced)
        costs.events = 0
        await reader.getReducerValue(scope, request)
        expect(costs.events).toBe(0)
        const originalPut = Reflect.get(reader, 'putSnapshot').bind(reader)
        let release!: () => void
        let entered!: () => void
        const started = new Promise<void>((resolve) => {
          entered = resolve
        })
        const gate = new Promise<void>((resolve) => {
          release = resolve
        })
        Reflect.set(
          reader,
          'putSnapshot',
          async (
            target: import('@defrex/autobuild/store-adapter').SnapshotScope,
            name: string,
            snapshot: import('@defrex/autobuild/store-adapter').ReducerSnapshot,
          ) => {
            entered()
            await gate
            return originalPut(target, name, snapshot)
          },
        )
        if (scope.kind === 'build') await writer.append(scope.slug, sampleEventWrite())
        else
          await writer.appendRepo(scope.repo, {
            actor: { kind: 'human', user: 'operator' },
            type: 'dispatcher.intake-set',
            payload: { enabled: true },
          })
        const delayed = reader.getReducerValue(scope, request)
        await started
        if (scope.kind === 'build') await writer.append(scope.slug, sampleEventWrite())
        else
          await writer.appendRepo(scope.repo, {
            actor: { kind: 'human', user: 'operator' },
            type: 'dispatcher.intake-set',
            payload: { enabled: true },
          })
        const winner = await writer.getReducerValue(scope, request)
        release()
        expect((await delayed).cursor).toBe(3002)
        expect(winner.cursor).toBe(3003)
        Reflect.set(reader, 'putSnapshot', originalPut)
        expect(await reader.getReducerValue(scope, request)).toEqual(winner)
        await sql`UPDATE reducer_snapshots SET state='{"corrupt":true}'::jsonb WHERE reducer=${key}`
        const originalRun = Reflect.get(reader, 'tx').bind(reader)
        let releaseRepair!: () => void
        let enteredRepair!: () => void
        const repairStarted = new Promise<void>((resolve) => {
          enteredRepair = resolve
        })
        const repairGate = new Promise<void>((resolve) => {
          releaseRepair = resolve
        })
        Reflect.set(reader, 'tx', (body: (q: unknown) => Promise<unknown>) =>
          originalRun((q: unknown) =>
            body(
              new Proxy(q as object, {
                apply(target, thisArg, args) {
                  const execute = () => Reflect.apply(target as CallableFunction, thisArg, args)
                  if (String(args[0][0]).startsWith('UPDATE reducer_snapshots')) {
                    enteredRepair()
                    return repairGate.then(execute)
                  }
                  return execute()
                },
              }),
            ),
          ),
        )
        const staleRepair = reader.getReducerValue(scope, request)
        await repairStarted
        if (scope.kind === 'build') await writer.append(scope.slug, sampleEventWrite())
        else
          await writer.appendRepo(scope.repo, {
            actor: { kind: 'human', user: 'operator' },
            type: 'dispatcher.intake-set',
            payload: { enabled: true },
          })
        const repairedWinner = await writer.getReducerValue(scope, request)
        releaseRepair()
        expect((await staleRepair).cursor).toBe(3003)
        expect(repairedWinner.cursor).toBe(3004)
        Reflect.set(reader, 'tx', originalRun)
        expect(await reader.getReducerValue(scope, request)).toEqual(repairedWinner)
      }
      for (const run of ['parameter-a', 'parameter-b']) {
        const scope = { kind: 'repo' as const, repo: 'value-cost' }
        const request = { reducer: 'openTick', args: { run } }
        await writer.getReducerValue(scope, request)
        costs.events = 0
        costs.metadata = 0
        expect((await reader!.getReducerValue(scope, request)).value).toBe(false)
        expect(costs.events).toBe(0)
        expect(costs.metadata).toBeLessThanOrEqual(4)
      }
    } finally {
      await reader.close()
      await writer.close()
      await sql.close()
      await database.cleanup()
    }
  }, 30_000)

if (testUrl)
  test('additive position migration preserves lockstep, concurrent increments and precision', async () => {
    const database = await isolatedDatabase()
    const sql = new SQL(database.url)
    try {
      const marker = await sql`SELECT * FROM ab_schema_migrations`
      // Simulate an existing current-version database before the additive rollout.
      await sql`DROP TABLE repo_change_positions`
      await migratePostgres(database.url)
      const blobs = new MemoryBlobStore()
      const store = await openPostgresBuildStore(database.url, blobs)
      try {
        await store.createBuild({ slug: 'counter-a', repo: 'repo' })
        await store.createBuild({ slug: 'counter-b', repo: 'repo' })
        // A creation advances twice: once for its change and once for its
        // wake (SPEC §7.2); the quiet worker appends advance once each.
        await Promise.all([
          runWorker(database.url, 'build', 'counter-a', 20),
          runWorker(database.url, 'build', 'counter-b', 20),
        ])
        expect(await store.getRepoChangePosition('repo')).toBe('44')
        await expect(
          sql.begin(async (tx) => {
            await tx`INSERT INTO builds(slug, repo, created_at, updated_at) VALUES ('rollback', 'repo', now(), now())`
            throw new Error('rollback')
          }),
        ).rejects.toThrow('rollback')
        expect(await store.getRepoChangePosition('repo')).toBe('44')
        await sql`UPDATE repo_change_positions SET position = 9007199254740993 WHERE repo = 'repo'`
        expect(await store.getRepoChangePosition('repo')).toBe('9007199254740993')
        await migratePostgres(database.url)
        expect(await store.getRepoChangePosition('repo')).toBe('9007199254740993')
        expect(await sql`SELECT * FROM ab_schema_migrations`).toEqual(marker)
        await sql`INSERT INTO builds(slug, repo, created_at, updated_at) VALUES ('old-writer', 'repo', now(), now())`
        expect(await store.getRepoChangePosition('repo')).toBe('9007199254740995')
        expect(await store.getRepoChangePosition('foreign')).toBe('0')
      } finally {
        await store.close()
      }
    } finally {
      await sql.close()
      await database.cleanup()
    }
  })

/** The build triggers a database from before the changed-builds feed had,
 * frozen as that release's migrate wrote them. */
const PRE_FEED_TRIGGERS = `
CREATE OR REPLACE FUNCTION ab_build_changed() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
 INSERT INTO repo_change_positions(repo, position)
 SELECT repo, 1 FROM builds WHERE slug = NEW.build
 ON CONFLICT(repo) DO UPDATE SET position = repo_change_positions.position + 1;
 RETURN NEW;
END $$;
DROP TRIGGER IF EXISTS builds_repo_change ON builds;
CREATE TRIGGER builds_repo_change AFTER INSERT ON builds FOR EACH ROW EXECUTE FUNCTION ab_repo_changed();
DROP TRIGGER IF EXISTS events_repo_change ON events;
CREATE TRIGGER events_repo_change AFTER INSERT ON events FOR EACH ROW EXECUTE FUNCTION ab_build_changed();
`

if (testUrl)
  test('build change positions backfill once, stay ordered beside old triggers, and page exactly', async () => {
    const database = await isolatedDatabase()
    const sql = new SQL(database.url)
    try {
      const marker = await sql`SELECT * FROM ab_schema_migrations`
      const blobs = new MemoryBlobStore()
      const store = await openPostgresBuildStore(database.url, blobs)
      try {
        await store.createBuild({ slug: 'feed-a', repo: 'repo' })
        await store.createBuild({ slug: 'feed-b', repo: 'repo' })
        await store.append('feed-a', sampleEventWrite())
        // Rebuild a database from before the feed: no table, the old triggers.
        await sql.unsafe(`DROP TABLE build_change_positions;
          DROP TRIGGER builds_change_recorded ON builds;
          DROP TRIGGER events_change_recorded ON events;
          ${PRE_FEED_TRIGGERS}`)
        await store.append('feed-b', sampleEventWrite())
        expect(await store.getRepoChangePosition('repo')).toBe('6')

        await migratePostgres(database.url)
        expect(await store.getRepoChangePosition('repo')).toBe('7')
        const backfilled = await store.listBuildsChangedSince('repo', '6')
        expect(backfilled.position).toBe('7')
        expect(backfilled.builds.toSorted((a, b) => a.slug.localeCompare(b.slug))).toEqual([
          { slug: 'feed-a', position: '7' },
          { slug: 'feed-b', position: '7' },
        ])
        expect(await sql`SELECT * FROM ab_schema_migrations`).toEqual(marker)
        const triggers =
          // The test database is a schema in a shared database: scope to it.
          (
            await sql`SELECT t.tgname FROM pg_trigger t JOIN pg_class c ON c.oid = t.tgrelid
            WHERE NOT t.tgisinternal AND c.relnamespace = current_schema()::regnamespace
            ORDER BY t.tgname`
          ).map((row: { tgname: string }) => row.tgname)
        expect(triggers).not.toContain('builds_repo_change')
        expect(triggers).not.toContain('events_repo_change')

        await Promise.all([
          runWorker(database.url, 'build', 'feed-a', 20),
          runWorker(database.url, 'build', 'feed-b', 20),
        ])
        expect(await store.getRepoChangePosition('repo')).toBe('47')
        const concurrent = await store.listBuildsChangedSince('repo', '7')
        expect(concurrent.position).toBe('47')
        expect(concurrent.builds.map((build) => build.slug).toSorted()).toEqual([
          'feed-a',
          'feed-b',
        ])
        expect(concurrent.builds.at(-1)!.position).toBe('47')
        expect(BigInt(concurrent.builds[0]!.position)).toBeLessThan(47n)

        // A second migrate is a no-op for positions.
        await migratePostgres(database.url)
        expect(await store.getRepoChangePosition('repo')).toBe('47')
        expect(await store.listBuildsChangedSince('repo', '47')).toEqual({
          position: '47',
          builds: [],
        })

        // An older release re-running migrate recreates its triggers: each
        // write advances twice, and the feed stays strictly ordered.
        await sql.unsafe(PRE_FEED_TRIGGERS)
        let previous = '47'
        for (const write of [
          () => store.append('feed-a', sampleEventWrite()),
          () => store.createBuild({ slug: 'feed-c', repo: 'repo' }),
          () => store.append('feed-b', sampleEventWrite()),
        ]) {
          await write()
          const changed = await store.listBuildsChangedSince('repo', previous)
          expect(BigInt(changed.position)).toBeGreaterThan(BigInt(previous))
          expect(changed.builds).toHaveLength(1)
          expect(BigInt(changed.builds[0]!.position)).toBeGreaterThan(BigInt(previous))
          previous = changed.position
        }
        await migratePostgres(database.url)

        // Microsecond rows written by another writer page without repeats or gaps.
        for (const slug of ['micro-a', 'micro-b', 'micro-c'])
          await sql`INSERT INTO builds(slug, repo, created_at, updated_at) VALUES (${slug}, 'repo', clock_timestamp(), clock_timestamp())`
        const walked: string[] = []
        let cursor: string | undefined
        do {
          const page = await store.listBuildsPage('repo', {
            limit: 1,
            ...(cursor === undefined ? {} : { cursor }),
          })
          walked.push(...page.builds.map((build) => build.slug))
          cursor = page.next ?? undefined
        } while (cursor !== undefined)
        expect(walked).toEqual(
          (await store.listBuildsForRepo('repo')).map((build) => build.slug).reverse(),
        )
        expect(walked).toHaveLength(6)
        const later = await store.listBuildsChangedSince('repo', previous)
        expect(later.builds.map((build) => build.slug)).toEqual(['micro-a', 'micro-b', 'micro-c'])
      } finally {
        await store.close()
      }
    } finally {
      await sql.close()
      await database.cleanup()
    }
  }, 30_000)

if (testUrl)
  test('build listing facts backfill once and answer filtered pages through the migration', async () => {
    const database = await isolatedDatabase()
    const sql = new SQL(database.url)
    try {
      const marker = await sql`SELECT * FROM ab_schema_migrations`
      const store = await openPostgresBuildStore(database.url, new MemoryBlobStore())
      try {
        const actor = { kind: 'dispatcher' } as const
        const created = (slug: string, kind: 'work' | 'node') => ({
          actor,
          type: 'build.created' as const,
          payload: {
            ticket: { source: 'file' as const, id: slug },
            repo: 'repo',
            baseBranch: 'main',
            kind,
          },
        })
        const complete = (slug: string, outcome: 'merged' | 'closed-unmerged') =>
          store.append(slug, { actor, type: 'build.completed', payload: { outcome } })
        await store.createBuild({
          slug: 'lf-node',
          repo: 'repo',
          created: created('lf-node', 'node'),
        })
        await complete('lf-node', 'merged')
        await store.createBuild({
          slug: 'lf-work',
          repo: 'repo',
          created: created('lf-work', 'work'),
        })
        await complete('lf-work', 'merged')
        await store.append('lf-work', {
          actor: { kind: 'human', user: 'op' } as const,
          type: 'build.reopened',
          payload: { feedback: 'again' },
        })
        await store.createBuild({ slug: 'lf-leaf', repo: 'repo' })
        await complete('lf-leaf', 'closed-unmerged')
        await complete('lf-leaf', 'merged')
        const since = '2000-01-01T00:00:00Z'
        const answers = async () => {
          const slugs = async (opts: Parameters<typeof store.listBuildsPage>[1]) => {
            const walked: string[] = []
            let cursor: string | undefined
            do {
              const page = await store.listBuildsPage('repo', {
                ...opts,
                limit: 1,
                ...(cursor === undefined ? {} : { cursor }),
              })
              walked.push(...page.builds.map((build) => build.slug))
              cursor = page.next ?? undefined
            } while (cursor !== undefined)
            return walked
          }
          return {
            node: await slugs({ kind: 'node' }),
            leaf: await slugs({ kind: 'leaf' }),
            merged: await slugs({ outcome: 'merged' }),
            mergedLeaf: await slugs({ kind: 'leaf', outcome: 'merged' }),
            active: await slugs({ activeSince: since }),
            activeNode: await slugs({ activeSince: since, kind: 'node' }),
          }
        }
        const before = await answers()
        const sorted = (value: Record<string, string[]>) =>
          Object.fromEntries(Object.entries(value).map(([key, slugs]) => [key, slugs.toSorted()]))
        expect(sorted(before)).toEqual({
          node: ['lf-node'],
          leaf: ['lf-leaf', 'lf-work'],
          merged: ['lf-leaf', 'lf-node'],
          mergedLeaf: ['lf-leaf'],
          active: ['lf-leaf', 'lf-node', 'lf-work'],
          activeNode: ['lf-node'],
        })
        // Rebuild a database from before the listing facts.
        await sql.unsafe(`DROP TABLE build_listing_facts;
          DROP TRIGGER builds_listing_seeded ON builds;
          DROP TRIGGER builds_listing_touched ON builds;
          DROP TRIGGER events_listing_recorded ON events;`)
        await migratePostgres(database.url)
        expect(await answers()).toEqual(before)
        expect(await sql`SELECT * FROM ab_schema_migrations`).toEqual(marker)
        // A second migrate is a no-op, and the triggers keep facts current.
        await migratePostgres(database.url)
        await store.append('lf-node', {
          actor: { kind: 'human', user: 'op' } as const,
          type: 'build.reopened',
          payload: { feedback: 'again' },
        })
        expect((await answers()).merged).toEqual(['lf-leaf'])
        expect((await answers()).active[0]).toBe('lf-node')
      } finally {
        await store.close()
      }
    } finally {
      await sql.close()
      await database.cleanup()
    }
  }, 30_000)

if (testUrl)
  test('merge facts backfill once, survive an older listing migrate and answer merged pages', async () => {
    const database = await isolatedDatabase()
    const sql = new SQL(database.url)
    try {
      const store = await openPostgresBuildStore(database.url, new MemoryBlobStore())
      try {
        const dispatcher = { kind: 'dispatcher' } as const
        const ticket = (id: string) => ({ source: 'file' as const, id })
        const parentA = { build: 'mf-node', ticket: ticket('mf-node') }
        const parentB = { build: 'mf-root', ticket: ticket('mf-root') }
        const created = (slug: string, extra: Record<string, unknown> = {}) => ({
          actor: dispatcher,
          type: 'build.created' as const,
          payload: { ticket: ticket(slug), repo: 'repo', baseBranch: 'main', ...extra },
        })
        const pr = (number: number) => ({ number, url: `https://forge/pr/${number}`, headSha: 'h' })
        const complete = (slug: string, outcome: 'merged' | 'closed-unmerged') =>
          store.append(slug, { actor: dispatcher, type: 'build.completed', payload: { outcome } })
        await store.createBuild({ slug: 'mf-leaf', repo: 'repo', created: created('mf-leaf') })
        await store.append('mf-leaf', {
          actor: dispatcher,
          type: 'pr.opened',
          payload: { pr: pr(1) },
        })
        await complete('mf-leaf', 'merged')
        await store.createBuild({
          slug: 'mf-child',
          repo: 'repo',
          created: created('mf-child', { target: parentA }),
        })
        await complete('mf-child', 'merged')
        await store.createBuild({
          slug: 'mf-node',
          repo: 'repo',
          created: created('mf-node', { kind: 'node', target: parentB }),
        })
        await store.append('mf-node', {
          actor: dispatcher,
          type: 'node.parent-accepted',
          payload: {
            id: 'p1',
            old: { target: parentB, branch: 'main' },
            next: { target: parentA, branch: 'main' },
            revision: 'r',
          },
        })
        await complete('mf-node', 'merged')
        await store.createBuild({
          slug: 'mf-reopened',
          repo: 'repo',
          created: created('mf-reopened'),
        })
        await complete('mf-reopened', 'merged')
        await store.append('mf-reopened', {
          actor: { kind: 'human', user: 'op' } as const,
          type: 'build.reopened',
          payload: { feedback: 'again' },
        })
        await store.createBuild({
          slug: 'mf-abandoned',
          repo: 'repo',
          created: created('mf-abandoned'),
        })
        await complete('mf-abandoned', 'closed-unmerged')
        await store.createBuild({ slug: 'mf-open', repo: 'repo', created: created('mf-open') })
        await store.append('mf-open', {
          actor: dispatcher,
          type: 'pr.opened',
          payload: { pr: pr(7) },
        })
        const before = await store.listMergedBuildsPage('repo')
        expect(before.builds.map((build) => build.record.slug).toSorted()).toEqual([
          'mf-child',
          'mf-leaf',
          'mf-node',
        ])
        const facts = () =>
          sql`SELECT slug, merged_at, pr_number, pr_url, target FROM build_listing_facts ORDER BY slug`
        const fresh = await facts()
        // Rebuild a database from before the merge facts.
        await sql.unsafe(`DROP TRIGGER events_listing_merge_facts ON events;
          DROP FUNCTION ab_build_listing_merge_facts();
          ALTER TABLE build_listing_facts DROP COLUMN merged_at, DROP COLUMN pr_number,
            DROP COLUMN pr_url, DROP COLUMN target;`)
        await migratePostgres(database.url)
        expect(await facts()).toEqual(fresh)
        expect(await store.listMergedBuildsPage('repo')).toEqual(before)
        // A second migrate does not backfill again.
        await sql`UPDATE build_listing_facts SET pr_url = 'kept' WHERE slug = 'mf-leaf'`
        await migratePostgres(database.url)
        expect(
          (await sql`SELECT pr_url FROM build_listing_facts WHERE slug = 'mf-leaf'`)[0].pr_url,
        ).toBe('kept')
        // An older release's migrate replaces its own listing function and
        // trigger; the merge facts keep their own and stay current.
        await sql.unsafe(BUILD_LISTING_DDL)
        await complete('mf-open', 'merged')
        expect((await store.listMergedBuildsPage('repo', { limit: 1 })).builds[0]).toMatchObject({
          record: { slug: 'mf-open' },
          pr: { number: 7 },
        })
      } finally {
        await store.close()
      }
    } finally {
      await sql.close()
      await database.cleanup()
    }
  }, 30_000)

if (testUrl)
  test('every filtered page range-scans only its class index under a skewed history', async () => {
    const database = await isolatedDatabase()
    const sql = new SQL(database.url)
    try {
      await migratePostgres(database.url)
      // Classes clustered in time, against the planner's uniform estimate: the
      // oldest 100 builds are merged nodes, then merged leaves, then the newest
      // 200 unmerged, leaves before nodes. A plan that walked a wider index and
      // filtered would discard a run of non-matching rows first.
      const n = 20_000
      await sql.unsafe(`INSERT INTO builds(slug, repo, created_at, updated_at)
        SELECT 's' || lpad(g::text, 6, '0'), 'repo', timestamptz '2026-01-01' + g * interval '1 second',
          timestamptz '2026-01-01' + g * interval '1 second' FROM generate_series(0, ${n - 1}) g`)
      await sql.unsafe(`UPDATE build_listing_facts SET
        node = (substr(slug, 2)::int < 100 OR substr(slug, 2)::int >= ${n - 100}),
        merged = (substr(slug, 2)::int < ${n - 200})`)
      await sql.unsafe('ANALYZE')
      const since = '2026-01-01T00:00:00.000Z'
      const cases = [
        ['kind_created', { kind: 'leaf' }],
        ['kind_created', { kind: 'node' }],
        ['merged_created', { outcome: 'merged' }],
        ['merged_kind_created', { kind: 'node', outcome: 'merged' }],
        ['merged_kind_created', { kind: 'leaf', outcome: 'merged' }],
        ['updated', { activeSince: since }],
        ['kind_updated', { kind: 'leaf', activeSince: since }],
        ['kind_updated', { kind: 'node', activeSince: since }],
        ['merged_updated', { outcome: 'merged', activeSince: since }],
        ['merged_kind_updated', { kind: 'node', outcome: 'merged', activeSince: since }],
        ['merged_kind_updated', { kind: 'leaf', outcome: 'merged', activeSince: since }],
      ] as const
      type PlanNode = Record<string, unknown> & { Plans?: PlanNode[] }
      const scans = (node: PlanNode): PlanNode[] => [
        ...(node['Relation Name'] === 'build_listing_facts' ? [node] : []),
        ...(node.Plans ?? []).flatMap(scans),
      ]
      for (const [index, filters] of cases) {
        let cursor: { order: 'created' | 'updated'; at: string; slug: string } | undefined
        for (const page of ['first', 'later']) {
          const query = filteredBuildPageQuery('repo', 26, filters, cursor)
          const [explained] = await sql.unsafe(
            `EXPLAIN (ANALYZE, FORMAT JSON) ${query.sql}`,
            query.params,
          )
          const [scan, ...others] = scans(explained['QUERY PLAN'][0].Plan)
          const label = `${JSON.stringify(filters)} ${page}`
          expect({ label, index: scan?.['Index Name'], others: others.length }).toEqual({
            label,
            index: `build_listing_${index}`,
            others: 0,
          })
          expect({
            label,
            rows: scan!['Actual Rows'],
            removed: scan!['Rows Removed by Filter'] ?? 0,
          }).toEqual({
            label,
            rows: 26,
            removed: 0,
          })
          const rows = await sql.unsafe(query.sql, query.params)
          expect(rows).toHaveLength(26)
          cursor = {
            order: 'activeSince' in filters ? 'updated' : 'created',
            at: String(rows[24].cursor_at),
            slug: String(rows[24].slug),
          }
        }
      }
      // The merged listing walks only the partial merge-time index, in its
      // order, for every window.
      await sql.unsafe('UPDATE build_listing_facts SET merged_at = created_at WHERE merged')
      await sql.unsafe('ANALYZE')
      const [{ until }] = await sql.unsafe(
        "SELECT to_json(min(merged_at) + interval '3 hours') #>> '{}' AS until FROM build_listing_facts",
      )
      for (const window of [{}, { since }, { until: new Date(until).toISOString(), since }]) {
        let cursor: { order: 'merged'; at: string; slug: string } | undefined
        for (const page of ['first', 'later']) {
          const query = mergedBuildPageQuery('repo', 26, window, cursor)
          const [explained] = await sql.unsafe(
            `EXPLAIN (ANALYZE, FORMAT JSON) ${query.sql}`,
            query.params,
          )
          const plan = explained['QUERY PLAN'][0].Plan as PlanNode
          const [scan, ...others] = scans(plan)
          const label = `${JSON.stringify(window)} ${page}`
          const sorts = (node: PlanNode): number =>
            (node['Node Type'] === 'Sort' ? 1 : 0) +
            (node.Plans ?? []).reduce((sum, child) => sum + sorts(child), 0)
          expect({
            label,
            index: scan?.['Index Name'],
            others: others.length,
            sorts: sorts(plan),
            rows: scan?.['Actual Rows'],
            removed: scan?.['Rows Removed by Filter'] ?? 0,
          }).toEqual({
            label,
            index: 'build_listing_merged_at',
            others: 0,
            sorts: 0,
            rows: 26,
            removed: 0,
          })
          const rows = await sql.unsafe(query.sql, query.params)
          cursor = { order: 'merged', at: String(rows[24].cursor_at), slug: String(rows[24].slug) }
        }
      }
    } finally {
      await sql.close()
      await database.cleanup()
    }
  }, 60_000)

if (testUrl) {
  test('mixed-version persisted events retain opaque bytes and replay under catalog-specific checkpoints', async () => {
    const {
      newerFact,
      readBuildFacts,
      readBuildStreamSeed,
      readRepositoryFacts,
      deferMixedVersion,
    } = await import('@defrex/autobuild/testing')
    const { resolveReducerValue } = await import('@defrex/autobuild/store-adapter')
    const database = await isolatedDatabase()
    const store = await openPostgresBuildStore(database.url, new MemoryBlobStore())
    const sql = new SQL(database.url, { max: 1 })
    try {
      await store.createBuild(sampleBuildInput('mixed'))
      await store.append('mixed', sampleEventWrite('known'))
      const writeFuture = async (seq: number, classification: 'advisory' | 'decisive') => {
        const fact = newerFact(seq, classification)
        await sql`INSERT INTO events (build, seq, ts, actor, type, payload, compatibility) VALUES (${'mixed'}, ${seq}, ${fact.ts}::timestamptz, ${JSON.stringify(fact.actor)}::jsonb, ${fact.type}, ${JSON.stringify(fact.payload)}::jsonb, ${JSON.stringify(fact.compatibility)}::jsonb)`
      }
      const amended =
        await sql`UPDATE events SET payload = payload || '{"future":{"enabled":true}}'::jsonb WHERE build=${'mixed'} AND seq=1 RETURNING payload`
      expect(amended).toHaveLength(1)
      expect((await store.getEvents('mixed'))[0]!.payload as unknown).toHaveProperty('future', {
        enabled: true,
      })
      await writeFuture(2, 'advisory')
      expect((await readBuildFacts(store, 'mixed')).value.state.compatibility.unknownFacts).toBe(1)
      expect((await readBuildFacts(store, 'mixed')).value.state.compatibility.decisiveFacts).toBe(0)
      await writeFuture(3, 'decisive')
      const facts = (await readBuildFacts(store, 'mixed')).value
      expect(facts.state.compatibility.decisiveFacts).toBe(1)
      expect(facts.state.lastSeq).toBe(3)
      expect((await readBuildStreamSeed(store, 'mixed')).value.build.compatibility).toEqual(
        facts.state.compatibility,
      )
      const raw = (await store.getEvents('mixed'))[2]!
      expect(raw.type as string).toBe(newerFact(3).type)
      expect(raw.payload as unknown).toEqual(newerFact(3).payload)
      expect(raw.compatibility).toEqual(newerFact(3).compatibility)
      const resolved = resolveReducerValue(
        { kind: 'build', slug: 'mixed' },
        { reducer: 'buildReadFacts' },
      )
      await sql`UPDATE reducer_snapshots SET version=${resolved.reducer.version + 1}, state=${JSON.stringify({ future: true })}::jsonb WHERE reducer=${resolved.key}`
      const before =
        await sql`SELECT version,cursor,state FROM reducer_snapshots WHERE reducer=${resolved.key}`
      await writeFuture(4, 'decisive')
      expect((await readBuildFacts(store, 'mixed')).value.state.compatibility.decisiveFacts).toBe(2)
      expect(
        await sql`SELECT version,cursor,state FROM reducer_snapshots WHERE reducer=${resolved.key}`,
      ).toEqual(before)
      await Promise.all([deferMixedVersion(store, 'mixed'), deferMixedVersion(store, 'mixed')])
      expect(
        (await store.getEvents('mixed')).filter((e) => e.type === 'build.compatibility-deferred'),
      ).toHaveLength(1)
      await store.ensureRepo('mixed-repo')
      const fact = newerFact(1)
      await sql`INSERT INTO repo_events (repo, seq, ts, actor, type, payload, compatibility) VALUES (${'mixed-repo'}, 1, ${fact.ts}::timestamptz, ${JSON.stringify(fact.actor)}::jsonb, ${fact.type}, ${JSON.stringify(fact.payload)}::jsonb, ${JSON.stringify(fact.compatibility)}::jsonb)`
      expect(
        (await readRepositoryFacts(store, 'mixed-repo')).value.compatibility.decisiveFacts,
      ).toBe(1)
      // Invalid known data is corruption, rather than a compatibility miss.
      await sql`UPDATE events SET payload=${JSON.stringify({ id: 123 })}::jsonb WHERE build=${'mixed'} AND seq=1`
      await sql`DELETE FROM reducer_snapshots WHERE scope_key=${'mixed'}`
      await expect(readBuildFacts(store, 'mixed')).rejects.toThrow()
    } finally {
      await store.close()
      await sql.close()
      await database.cleanup()
    }
  })
}

if (testUrl)
  for (const order of ['older-first', 'newer-first']) {
    test(`PostgreSQL keeps equal-version catalogs independent after upgrade (${order})`, async () => {
      const { buildCreatedWrite, catalogIdentity, readBuildFacts, deferMixedVersion } =
        await import('@defrex/autobuild/testing')
      const { resolveReducerValue } = await import('@defrex/autobuild/store-adapter')
      const database = await isolatedDatabase()
      const store = await openPostgresBuildStore(database.url, new MemoryBlobStore())
      const sql = new SQL(database.url, { max: 1 })
      try {
        await store.createBuild(sampleBuildInput('supported'))
        await store.append('supported', buildCreatedWrite())
        const known = await store.getEvents('supported')
        const pause = await store.append('supported', {
          actor: { kind: 'human', user: 'fixture' },
          type: 'build.pause-requested',
          payload: {},
        })
        const scope = { kind: 'build', slug: 'supported' } as const
        const request = { reducer: 'buildReadFacts' }
        const current = resolveReducerValue(scope, request)
        const older = resolveReducerValue(
          scope,
          request,
          catalogIdentity({ 'build.created': 'decisive' }),
        )
        expect(older.reducer.version).toBe(current.reducer.version)
        const olderAcc = older.reducer.advance(older.reducer.initial(), known)
        olderAcc.build.compatibility = {
          unknownFacts: 1,
          decisiveFacts: 1,
          lastSeq: 2,
          decisiveBoundary: 2,
          types: ['build.pause-requested'],
          writerVersions: [pause.compatibility!.writerVersion],
          legacyVersionUnavailable: false,
          decisiveTypes: ['build.pause-requested'],
          decisiveWriterVersions: [pause.compatibility!.writerVersion],
          decisiveLegacyVersionUnavailable: false,
        }
        expect(older.entry.validate(olderAcc)).toBe(true)
        const installOlder = () =>
          sql`INSERT INTO reducer_snapshots (scope_kind,scope_key,reducer,version,cursor,state,updated_at) VALUES (${'build'},${'supported'},${older.key},${older.reducer.version},2,${JSON.stringify({ identity: older.identity, acc: olderAcc })}::jsonb,${new Date().toISOString()}::timestamptz)`
        if (order === 'older-first') await installOlder()
        expect(
          (await readBuildFacts(store, 'supported')).value.state.compatibility.decisiveFacts,
        ).toBe(0)
        if (order === 'newer-first') await installOlder()
        const before = await sql`SELECT * FROM reducer_snapshots WHERE reducer=${older.key}`
        expect(
          (await readBuildFacts(store, 'supported')).value.state.compatibility.unknownFacts,
        ).toBe(0)
        expect(await deferMixedVersion(store, 'supported')).toBe(false)
        expect(await sql`SELECT * FROM reducer_snapshots WHERE reducer=${older.key}`).toEqual(
          before,
        )
        const rows = await sql`SELECT reducer FROM reducer_snapshots WHERE scope_key=${'supported'}`
        expect(rows.map((row: { reducer: string }) => row.reducer).sort()).toEqual(
          [older.key, current.key].sort(),
        )
      } finally {
        await store.close()
        await sql.close()
        await database.cleanup()
      }
    })
  }

if (testUrl)
  test('dispatcher credential deletion and bounded indexed pruning isolate project and purpose', async () => {
    const database = await isolatedDatabase()
    const sql = new SQL(database.url)
    try {
      const { PostgresCredentialStore } = await import('./credentials')
      const { PostgresProjectRegistry } = await import('./projects')
      const projects = new PostgresProjectRegistry(sql)
      const repo = 'https://github.com/acme/cron'
      const other = 'https://github.com/acme/other'
      await projects.add(repo, 'test')
      await projects.add(other, 'test')
      const credentials = new PostgresCredentialStore(sql, projects)
      const owner = await credentials.issue(repo, 'owner')
      const overlap = await credentials.issue(repo, 'overlap', { purpose: 'dispatcher' })
      const foreign = await credentials.issue(other, 'foreign', { purpose: 'dispatcher' })
      const exact = await credentials.issue(repo, 'tick', { purpose: 'dispatcher' })
      expect(await credentials.deleteDispatcherCredential(repo, owner.credential.id)).toBe(0)
      expect(await credentials.deleteDispatcherCredential(repo, foreign.credential.id)).toBe(0)
      expect(
        await credentials.deleteDispatcherCredential(
          'git@github.com:acme/cron.git',
          exact.credential.id,
        ),
      ).toBe(1)
      expect(await credentials.authenticate(exact.token, new Date())).toBeNull()
      const cutoff = new Date()
      // Seed a historical backlog without minting 250 live secrets.
      await sql`INSERT INTO project_credentials (id, digest, repo, created_at, created_by, purpose, expires_at, revoked_at)
      SELECT md5(n::text), repeat('a', 64), ${repo}, ${cutoff.toISOString()}, 'legacy', 'dispatcher',
        CASE WHEN n <= 125 THEN ${cutoff.toISOString()}::timestamptz ELSE NULL END,
        CASE WHEN n > 125 THEN ${cutoff.toISOString()}::timestamptz ELSE NULL END
      FROM generate_series(1,250) n`
      // Owner and another project's expired rows must survive both sweeps.
      await sql`UPDATE project_credentials SET expires_at = ${cutoff.toISOString()}
      WHERE id IN (${owner.credential.id}, ${foreign.credential.id})`
      expect(await credentials.pruneDispatcherCredentials(repo, cutoff)).toBe(100)
      expect(await credentials.pruneDispatcherCredentials(repo, cutoff)).toBe(100)
      expect(await credentials.pruneDispatcherCredentials(repo, cutoff)).toBe(50)
      expect(await credentials.pruneDispatcherCredentials(repo, cutoff)).toBe(0)
      expect((await credentials.list(repo)).map((row) => row.id).sort()).toEqual(
        [owner.credential.id, overlap.credential.id].sort(),
      )
      expect(await credentials.list(other)).toHaveLength(1)
      expect(await credentials.authenticate(overlap.token, cutoff)).not.toBeNull()
      // Force index consideration to prove both candidate predicates have matching partial indexes.
      await sql`SET enable_seqscan = off`
      for (const column of ['expires_at', 'revoked_at']) {
        const plan = await sql.unsafe(
          `EXPLAIN SELECT id FROM project_credentials WHERE repo = '${repo}' AND purpose = 'dispatcher' AND ${column} <= now() ORDER BY ${column}, id LIMIT 100`,
        )
        expect(JSON.stringify(plan)).toContain(
          column === 'expires_at'
            ? 'dispatcher_credentials_expiry'
            : 'dispatcher_credentials_revoked',
        )
      }
    } finally {
      await sql.close()
      await database.cleanup()
    }
  })

if (testUrl)
  test('placement publication serializes independent connections, persists canonical values and fences old generations', async () => {
    const database = await isolatedDatabase()
    const sql = new SQL(database.url)
    const { MemoryBlobStore } = await import('@defrex/autobuild/plugin-sdk')
    const { PostgresProjectRegistry } = await import('./projects')
    const { withHostedProjectContext, rememberProjectGeneration } = await import(
      './request-context'
    )
    const first = await openPostgresBuildStore(database.url, new MemoryBlobStore())
    const second = await openPostgresBuildStore(database.url, new MemoryBlobStore())
    try {
      const projects = new PostgresProjectRegistry(sql)
      const repo = 'https://github.com/acme/placement'
      await projects.add(repo, 'test')
      const hosted = { hosted: true, origin: 'https://store.test' } as const
      const known = { status: 'known', placement: hosted } as const
      expect(
        await Promise.all([
          first.syncDispatchPlacement(repo, hosted),
          second.syncDispatchPlacement(repo, hosted),
        ]),
      ).toEqual([known, known])
      expect(await first.getRepoHighWater(repo)).toBe(1)
      for (let i = 0; i < 3; i++) {
        await Promise.all([
          first.syncDispatchPlacement(repo, { hosted: false }),
          second.syncDispatchPlacement(repo, hosted),
        ])
        const log = await first.getRepoEvents(repo)
        expect(
          (await second.getRepoStateEvents(repo)).filter(
            (event) => event.type === 'dispatcher.placement-set',
          ),
        ).toEqual(log.filter((event) => event.type === 'dispatcher.placement-set').slice(-1))
        expect(
          (await second.getReducerValue({ kind: 'repo', repo }, { reducer: 'dispatchPlacement' }))
            .value,
        ).toEqual({ status: 'known', placement: log.at(-1)!.payload })
        for (let j = 1; j < log.length; j++)
          expect(log[j]!.payload).not.toEqual(log[j - 1]!.payload)
      }
      const before = await first.getRepoHighWater(repo)
      const final = (await first.getRepoEvents(repo)).at(-1)!.payload as typeof hosted
      await Promise.all([
        first.syncDispatchPlacement(repo, final),
        second.syncDispatchPlacement(repo, final),
      ])
      expect(await first.getRepoHighWater(repo)).toBe(before)
      const [generation] = await sql`SELECT generation FROM project_generations WHERE repo=${repo}`
      await withHostedProjectContext(async () => {
        rememberProjectGeneration(repo, String(generation.generation))
        await projects.remove(repo, 'test')
        await projects.add(repo, 'test')
        await expect(first.syncDispatchPlacement(repo, { hosted: false })).rejects.toThrow(
          'project not registered',
        )
      })
      expect(await first.getRepoHighWater(repo)).toBe(before)
    } finally {
      await first.close()
      await second.close()
      await sql.close()
      await database.cleanup()
    }
  })
test.skipIf(!testUrl)(
  'hosted pages, exact seeds, durable restart and checkpoint failures',
  async () => {
    const { CursorTooOldError, IncompleteEventReadError, CheckpointIntegrityError } = await import(
      '@defrex/autobuild/store-adapter'
    )
    const database = await isolatedDatabase()
    const sql = new SQL(database.url, { max: 2 })
    const store = new PostgresBuildStore(new SQL(database.url, { max: 4 }), {
      blobs: new MemoryBlobStore(),
    })
    try {
      await store.ensureRepo('bounded')
      await store.createBuild(sampleBuildInput('bounded', { repo: 'bounded' }))
      await sql`INSERT INTO events(build,seq,ts,actor,type,payload) SELECT 'bounded',n,now(),' {"kind":"kernel"}'::jsonb,'build.paused','{}'::jsonb FROM generate_series(1,1100) n`
      await sql`INSERT INTO repo_events(repo,seq,ts,actor,type,payload) SELECT 'bounded',n,now(),'{"kind":"human","user":"budget"}'::jsonb,'dispatcher.intake-set','{"enabled":true}'::jsonb FROM generate_series(1,1100) n`
      const page = await store.getBuildEventPage('bounded')
      expect(page.events).toHaveLength(256)
      expect(page.cursor).toBe(256)
      expect(page.hasMore).toBe(true)
      await expect(store.getEvents('bounded')).rejects.toBeInstanceOf(IncompleteEventReadError)
      await expect(store.getRepoEvents('bounded', 99)).rejects.toBeInstanceOf(CursorTooOldError)
      expect(await store.getRepoEvents('bounded', 100)).toHaveLength(1000)
      const scopes = [
        { kind: 'build', slug: 'bounded' },
        { kind: 'repo', repo: 'bounded' },
      ] as const
      const seeds = await Promise.all(
        scopes.flatMap((scope) =>
          Array.from({ length: 4 }, () => store.getStreamSeed(scope, 1093)),
        ),
      )
      expect(seeds.every((seed) => seed.cursor === 1093)).toBe(true)
      expect((await sql`SELECT count(*) AS count FROM stream_seed_checkpoints`)[0]!.count).toBe(
        '2002',
      )
      const restarted = new PostgresBuildStore(new SQL(database.url, { max: 1 }), {
        blobs: new MemoryBlobStore(),
      })
      try {
        expect(await restarted.getStreamSeed(scopes[0], 1093)).toEqual(seeds[0]!)
      } finally {
        await restarted.close()
      }
      await sql`DELETE FROM stream_seed_checkpoints WHERE scope_kind='build' AND scope_key='bounded' AND cursor=1093`
      await expect(store.getStreamSeed(scopes[0], 1093)).rejects.toBeInstanceOf(
        CheckpointIntegrityError,
      )
      // Missing derived history never blocks an authoritative append.
      expect((await store.append('bounded', sampleEventWrite('still-writable'))).seq).toBe(1101)
      await sql.unsafe(
        `CREATE FUNCTION fail_seed_publish() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'seed publication unavailable'; END $$; CREATE TRIGGER fail_seed_publish BEFORE INSERT ON stream_seed_checkpoints FOR EACH ROW EXECUTE FUNCTION fail_seed_publish()`,
      )
      await expect(store.getStreamSeed(scopes[0], 1101)).rejects.toThrow(
        'seed publication unavailable',
      )
      expect(
        (
          await sql`SELECT cursor FROM reducer_snapshots WHERE scope_kind='build' AND scope_key='bounded'`
        )[0]!.cursor,
      ).toBe('1100')
      expect((await store.append('bounded', sampleEventWrite('still-writable-again'))).seq).toBe(
        1102,
      )
    } finally {
      await store.close()
      await sql.close()
      await database.cleanup()
    }
  },
)

test.skipIf(!testUrl)(
  'seed generations support old/new/old readers and permanent indexed retirement',
  async () => {
    const { RetiredSeedGenerationError, resolveReducerValue } = await import(
      '@defrex/autobuild/store-adapter'
    )
    const database = await isolatedDatabase()
    const sql = new SQL(database.url)
    const store = new PostgresBuildStore(new SQL(database.url, { max: 4 }), {
      blobs: new MemoryBlobStore(),
    })
    const { entry } = resolveReducerValue(
      { kind: 'repo', repo: 'generations' },
      { reducer: 'repositoryAttention' },
    )
    const create = entry.create
    try {
      await store.ensureRepo('generations')
      const scope = { kind: 'repo', repo: 'generations' } as const
      const old = await store.getStreamSeed(scope, 0)
      const oldReducer = create({})
      entry.create = () => ({ ...oldReducer, version: oldReducer.version + 1 })
      await store.getStreamSeed(scope, 0)
      await store.appendRepo('generations', {
        actor: { kind: 'human', user: 'new' },
        type: 'dispatcher.intake-set',
        payload: { enabled: false },
      })
      await store.getStreamSeed(scope, 1)
      entry.create = create
      expect(await store.getStreamSeed(scope, 0)).toEqual(old)
      await store.appendRepo('generations', {
        actor: { kind: 'human', user: 'old' },
        type: 'dispatcher.intake-set',
        payload: { enabled: true },
      })
      expect((await store.getStreamSeed(scope, 2)).cursor).toBe(2)
      entry.create = () => ({ ...oldReducer, version: oldReducer.version + 2 })
      await store.getStreamSeed(scope, 2)
      entry.create = create
      await expect(store.getStreamSeed(scope, 2)).rejects.toBeInstanceOf(RetiredSeedGenerationError)
      // Retired processes can still append, but never re-admit their seed identity.
      await store.appendRepo('generations', {
        actor: { kind: 'human', user: 'old' },
        type: 'dispatcher.intake-set',
        payload: { enabled: false },
      })
      await expect(store.getStreamSeed(scope, 3)).rejects.toBeInstanceOf(RetiredSeedGenerationError)
      entry.create = () => ({ ...oldReducer, version: oldReducer.version + 1 })
      expect((await store.getStreamSeed(scope, 3)).cursor).toBe(3)
      expect(
        (await sql`SELECT count(*) AS n FROM stream_seed_generations WHERE retired`)[0]!.n,
      ).toBe('1')
      expect(
        (await sql`SELECT count(*) AS n FROM stream_seed_generations WHERE NOT retired`)[0]!.n,
      ).toBe('2')
    } finally {
      entry.create = create
      await store.close()
      await sql.close()
      await database.cleanup()
    }
  },
)

if (testUrl)
  describe('PostgreSQL rollup advances on a small pool (SPEC §7.7)', () => {
    const repo = 'rollup/pg'
    const scope = { kind: 'rollup', repo } as const
    const request = { reducer: 'stepDurations', args: { outcome: 'all' }, read: { window: 'all' } }
    const kernel = { kind: 'kernel' } as const
    const agent = { kind: 'agent', role: 'plan', session: 's' } as const

    async function plan(store: PostgresBuildStore, slug: string, round: number) {
      await store.append(slug, { actor: kernel, type: 'plan.started', payload: { round } })
      await store.append(slug, {
        actor: agent,
        type: 'plan.completed',
        payload: { round, artifact: { kind: 'plan', rev: 0 } },
      })
    }
    async function seed(store: PostgresBuildStore, count: number) {
      for (let i = 0; i < count; i++) {
        await store.createBuild({ slug: `rollup-${i}`, repo })
        await plan(store, `rollup-${i}`, 1)
      }
    }
    const planCount = (value: unknown) =>
      (value as { steps: { step: string; count: number }[] }).steps.find((s) => s.step === 'plan')
        ?.count

    async function savedRows(url: string) {
      const raw = new SQL(url)
      try {
        const [rollups] =
          await raw`SELECT COUNT(*)::int AS n FROM reducer_snapshots WHERE scope_kind='rollup' AND scope_key=${repo}`
        // The only named values these builds have are their saved timelines.
        const timelines = await raw`SELECT scope_key FROM reducer_snapshots WHERE scope_kind='build'
          AND scope_key LIKE 'rollup-%' AND reducer LIKE 'value.v2.%'`
        return { rollups: Number(rollups!.n), timelines: timelines.length }
      } finally {
        await raw.close()
      }
    }

    test('a cold and an incremental advance complete on a single-connection pool', async () => {
      const database = await isolatedDatabase()
      const store = new PostgresBuildStore(new SQL(database.url, { max: 1 }), {
        blobs: new MemoryBlobStore(),
      })
      try {
        await seed(store, 5)
        expect(planCount((await store.getReducerValue(scope, request)).value)).toBe(5)
        await plan(store, 'rollup-2', 2)
        expect(planCount((await store.getReducerValue(scope, request)).value)).toBe(6)
        expect(await savedRows(database.url)).toEqual({ rollups: 1, timelines: 5 })
      } finally {
        await store.close()
        await database.cleanup()
      }
    }, 20_000)

    test('four concurrent cold readers on a two-connection pool agree and query the feed once', async () => {
      const database = await isolatedDatabase()
      const store = new PostgresBuildStore(new SQL(database.url, { max: 2 }), {
        blobs: new MemoryBlobStore(),
      })
      try {
        await seed(store, 5)
        const feedFrom: string[] = []
        const feed = Reflect.get(store, 'changedBuildsOn').bind(store)
        Reflect.set(store, 'changedBuildsOn', (q: unknown, target: string, since: string) => {
          feedFrom.push(since)
          return feed(q, target, since)
        })
        const answers = await Promise.all(
          Array.from({ length: 4 }, () => store.getReducerValue(scope, request)),
        )
        for (const answer of answers) {
          expect(answer.value).toEqual(answers[0]!.value)
          expect(planCount(answer.value)).toBe(5)
        }
        expect(feedFrom).toEqual(['0'])
        expect(await savedRows(database.url)).toEqual({ rollups: 1, timelines: 5 })
      } finally {
        await store.close()
        await database.cleanup()
      }
    }, 20_000)
  })

/** The wake index's rows, wake positions aside, in comparable form. */
async function wakeIndexRows(sql: SQL) {
  const plain = (row: Record<string, unknown>) =>
    Object.fromEntries(
      Object.entries(row).map(([key, value]) => [
        key,
        value instanceof Date
          ? value.toISOString()
          : typeof value === 'bigint'
            ? String(value)
            : value,
      ]),
    )
  const facts: Record<string, unknown>[] =
    await sql`SELECT * FROM build_dispatch_facts ORDER BY slug`
  return {
    facts: facts.map(({ wake_position: _, ...row }) => ({
      ...plain(row),
      // A node that never wrote an optimization fact has no state either
      // way; only a current append stamps its fold version.
      ...(row.optimization_state === null && row.optimization_written_through === null
        ? { optimization_version: null, optimization_folded_through: null }
        : {}),
    })),
    readiness: (await sql`SELECT * FROM repo_readiness ORDER BY repo`).map(plain),
    targets: (await sql`SELECT * FROM build_node_targets ORDER BY slug, node`).map(plain),
    attachments: (await sql`SELECT * FROM build_pending_attachments ORDER BY slug`).map(plain),
    rejections: (await sql`SELECT * FROM build_pending_rejections ORDER BY slug`).map(plain),
    observations: (await sql`SELECT * FROM node_poll_observations ORDER BY slug, type`).map(plain),
    published: (await sql`SELECT * FROM build_published_shas ORDER BY slug, sha`).map(plain),
    landings: (await sql`SELECT * FROM build_landing_facts ORDER BY slug`).map(plain),
    transports: (await sql`SELECT * FROM build_landing_transports ORDER BY slug, identity`).map(
      plain,
    ),
  }
}

/** Every landing answer for the seeded history, and the revision's sign. */
async function landingAnswers(store: PostgresBuildStore) {
  const slugs = (await store.listBuildsForRepo('repo')).map((record) => record.slug)
  return {
    confirmed: await store.listLandings('repo', { slugs }),
    unrecorded: await store.listLandings('repo', { unrecordedNodes: true }),
    landed: (await store.getRepoLandingRevision('repo')) !== '0',
  }
}

const DROP_LANDINGS =
  'DROP TABLE build_landing_transports, build_landing_facts, repo_landing_revisions'

if (testUrl)
  test('the wake index backfill matches its triggers and initializes wake positions once', async () => {
    const { manualClock, seedWakeHistory } = await import('@defrex/autobuild/testing')
    const database = await isolatedDatabase()
    const sql = new SQL(database.url)
    const clock = manualClock()
    const store = await openPostgresBuildStore(database.url, new MemoryBlobStore(), { clock })
    try {
      const { quietLast } = await seedWakeHistory(store, clock, 'repo')
      const maintained = await wakeIndexRows(sql)
      const changeHead = await store.getRepoChangePosition('repo')
      const changed: { slug: string; position: string }[] =
        await sql`SELECT slug, position::text AS position FROM build_change_positions`
      const triggers: { name: string; table: string }[] = await sql`SELECT t.tgname AS name,
          c.relname AS "table" FROM pg_trigger t JOIN pg_class c ON c.oid = t.tgrelid
        WHERE NOT t.tgisinternal AND c.relnamespace = current_schema()::regnamespace
          AND t.tgname LIKE 'ab\\_dispatch\\_%'`
      for (const { name, table } of triggers)
        await sql.unsafe(`DROP TRIGGER "${name}" ON "${table}"`)
      await sql.unsafe(`DROP TABLE build_pending_attachments, build_pending_rejections,
        node_poll_observations, build_node_targets, build_published_shas, build_dispatch_facts, repo_wake_positions`)
      await sql.unsafe('DROP TABLE repo_readiness')
      await sql.unsafe(DROP_LANDINGS)
      await migratePostgres(database.url)
      expect(await wakeIndexRows(sql)).toEqual(maintained)
      // A build last written by a quiet type starts at 0, every other at its
      // change position; the head is their greatest and the counter never moves.
      const wake = async () =>
        Object.fromEntries(
          (
            (await sql`SELECT slug, wake_position::text AS position FROM build_dispatch_facts`) as {
              slug: string
              position: string
            }[]
          ).map(({ slug, position }) => [slug, position]),
        )
      const expected = Object.fromEntries(
        changed.map(({ slug, position }) => [slug, quietLast.includes(slug) ? '0' : position]),
      )
      expect(await wake()).toEqual(expected)
      const greatest = Object.values(expected).reduce(
        (max, position) => (BigInt(position) > max ? BigInt(position) : max),
        0n,
      )
      expect(await store.getRepoWakeHead('repo')).toBe(String(greatest))
      expect(await store.getRepoChangePosition('repo')).toBe(changeHead)
      // Rerunning migrate changes nothing.
      await migratePostgres(database.url)
      expect(await wakeIndexRows(sql)).toEqual(maintained)
      expect(await wake()).toEqual(expected)
    } finally {
      await store.close()
      await sql.close()
      await database.cleanup()
    }
  })

for (const version of [1, 2, 3, 4] as const)
  if (testUrl)
    test(`a version-${version} wake index upgrades once to current facts`, async () => {
      const { manualClock, seedWakeHistory } = await import('@defrex/autobuild/testing')
      const { DISPATCH_FACTS_TRIGGER_VERSION } = await import('./wake-index')
      const database = await isolatedDatabase()
      const sql = new SQL(database.url)
      const clock = manualClock()
      const store = await openPostgresBuildStore(database.url, new MemoryBlobStore(), { clock })
      try {
        await seedWakeHistory(store, clock, 'repo')
        // A version-3 database keeps its idle slot verdicts: its v3 facts are
        // not backfilled again.
        if (version >= 3) {
          const { builds } = await store.listBuildsChangedSince('repo', '0')
          const open = builds.find((build) => build.slug === 'h-open')!
          expect(await store.recordSlotIdle('repo', 'h-open', { ...open, rules: 'r' })).toBe(true)
        }
        const readiness = await store.getRepoReadiness('repo')
        expect(readiness.everNode).toBe(true)
        expect(readiness.head).not.toBe('0')
        const maintained = await wakeIndexRows(sql)
        const answers = await landingAnswers(store)
        expect(answers.confirmed.map((landing) => landing.slug)).toEqual(['h-landed', 'h-merged'])
        expect(answers.unrecorded.map((landing) => landing.slug)).toEqual(['h-unrecorded'])
        expect(answers.landed).toBe(true)
        expect(maintained.published.length).toBeGreaterThan(0)
        const wake = async () =>
          (await sql`SELECT slug, wake_position::text AS wake, work, due_at
          FROM build_dispatch_facts ORDER BY slug`) as unknown[]
        const before = await wake()
        const heads = [
          await store.getRepoWakeHead('repo'),
          await store.getRepoChangePosition('repo'),
        ]
        const triggers: { name: string; table: string }[] = await sql`SELECT t.tgname AS name,
          c.relname AS "table" FROM pg_trigger t JOIN pg_class c ON c.oid = t.tgrelid
        WHERE NOT t.tgisinternal AND c.relnamespace = current_schema()::regnamespace
          AND t.tgname LIKE 'ab\\_dispatch\\_%'`
        for (const { name, table } of triggers)
          await sql.unsafe(`DROP TRIGGER "${name}" ON "${table}"`)
        await sql.unsafe('DROP TABLE repo_readiness')
        if (version < 4) await sql.unsafe(DROP_LANDINGS)
        if (version < 3)
          await sql.unsafe(`DROP TABLE build_node_targets;
        ALTER TABLE build_dispatch_facts DROP COLUMN wait_pending, DROP COLUMN wait_id,
          DROP COLUMN wait_escalation, DROP COLUMN pr_live, DROP COLUMN node_target,
          DROP COLUMN slot_idle_rules`)
        if (version === 1)
          await sql.unsafe(`DROP TABLE build_published_shas;
          ALTER TABLE build_dispatch_facts DROP COLUMN own_branch, DROP COLUMN ticket_source,
            DROP COLUMN ticket_id`)
        await sql.unsafe(`CREATE TRIGGER ab_dispatch_legacy_v${version} AFTER INSERT ON builds
        FOR EACH ROW EXECUTE FUNCTION ab_dispatch_lease_v${DISPATCH_FACTS_TRIGGER_VERSION}()`)
        await migratePostgres(database.url)
        expect(await wakeIndexRows(sql)).toEqual(maintained)
        expect(await store.getRepoReadiness('repo')).toEqual(readiness)
        expect(await landingAnswers(store)).toEqual(answers)
        expect(await wake()).toEqual(before)
        expect([
          await store.getRepoWakeHead('repo'),
          await store.getRepoChangePosition('repo'),
        ]).toEqual(heads)
      } finally {
        await store.close()
        await sql.close()
        await database.cleanup()
      }
    })

if (testUrl)
  test('an idle verdict and a concurrent append wait in one lock order and never deadlock', async () => {
    const { DISPATCHER } = await import('@defrex/autobuild/testing')
    const database = await isolatedDatabase()
    const sql = new SQL(database.url)
    const store = await openPostgresBuildStore(database.url, new MemoryBlobStore())
    const repo = 'repo'
    const position = async () =>
      (await store.listBuildsChangedSince(repo, '0')).builds.find((b) => b.slug === 'b')!.position
    const candidates = async (rules: string) =>
      (await store.listWorkBuilds(repo, { slotCandidates: rules })).map((build) => build.slug)
    // Resolves once some backend of this database waits on a row lock.
    const blocked = async () => {
      for (let i = 0; i < 500; i++) {
        const [row] = (await sql`SELECT count(*)::int AS n FROM pg_stat_activity
          WHERE datname = current_database() AND wait_event_type = 'Lock'`) as { n: number }[]
        if (row!.n > 0) return
        await Bun.sleep(20)
      }
      throw new Error('no backend ever waited on a lock')
    }
    const holding = <T>(body: (tx: SQL) => Promise<T>) => {
      let release!: () => void
      const gate = new Promise<void>((resolve) => {
        release = resolve
      })
      let held!: () => void
      const ready = new Promise<void>((resolve) => {
        held = resolve
      })
      const done = sql.begin(async (tx) => {
        const result = await body(tx as unknown as SQL)
        held()
        await gate
        return result
      })
      return { ready, release, done }
    }
    try {
      await store.createBuild({ slug: 'b', repo })
      const first = await position()
      expect(await store.recordSlotIdle(repo, 'b', { position: first, rules: 'r1' })).toBe(true)

      // An uncommitted append (any writer, here a raw insert) holds the facts
      // and position rows; the verdict waits for it and then sees the move.
      const append = holding(
        (tx) => tx`INSERT INTO events (build, seq, ts, actor, type, payload)
          VALUES ('b', 1, now(), ${DISPATCHER}, 'build.priority-set', ${{ priority: 'urgent' }})`,
      )
      await append.ready
      const verdict = store.recordSlotIdle(repo, 'b', { position: first, rules: 'r2' })
      await blocked()
      append.release()
      await append.done
      expect(await verdict).toBe(false)
      expect(await candidates('r1')).toEqual(['b'])
      expect(await candidates('r2')).toEqual(['b'])

      // A verdict holding the facts row: a quiet append waits for it, then
      // moves the position and erases the verdict.
      const second = await position()
      expect(await store.recordSlotIdle(repo, 'b', { position: second, rules: 'r1' })).toBe(true)
      expect(await candidates('r1')).toEqual([])
      const lock = holding(
        (tx) => tx`SELECT 1 FROM build_dispatch_facts WHERE slug = 'b' FOR UPDATE`,
      )
      await lock.ready
      const quiet = store.append('b', {
        actor: DISPATCHER,
        type: 'target.distance',
        payload: { branch: 'main', sha: 'a'.repeat(40), head: 'b'.repeat(40), count: 1 },
      } as never)
      await blocked()
      lock.release()
      await lock.done
      await quiet
      expect(await position()).not.toBe(second)
      expect(await store.recordSlotIdle(repo, 'b', { position: second, rules: 'r1' })).toBe(false)
      expect(await candidates('r1')).toEqual(['b'])
    } finally {
      await store.close()
      await sql.close()
      await database.cleanup()
    }
  })

if (testUrl)
  test('slot candidates read three ranges of the slot index, never the idle population', async () => {
    const { SLOT_CANDIDATES_SQL } = await import('./wake-index')
    const database = await isolatedDatabase()
    const sql = new SQL(database.url)
    const store = await openPostgresBuildStore(database.url, new MemoryBlobStore())
    try {
      const idle = 2000
      await sql`INSERT INTO builds (slug, repo, created_at, updated_at)
        SELECT 'idle-' || lpad(i::text, 4, '0'), 'repo', now(), now() FROM generate_series(1, ${idle}) i`
      await store.createBuild({ slug: 'candidate', repo: 'repo' })
      await sql`UPDATE build_dispatch_facts SET slot_idle_rules = 'r' WHERE slug LIKE 'idle-%'`
      await sql`ANALYZE build_dispatch_facts`
      expect(
        (await store.listWorkBuilds('repo', { slotCandidates: 'r' })).map((build) => build.slug),
      ).toEqual(['candidate'])
      const [row] = (await sql.begin(async (tx) => {
        await tx`SET LOCAL enable_seqscan = off`
        return tx.unsafe(`EXPLAIN (ANALYZE, FORMAT JSON) ${SLOT_CANDIDATES_SQL}`, ['repo', 'r'])
      })) as { 'QUERY PLAN': unknown }[]
      const scans: Record<string, unknown>[] = []
      const visit = (node: Record<string, unknown>) => {
        if (node['Relation Name'] === 'build_dispatch_facts') scans.push(node)
        for (const child of (node.Plans as Record<string, unknown>[] | undefined) ?? [])
          visit(child)
      }
      const plan = row!['QUERY PLAN']
      visit((typeof plan === 'string' ? JSON.parse(plan) : plan)[0].Plan)
      expect(scans).toHaveLength(3)
      for (const scan of scans) {
        expect(scan['Index Name']).toBe('build_dispatch_slot')
        expect(String(scan['Index Cond'])).toContain('slot_idle_rules')
        expect(String(scan.Filter ?? '')).not.toContain('slot_idle_rules')
        expect(scan['Rows Removed by Filter'] ?? 0).toBe(0)
      }
      // Only the candidate's index entry is fetched, never the idle ones.
      expect(scans.reduce((sum, scan) => sum + Number(scan['Actual Rows']), 0)).toBe(1)
    } finally {
      await store.close()
      await sql.close()
      await database.cleanup()
    }
  })

if (testUrl)
  test('raw writers keep the wake index exact, leases included', async () => {
    const { checkRawWakeWriters, DISPATCHER, manualClock } = await import(
      '@defrex/autobuild/testing'
    )
    const database = await isolatedDatabase()
    const sql = new SQL(database.url)
    const clock = manualClock()
    const store = await openPostgresBuildStore(database.url, new MemoryBlobStore(), { clock })
    try {
      await checkRawWakeWriters(
        store,
        clock,
        (slug, seq, type, payload) =>
          sql`INSERT INTO events (build, seq, ts, actor, type, payload)
            VALUES (${slug}, ${seq}, ${clock().toISOString()}, ${DISPATCHER}, ${type}, ${payload})`,
      )
      await sql`UPDATE builds SET lease_holder = 'old', lease_expires_at = '2026-07-15T13:00:00Z'
        WHERE slug = 'raw'`
      const leased = (await store.listWorkBuilds('work/raw')).find((build) => build.slug === 'raw')
      expect(leased?.due).toEqual({ lease: '2026-07-15T13:00:00.000Z' })
    } finally {
      await store.close()
      await sql.close()
      await database.cleanup()
    }
  })

if (testUrl)
  test('webhook lookups range-scan only matching work builds among 10,000 finished ones', async () => {
    const { workBuildsQuery } = await import('./wake-index')
    const database = await isolatedDatabase()
    const sql = new SQL(database.url)
    try {
      await migratePostgres(database.url)
      // Every build shares the branch, ticket and a published SHA; all but
      // one leave the work set, which moves their published rows' flag too.
      const sha = 'd'.repeat(40)
      await sql.unsafe(`INSERT INTO builds(slug, repo, ticket, branch, created_at, updated_at)
        SELECT 's' || lpad(g::text, 6, '0'), 'repo', '{"source":"github","id":"42"}'::jsonb,
          'ab/shared', now(), now() FROM generate_series(0, 10000) g`)
      await sql.unsafe(`INSERT INTO build_published_shas(slug, repo, sha, work)
        SELECT slug, repo, '${sha}', work FROM build_dispatch_facts`)
      await sql.unsafe("UPDATE build_dispatch_facts SET is_open = false WHERE slug <> 's000000'")
      expect((await sql`SELECT count(*)::int AS n FROM build_published_shas WHERE work`)[0].n).toBe(
        1,
      )
      await sql.unsafe('ANALYZE')
      type PlanNode = Record<string, unknown> & { Plans?: PlanNode[] }
      const scans = (node: PlanNode): PlanNode[] => [
        ...(node['Index Name'] !== undefined || node['Relation Name'] !== undefined ? [node] : []),
        ...(node.Plans ?? []).flatMap(scans),
      ]
      for (const [index, query] of [
        ['build_dispatch_own_branch', { kind: 'branch', value: 'ab/shared' }],
        ['build_dispatch_ticket', { kind: 'ticket', value: { source: 'github', id: '42' } }],
        ['build_published_sha_work', { kind: 'publishedSha', value: sha }],
      ] as const) {
        const { sql: text, params } = workBuildsQuery('repo', query)
        const [explained] = await sql.unsafe(`EXPLAIN (ANALYZE, FORMAT JSON) ${text}`, params)
        const visited = scans(explained['QUERY PLAN'][0].Plan).map((scan) => ({
          index: scan['Index Name'],
          rows: scan['Actual Rows'],
          removed: scan['Rows Removed by Filter'] ?? 0,
        }))
        expect({ index, first: visited[0] }).toEqual({
          index,
          first: { index, rows: 1, removed: 0 },
        })
        expect(visited.every((scan) => scan.rows === 1 && scan.removed === 0)).toBe(true)
        expect((await sql.unsafe(text, params)).map((row: { slug: string }) => row.slug)).toEqual([
          's000000',
        ])
      }
    } finally {
      await sql.close()
      await database.cleanup()
    }
  }, 30_000)

if (testUrl)
  test('wake reads use the wake and partial work indexes', async () => {
    const { WAKE_FEED_SQL, relatedBuildsQuery, workBuildsQuery } = await import('./wake-index')
    const database = await isolatedDatabase()
    const sql = new SQL(database.url)
    try {
      const plans: [string, string, unknown[]][] = [
        ['build_dispatch_wake', WAKE_FEED_SQL, ['repo', '0']],
        ...(
          [
            ['build_dispatch_work', { kind: 'all' }],
            ['build_dispatch_due', { kind: 'dueBy', value: '2026-07-15T12:00:00.000Z' }],
            ['build_dispatch_pr', { kind: 'prNumber', value: 7 }],
            ['build_dispatch_sha', { kind: 'headSha', value: 'a' }],
            ['build_dispatch_branch', { kind: 'targetBranch', value: 'main' }],
            ['build_dispatch_execution', { kind: 'execution', value: true }],
            ['build_dispatch_ticket_wait', { kind: 'ticketWait', value: true }],
            ['build_dispatch_node', { kind: 'node', value: true }],
            ['build_dispatch_open_pr', { kind: 'openPr', value: true }],
          ] as const
        ).map(([index, query]): [string, string, unknown[]] => {
          const { sql: text, params } = workBuildsQuery('repo', query)
          return [index, text, params]
        }),
        ...(
          [
            ['build_node_targets_node', { kind: 'childrenOf', value: 'n' }],
            ['build_dispatch_related_ticket', { kind: 'ticketId', value: 't' }],
          ] as const
        ).map(([index, query]): [string, string, unknown[]] => {
          const { sql: text, params } = relatedBuildsQuery('repo', query)
          return [index, text, params]
        }),
      ]
      for (const [index, text, params] of plans) {
        const plan = await sql.begin(async (tx) => {
          await tx`SET LOCAL enable_seqscan = off`
          return (await tx.unsafe(`EXPLAIN ${text}`, params)) as { 'QUERY PLAN': string }[]
        })
        expect(plan.map((row) => row['QUERY PLAN']).join('\n')).toContain(index)
      }
    } finally {
      await sql.close()
      await database.cleanup()
    }
  })
