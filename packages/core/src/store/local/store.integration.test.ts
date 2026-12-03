import { temporaryDirectories } from '../../testing/temp-directories'
import { repositoryReadFactsReducer } from '../../kernel/read-facts'
import { validateReducerValue } from '../reducer-value-validation'
/**
 * SqliteBuildStore against the shared BuildStore contract (SPEC §7), plus
 * the adapter-specific facts the contract can't see: durability across
 * close/reopen (resumability, §2.2, §7.4), two sequential connections on
 * one file observing each other's appends (§7.2.1), and genuine
 * cross-process contention — the store is the ONLY coordination surface
 * ([D2], §15.2.7), so the dispatcher, runners, and the agent's `ab` CLI
 * write this file from separate processes (§3.3).
 */
import { afterEach, describe, expect, test } from 'bun:test'
import { Database } from 'bun:sqlite'
import { rm } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { DISPATCHER, humanActor, KERNEL } from '../../events/envelope'
import { reduceDispatchSettings } from '../../kernel/dispatch-settings'
import { manualClock } from '../../testing/fixed'
import {
  buildCreatedWrite,
  CONTRACT_T0,
  describeBuildStoreContract,
  harvestStartedWrite,
  messagePostedWrite,
  sampleBuildInput,
  sampleEventWrite,
} from '../contract'
import { MemoryBlobStore } from '../memory'
import { StreamBatchTooLargeError, StreamClosedError, type StreamPart } from '../streams/types'
import { textContent, type BlobStore } from '../types'
import { builds, repoStreams } from './schema'
import {
  BUILD_PAGE_AFTER_SQL,
  BUILD_PAGE_SQL,
  CHANGED_BUILDS_SQL,
  filteredBuildPageQuery,
  mergedBuildPageQuery,
  openLocalStore,
  SqliteBuildStore,
} from './store'
import * as heads from './ticket-asset-heads'
import {
  DISPATCH_FACTS_TRIGGER_VERSION,
  ensureDispatchFacts,
  workBuildsQuery,
  SLOT_CANDIDATES_SQL,
} from './wake-index'
import { checkRawWakeWriters, seedWakeHistory } from '../contract-wake'

const mkdtemp = temporaryDirectories(afterEach)

async function freshRoot(): Promise<string> {
  return mkdtemp(join(tmpdir(), 'ab-sqlite-'))
}

describeBuildStoreContract('SqliteBuildStore', async (opts) => {
  const root = await freshRoot()
  const store = openLocalStore(root, {
    ...(opts?.clock ? { clock: opts.clock } : {}),
    ...(opts?.retention ? { retention: opts.retention } : {}),
  })
  return {
    store,
    cleanup: () => rm(root, { recursive: true, force: true }),
  }
})

describe('SqliteBuildStore durability', () => {
  test('close + reopen from the same dir preserves builds, events, artifacts, and lease columns', async () => {
    const root = await freshRoot()
    try {
      const clock = manualClock(CONTRACT_T0)
      const first = openLocalStore(root, { clock })
      await first.createBuild(sampleBuildInput('persist'))
      await first.append('persist', buildCreatedWrite())
      await first.putArtifact('persist', {
        kind: 'spec',
        content: 'the spec body',
        metadata: { phase: 'spec' },
      })
      expect(await first.claimLease('persist', 'runner-a', 60_000)).toBe(true)
      clock.advance(1000)
      expect(await first.heartbeat('persist', 'runner-a')).toBe(true)
      await first.ensureRepo('acme/rate-limiter')
      const cadence = {
        scanSeq: 1,
        startedAt: CONTRACT_T0,
        mode: 'admission' as const,
        readinessFingerprint: 'ready',
        criteriaFingerprint: 'criteria',
      }
      await first.putScanCadence('acme/rate-limiter', cadence)
      await first.appendRepo('acme/rate-limiter', {
        actor: humanActor('operator'),
        type: 'dispatcher.intake-set',
        payload: { enabled: false },
      })
      await first.appendRepo('acme/rate-limiter', {
        actor: humanActor('operator'),
        type: 'dispatcher.auto-merge-default-set',
        payload: { enabled: true },
      })
      await first.appendRepo('acme/rate-limiter', {
        actor: humanActor('operator'),
        type: 'dispatcher.pause-set',
        payload: { enabled: true },
      })
      await first.close()

      const second = openLocalStore(root, { clock })
      expect(await second.getScanCadence('acme/rate-limiter')).toEqual(cadence)
      try {
        const record = await second.getBuild('persist')
        expect(record?.repo).toBe('https://github.com/acme/rate-limiter')
        expect(record?.ticket?.id).toBe('TICK-1')
        expect(record?.lease).toEqual({
          holder: 'runner-a',
          // heartbeat at T0+1s extended expiry to T0+1s+ttl
          expiresAt: new Date(Date.parse(CONTRACT_T0) + 61_000).toISOString(),
        })
        expect(record?.heartbeatAt).toBe(new Date(Date.parse(CONTRACT_T0) + 1000).toISOString())

        const log = await second.getEvents('persist')
        expect(log.map((e) => [e.seq, e.type])).toEqual([[1, 'build.created']])
        expect(log[0]?.payload).toEqual(buildCreatedWrite().payload)

        const spec = await second.getArtifact('persist', 'spec')
        expect(textContent(spec!)).toBe('the spec body')
        expect(spec?.meta.metadata).toEqual({ phase: 'spec' })

        expect(
          (await second.getRepoEvents('acme/rate-limiter')).map((event) => ({
            seq: event.seq,
            type: event.type,
            payload: event.payload,
          })),
        ).toEqual([
          {
            seq: 1,
            type: 'dispatcher.intake-set',
            payload: { enabled: false },
          },
          {
            seq: 2,
            type: 'dispatcher.auto-merge-default-set',
            payload: { enabled: true },
          },
          {
            seq: 3,
            type: 'dispatcher.pause-set',
            payload: { enabled: true },
          },
        ])

        // The repository-wide hold is durable across a real file-level reopen,
        // and is releasable afterwards through the reopened store.
        expect(reduceDispatchSettings(await second.getRepoEvents('acme/rate-limiter')).paused).toBe(
          true,
        )
        await second.appendRepo('acme/rate-limiter', {
          actor: humanActor('operator'),
          type: 'dispatcher.pause-set',
          payload: { enabled: false },
        })
        expect(reduceDispatchSettings(await second.getRepoEvents('acme/rate-limiter')).paused).toBe(
          false,
        )

        // The reopened store keeps assigning seq where the log left off.
        const next = await second.append('persist', sampleEventWrite('after reopen'))
        expect(next.seq).toBe(2)
      } finally {
        await second.close()
      }
    } finally {
      await rm(root, { recursive: true, force: true })
    }
  })

  test('streams created before a reopen still read with their chunks and artifact after it', async () => {
    const root = await freshRoot()
    try {
      const clock = manualClock(CONTRACT_T0)
      const first = openLocalStore(root, { clock })
      await first.createBuild(sampleBuildInput('persist-streams'))
      await first.ensureRepo('acme/rate-limiter')
      const stream = await first.createStream(
        { kind: 'build', build: 'persist-streams' },
        'turn one',
      )
      await first.appendStreamParts(stream.id, [
        { type: 'start', messageId: 'm' },
        { type: 'text-start', id: 't' },
      ])
      await first.appendStreamParts(stream.id, [
        { type: 'text-delta', id: 't', delta: 'durable' },
        { type: 'text-end', id: 't' },
      ])
      const closed = await first.closeStream(stream.id, 'completed')
      const repoStream = await first.createStream(
        { kind: 'repo', repo: 'acme/rate-limiter' },
        'harvest stream',
      )
      await first.appendStreamParts(repoStream.id, [{ type: 'text-delta', id: 'u', delta: 'r' }])
      await first.close()

      const second = openLocalStore(root, { clock })
      try {
        const record = await second.getStream(stream.id)
        expect(record?.status).toBe('closed')
        expect(record?.outcome).toBe('completed')
        expect(record?.artifact).toEqual(closed.artifact)
        const read = await second.readStream(stream.id)
        expect(read.chunks.map((chunk) => chunk.seq)).toEqual([1, 2])
        const artifact = await second.getArtifact('persist-streams', `stream:${stream.id}`)
        expect(JSON.parse(textContent(artifact!))).toEqual([
          { id: 'm', role: 'assistant', parts: [{ type: 'text', text: 'durable', state: 'done' }] },
        ])

        // The open repo-side stream resumes: appends continue the sequence.
        const resumed = await second.readStream(repoStream.id)
        expect(resumed.chunks).toHaveLength(1)
        const next = await second.appendStreamParts(repoStream.id, [{ type: 'text-end', id: 'u' }])
        expect(next.seq).toBe(2)
        expect(
          (await second.listStreams({ kind: 'build', build: 'persist-streams' })).map((r) => r.id),
        ).toEqual([stream.id])
      } finally {
        await second.close()
      }
    } finally {
      await rm(root, { recursive: true, force: true })
    }
  })

  test('opening a pre-origin store adds repo_origin without a migration step and keeps old rows', async () => {
    const root = await freshRoot()
    try {
      const legacy = new Database(join(root, 'autobuild.sqlite'), { create: true })
      legacy.exec(`CREATE TABLE builds (
        slug TEXT PRIMARY KEY,
        repo TEXT NOT NULL,
        ticket TEXT,
        branch TEXT,
        created_at TEXT NOT NULL,
        updated_at TEXT NOT NULL,
        lease_holder TEXT,
        lease_expires_at TEXT,
        lease_ttl_ms INTEGER,
        heartbeat_at TEXT
      )`)
      legacy
        .prepare(`INSERT INTO builds (slug, repo, created_at, updated_at) VALUES (?, ?, ?, ?)`)
        .run('legacy', 'acme/legacy', CONTRACT_T0, CONTRACT_T0)
      legacy.close()

      const store = openLocalStore(root)
      try {
        const old = await store.getBuild('legacy')
        expect(old?.slug).toBe('legacy')
        expect(old?.repoOrigin).toBeUndefined()
        const created = await store.createBuild(
          sampleBuildInput('fresh', { repoOrigin: 'https://github.com/acme/rate-limiter' }),
        )
        expect(created.repoOrigin).toBe('https://github.com/acme/rate-limiter')
        expect((await store.getBuild('legacy'))?.repoOrigin).toBeUndefined()
      } finally {
        await store.close()
      }
    } finally {
      await rm(root, { recursive: true, force: true })
    }
  })

  test('opening a pre-open-builds file backfills the open set once, and later opens never backfill', async () => {
    const root = await freshRoot()
    try {
      const repo = sampleBuildInput('probe').repo
      const slugs = async (store: SqliteBuildStore) =>
        (await store.listOpenBuilds(repo)).map(({ record }) => record.slug).sort()
      const first = openLocalStore(root)
      for (const slug of ['queued', 'done', 'aborted'])
        await first.createBuild(sampleBuildInput(slug))
      await first.append('done', {
        actor: DISPATCHER,
        type: 'build.completed',
        payload: { outcome: 'merged' },
      })
      await first.append('aborted', { actor: KERNEL, type: 'build.aborted', payload: {} })
      await first.close()
      // Simulate a file written before the open-build set existed.
      const legacy = new Database(join(root, 'autobuild.sqlite'))
      legacy.exec(`DROP TRIGGER builds_open_insert; DROP TRIGGER events_open_completed;
        DROP TRIGGER events_open_rederive; DROP TABLE open_builds`)
      legacy.close()

      let reopened = openLocalStore(root)
      expect(await slugs(reopened)).toEqual(['aborted', 'queued'])
      await reopened.close()
      // A row removed by hand stays removed: only table creation backfills.
      const edit = new Database(join(root, 'autobuild.sqlite'))
      edit.exec(`DELETE FROM open_builds WHERE slug = 'queued'`)
      edit.close()
      reopened = openLocalStore(root)
      expect(await slugs(reopened)).toEqual(['aborted'])
      await reopened.close()
    } finally {
      await rm(root, { recursive: true, force: true })
    }
  })

  test('opening a pre-tiebreak store backfills streams.creation_seq in insertion order and keeps old rows', async () => {
    const root = await freshRoot()
    try {
      // Hand-build a database whose streams table predates the listStreams
      // creation-order tiebreak: the current DDL minus creation_seq, with two
      // same-millisecond streams whose id order is reversed from insertion
      // order.
      const legacy = new Database(join(root, 'autobuild.sqlite'), { create: true })
      legacy.exec(`CREATE TABLE builds (
        slug TEXT PRIMARY KEY,
        repo TEXT NOT NULL,
        ticket TEXT,
        branch TEXT,
        created_at TEXT NOT NULL,
        updated_at TEXT NOT NULL,
        lease_holder TEXT,
        lease_expires_at TEXT,
        lease_ttl_ms INTEGER,
        heartbeat_at TEXT
      )`)
      legacy.exec(`CREATE TABLE streams (
        id TEXT PRIMARY KEY,
        scope_kind TEXT NOT NULL CHECK (scope_kind IN ('build','repo','session')),
        build TEXT,
        repo TEXT,
        session TEXT,
        label TEXT NOT NULL,
        format TEXT NOT NULL,
        status TEXT NOT NULL CHECK (status IN ('open','closed')),
        outcome TEXT,
        artifact_kind TEXT,
        artifact_revision INTEGER,
        artifact_blob_ref TEXT,
        created_at TEXT NOT NULL,
        closed_at TEXT,
        CHECK (
          (scope_kind = 'build' AND build IS NOT NULL AND repo IS NULL AND session IS NULL)
          OR
          (scope_kind = 'repo' AND build IS NULL AND repo IS NOT NULL AND session IS NULL)
          OR
          (scope_kind = 'session' AND build IS NULL AND repo IS NULL AND session IS NOT NULL)
        )
      )`)
      legacy
        .prepare(`INSERT INTO builds (slug, repo, created_at, updated_at) VALUES (?, ?, ?, ?)`)
        .run('legacy-tie', 'acme/legacy', CONTRACT_T0, CONTRACT_T0)
      for (const id of ['st_legacy-2', 'st_legacy-1']) {
        legacy
          .prepare(
            `INSERT INTO streams (id, scope_kind, build, label, format, status, created_at)
             VALUES (?, 'build', 'legacy-tie', 'before', 'ai-ui-message-stream/v1', 'open', ?)`,
          )
          .run(id, CONTRACT_T0)
      }
      legacy.close()

      const clock = manualClock(CONTRACT_T0)
      const store = openLocalStore(root, { clock })
      try {
        // Both rows survived, backfilled in insertion order (rowid) — not id
        // order, which is reversed here.
        expect(
          (await store.listStreams({ kind: 'build', build: 'legacy-tie' })).map((s) => s.id),
        ).toEqual(['st_legacy-2', 'st_legacy-1'])
        // A fresh same-millisecond creation gets a counter above the backfill
        // and sorts after both migrated rows.
        const created = await store.createStream({ kind: 'build', build: 'legacy-tie' }, 'after')
        expect(created.createdAt).toBe(CONTRACT_T0)
        expect(
          (await store.listStreams({ kind: 'build', build: 'legacy-tie' })).map((s) => s.id),
        ).toEqual(['st_legacy-2', 'st_legacy-1', created.id])
      } finally {
        await store.close()
      }
    } finally {
      await rm(root, { recursive: true, force: true })
    }
  })

  test("two stores opened on the same file see each other's appends (sequential)", async () => {
    const root = await freshRoot()
    try {
      const a = openLocalStore(root)
      const b = openLocalStore(root)
      try {
        await a.createBuild(sampleBuildInput('shared'))
        expect((await b.getBuild('shared'))?.slug).toBe('shared')

        const e1 = await a.append('shared', sampleEventWrite('from a'))
        const e2 = await b.append('shared', sampleEventWrite('from b'))
        expect(e1.seq).toBe(1)
        expect(e2.seq).toBe(2) // b's seq continues a's — one shared log

        expect((await a.getEvents('shared')).map((e) => e.seq)).toEqual([1, 2])
        expect((await b.getEvents('shared')).map((e) => e.seq)).toEqual([1, 2])
      } finally {
        await a.close()
        await b.close()
      }
    } finally {
      await rm(root, { recursive: true, force: true })
    }
  })
})

