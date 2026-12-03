/**
 * #1520: per-ticket active-identity lookups over the real Postgres build
 * store and ticket source, where a build's stored ticket id differs from the
 * readable id (`ENG-N`): an internal id, a case variant, the `database`
 * source, a migrated pre-image, and a migration into an internal id that only
 * the projected identity maps back. Skips without `AB_POSTGRES_TEST_URL`.
 */
import { describe, expect, test } from 'bun:test'
import { SQL } from 'bun'
import {
  ActiveTicketLookup,
  DISPATCHER,
  KERNEL,
  MemoryBlobStore,
  humanActor,
  identityNeed,
  matchesTicket,
  resolveActiveRef,
} from '@defrex/autobuild/testing'
import { migratePostgres } from './schema'
import { openPostgresBuildStore } from './store'
import { openPostgresTicketDatabase } from './tickets'

const testUrl = process.env.AB_POSTGRES_TEST_URL?.trim()
const REPO = 'https://github.com/acme/identity'

async function isolatedDatabase(): Promise<{ url: string; cleanup: () => Promise<void> }> {
  if (!testUrl) throw new Error('AB_POSTGRES_TEST_URL is required')
  const schema = `ab_identity_${crypto.randomUUID().replaceAll('-', '')}`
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
      const sql = new SQL(testUrl)
      try {
        await sql.unsafe(`DROP SCHEMA ${schema} CASCADE`)
      } finally {
        await sql.close()
      }
    },
  }
}

if (!testUrl)
  describe('hosted active-ticket identity on PostgreSQL', () => {
    test.skip('set AB_POSTGRES_TEST_URL to run hosted identity equivalence', () => {})
  })