describe('SqliteBuildStore write pattern', () => {
  /**
   * Counting spy on the store's private drizzle instance. `depositInTx` /
   * `depositRepoInTx` read `this.db.update` at call time, so replacing the
   * method intercepts updates inside the transaction while still dispatching
   * to the real drizzle — the tests observe the actual SQLite write path.
   */
  function spyUpdates(store: unknown): { count(table: unknown): number; restore(): void } {
    const db = (store as { db: { update: (table: unknown) => unknown } }).db
    if (!db) throw new Error('store has no private `db` field — spy setup is stale')
    const original = db.update.bind(db)
    const counts = new Map<unknown, number>()
    db.update = (table: unknown) => {
      counts.set(table, (counts.get(table) ?? 0) + 1)
      return original(table)
    }
    return {
      count: (table) => counts.get(table) ?? 0,
      restore: () => {
        db.update = original
      },
    }
  }

  test('putArtifact issues exactly one builds update per deposit', async () => {
    const root = await freshRoot()
    try {
      const clock = manualClock(CONTRACT_T0)
      const store = openLocalStore(root, { clock })
      try {
        await store.createBuild(sampleBuildInput('spy'))
        clock.advance(1000)
        const spy = spyUpdates(store)
        const meta = await store.putArtifact('spy', { kind: 'spec', content: 'the spec body' })
        expect(spy.count(builds)).toBe(1)
        spy.restore()
        // Observable state unchanged: one idempotent write at the deposit ts.
        expect((await store.getBuild('spy'))?.updatedAt).toBe(meta.createdAt)
        expect(meta.createdAt).toBe(new Date(Date.parse(CONTRACT_T0) + 1000).toISOString())
      } finally {
        await store.close()
      }
    } finally {
      await rm(root, { recursive: true, force: true })
    }
  })

  test('a deposit that prunes still issues exactly one builds update (regression guard)', async () => {
    const root = await freshRoot()
    try {
      const clock = manualClock(CONTRACT_T0)
      const store = openLocalStore(root, { clock, retention: { maxRevisions: 1 } })
      try {
        await store.createBuild(sampleBuildInput('pruned'))
        await store.putArtifact('pruned', {
          kind: 'build-runner-effective-config',
          content: 'cfg-0',
        })
        clock.advance(1000)
        const spy = spyUpdates(store)
        await store.putArtifact('pruned', {
          kind: 'build-runner-effective-config',
          content: 'cfg-1',
        })
        expect(spy.count(builds)).toBe(1)
        spy.restore()
        // Prune behavior unchanged: only the newest revision survives.
        expect(
          (await store.listArtifacts('pruned', 'build-runner-effective-config')).map(
            (m) => m.revision,
          ),
        ).toEqual([1])
        expect(await store.getArtifact('pruned', 'build-runner-effective-config', 0)).toBeNull()
        expect(
          new TextDecoder().decode(
            (await store.getArtifact('pruned', 'build-runner-effective-config'))!.content,
          ),
        ).toBe('cfg-1')
        // updatedAt advanced exactly once — to the second deposit's ts.
        expect((await store.getBuild('pruned'))?.updatedAt).toBe(
          new Date(Date.parse(CONTRACT_T0) + 1000).toISOString(),
        )
      } finally {
        await store.close()
      }
    } finally {
      await rm(root, { recursive: true, force: true })
    }
  })

  test('putRepoArtifact issues exactly one repoStreams update per deposit, including the prune case', async () => {
    const root = await freshRoot()
    try {
      const clock = manualClock(CONTRACT_T0)
      const store = openLocalStore(root, { clock, retention: { maxRevisions: 1 } })
      try {
        await store.ensureRepo('acme/spied')
        await store.putRepoArtifact('acme/spied', {
          kind: 'dispatcher-effective-config',
          content: 'cfg-0',
        })
        clock.advance(1000)
        const spy = spyUpdates(store)
        await store.putRepoArtifact('acme/spied', {
          kind: 'dispatcher-effective-config',
          content: 'cfg-1',
        })
        expect(spy.count(repoStreams)).toBe(1)
        spy.restore()
        expect(
          (await store.listRepoArtifacts('acme/spied', 'dispatcher-effective-config')).map(
            (m) => m.revision,
          ),
        ).toEqual([1])
        expect(
          await store.getRepoArtifact('acme/spied', 'dispatcher-effective-config', 0),
        ).toBeNull()
        expect((await store.getRepo('acme/spied'))?.updatedAt).toBe(
          new Date(Date.parse(CONTRACT_T0) + 1000).toISOString(),
        )
      } finally {
        await store.close()
      }
    } finally {
      await rm(root, { recursive: true, force: true })
    }
  })
})

// ── Cross-process contention ([D2], §3.3, §7.2.1, §7.4) ─────────────────────
//
// bun:sqlite transactions are synchronous, so two connections inside ONE
// process can never interleave mid-transaction — real contention needs real
// processes. Each worker opens the store file itself, meets the other at a
// file barrier (so the loops genuinely overlap), then hammers the same
// build. Deferred transactions fail these tests with raw "database is
// locked" losses; BEGIN IMMEDIATE (`writeTx`) queues writers on
// busy_timeout instead.

/** One worker process: `bun worker.ts <root> <a|b> <append|lease> <count>`. */
const WORKER_SOURCE = `
import { existsSync, writeFileSync } from 'node:fs'
import { join } from 'node:path'
import { openLocalStore } from ${JSON.stringify(join(import.meta.dir, 'store.ts'))}

const [root, name, mode, countStr] = process.argv.slice(2) as [string, string, string, string]
const count = Number(countStr)
const store = openLocalStore(root)

// Barrier: announce readiness, then wait for the other worker.
writeFileSync(join(root, 'ready-' + name), '')
while (!existsSync(join(root, 'ready-a')) || !existsSync(join(root, 'ready-b'))) {
  await Bun.sleep(2)
}

const errors: string[] = []
let wins = 0
let exclusionViolations = 0

for (let i = 0; i < count; i++) {
  try {
    if (mode === 'append') {
      await store.append('shared', {
        actor: { kind: 'agent', role: 'implement', session: 's_' + name },
        type: 'observation.recorded',
        payload: { id: 'o_' + name + '_' + i, kind: 'followup', summary: name + ' ' + i },
      })
    } else if (mode === 'conditional') {
      const appended = await store.appendIfCurrent('conditional', 0, {
        actor: { kind: 'agent', role: 'implement', session: 's_' + name },
        type: 'observation.recorded',
        payload: { id: 'o_' + name, kind: 'followup', summary: name },
      })
      if (appended !== null) wins++
    } else {
      const claimed = await store.claimLease('contested', name, 60_000)
      if (claimed) {
        wins++
        // While held, the holder must be us — an unexpired lease cannot be
        // stolen (§7.4), so anything else is a double grant.
        const record = await store.getBuild('contested')
        if (record?.lease?.holder !== name) exclusionViolations++
        await store.releaseLease('contested', name)
      }
    }
  } catch (error) {
    errors.push(String(error))
  }
}

await store.close()
console.log(JSON.stringify({ errors: errors.slice(0, 3), errorCount: errors.length, wins, exclusionViolations }))
`

interface WorkerReport {
  errors: string[]
  errorCount: number
  wins: number
  exclusionViolations: number
}

async function runWorker(script: string, args: string[]): Promise<WorkerReport> {
  const proc = Bun.spawn([process.execPath, script, ...args], {
    stdout: 'pipe',
    stderr: 'pipe',
  })
  const [stdout, stderr, exitCode] = await Promise.all([
    new Response(proc.stdout).text(),
    new Response(proc.stderr).text(),
    proc.exited,
  ])
  if (exitCode !== 0) throw new Error(`worker exited ${exitCode}: ${stderr}`)
  return JSON.parse(stdout) as WorkerReport
}

describe('SqliteBuildStore cross-process contention', () => {
  test('concurrent cross-process appends: no write is lost, seq serializes 1..N ([D2], §7.2.1)', async () => {
    const root = await freshRoot()
    try {
      const setup = openLocalStore(root)
      await setup.createBuild(sampleBuildInput('shared'))
      await setup.close()
      const script = join(root, 'worker.ts')
      await Bun.write(script, WORKER_SOURCE)

      const COUNT = 50
      const [a, b] = await Promise.all([
        runWorker(script, [root, 'a', 'append', String(COUNT)]),
        runWorker(script, [root, 'b', 'append', String(COUNT)]),
      ])
      // No append may fail with a raw "database is locked" — a lost
      // `ab done`/heartbeat collision becomes a spurious phase.failed.
      expect(a.errors).toEqual([])
      expect(b.errors).toEqual([])
      expect(a.errorCount + b.errorCount).toBe(0)

      const check = openLocalStore(root)
      try {
        const log = await check.getEvents('shared')
        expect(log.map((e) => e.seq)).toEqual(Array.from({ length: COUNT * 2 }, (_, i) => i + 1))
        for (const session of ['s_a', 's_b']) {
          expect(
            log.filter((e) => e.actor.kind === 'agent' && e.actor.session === session).length,
          ).toBe(COUNT)
        }
      } finally {
        await check.close()
      }
    } finally {
      await rm(root, { recursive: true, force: true })
    }
  }, 30_000)

  test('cross-process conditional append has exactly one winner for one expected tail', async () => {
    const root = await freshRoot()
    try {
      const setup = openLocalStore(root)
      await setup.createBuild(sampleBuildInput('conditional'))
      await setup.close()
      const script = join(root, 'worker.ts')
      await Bun.write(script, WORKER_SOURCE)

      const [a, b] = await Promise.all([
        runWorker(script, [root, 'a', 'conditional', '1']),
        runWorker(script, [root, 'b', 'conditional', '1']),
      ])
      expect(a.errors).toEqual([])
      expect(b.errors).toEqual([])
      expect(a.wins + b.wins).toBe(1)

      const check = openLocalStore(root)
      try {
        expect((await check.getEvents('conditional')).map((event) => event.seq)).toEqual([1])
      } finally {
        await check.close()
      }
    } finally {
      await rm(root, { recursive: true, force: true })
    }
  }, 30_000)

  test('cross-process lease contention: losers get a clean false, never a raw sqlite error; one holder at a time (§7.4, §15.2.6)', async () => {
    const root = await freshRoot()
    try {
      const setup = openLocalStore(root)
      await setup.createBuild(sampleBuildInput('contested'))
      await setup.close()
      const script = join(root, 'worker.ts')
      await Bun.write(script, WORKER_SOURCE)

      const ITERATIONS = 150
      const [a, b] = await Promise.all([
        runWorker(script, [root, 'a', 'lease', String(ITERATIONS)]),
        runWorker(script, [root, 'b', 'lease', String(ITERATIONS)]),
      ])
      // The dispatcher's sweep and a live runner's attach share this
      // claim path: a contended loser must see `false`, not a crash.
      expect(a.errors).toEqual([])
      expect(b.errors).toEqual([])
      expect(a.errorCount + b.errorCount).toBe(0)
      // Exactly one holder at a time — no double grants.
      expect(a.exclusionViolations + b.exclusionViolations).toBe(0)
      // The loop was not vacuous: claims really succeeded.
      expect(a.wins + b.wins).toBeGreaterThan(0)
    } finally {
      await rm(root, { recursive: true, force: true })
    }
  }, 30_000)
})

describe('SqliteBuildStore close/append interleaving (AUT-348)', () => {
  // A BlobStore whose first put() suspends on a gate — closeStream's prepare
  // window. The gate fires before the close's blob write lands and the test
  // decides when the close resumes: forced ordering, no timing.
  function gatedBlobs() {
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
    return { blobs, entered, release }
  }

  async function openRaw(root: string, blobs: BlobStore): Promise<SqliteBuildStore> {
    const database = new Database(join(root, 'autobuild.sqlite'), { create: true })
    return new SqliteBuildStore({ database, blobs })
  }

  test('an append issued during a same-instance close waits for the commit and rejects with StreamClosedError', async () => {
    const root = await freshRoot()
    const { blobs, entered, release } = gatedBlobs()
    const store = await openRaw(root, blobs)
    try {
      await store.createBuild(sampleBuildInput('st-close-race'))
      const stream = await store.createStream({ kind: 'build', build: 'st-close-race' }, 'turn')
      await store.appendStreamParts(stream.id, [{ type: 'start', messageId: 'm' }])
      await store.appendStreamParts(stream.id, [{ type: 'text-start', id: 't' }])
      await store.appendStreamParts(stream.id, [{ type: 'text-delta', id: 't', delta: 'hello' }])

      const closing = store.closeStream(stream.id, 'completed')
      await entered // the close is suspended inside blobs.put — its prepare window
      const pending = store.appendStreamParts(stream.id, [
        { type: 'text-delta', id: 't', delta: 'late' },
      ])
      release()
      await closing
      const err = await pending.catch((e: unknown) => e)
      expect(err).toBeInstanceOf(StreamClosedError)

      // The late append persisted nothing: three chunks, all pre-close, and
      // the artifact's chunkCount/document cover only those.
      const read = await store.readStream(stream.id)
      expect(read.chunks).toHaveLength(3)
      const artifact = await store.getArtifact('st-close-race', `stream:${stream.id}`)
      expect(artifact?.meta.metadata).toMatchObject({ chunkCount: 3 })
      const document = JSON.parse(textContent(artifact!)) as Array<{
        parts: Array<{ type: string; text?: string; state?: string }>
      }>
      expect(document[0]?.parts.some((part) => part.type === 'text' && part.text === 'late')).toBe(
        false,
      )
      expect(document[0]?.parts).toContainEqual({ type: 'text', text: 'hello', state: 'streaming' })
    } finally {
      await store.close()
      await rm(root, { recursive: true, force: true })
    }
  })

  test('a cross-connection append inside the prepare window is included in the finalized artifact', async () => {
    const root = await freshRoot()
    const { blobs, entered, release } = gatedBlobs()
    // Two instances on one database file — the cross-connection writer shape
    // the per-instance mutex cannot see. The shared gated blob store forces
    // instance B's append to commit while instance A's close sits in its
    // prepare phase, exercising the commit-time chunk re-verification.
    const a = await openRaw(root, blobs)
    const b = await openRaw(root, blobs)
    try {
      await a.createBuild(sampleBuildInput('st-cross'))
      const stream = await a.createStream({ kind: 'build', build: 'st-cross' }, 'turn')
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

      // The retry loop re-prepared from the newer chunk set: all three
      // acknowledged appends are in chunkCount and the document.
      const artifact = await a.getArtifact('st-cross', `stream:${stream.id}`)
      expect(artifact?.meta.metadata).toMatchObject({ chunkCount: 3 })
      const document = JSON.parse(textContent(artifact!)) as Array<{ parts: unknown[] }>
      expect(document[0]?.parts).toContainEqual({
        type: 'text',
        text: 'late',
        state: 'streaming',
      })
    } finally {
      await a.close()
      await b.close()
      await rm(root, { recursive: true, force: true })
    }
  })

  test('a close held on stream A does not serialize an append on stream B', async () => {
    const root = await freshRoot()
    const { blobs, entered, release } = gatedBlobs()
    const store = await openRaw(root, blobs)
    try {
      await store.createBuild(sampleBuildInput('st-two-streams'))
      const a = await store.createStream({ kind: 'build', build: 'st-two-streams' }, 'a')
      const b = await store.createStream({ kind: 'build', build: 'st-two-streams' }, 'b')
      await store.appendStreamParts(a.id, [{ type: 'start', messageId: 'am' }])

      const closing = store.closeStream(a.id, 'completed')
      await entered // A's close holds its lock, suspended inside blobs.put
      const chunk = await store.appendStreamParts(b.id, [{ type: 'start', messageId: 'bm' }])
      expect(chunk.seq).toBe(1)
      release()
      const record = await closing
      expect(record.status).toBe('closed')
      expect((await store.readStream(b.id)).chunks).toHaveLength(1)
    } finally {
      await store.close()
      await rm(root, { recursive: true, force: true })
    }
  })
})

describe('SqliteBuildStore append rejection precedence (SPEC §7.6)', () => {
  // Local-side adapters validate the batch and check the ceiling BEFORE
  // resolving the stream, so an invalid batch on an unknown stream reports
  // the validation or ceiling error — not unknown-stream. The remote server
  // deliberately runs the opposite order (SPEC §7.6); that side is pinned in
  // remote.integration.test.ts, and the shared contract suite cannot host this test
  // because it also runs over the remote transport. Both orders must write
  // nothing.
  test('an invalid batch on an unknown stream rejects with the part-validation error and writes nothing', async () => {
    const root = await freshRoot()
    const store = openLocalStore(root)
    try {
      await store.createBuild(sampleBuildInput('st-ghost'))

      const empty = await store.appendStreamParts('st_ghost', []).catch((e: unknown) => e)
      expect(empty).toBeInstanceOf(Error)
      expect((empty as Error).message).toContain('stream parts must be a nonempty array')

      const noType = await store
        .appendStreamParts('st_ghost', [{ delta: 'x' } as unknown as StreamPart])
        .catch((e: unknown) => e)
      expect(noType).toBeInstanceOf(Error)
      expect((noType as Error).message).toContain('must carry a nonempty string "type"')
      expect((noType as Error).message).not.toContain('unknown stream')

      expect(await store.getStream('st_ghost')).toBeNull()
    } finally {
      await store.close()
      await rm(root, { recursive: true, force: true })
    }
  })

  test('an oversized batch on an unknown stream rejects with StreamBatchTooLargeError and writes nothing', async () => {
    const root = await freshRoot()
    const store = openLocalStore(root)
    try {
      await store.createBuild(sampleBuildInput('st-ghost-big'))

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
      await rm(root, { recursive: true, force: true })
    }
  })
})