else
  test('hosted active-ticket lookups match stored internal, case, database and migrated ids', async () => {
    const isolated = await isolatedDatabase()
    const tickets = await openPostgresTicketDatabase(isolated.url)
    const store = await openPostgresBuildStore(isolated.url, new MemoryBlobStore())
    try {
      const source = tickets.source({
        teamKey: 'ENG',
        repo: REPO,
        lifecycle: { triage: 'Triage', ready: 'Ready', doing: 'Doing', done: 'Done' },
      })
      const readable: string[] = []
      for (let i = 1; i <= 6; i++)
        readable.push((await source.create({ title: `T${i}`, body: 'Body' })).ref.id)
      const internal = async (id: string) =>
        String(
          (
            await tickets.sql`SELECT id FROM ab_tickets WHERE repo = ${REPO} AND readable_id = ${id}`
          )[0].id,
        )
      const [eng1, eng2, eng3, eng4, eng5, eng6] = readable as [
        string,
        string,
        string,
        string,
        string,
        string,
      ]
      const internal1 = await internal(eng1)
      const internal6 = await internal(eng6)
      expect(internal1).not.toBe(eng1)
      await store.ensureRepo(REPO)
      const migration = {
        identity: 'file-to-hosted',
        from: 'file',
        to: 'hosted',
        mapping: { 'F-4': eng4, 'F-6': internal6 },
      }
      await store.appendRepo(REPO, {
        actor: humanActor('operator'),
        type: 'tickets.migration-recorded',
        payload: migration,
      })
      const migrations = { migrations: [migration] }
      const builds: [string, { source: string; id: string }, ('completed' | 'aborted')?][] = [
        ['b-internal', { source: 'hosted', id: internal1 }],
        ['b-case', { source: 'hosted', id: eng2.toLowerCase() }],
        ['b-database', { source: 'database', id: eng3 }],
        ['b-migrated', { source: 'file', id: 'F-4' }],
        ['b-canonical', { source: 'hosted', id: eng5 }],
        ['b-combined', { source: 'file', id: 'F-6' }],
        ['b-completed', { source: 'hosted', id: eng1 }, 'completed'],
        ['b-aborted', { source: 'hosted', id: eng5 }, 'aborted'],
      ]
      for (const [slug, ticket, end] of builds) {
        await store.createBuild({
          slug,
          repo: REPO,
          ticket,
          created: {
            actor: DISPATCHER,
            type: 'build.created',
            payload: { ticket, repo: REPO, baseBranch: 'main' },
          },
        })
        if (end === 'completed')
          await store.append(slug, {
            actor: DISPATCHER,
            type: 'build.completed',
            payload: { outcome: 'merged' },
          })
        if (end === 'aborted')
          await store.append(slug, { actor: KERNEL, type: 'build.aborted', payload: {} })
      }
      // The janitor's identity duty, with the real source's `get`. The
      // Postgres source returns `database` refs; hosted transport presents
      // those same readable ids as `hosted` refs to the dispatcher.
      const digests = await store.getRepoBuildDigests(REPO)
      const projected: { build: string; recorded: string; canonical: string }[] = []
      for (const [slug, ticket] of builds) {
        const want = identityNeed({ slug, ticket }, digests.get(slug), {}, migrations, 'hosted')
        if (want.need !== 'project') continue
        const resolved = await source.get(want.ref.id)
        projected.push({
          build: slug,
          recorded: want.ref.id,
          canonical: resolved?.ref.source === source.name ? resolved.ref.id : want.ref.id,
        })
      }
      await store.appendRepo(REPO, {
        actor: DISPATCHER,
        type: 'ticket.identity-recorded',
        payload: { identities: projected },
      })
      // Read the projection back as the dispatcher's reduced facts fold it.
      const identities: Record<string, { recorded: string; canonical: string }> = {}
      for (const event of await store.getRepoEvents(REPO))
        if (event.type === 'ticket.identity-recorded')
          for (const { build, recorded, canonical } of event.payload.identities)
            identities[build] = { recorded, canonical }
      expect(identities['b-internal']).toEqual({ recorded: internal1, canonical: eng1 })
      expect(identities['b-combined']).toEqual({ recorded: internal6, canonical: eng6 })

      const lookup = (projection = identities) =>
        new ActiveTicketLookup(store, {
          repo: REPO,
          destination: 'hosted',
          migrations,
          identities: projection,
        })
      // The pass-wide scan the lookups replaced.
      const oracle = async (requested: { source: string; id: string }) => {
        const found: string[] = []
        for (const record of await store.listBuilds()) {
          if (record.repo !== REPO || record.ticket === undefined) continue
          if (digests.get(record.slug)?.terminal !== undefined) continue
          const ref = resolveActiveRef(migrations, record.ticket, 'hosted', record.slug)
          if (matchesTicket(requested, ref, record.slug, identities)) found.push(record.slug)
        }
        return found.sort()
      }
      const expected: Record<string, string[]> = {
        [eng1]: ['b-internal'],
        [eng2]: ['b-case'],
        [eng3]: ['b-database'],
        [eng4]: ['b-migrated'],
        [eng5]: ['b-canonical'],
        [eng6]: ['b-combined'],
      }
      const active = lookup()
      for (const id of readable) {
        const ref = { source: 'hosted', id }
        const found = (await active.find(ref)).map(({ slug }) => slug).sort()
        expect(found).toEqual(expected[id]!)
        expect(found).toEqual(await oracle(ref))
      }
      expect(
        [
          ...(await active.activeKeys(readable.map((id) => ({ ref: { source: 'hosted', id } })))),
        ].sort(),
      ).toEqual(readable.map((id) => `hosted:${id}`).sort())
      // The projection supplies the equivalence: the exact readable query
      // alone misses the internal-id build, and the reverse-migrated alias
      // closure alone reaches the combined one.
      expect(await store.listWorkBuilds(REPO, { ticket: { source: 'hosted', id: eng1 } })).toEqual(
        [],
      )
      expect(await lookup({}).find({ source: 'hosted', id: eng1 })).toEqual([])
      expect(await lookup({}).find({ source: 'hosted', id: eng6 })).toEqual([])
    } finally {
      await store.close()
      await tickets.close()
      await isolated.cleanup()
    }
  })