describe('SqliteBuildStore held event pacing (AUT-394)', () => {
  // Every held event read — build, repository, and session — must poll at
  // the one-second event-wait budget, not the 25 ms STREAM_WAIT_POLL_MS
  // stream default: the writer appends at ~500 ms, so a 1 s poll first
  // observes it at ~1000 ms. The ≥ 900 ms lower bound fails a regression
  // to the stream default (which resolves at ~525 ms); the < 2 s upper
  // bound is the one-poll worst-case convention from the Postgres live
  // suite (1 s poll plus scheduler slack), not a hard delivery guarantee.
  // A scheduler pause can only inflate elapsed time, so the lower bound —
  // the regression guard — is pause-safe.
  test('a held build-event read observes an append within the one-poll worst-case budget, no faster (AUT-394)', async () => {
    const root = await freshRoot()
    const store = openLocalStore(root)
    try {
      await store.createBuild(sampleBuildInput('pacing'))

      const started = Date.now()
      const pending = store.getEvents('pacing', 0, { waitSeconds: 5 })
      await Bun.sleep(500)
      const event = await store.append('pacing', sampleEventWrite('cross'))
      expect(await pending).toEqual([event])
      expect(Date.now() - started).toBeGreaterThanOrEqual(900)
      expect(Date.now() - started).toBeLessThan(2_000)
    } finally {
      await store.close()
      await rm(root, { recursive: true, force: true })
    }
  })

  test('a held repository-event read observes an append within the one-poll worst-case budget, no faster (AUT-394)', async () => {
    const root = await freshRoot()
    const store = openLocalStore(root)
    try {
      await store.ensureRepo('acme/pacing')

      const started = Date.now()
      const pending = store.getRepoEvents('acme/pacing', 0, { waitSeconds: 5 })
      await Bun.sleep(500)
      const event = await store.appendRepo('acme/pacing', harvestStartedWrite('h_x'))
      expect(await pending).toEqual([event])
      expect(Date.now() - started).toBeGreaterThanOrEqual(900)
      expect(Date.now() - started).toBeLessThan(2_000)
    } finally {
      await store.close()
      await rm(root, { recursive: true, force: true })
    }
  })

  test('a held session-event read observes an append within the one-poll worst-case budget, no faster (AUT-394)', async () => {
    const root = await freshRoot()
    const store = openLocalStore(root)
    try {
      const session = await store.createSession({ repo: 'acme/pacing', operator: 'op' })
      // session.created (seq 1) auto-appends; warm the path once so the held
      // read starts from an established initial poll.
      expect((await store.getSessionEvents(session.id)).map((event) => event.seq)).toEqual([1])

      const started = Date.now()
      const pending = store.getSessionEvents(session.id, 1, { waitSeconds: 5 })
      await Bun.sleep(500)
      const event = await store.appendSessionEvent(session.id, messagePostedWrite('cross'))
      expect(await pending).toEqual([event])
      expect(Date.now() - started).toBeGreaterThanOrEqual(900)
      expect(Date.now() - started).toBeLessThan(2_000)
    } finally {
      await store.close()
      await rm(root, { recursive: true, force: true })
    }
  })
})

test('fresh SQLite handles read only reducer deltas across thousands of events and repair poison', async () => {
  const root = await freshRoot()
  const writer = openLocalStore(root)
  let reader: SqliteBuildStore | undefined
  try {
    await writer.createBuild(sampleBuildInput('value-cost'))
    await writer.ensureRepo('value-cost')
    for (let index = 0; index < 3000; index++) {
      await writer.append('value-cost', sampleEventWrite())
      await writer.appendRepo('value-cost', {
        actor: humanActor('operator'),
        type: 'dispatcher.intake-set',
        payload: { enabled: true },
      })
    }
    for (const scope of [
      { kind: 'build' as const, slug: 'value-cost' },
      { kind: 'repo' as const, repo: 'value-cost' },
    ])
      await writer.getReducerValue(scope, {
        reducer: scope.kind === 'build' ? 'setupStreak' : 'effectiveConfig',
      })
    reader = openLocalStore(root)
    const db = Reflect.get(reader, 'sqlite') as Database
    const costs = { events: 0, metadata: 0 }
    db.query = new Proxy(db.query, {
      apply(target, thisArg, args) {
        const statement = Reflect.apply(target, thisArg, args)
        const eventQuery = /SELECT \* FROM (?:repo_)?events\b/i.test(String(args[0]))
        return new Proxy(statement, {
          get(target, key) {
            const method = Reflect.get(target, key)
            if ((key === 'get' || key === 'all') && typeof method === 'function')
              return (...inputs: unknown[]) => {
                const result = Reflect.apply(method, target, inputs)
                const count =
                  key === 'all' && Array.isArray(result) ? result.length : result === null ? 0 : 1
                costs[eventQuery ? 'events' : 'metadata'] += count
                return result
              }
            return typeof method === 'function' ? method.bind(target) : method
          },
        })
      },
    })
    for (const scope of [
      { kind: 'build' as const, slug: 'value-cost' },
      { kind: 'repo' as const, repo: 'value-cost' },
    ]) {
      const request = { reducer: scope.kind === 'build' ? 'setupStreak' : 'effectiveConfig' }
      costs.events = 0
      costs.metadata = 0
      await reader.getReducerValue(scope, request)
      expect(costs.events).toBe(0)
      expect(costs.metadata).toBeLessThanOrEqual(3)
      if (scope.kind === 'build') await writer.append(scope.slug, sampleEventWrite())
      else
        await writer.appendRepo(scope.repo, {
          actor: humanActor('operator'),
          type: 'dispatcher.intake-set',
          payload: { enabled: true },
        })
      costs.events = 0
      costs.metadata = 0
      expect((await reader.getReducerValue(scope, request)).cursor).toBe(3001)
      expect(costs.events).toBe(1)
      expect(costs.metadata).toBeLessThanOrEqual(4)
      const prefix = reader.getReducerValue(scope, request)
      if (scope.kind === 'build') await writer.append(scope.slug, sampleEventWrite())
      else
        await writer.appendRepo(scope.repo, {
          actor: humanActor('operator'),
          type: 'dispatcher.intake-set',
          payload: { enabled: true },
        })
      const earlier = await prefix
      const later = await writer.getReducerValue(scope, request)
      expect(earlier.cursor).toBeLessThanOrEqual(later.cursor)
      expect(later.cursor).toBe(3002)
      expect(await reader.getReducerValue(scope, request)).toEqual(later)
      const { resolveReducerValue } = await import('../reducer-values')
      const { key } = resolveReducerValue(scope, request)
      for (const cursor of [3002, 99999]) {
        db.query('UPDATE reducer_snapshots SET cursor=?1,state=?2 WHERE reducer=?3').run(
          cursor,
          'malformed JSON',
          key,
        )
        expect(await reader.getReducerValue(scope, request)).toEqual(later)
        costs.events = 0
        expect(await reader.getReducerValue(scope, request)).toEqual(later)
        expect(costs.events).toBe(0)
      }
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
    await reader?.close()
    await writer.close()
    await rm(root, { recursive: true, force: true })
  }
}, 30_000)
test('populated pre-telemetry SQLite repositories upgrade and share quiet completion across connections', async () => {
  const root = await freshRoot()
  const clock = manualClock(CONTRACT_T0)
  try {
    const legacy = new Database(join(root, 'autobuild.sqlite'), { create: true })
    legacy.exec(`CREATE TABLE repo_streams (
      repo TEXT PRIMARY KEY, created_at TEXT NOT NULL, updated_at TEXT NOT NULL,
      lease_holder TEXT, lease_expires_at TEXT, lease_ttl_ms INTEGER, heartbeat_at TEXT
    )`)
    legacy
      .query('INSERT INTO repo_streams (repo, created_at, updated_at) VALUES (?, ?, ?)')
      .run('legacy', CONTRACT_T0, CONTRACT_T0)
    legacy.close()
    const first = openLocalStore(root, { clock })
    const second = openLocalStore(root, { clock })
    try {
      expect((await second.getRepo('legacy'))!.tick).toBeUndefined()
      await first.claimRepoLease('legacy', 'owner', 60000)
      await first.beginRepoTick('legacy', 'owner')
      expect((await second.getRepo('legacy'))!.tick!.open!.startedAt).toBe(CONTRACT_T0)
      const { emptyTickReport } = await import('../../processes/dispatcher')
      const {
        queued,
        janitorDiagnostics,
        blockedDiagnostics,
        ticketDiagnostics,
        creationDiagnostics,
        dependencyDiagnostics,
        agentContextDiagnostics,
        deferredDiagnostics,
        ...counters
      } = emptyTickReport()
      clock.advance(1000)
      await first.finishRepoTick('legacy', 'owner', { outcome: 'completed', counters }, [])
      expect((await second.getRepo('legacy'))!.tick!.finished!.completedAt).toBe(
        clock().toISOString(),
      )
      expect(await second.getRepoEvents('legacy')).toEqual([])
    } finally {
      await first.close()
      await second.close()
    }
  } finally {
    await rm(root, { recursive: true, force: true })
  }
})

test('repository counter survives reopen, concurrent handles, SQL rollback and large integers', async () => {
  const root = await freshRoot()
  const first = openLocalStore(root)
  const second = openLocalStore(root)
  try {
    await first.createBuild({ slug: 'counter', repo: 'repo' })
    // Creation is a wake, which advances the counter a second time; only the
    // order is contracted, so compare positions rather than counting bumps.
    const created = await second.getRepoChangePosition('repo')
    expect(BigInt(created)).toBeGreaterThan(0n)
    await second.append('counter', sampleEventWrite())
    expect(BigInt(await first.getRepoChangePosition('repo'))).toBeGreaterThan(BigInt(created))
    // Exercise the existing database write paths directly: triggers own updates.
    const sqlite = (first as unknown as { sqlite: Database }).sqlite
    sqlite.exec("UPDATE repo_change_positions SET position = 9007199254740993 WHERE repo = 'repo'")
    expect(await second.getRepoChangePosition('repo')).toBe('9007199254740993')
    expect(() =>
      sqlite.transaction(() => {
        sqlite.exec(
          "INSERT INTO builds(slug, repo, created_at, updated_at) VALUES ('rolled-back', 'repo', 'now', 'now')",
        )
        throw new Error('rollback')
      })(),
    ).toThrow('rollback')
    expect(await first.getRepoChangePosition('repo')).toBe('9007199254740993')
    await second.close()
    const reopened = openLocalStore(root)
    try {
      expect(await reopened.getRepoChangePosition('repo')).toBe('9007199254740993')
    } finally {
      await reopened.close()
    }
  } finally {
    await first.close()
    await rm(root, { recursive: true, force: true })
  }
})

test('opening a pre-counter database installs additive triggers without replay', async () => {
  const root = await freshRoot()
  const old = openLocalStore(root)
  await old.createBuild({ slug: 'before-upgrade', repo: 'repo' })
  const sqlite = (old as unknown as { sqlite: Database }).sqlite
  sqlite.exec(`DROP TRIGGER builds_change_recorded;
    DROP TRIGGER events_change_recorded;
    DROP TRIGGER repo_events_repo_change;
    DROP TRIGGER repo_holder_change;
    DROP TABLE build_change_positions;
    DROP TABLE repo_change_positions;`)
  await old.close()
  const upgraded = openLocalStore(root)
  try {
    // The build-position backfill advances the fresh counter once.
    expect(await upgraded.getRepoChangePosition('repo')).toBe('1')
    await upgraded.append('before-upgrade', sampleEventWrite())
    expect(await upgraded.getRepoChangePosition('repo')).toBe('2')
    expect((await upgraded.listBuildsChangedSince('repo', '1')).builds).toEqual([
      { slug: 'before-upgrade', position: '2' },
    ])
  } finally {
    await upgraded.close()
    await rm(root, { recursive: true, force: true })
  }
})

/** The triggers a store from before the changed-builds feed had, frozen as
 * that release wrote them, so a test can rebuild such a database. */
const PRE_FEED_TRIGGERS = `
CREATE TRIGGER IF NOT EXISTS builds_repo_change AFTER INSERT ON builds
 BEGIN INSERT INTO repo_change_positions(repo, position) VALUES (NEW.repo, 1)
 ON CONFLICT(repo) DO UPDATE SET position = position + 1; END;
CREATE TRIGGER IF NOT EXISTS events_repo_change AFTER INSERT ON events
 BEGIN INSERT INTO repo_change_positions(repo, position) VALUES ((SELECT repo FROM builds WHERE slug = NEW.build), 1)
 ON CONFLICT(repo) DO UPDATE SET position = position + 1; END;
`

function sqliteOf(store: SqliteBuildStore): Database {
  return (store as unknown as { sqlite: Database }).sqlite
}

/** Remove the wake index, as a database from before it has none. */
function dropDispatchFacts(sqlite: Database): void {
  const triggers = sqlite
    .query("SELECT name FROM sqlite_master WHERE type = 'trigger' AND name LIKE 'ab_dispatch_%'")
    .all() as { name: string }[]
  for (const { name } of triggers) sqlite.exec(`DROP TRIGGER "${name}"`)
  sqlite.exec(`DROP TABLE build_pending_attachments; DROP TABLE build_pending_rejections;
    DROP TABLE node_poll_observations; DROP TABLE build_node_targets; DROP TABLE build_published_shas;
    DROP TABLE build_dispatch_facts; DROP TABLE repo_wake_positions; DROP TABLE repo_readiness;`)
  dropLandingFacts(sqlite)
}

/** Remove the landing index, as a database from before version 4 has none. */
function dropLandingFacts(sqlite: Database): void {
  sqlite.exec(`DROP TABLE build_landing_transports; DROP TABLE build_landing_facts;
    DROP TABLE repo_landing_revisions;`)
}

/** Restore an older version's schema: version 4 lacks readiness, version 3 the landing index;
 * versions 1 and 2 also the duty indexes, retaining upstream v2 facts. */
function downgradeDispatchFacts(sqlite: Database, version: 1 | 2 | 3 | 4): void {
  for (const { name } of sqlite
    .query("SELECT name FROM sqlite_master WHERE type = 'trigger' AND name LIKE 'ab_dispatch_%'")
    .all() as { name: string }[])
    sqlite.exec(`DROP TRIGGER "${name}"`)
  sqlite.exec('DROP TABLE repo_readiness')
  if (version === 4) {
    sqlite.exec(
      'CREATE TRIGGER ab_dispatch_legacy_v4 AFTER INSERT ON repo_wake_positions BEGIN SELECT 1; END',
    )
    return
  }
  dropLandingFacts(sqlite)
  if (version === 3) {
    sqlite.exec(
      'CREATE TRIGGER ab_dispatch_legacy_v3 AFTER INSERT ON repo_wake_positions BEGIN SELECT 1; END',
    )
    return
  }
  for (const index of ['execution', 'ticket_wait', 'node', 'open_pr', 'slot', 'related_ticket'])
    sqlite.exec(`DROP INDEX build_dispatch_${index}`)
  sqlite.exec('DROP TABLE build_node_targets')
  for (const column of [
    'wait_pending',
    'wait_id',
    'wait_escalation',
    'pr_live',
    'node_target',
    'slot_idle_rules',
  ])
    sqlite.exec(`ALTER TABLE build_dispatch_facts DROP COLUMN ${column}`)
  if (version === 1) {
    sqlite.exec(`DROP TABLE build_published_shas; DROP INDEX build_dispatch_own_branch;
      DROP INDEX build_dispatch_ticket; ALTER TABLE build_dispatch_facts DROP COLUMN own_branch;
      ALTER TABLE build_dispatch_facts DROP COLUMN ticket_source;
      ALTER TABLE build_dispatch_facts DROP COLUMN ticket_id;`)
  }
  sqlite.exec(
    `CREATE TRIGGER ab_dispatch_legacy_v${version} AFTER INSERT ON repo_wake_positions BEGIN SELECT 1; END`,
  )
}

/** The wake index's rows, wake positions aside, with JSON compared by value. */
function wakeIndexRows(sqlite: Database) {
  const parse = (value: unknown) => (value === null ? null : JSON.parse(String(value)))
  return {
    facts: (
      sqlite.query('SELECT * FROM build_dispatch_facts ORDER BY slug').all() as Record<
        string,
        unknown
      >[]
    ).map(({ wake_position: _, optimization_state, ...rest }) => ({
      ...rest,
      optimization_state: parse(optimization_state),
      // A node that never wrote an optimization fact has no state either
      // way; only a current append stamps its fold version.
      ...(optimization_state === null && rest.optimization_written_through === null
        ? { optimization_version: null, optimization_folded_through: null }
        : {}),
    })),
    readiness: sqlite.query('SELECT * FROM repo_readiness ORDER BY repo').all(),
    targets: sqlite.query('SELECT * FROM build_node_targets ORDER BY slug, node').all(),
    attachments: sqlite.query('SELECT * FROM build_pending_attachments ORDER BY slug').all(),
    rejections: sqlite.query('SELECT * FROM build_pending_rejections ORDER BY slug').all(),
    published: sqlite.query('SELECT * FROM build_published_shas ORDER BY slug, sha').all(),
    observations: (
      sqlite.query('SELECT * FROM node_poll_observations ORDER BY slug, type').all() as Record<
        string,
        unknown
      >[]
    ).map((row) => ({
      ...row,
      current: parse(row.current),
      at_checkpoint: parse(row.at_checkpoint),
    })),
    landings: (
      sqlite.query('SELECT * FROM build_landing_facts ORDER BY slug').all() as Record<
        string,
        unknown
      >[]
    ).map((row) => ({
      ...row,
      contribution: parse(row.contribution),
      landed_contribution: parse(row.landed_contribution),
    })),
    transports: sqlite
      .query('SELECT * FROM build_landing_transports ORDER BY slug, identity')
      .all(),
  }
}

/** Every landing answer for the seeded history, and the revision's sign. */
async function landingAnswers(store: SqliteBuildStore) {
  const slugs = (await store.listBuildsForRepo('repo')).map((record) => record.slug)
  return {
    confirmed: await store.listLandings('repo', { slugs }),
    unrecorded: await store.listLandings('repo', { unrecordedNodes: true }),
    landed: (await store.getRepoLandingRevision('repo')) !== '0',
  }
}

test('the wake index backfill matches its triggers and initializes wake positions once', async () => {
  const clock = manualClock()
  const store = openLocalStore(await freshRoot(), { clock })
  try {
    const { quietLast } = await seedWakeHistory(store, clock, 'repo')
    const sqlite = sqliteOf(store)
    const maintained = wakeIndexRows(sqlite)
    const changeHead = await store.getRepoChangePosition('repo')
    const changed = (
      sqlite
        .query('SELECT slug, CAST(position AS TEXT) AS position FROM build_change_positions')
        .all() as { slug: string; position: string }[]
    ).map(({ slug, position }) => [slug, quietLast.includes(slug) ? '0' : position])
    dropDispatchFacts(sqlite)
    ensureDispatchFacts(sqlite)
    expect(wakeIndexRows(sqlite)).toEqual(maintained)
    // A build last written by a quiet type starts at 0, every other at its
    // change position; the head is their greatest and the counter never moves.
    const wake = sqlite
      .query('SELECT slug, CAST(wake_position AS TEXT) AS position FROM build_dispatch_facts')
      .all() as { slug: string; position: string }[]
    expect(Object.fromEntries(wake.map(({ slug, position }) => [slug, position]))).toEqual(
      Object.fromEntries(changed),
    )
    const greatest = wake.reduce(
      (max, { position }) => (BigInt(position) > max ? BigInt(position) : max),
      0n,
    )
    expect(await store.getRepoWakeHead('repo')).toBe(String(greatest))
    expect(await store.getRepoChangePosition('repo')).toBe(changeHead)
  } finally {
    await store.close()
  }
})

for (const version of [1, 2, 3, 4] as const)
  test(`a version-${version} wake index upgrades once to current facts`, async () => {
    const clock = manualClock()
    const store = openLocalStore(await freshRoot(), { clock })
    try {
      await seedWakeHistory(store, clock, 'repo')
      const sqlite = sqliteOf(store)
      // A version-3 file keeps its idle slot verdicts: its v3 facts are not
      // backfilled again.
      if (version >= 3) {
        const { builds } = await store.listBuildsChangedSince('repo', '0')
        const open = builds.find((build) => build.slug === 'h-open')!
        expect(await store.recordSlotIdle('repo', 'h-open', { ...open, rules: 'r' })).toBe(true)
      }
      const readiness = await store.getRepoReadiness('repo')
      expect(readiness.everNode).toBe(true)
      expect(readiness.head).not.toBe('0')
      const maintained = wakeIndexRows(sqlite)
      const answers = await landingAnswers(store)
      expect(answers.confirmed.map((landing) => landing.slug)).toEqual(['h-landed', 'h-merged'])
      expect(answers.unrecorded.map((landing) => landing.slug)).toEqual(['h-unrecorded'])
      expect(answers.landed).toBe(true)
      const wake = () =>
        sqlite
          .query('SELECT slug, wake_position, work, due_at FROM build_dispatch_facts ORDER BY slug')
          .all()
      const before = wake()
      const heads = [await store.getRepoWakeHead('repo'), await store.getRepoChangePosition('repo')]
      downgradeDispatchFacts(sqlite, version)
      ensureDispatchFacts(sqlite)
      expect(wakeIndexRows(sqlite)).toEqual(maintained)
      expect(await store.getRepoReadiness('repo')).toEqual(readiness)
      expect(await landingAnswers(store)).toEqual(answers)
      expect(wake()).toEqual(before)
      expect([
        await store.getRepoWakeHead('repo'),
        await store.getRepoChangePosition('repo'),
      ]).toEqual(heads)
    } finally {
      await store.close()
    }
  })

test('webhook lookups use their partial indexes and skip 10,000 finished builds', async () => {
  const store = openLocalStore(await freshRoot())
  try {
    const sqlite = sqliteOf(store)
    // Every build shares the branch, ticket and a published SHA; all but one
    // leave the work set, which moves their published rows' flag too.
    const sha = 'd'.repeat(40)
    sqlite.exec(`WITH RECURSIVE g(n) AS (SELECT 0 UNION ALL SELECT n + 1 FROM g WHERE n < 10000)
      INSERT INTO builds(slug, repo, ticket, branch, created_at, updated_at)
      SELECT printf('s%06d', n), 'repo', '{"source":"github","id":"42"}', 'ab/shared',
        '2026-12-01T00:00:00.000Z', '2026-12-01T00:00:00.000Z' FROM g`)
    sqlite.exec(`INSERT INTO build_published_shas(slug, repo, sha, work)
      SELECT slug, repo, '${sha}', work FROM build_dispatch_facts`)
    sqlite.exec("UPDATE build_dispatch_facts SET is_open = 0 WHERE slug <> 's000000'")
    expect(
      sqlite.query('SELECT count(*) AS n FROM build_published_shas WHERE work = 1').get(),
    ).toEqual({ n: 1 })
    for (const [index, query, resolved] of [
      [
        'build_dispatch_own_branch',
        { branch: 'ab/shared' },
        { kind: 'branch', value: 'ab/shared' },
      ],
      [
        'build_dispatch_ticket',
        { ticket: { source: 'github', id: '42' } },
        { kind: 'ticket', value: { source: 'github', id: '42' } },
      ],
      ['build_published_sha_work', { publishedSha: sha }, { kind: 'publishedSha', value: sha }],
    ] as const) {
      const { sql, params } = workBuildsQuery('repo', resolved)
      const details = (
        sqlite.query(`EXPLAIN QUERY PLAN ${sql}`).all(...params) as { detail: string }[]
      ).map((row) => row.detail)
      expect(details).toContainEqual(
        expect.stringMatching(new RegExp(`^SEARCH \\w+ USING (COVERING )?INDEX ${index} \\(`)),
      )
      expect(details.some((detail) => /^SCAN |TEMP B-TREE/.test(detail))).toBe(false)
      expect((await store.listWorkBuilds('repo', query)).map((build) => build.slug)).toEqual([
        's000000',
      ])
    }
  } finally {
    await store.close()
  }
})

test('slot candidates read three ranges of the slot index, never the idle population', async () => {
  const store = openLocalStore(await freshRoot())
  try {
    const sqlite = sqliteOf(store)
    for (let index = 0; index < 300; index++)
      await store.createBuild({ slug: `idle-${String(index).padStart(3, '0')}`, repo: 'repo' })
    await store.createBuild({ slug: 'candidate', repo: 'repo' })
    const { builds } = await store.listBuildsChangedSince('repo', '0')
    for (const { slug, position } of builds)
      if (slug !== 'candidate') await store.recordSlotIdle('repo', slug, { position, rules: 'r' })
    const answer = await store.listWorkBuilds('repo', { slotCandidates: 'r' })
    expect(answer.map((build) => build.slug)).toEqual(['candidate'])
    const plan = (
      sqlite.query(`EXPLAIN QUERY PLAN ${SLOT_CANDIDATES_SQL}`).all('repo', 'r') as {
        detail: string
      }[]
    ).map((row) => row.detail)
    const facts = plan.filter((detail) => detail.includes(' f '))
    expect(facts).toHaveLength(3)
    for (const range of ['slot_idle_rules=?', 'slot_idle_rules<?', 'slot_idle_rules>?'])
      expect(
        facts.some((detail) => detail.includes(`build_dispatch_slot (repo=? AND ${range})`)),
      ).toBe(true)
    expect(plan.some((detail) => detail.startsWith('SCAN f'))).toBe(false)
  } finally {
    await store.close()
  }
})

test('raw writers keep the wake index exact; a current append folds their optimization gap', async () => {
  const clock = manualClock()
  const store = openLocalStore(await freshRoot(), { clock })
  try {
    await checkRawWakeWriters(store, clock, async (slug, seq, type, payload) =>
      sqliteOf(store)
        .query(
          'INSERT INTO events (build, seq, ts, actor, type, payload) VALUES (?, ?, ?, ?, ?, ?)',
        )
        .run(
          slug,
          seq,
          clock().toISOString(),
          JSON.stringify(DISPATCHER),
          type,
          JSON.stringify(payload),
        ),
    )
  } finally {
    await store.close()
  }
})

test('wake index triggers replace lower versions and leave higher ones alone', async () => {
  const root = await freshRoot()
  const names = (store: SqliteBuildStore) =>
    (
      sqliteOf(store)
        .query(
          "SELECT name FROM sqlite_master WHERE type = 'trigger' AND name LIKE 'ab_dispatch_%' ORDER BY name",
        )
        .all() as { name: string }[]
    ).map((row) => row.name)
  const stub = (name: string) =>
    `CREATE TRIGGER ${name} AFTER INSERT ON repo_wake_positions BEGIN SELECT 1; END`
  const first = openLocalStore(root)
  const installed = names(first)
  for (const name of installed) sqliteOf(first).exec(`DROP TRIGGER "${name}"`)
  sqliteOf(first).exec(stub('ab_dispatch_legacy_v0'))
  await first.close()
  const second = openLocalStore(root)
  expect(names(second)).toEqual(installed)
  const current = DISPATCH_FACTS_TRIGGER_VERSION
  sqliteOf(second).exec(
    `DROP TRIGGER ab_dispatch_lease_v${current}; ${stub(`ab_dispatch_future_v${current + 1}`)}`,
  )
  await second.close()
  const third = openLocalStore(root)
  try {
    expect(names(third)).toContain(`ab_dispatch_future_v${current + 1}`)
    expect(names(third)).not.toContain(`ab_dispatch_lease_v${current}`)
  } finally {
    await third.close()
  }
})

test('opening a pre-feed database backfills build positions once at a bumped head', async () => {
  const root = await freshRoot()
  const old = openLocalStore(root)
  dropDispatchFacts(sqliteOf(old))
  await old.createBuild({ slug: 'old-a', repo: 'repo' })
  await old.createBuild({ slug: 'old-b', repo: 'repo' })
  await old.append('old-a', sampleEventWrite())
  await old.createBuild({ slug: 'old-other', repo: 'other' })
  sqliteOf(old).exec(`DROP TRIGGER builds_change_recorded;
    DROP TRIGGER events_change_recorded;
    DROP TABLE build_change_positions;
    ${PRE_FEED_TRIGGERS}`)
  // The old triggers still count: a pre-feed write moves only the counter.
  await old.append('old-b', sampleEventWrite())
  expect(await old.getRepoChangePosition('repo')).toBe('4')
  await old.close()
  const upgraded = openLocalStore(root)
  try {
    expect(await upgraded.getRepoChangePosition('repo')).toBe('5')
    expect(await upgraded.getRepoChangePosition('other')).toBe('2')
    expect(await upgraded.listBuildsChangedSince('repo', '4')).toEqual({
      position: '5',
      builds: [
        { slug: 'old-a', position: '5' },
        { slug: 'old-b', position: '5' },
      ],
    })
    const triggers = sqliteOf(upgraded)
      .query("SELECT name FROM sqlite_master WHERE type = 'trigger' ORDER BY name")
      .all() as { name: string }[]
    expect(triggers.map((trigger) => trigger.name)).not.toContain('events_repo_change')
    expect(triggers.map((trigger) => trigger.name)).not.toContain('builds_repo_change')
    await upgraded.append('old-b', sampleEventWrite())
    expect(await upgraded.listBuildsChangedSince('repo', '5')).toEqual({
      position: '6',
      builds: [{ slug: 'old-b', position: '6' }],
    })
  } finally {
    await upgraded.close()
  }
  // A later open finds the table and bumps nothing.
  const reopened = openLocalStore(root)
  try {
    expect(await reopened.getRepoChangePosition('repo')).toBe('6')
    expect(await reopened.getRepoChangePosition('other')).toBe('2')
  } finally {
    await reopened.close()
    await rm(root, { recursive: true, force: true })
  }
})

test('old triggers recreated by an older runtime keep positions strictly ordered', async () => {
  const root = await freshRoot()
  const store = openLocalStore(root)
  try {
    await store.createBuild({ slug: 'mixed', repo: 'repo' })
    // A predecessor generation's bootstrap recreates its triggers.
    sqliteOf(store).exec(PRE_FEED_TRIGGERS)
    let previous = await store.getRepoChangePosition('repo')
    for (const write of [
      () => store.append('mixed', sampleEventWrite()),
      () => store.createBuild({ slug: 'mixed-2', repo: 'repo' }),
      () => store.append('mixed', sampleEventWrite()),
    ]) {
      await write()
      const changed = await store.listBuildsChangedSince('repo', previous)
      expect(BigInt(changed.position)).toBeGreaterThan(BigInt(previous))
      expect(changed.builds).toHaveLength(1)
      expect(BigInt(changed.builds[0]!.position)).toBeGreaterThan(BigInt(previous))
      previous = changed.position
    }
  } finally {
    await store.close()
    await rm(root, { recursive: true, force: true })
  }
})

test('opening a database without listing facts backfills them once', async () => {
  const root = await freshRoot()
  const old = openLocalStore(root)
  const created = (slug: string, kind: 'work' | 'node') => ({
    actor: DISPATCHER,
    type: 'build.created' as const,
    payload: {
      ticket: { source: 'file' as const, id: slug },
      repo: 'repo',
      baseBranch: 'main',
      kind,
    },
  })
  const complete = (slug: string, outcome: 'merged' | 'closed-unmerged') =>
    old.append(slug, { actor: DISPATCHER, type: 'build.completed', payload: { outcome } })
  await old.createBuild({ slug: 'bf-node', repo: 'repo', created: created('bf-node', 'node') })
  await complete('bf-node', 'merged')
  await old.createBuild({ slug: 'bf-work', repo: 'repo', created: created('bf-work', 'work') })
  await complete('bf-work', 'merged')
  await old.append('bf-work', {
    actor: humanActor('op'),
    type: 'build.reopened',
    payload: { feedback: 'again' },
  })
  await old.createBuild({ slug: 'bf-leaf', repo: 'repo' })
  await complete('bf-leaf', 'closed-unmerged')
  await complete('bf-leaf', 'merged')
  const slugs = async (
    store: SqliteBuildStore,
    opts: Parameters<SqliteBuildStore['listBuildsPage']>[1],
  ) => (await store.listBuildsPage('repo', opts)).builds.map((build) => build.slug)
  const expected = async (store: SqliteBuildStore) => ({
    node: await slugs(store, { kind: 'node' }),
    leaf: await slugs(store, { kind: 'leaf' }),
    merged: await slugs(store, { outcome: 'merged' }),
    active: await slugs(store, { activeSince: '2000-01-01T00:00:00Z' }),
    activeMergedLeaf: await slugs(store, {
      activeSince: '2000-01-01T00:00:00Z',
      kind: 'leaf',
      outcome: 'merged',
    }),
  })
  const before = await expected(old)
  expect(before.node).toEqual(['bf-node'])
  expect(before.merged.sort()).toEqual(['bf-leaf', 'bf-node'])
  sqliteOf(old).exec(`DROP TRIGGER builds_listing_seeded;
    DROP TRIGGER builds_listing_touched;
    DROP TRIGGER events_listing_kind;
    DROP TRIGGER events_listing_completed;
    DROP TRIGGER events_listing_reopened;
    DROP TABLE build_listing_facts;`)
  await old.close()
  const upgraded = openLocalStore(root)
  try {
    expect(await expected(upgraded)).toEqual(before)
  } finally {
    await upgraded.close()
  }
  // A later open finds the table and keeps the facts.
  const reopened = openLocalStore(root)
  try {
    expect(await expected(reopened)).toEqual(before)
  } finally {
    await reopened.close()
    await rm(root, { recursive: true, force: true })
  }
})

test('opening a database without merge facts backfills them once and matches a fresh catalog', async () => {
  const root = await freshRoot()
  const old = openLocalStore(root)
  const ticket = (id: string) => ({ source: 'file' as const, id })
  const parentA = { build: 'mf-node', ticket: ticket('mf-node') }
  const parentB = { build: 'mf-root', ticket: ticket('mf-root') }
  const created = (slug: string, extra: Record<string, unknown> = {}) => ({
    actor: DISPATCHER,
    type: 'build.created' as const,
    payload: { ticket: ticket(slug), repo: 'repo', baseBranch: 'main', ...extra },
  })
  const pr = (number: number) => ({ number, url: `https://forge/pr/${number}`, headSha: 'h' })
  const complete = (slug: string, outcome: 'merged' | 'closed-unmerged') =>
    old.append(slug, { actor: DISPATCHER, type: 'build.completed', payload: { outcome } })
  await old.createBuild({ slug: 'mf-leaf', repo: 'repo', created: created('mf-leaf') })
  await old.append('mf-leaf', { actor: DISPATCHER, type: 'pr.opened', payload: { pr: pr(1) } })
  await complete('mf-leaf', 'merged')
  await old.createBuild({
    slug: 'mf-child',
    repo: 'repo',
    created: created('mf-child', { target: parentA }),
  })
  await complete('mf-child', 'merged')
  await old.createBuild({
    slug: 'mf-node',
    repo: 'repo',
    created: created('mf-node', { kind: 'node', target: parentB }),
  })
  await old.append('mf-node', {
    actor: DISPATCHER,
    type: 'node.parent-accepted',
    payload: {
      id: 'p1',
      old: { target: parentB, branch: 'main' },
      next: { target: parentA, branch: 'main' },
      revision: 'r',
    },
  })
  await complete('mf-node', 'merged')
  await old.createBuild({ slug: 'mf-reopened', repo: 'repo', created: created('mf-reopened') })
  await complete('mf-reopened', 'merged')
  await old.append('mf-reopened', {
    actor: humanActor('op'),
    type: 'build.reopened',
    payload: { feedback: 'again' },
  })
  await old.createBuild({ slug: 'mf-abandoned', repo: 'repo', created: created('mf-abandoned') })
  await complete('mf-abandoned', 'closed-unmerged')
  await old.createBuild({ slug: 'mf-open', repo: 'repo', created: created('mf-open') })
  await old.append('mf-open', { actor: DISPATCHER, type: 'pr.opened', payload: { pr: pr(7) } })
  const before = await old.listMergedBuildsPage('repo')
  expect(before.builds.map((build) => build.record.slug).sort()).toEqual([
    'mf-child',
    'mf-leaf',
    'mf-node',
  ])
  const facts = (store: SqliteBuildStore) =>
    sqliteOf(store)
      .query(
        'SELECT slug, merged_at, pr_number, pr_url, target FROM build_listing_facts ORDER BY slug',
      )
      .all()
  const freshFacts = facts(old)
  sqliteOf(old).exec(`DROP TRIGGER events_listing_merge_facts_completed;
    DROP TRIGGER events_listing_merge_facts_reopened;
    DROP TRIGGER events_listing_merge_facts_pr;
    DROP TRIGGER events_listing_merge_facts_created;
    DROP TRIGGER events_listing_merge_facts_parent;
    DROP INDEX build_listing_merged_at;
    ALTER TABLE build_listing_facts DROP COLUMN merged_at;
    ALTER TABLE build_listing_facts DROP COLUMN pr_number;
    ALTER TABLE build_listing_facts DROP COLUMN pr_url;
    ALTER TABLE build_listing_facts DROP COLUMN target;`)
  await old.close()
  const upgraded = openLocalStore(root)
  try {
    expect(facts(upgraded)).toEqual(freshFacts)
    expect(await upgraded.listMergedBuildsPage('repo')).toEqual(before)
    expect((await upgraded.inspectDispatcherOverlap(new AbortController().signal)).compatible).toBe(
      true,
    )
    // Merging the open build after the upgrade keeps its pre-upgrade PR.
    await upgraded.append('mf-open', {
      actor: DISPATCHER,
      type: 'build.completed',
      payload: { outcome: 'merged' },
    })
    expect((await upgraded.listMergedBuildsPage('repo', { limit: 1 })).builds[0]).toMatchObject({
      record: { slug: 'mf-open' },
      pr: { number: 7 },
    })
  } finally {
    await upgraded.close()
  }
  // A later open finds the column and does not backfill again.
  const reopened = openLocalStore(root)
  try {
    sqliteOf(reopened).exec("UPDATE build_listing_facts SET pr_url = 'kept' WHERE slug = 'mf-leaf'")
  } finally {
    await reopened.close()
  }
  const third = openLocalStore(root)
  try {
    expect(
      sqliteOf(third)
        .query("SELECT pr_url AS url FROM build_listing_facts WHERE slug = 'mf-leaf'")
        .get(),
    ).toEqual({ url: 'kept' })
  } finally {
    await third.close()
    await rm(root, { recursive: true, force: true })
  }
})

test('feed and page statements range-scan their indexes', async () => {
  const root = await freshRoot()
  const store = openLocalStore(root)
  try {
    const plan = (statement: string, ...params: (string | number | bigint)[]) =>
      (
        sqliteOf(store)
          .query(`EXPLAIN QUERY PLAN ${statement}`)
          .all(...params) as { detail: string }[]
      ).map((row) => row.detail)
    const feed = plan(CHANGED_BUILDS_SQL, 'repo', 0n)
    expect(
      feed.some((detail) =>
        /SEARCH c USING .*INDEX build_change_positions_repo_position/.test(detail),
      ),
    ).toBe(true)
    expect(feed.some((detail) => /SCAN (c|build_change_positions)\b/.test(detail))).toBe(false)
    for (const page of [
      plan(BUILD_PAGE_SQL, 'repo', 26),
      plan(BUILD_PAGE_AFTER_SQL, 'repo', 26, '2026-01-01T00:00:00.000Z', 'slug'),
    ]) {
      expect(
        page.some((detail) => /SEARCH builds USING INDEX builds_repo_created_slug/.test(detail)),
      ).toBe(true)
      expect(page.some((detail) => /SCAN builds\b/.test(detail))).toBe(false)
      expect(page.some((detail) => /TEMP B-TREE/.test(detail))).toBe(false)
    }
    // Every filter class in both orders, first and later pages: one backward
    // search of its listing-facts index, never a scan, a sort or an event row.
    const at = '2026-01-01T00:00:00.000Z'
    for (const kind of [undefined, 'node', 'leaf'] as const)
      for (const outcome of [undefined, 'merged'] as const)
        for (const activeSince of [undefined, at])
          for (const cursor of [undefined, { order: 'created' as const, at, slug: 'slug' }]) {
            if (kind === undefined && outcome === undefined && activeSince === undefined) continue
            const query = filteredBuildPageQuery(
              'repo',
              26,
              {
                ...(kind ? { kind } : {}),
                ...(outcome ? { outcome } : {}),
                ...(activeSince ? { activeSince } : {}),
              },
              cursor,
            )
            const page = plan(query.sql, ...query.params)
            expect(
              page.some((detail) => /SEARCH f USING (COVERING )?INDEX build_listing_/.test(detail)),
            ).toBe(true)
            expect(page.some((detail) => /\bSCAN\b/.test(detail))).toBe(false)
            expect(page.some((detail) => /TEMP B-TREE/.test(detail))).toBe(false)
            expect(page.some((detail) => /\bevents\b/.test(detail))).toBe(false)
          }
    // The merged listing, every window and a later page: one search of the
    // partial merge-time index.
    for (const window of [{}, { since: at }, { until: at }, { since: at, until: at }])
      for (const cursor of [undefined, { order: 'merged' as const, at, slug: 'slug' }]) {
        const query = mergedBuildPageQuery('repo', 26, window, cursor)
        const page = plan(query.sql, ...query.params)
        expect(
          page.some((detail) => /SEARCH f USING INDEX build_listing_merged_at/.test(detail)),
        ).toBe(true)
        expect(page.some((detail) => /\bSCAN\b/.test(detail))).toBe(false)
        expect(page.some((detail) => /TEMP B-TREE/.test(detail))).toBe(false)
        expect(page.some((detail) => /\bevents\b/.test(detail))).toBe(false)
      }
  } finally {
    await store.close()
    await rm(root, { recursive: true, force: true })
  }
})

test('independent SQLite handles read exact repository prefixes during appends', async () => {
  const root = await freshRoot()
  const first = openLocalStore(root)
  const second = openLocalStore(root)
  try {
    await first.ensureRepo('prefix')
    for (let i = 0; i < 8; i++) {
      const answers = await Promise.all([
        first.getReducerValue({ kind: 'repo', repo: 'prefix' }, { reducer: 'repositoryReadFacts' }),
        second.getReducerValue(
          { kind: 'repo', repo: 'prefix' },
          { reducer: 'repositoryReadFacts' },
        ),
        second.appendRepo('prefix', {
          actor: { kind: 'dispatcher' },
          type: 'dispatcher.ticket-source-degraded',
          payload: {
            source: 'linear',
            operation: 'ready-scan',
            cause: 'rate-limited',
            message: 'limited',
            resetAt: '2026-10-20T20:00:00.000Z',
          },
        }),
      ])
      const events = await first.getRepoEvents('prefix')
      for (const answer of answers.slice(0, 2) as import('../reducer-values').ReducerValue[]) {
        expect(validateReducerValue('repositoryReadFacts', answer.value)).toBe(true)
        const acc = repositoryReadFactsReducer.advance(
          repositoryReadFactsReducer.initial(),
          events.slice(0, answer.cursor),
        )
        expect(answer.value as unknown).toEqual(repositoryReadFactsReducer.finish(acc))
      }
    }
  } finally {
    await first.close()
    await second.close()
    await rm(root, { recursive: true, force: true })
  }
})

test('repository tail enforces its window before selecting and honors through', async () => {
  const store = openLocalStore(await freshRoot())
  const repo = '/tail-window'
  try {
    await store.ensureRepo(repo)
    for (let i = 0; i < 1002; i++)
      await store.appendRepo(repo, {
        actor: humanActor('test'),
        type: 'dispatcher.pause-set',
        payload: { enabled: false },
      })
    expect(await store.getRepositoryTail(repo, 2)).toEqual(await store.getRepoEvents(repo, 2))
    expect((await store.getRepositoryTail(repo, 2)).length).toBe(1000)
    expect((await store.getRepositoryTail(repo, 3, { through: 5 })).map((e) => e.seq)).toEqual([
      4, 5,
    ])
    expect(await store.getRepositoryTail(repo, 1002)).toEqual([])
    await expect(store.getRepositoryTail(repo, 1)).rejects.toThrow('too old')
    await expect(store.getRepositoryTail('/unknown', 0)).rejects.toThrow()
    await expect(store.getRepositoryTail(repo, -1)).rejects.toThrow('cursor')
    await expect(store.getRepositoryTail(repo, 2, { through: -1 })).rejects.toThrow('cursor')
  } finally {
    await store.close()
  }
})

describe('SqliteBuildStore current ticket assets (store read cost)', () => {
  test('each listing statement seeks the full primary-key prefix, skipping history', async () => {
    const root = await freshRoot()
    const store = openLocalStore(root)
    const repo = '/acme/assets'
    const put = (kind: string, name: string, text: string) =>
      store.putTicketAsset(repo, 'T-1', {
        kind,
        name,
        layout: 'file',
        entries: [{ type: 'file', path: name, content: new TextEncoder().encode(text) }],
      })
    try {
      for (const [kind, name] of [
        ['design', 'a'],
        ['design', 'b'],
        ['ref', 'c'],
        ['ref', 'd'],
      ] as const)
        for (let revision = 0; revision < 50; revision += 1) await put(kind, name, `${revision}`)
      expect((await store.listTicketAssets(repo, 'T-1')).map((a) => [a.name, a.revision])).toEqual([
        ['a', 49],
        ['b', 49],
        ['c', 49],
        ['d', 49],
      ])
      const db = new Database(join(root, 'autobuild.sqlite'), { readonly: true })
      try {
        const plan = (sql: string, ...args: string[]) =>
          (
            db.query(`EXPLAIN QUERY PLAN ${sql}`).all(...args) as {
              detail: string
            }[]
          ).map((row) => row.detail)
        const cases = [
          [heads.FIRST_NAME, ['repo', 'ticket_id'], [repo, 'T-1']],
          [
            heads.NEXT_NAME_SAME_KIND,
            ['repo', 'ticket_id', 'kind', 'name>'],
            [repo, 'T-1', 'design', 'a'],
          ],
          [heads.FIRST_NAME_NEXT_KIND, ['repo', 'ticket_id', 'kind>'], [repo, 'T-1', 'design']],
          [heads.HEAD, ['repo', 'ticket_id', 'kind', 'name'], [repo, 'T-1', 'ref', 'c']],
        ] as const
        for (const [sql, columns, args] of cases) {
          const constraint = columns
            .map((column) => (column.endsWith('>') ? `${column}?` : `${column}=?`))
            .join(' AND ')
          const details = plan(sql, ...args)
          // A composite primary key on a rowid table is its first autoindex.
          expect(details).toContainEqual(
            expect.stringMatching(
              new RegExp(
                `^SEARCH ticket_assets USING (COVERING )?INDEX sqlite_autoindex_ticket_assets_1 \\(${constraint.replaceAll('?', '\\?')}\\)$`,
              ),
            ),
          )
          expect(details.some((d) => /\bSCAN\b|TEMP B-TREE/.test(d))).toBe(false)
        }
      } finally {
        db.close()
      }
    } finally {
      await store.close()
    }
  })
})

describe('SqliteBuildStore rollup serialization (SPEC §7.7)', () => {
  const repo = 'rollup/sqlite'
  const scope = { kind: 'rollup', repo } as const
  const request = { reducer: 'stepDurations', args: { outcome: 'all' }, read: { window: 'all' } }

  async function seed(store: SqliteBuildStore, count: number) {
    const { agentActor, KERNEL } = await import('../../events/envelope')
    for (let i = 0; i < count; i++) {
      const slug = `rollup-${i}`
      await store.createBuild({ slug, repo })
      await store.append(slug, { actor: KERNEL, type: 'plan.started', payload: { round: 1 } })
      await store.append(slug, {
        actor: agentActor('plan', 's'),
        type: 'plan.completed',
        payload: { round: 1, artifact: { kind: 'plan', rev: 0 } },
      })
    }
  }

  /** Count build-event rows each instance's private database returns, by build. */
  function countEventRows(stores: SqliteBuildStore[]): Map<string, number> {
    const rows = new Map<string, number>()
    const wrapped = new WeakSet<object>()
    for (const store of stores) {
      const sqlite = Reflect.get(store, 'sqlite') as Database
      const query = sqlite.query.bind(sqlite)
      Reflect.set(sqlite, 'query', (text: string) => {
        const statement = query(text)
        if (/FROM events WHERE build=\?1 AND seq>\?2/.test(text) && !wrapped.has(statement)) {
          wrapped.add(statement)
          const all = statement.all.bind(statement)
          Reflect.set(statement, 'all', (...args: unknown[]) => {
            const result = all(...(args as [])) as { build: string }[]
            for (const row of result) rows.set(row.build, (rows.get(row.build) ?? 0) + 1)
            return result
          })
        }
        return statement
      })
    }
    return rows
  }

  const leaseState = (database: Database, key: string) =>
    (
      database
        .query(
          "SELECT state FROM reducer_snapshots WHERE scope_kind='rollup-lease' AND scope_key=?1 AND reducer=?2",
        )
        .get(repo, key) as { state: string } | null
    )?.state

  test('cold readers on two instances read each build log once and agree', async () => {
    const root = await freshRoot()
    const clock = manualClock(CONTRACT_T0)
    const first = openLocalStore(root, { clock })
    const second = openLocalStore(root, { clock })
    try {
      await seed(first, 4)
      const rows = countEventRows([first, second])
      // Hold the first instance's lease across a real wait, so the second
      // instance contends on the lease row rather than finding a saved row.
      const read = first.getReducerValue.bind(first)
      Reflect.set(first, 'getReducerValue', async (...args: Parameters<typeof read>) => {
        if (args[0].kind === 'build') await Bun.sleep(30)
        return read(...args)
      })
      const feedFrom: string[] = []
      const feed = second.listBuildsChangedSince.bind(second)
      Reflect.set(second, 'listBuildsChangedSince', (target: string, since: string) => {
        feedFrom.push(since)
        return feed(target, since)
      })
      const answers = await Promise.all([
        first.getReducerValue(scope, request),
        Bun.sleep(5).then(() => second.getReducerValue(scope, request)),
      ])
      expect(answers[0]!.value).toEqual(answers[1]!.value)
      const plan = (answers[0]!.value as { steps: { step: string; count: number }[] }).steps
      expect(plan).toEqual([expect.objectContaining({ step: 'plan', count: 4 })])
      // The second instance waited on the lease, then found the rollup current.
      expect(feedFrom).toEqual([])
      expect(Object.fromEntries(rows)).toEqual({
        'rollup-0': 2,
        'rollup-1': 2,
        'rollup-2': 2,
        'rollup-3': 2,
      })
    } finally {
      await first.close()
      await second.close()
      await rm(root, { recursive: true, force: true })
    }
  })

  test("a crashed holder's lease is taken over once it expires by the store clock", async () => {
    const root = await freshRoot()
    const clock = manualClock(CONTRACT_T0)
    const store = openLocalStore(root, { clock })
    try {
      await seed(store, 2)
      const { resolveRollupValue } = await import('../rollups')
      const { key } = resolveRollupValue(repo, request)
      const database = Reflect.get(store, 'sqlite') as Database
      database
        .query(
          "INSERT INTO reducer_snapshots (scope_kind, scope_key, reducer, version, cursor, state, updated_at) VALUES ('rollup-lease', ?1, ?2, 1, 0, ?3, ?4)",
        )
        .run(
          repo,
          key,
          JSON.stringify({ holder: 'crashed', expiresAt: clock().getTime() + 5_000 }),
          CONTRACT_T0,
        )
      let settled = false
      const pending = store.getReducerValue(scope, request).finally(() => {
        settled = true
      })
      await Bun.sleep(60)
      expect(settled).toBe(false)
      clock.advance(10_000)
      const answer = await pending
      expect((answer.value as { steps: unknown[] }).steps).toHaveLength(1)
      // Released after the advance.
      expect(leaseState(database, key)).toBeUndefined()
    } finally {
      await store.close()
      await rm(root, { recursive: true, force: true })
    }
  })

  for (const [name, builds] of [
    ['commit', 2],
    ['renewal', 17],
  ] as const)
    test(`a holder whose lease was taken over fails at ${name} and changes nothing`, async () => {
      const root = await freshRoot()
      const clock = manualClock(CONTRACT_T0)
      const store = openLocalStore(root, { clock })
      try {
        await seed(store, builds)
        const { resolveRollupValue, RollupLeaseLostError } = await import('../rollups')
        const { key } = resolveRollupValue(repo, request)
        const database = Reflect.get(store, 'sqlite') as Database
        const thief = JSON.stringify({ holder: 'thief', expiresAt: clock().getTime() + 600_000 })
        const read = store.getReducerValue.bind(store)
        let stolen = false
        Reflect.set(store, 'getReducerValue', async (...args: Parameters<typeof read>) => {
          if (args[0].kind === 'build' && !stolen) {
            stolen = true
            database
              .query(
                "UPDATE reducer_snapshots SET state=?3 WHERE scope_kind='rollup-lease' AND scope_key=?1 AND reducer=?2",
              )
              .run(repo, key, thief)
          }
          return read(...args)
        })
        const failure = await store.getReducerValue(scope, request).catch((error: unknown) => error)
        expect(failure).toBeInstanceOf(Error)
        if (name === 'renewal') expect(failure).toBeInstanceOf(RollupLeaseLostError)
        const rollupRows = database
          .query("SELECT COUNT(*) AS n FROM reducer_snapshots WHERE scope_kind='rollup'")
          .get() as { n: number }
        expect(rollupRows.n).toBe(0)
        const absorbed = database
          .query(
            "SELECT COUNT(*) AS n FROM reducer_snapshots WHERE scope_kind='build' AND reducer LIKE 'value.absorbed.%'",
          )
          .get() as { n: number }
        expect(absorbed.n).toBe(0)
        // The thief's lease is untouched by the failed holder's release.
        expect(leaseState(database, key)).toBe(thief)
      } finally {
        await store.close()
        await rm(root, { recursive: true, force: true })
      }
    })
})

test('a cold process validates each event write before mutation when validation loads on first use', async () => {
  const env: Record<string, string> = {}
  for (const [key, value] of Object.entries(process.env))
    if (value !== undefined && !key.startsWith('AB_')) env[key] = value
  const run = async (root: string, valid: boolean) => {
    const script = `
      const { openLocalStore } = await import(${JSON.stringify(join(import.meta.dir, 'store.ts'))})
      const { Database } = await import('bun:sqlite')
      const root = process.env.STORE_ROOT
      const valid = process.env.VALID_WRITES === '1'
      const store = openLocalStore(root)
      const db = new Database(root + '/autobuild.sqlite', { readonly: true })
      const count = (table) => db.query('SELECT count(*) AS n FROM ' + table).get().n
      const deferred = !Object.keys(require.cache).some((key) => key.endsWith('/events/repository.ts'))
      const out = { deferred }
      const attempt = async (name, table, write) => {
        const before = count(table)
        try {
          await write()
          out[name] = { outcome: 'accepted', added: count(table) - before }
        } catch (error) {
          out[name] = { outcome: error?.name ?? String(error), added: count(table) - before }
        }
      }
      const human = { kind: 'human', user: 'op' }
      await store.ensureRepo('/repo')
      await attempt('repository', 'repo_events', () =>
        store.appendRepo('/repo', {
          actor: human,
          type: 'dispatcher.intake-set',
          payload: { enabled: valid ? true : 'no' },
        }),
      )
      if (!valid) {
        await store.createBuild({ slug: 'cold', repo: '/repo' })
        await attempt('build', 'events', () =>
          store.append('cold', { actor: human, type: 'build.paused', payload: { nope: 1 } }),
        )
        const session = await store.createSession({ repo: '/repo', operator: 'op' })
        await attempt('session', 'session_events', () =>
          store.appendSessionEvent(session.id, {
            actor: human,
            type: 'message.posted',
            payload: { text: 7 },
          }),
        )
      }
      db.close()
      await store.close()
      console.log(JSON.stringify(out))
    `
    const proc = Bun.spawn([process.execPath, '-e', script], {
      env: { ...env, STORE_ROOT: root, VALID_WRITES: valid ? '1' : '0' },
      stdout: 'pipe',
      stderr: 'pipe',
    })
    const [stdout, stderr, code] = await Promise.all([
      new Response(proc.stdout).text(),
      new Response(proc.stderr).text(),
      proc.exited,
    ])
    expect(code, stderr).toBe(0)
    return JSON.parse(stdout.trim())
  }
  const rejected = { outcome: 'EventValidationError', added: 0 }
  expect(await run(await freshRoot(), false)).toEqual({
    deferred: true,
    repository: rejected,
    build: rejected,
    session: rejected,
  })
  expect(await run(await freshRoot(), true)).toEqual({
    deferred: true,
    repository: { outcome: 'accepted', added: 1 },
  })
}, 60_000)
