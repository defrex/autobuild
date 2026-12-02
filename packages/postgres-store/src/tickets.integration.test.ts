import { describe, test } from 'bun:test'
import { SQL } from 'bun'
import { describeTicketSourceContract } from '@defrex/autobuild/plugin-sdk'
import { migratePostgres } from './schema'
import { openPostgresTicketDatabase } from './tickets'
import { TicketRevisionConflict } from '@defrex/autobuild/hosted-tickets'

const testUrl = process.env.AB_POSTGRES_TEST_URL?.trim()

async function isolatedDatabase(): Promise<{ url: string; cleanup(): Promise<void> }> {
  if (!testUrl) throw new Error('AB_POSTGRES_TEST_URL is required')
  const schema = `ab_tickets_${crypto.randomUUID().replaceAll('-', '')}`
  const admin = new SQL(testUrl)
  await admin.unsafe(`CREATE SCHEMA ${schema}`)
  await admin.close()
  const scoped = new URL(testUrl)
  scoped.searchParams.set('options', `-csearch_path=${schema}`)
  await migratePostgres(scoped.toString())
  return {
    url: scoped.toString(),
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

if (!testUrl) {
  describe('PostgreSQL TicketSource live contract', () => {
    test.skip('set AB_POSTGRES_TEST_URL to run TicketSource conformance', () => {})
  })
} else {
  describeTicketSourceContract('PostgresTicketSource', async () => {
    const isolated = await isolatedDatabase()
    const database = await openPostgresTicketDatabase(isolated.url)
    return {
      source: database.source({
        teamKey: 'AUT',
        repo: 'https://github.com/acme/one',
        lifecycle: { triage: 'Triage', ready: 'Ready', doing: 'Doing', done: 'Done' },
      }),
      states: { ready: 'Ready', claimed: 'Doing', completed: 'Done' },
      editableLabel: 'autobuild',
      cleanup: async () => {
        await database.close()
        await isolated.cleanup()
      },
    }
  })
}

import { expect } from 'bun:test'
if (testUrl)
  test('project sources isolate reused ids, creation keys, blockers, comments and lifecycle policy', async () => {
    const isolated = await isolatedDatabase()
    const database = await openPostgresTicketDatabase(isolated.url)
    const one = database.source({
      teamKey: 'AUT',
      repo: 'https://github.com/acme/one',
      lifecycle: { triage: 'Inbox', ready: 'Open', doing: 'Open', done: 'Complete' },
      createState: 'Draft',
      proposalState: 'Proposed',
    })
    const two = database.source({
      teamKey: 'TWO',
      repo: 'https://github.com/acme/two',
      lifecycle: { triage: 'Backlog', ready: 'Todo', doing: 'Active', done: 'Shipped' },
    })
    try {
      const a = await one.create({ title: 'One', body: 'Body' }, { idempotencyKey: 'same' })
      const b = await two.create({ title: 'Two', body: 'Body' }, { idempotencyKey: 'same' })
      expect(a.ref.id).not.toBe(b.ref.id)
      expect(a.state).toBe('Draft')
      expect(b.state).toBe('Backlog')
      expect((await one.get(a.ref.id))?.comments).toEqual([])
      expect(await one.get('missing')).toBeNull()
      expect(await two.get(a.ref.id)).toBeNull()
      expect(await two.claim(a.ref.id)).toBe(false)
      for (const operation of [
        () => two.comment(a.ref.id, 'foreign'),
        () => two.update(a.ref.id, { body: 'foreign' }),
        () => two.transition(a.ref.id, 'Todo'),
        () => two.addBlocker(b.ref.id, a.ref.id),
        () => two.removeBlocker(a.ref.id, b.ref.id),
        () => two.create({ title: 'Foreign blocker', body: 'Body', blockedBy: [a.ref.id] }),
      ])
        await expect(operation()).rejects.toThrow('unknown ticket')
      expect(await two.dependencyStates([a.ref.id])).toEqual([
        { id: a.ref.id, exists: false, resolved: false, blockedBy: [] },
      ])
      // Reused historical ids must stay independent as well.
      await database.sql`UPDATE ab_tickets SET id = ${a.ref.id} WHERE repo = 'https://github.com/acme/two' AND readable_id = ${b.ref.id}`
      await one.comment(a.ref.id, 'one comment')
      await two.comment(a.ref.id, 'two comment')
      expect((await one.get(a.ref.id))?.comments?.map((c) => c.body)).toEqual(['one comment'])
      expect((await two.get(a.ref.id))?.comments?.map((c) => c.body)).toEqual(['two comment'])
      const exact = '  ☃\r\n\r\ntrailing  \n'
      await one.comment(a.ref.id, exact)
      await one.comment(a.ref.id, 'Attached asset: evidence/test.png\n')
      await database.sql`UPDATE ab_ticket_comments SET created_at = '2026-01-02T00:00:00Z'
        WHERE repo = 'https://github.com/acme/one' AND ticket_id = (SELECT id FROM ab_tickets WHERE repo = 'https://github.com/acme/one' AND readable_id = ${a.ref.id})`
      await database.sql`UPDATE ab_ticket_comments SET created_at = '2026-01-01T00:00:00Z'
        WHERE repo = 'https://github.com/acme/one' AND ticket_id = (SELECT id FROM ab_tickets WHERE repo = 'https://github.com/acme/one' AND readable_id = ${a.ref.id}) AND seq = 3`
      expect((await one.get(a.ref.id))?.comments).toEqual([
        { body: 'Attached asset: evidence/test.png\n', createdAt: '2026-01-01T00:00:00.000Z' },
        { body: 'one comment', createdAt: '2026-01-02T00:00:00.000Z' },
        { body: exact, createdAt: '2026-01-02T00:00:00.000Z' },
      ])
      expect(
        (await one.listReady({ state: 'Draft' })).tickets.every((t) => t.comments === undefined),
      ).toBe(true)
      await one.transition(a.ref.id, 'Complete')
      await two.transition(a.ref.id, 'Shipped')
      expect((await one.get(a.ref.id))?.resolved).toBe(true)
      expect((await two.get(a.ref.id))?.resolved).toBe(true)
      expect((await one.get(a.ref.id))?.title).toBe('One')
      expect((await two.get(a.ref.id))?.title).toBe('Two')
      const comments =
        await database.sql`SELECT repo, seq, body FROM ab_ticket_comments WHERE seq = 1 ORDER BY repo`
      expect(comments.map((row: { body: string }) => row.body)).toEqual([
        'one comment',
        'two comment',
      ])
      expect(comments.map((row: { seq: number }) => Number(row.seq))).toEqual([1, 1])
      expect(
        (await one.create({ title: 'ignored', body: 'ignored' }, { idempotencyKey: 'same' })).title,
      ).toBe('One')
      expect(
        (await two.create({ title: 'ignored', body: 'ignored' }, { idempotencyKey: 'same' })).title,
      ).toBe('Two')
    } finally {
      await database.close()
      await isolated.cleanup()
    }
  })

if (testUrl) {
  test('readable numbering serializes independent pools, adopts creation keys, and survives deletion and prefix changes', async () => {
    const isolated = await isolatedDatabase()
    const a = await openPostgresTicketDatabase(isolated.url)
    const b = await openPostgresTicketDatabase(isolated.url)
    const context = {
      repo: 'one',
      teamKey: 'Eng',
      lifecycle: { triage: 'Triage', ready: 'Ready', doing: 'Doing', done: 'Done' },
    }
    const one = a.source(context),
      otherPool = b.source(context)
    const draft = { title: 'Ticket', body: 'Body' }
    try {
      const adopted = await Promise.all(
        Array.from({ length: 12 }, (_, i) =>
          (i % 2 ? one : otherPool).create(draft, { idempotencyKey: 'same' }),
        ),
      )
      expect(new Set(adopted.map((t) => t.ref.id))).toEqual(new Set(['Eng-1']))
      const created = await Promise.all(
        Array.from({ length: 12 }, (_, i) => (i % 2 ? one : otherPool).create(draft)),
      )
      expect(new Set(created.map((t) => t.ref.id)).size).toBe(12)
      expect(
        (await a.sql`SELECT last_number::text FROM ab_ticket_counters WHERE repo = 'one'`)[0]
          .last_number,
      ).toBe('13')
      await a.sql`DELETE FROM ab_tickets WHERE repo = 'one' AND ticket_number = 13`
      const changed = a.source({ ...context, teamKey: 'NEW' })
      expect((await changed.create(draft)).ref.id).toBe('NEW-14')
      expect((await one.create(draft)).ref.id).toBe('Eng-15')
      expect((await one.get('eng-1'))?.ref.id).toBe('Eng-1')
      expect((await a.source({ ...context, repo: 'two' }).create(draft)).ref.id).toBe('Eng-1')
      const [legacy] =
        await a.sql`SELECT id FROM ab_tickets WHERE repo = 'one' AND ticket_number = 1`
      expect(await b.source({ ...context, repo: 'two' }).get(String(legacy.id))).toBeNull()
      await expect(one.create({ ...draft, blockedBy: ['missing'] })).rejects.toThrow(
        'unknown ticket',
      )
      expect((await one.create(draft)).ref.id).toBe('Eng-16')
      await a.sql`ALTER TABLE ab_tickets ADD CONSTRAINT fail_insert CHECK (title <> 'rollback')`
      await expect(one.create({ title: 'rollback', body: 'Body' })).rejects.toThrow()
      expect((await one.create(draft)).ref.id).toBe('Eng-17')
      // bigint allocation never passes through a JS number.
      await a.sql`UPDATE ab_ticket_counters SET last_number = 9007199254740992 WHERE repo = 'one'`
      expect((await one.create(draft)).ref.id).toBe('Eng-9007199254740993')
    } finally {
      await a.close()
      await b.close()
      await isolated.cleanup()
    }
  })

  test('all operations accept legacy and mixed-case ids and normalize blocker identity', async () => {
    const isolated = await isolatedDatabase()
    const db = await openPostgresTicketDatabase(isolated.url)
    const source = db.source({
      repo: 'one',
      teamKey: 'ENG',
      lifecycle: { triage: 'Triage', ready: 'Ready', doing: 'Doing', done: 'Done' },
    })
    try {
      const first = await source.create({ title: 'One', body: 'Body' })
      const [row] =
        await db.sql`SELECT id FROM ab_tickets WHERE repo = 'one' AND readable_id = ${first.ref.id}`
      const legacy = String(row.id)
      expect((await source.get(legacy))?.ref.id).toBe('ENG-1')
      await source.comment('eng-1', 'comment')
      for (const id of [legacy, 'ENG-1', 'eng-1']) {
        expect((await source.get(id))?.comments?.map((comment) => comment.body)).toEqual([
          'comment',
        ])
      }
      await source.update(legacy, { body: 'changed' })
      await source.transition('eNg-1', 'Ready')
      expect(await source.claim('eng-1')).toBe(true)
      expect(await source.claim(legacy)).toBe(false)
      const second = await source.create({
        title: 'Two',
        body: 'Body',
        blockedBy: [legacy, 'eng-1', 'ENG-1'],
      })
      expect(second.blockedBy).toEqual(['ENG-1'])
      await source.addBlocker('eng-2', legacy)
      await expect(source.addBlocker('eng-1', legacy)).rejects.toThrow('cannot block itself')
      // Existing ids report their row's native state; the read count is unchanged.
      const legacyState = (await source.get(legacy))?.state
      const secondState = (await source.get('eng-2'))?.state
      expect(legacyState).toBeString()
      expect(await source.dependencyStates([legacy, 'eNg-2'])).toEqual([
        { id: legacy, exists: true, resolved: false, state: legacyState!, blockedBy: [] },
        { id: 'eNg-2', exists: true, resolved: false, state: secondState!, blockedBy: ['ENG-1'] },
      ])
      await source.removeBlocker('eNg-2', 'eng-1')
      expect((await source.get('eng-2'))?.blockedBy).toBeUndefined()
      await source.addBlocker('ENG-2', 'eng-1')
      await source.removeBlocker('eng-2', legacy)
      expect((await source.get('eng-2'))?.blockedBy).toBeUndefined()
      await source.transition(legacy, 'Done')
      expect((await source.get('eng-1'))?.resolved).toBe(true)
    } finally {
      await db.close()
      await isolated.cleanup()
    }
  })
}
if (testUrl)
  test('priority persists, is revisioned, survives omitting updates, and orders the ready listing', async () => {
    const isolated = await isolatedDatabase()
    const database = await openPostgresTicketDatabase(isolated.url)
    const source = database.source({
      repo: 'https://github.com/acme/priority',
      teamKey: 'ENG',
      lifecycle: { triage: 'Triage', ready: 'Ready', doing: 'Doing', done: 'Done' },
    })
    try {
      expect(source.priority).toBe(true)
      const n1 = await source.create({ title: 'N1', body: 'Body' }, { state: 'Ready' })
      const l1 = await source.create(
        { title: 'L1', body: 'Body', priority: 'low' },
        { state: 'Ready' },
      )
      const n2 = await source.create({ title: 'N2', body: 'Body' }, { state: 'Ready' })
      const h1 = await source.create(
        { title: 'H1', body: 'Body', priority: 'high' },
        { state: 'Ready' },
      )
      const u1 = await source.create(
        { title: 'U1', body: 'Body', priority: 'urgent' },
        { state: 'Ready' },
      )
      expect([u1.priority, h1.priority, l1.priority]).toEqual(['urgent', 'high', 'low'])
      expect('priority' in n1).toBe(false)
      const ready = await source.listReady({ state: 'Ready' })
      expect(ready.tickets.map((ticket) => ticket.title)).toEqual(['U1', 'H1', 'N1', 'N2', 'L1'])
      const first = await source.listPage!({ state: 'Ready' }, { limit: 2 })
      expect(first.tickets.map((ticket) => ticket.title)).toEqual(['U1', 'H1'])
      expect(first.total).toBe(5)
      const rest = await source.listPage!({ state: 'Ready' }, { limit: 3, offset: 2 })
      expect(rest.tickets.map((ticket) => ticket.title)).toEqual(['N1', 'N2', 'L1'])
      const newest = await source.listPage!({ state: 'Ready' }, { limit: 5, order: 'newest' })
      expect(newest.tickets.map((ticket) => ticket.title)).toEqual(['U1', 'H1', 'N2', 'L1', 'N1'])
      expect((await source.get(u1.ref.id))?.priority).toBe('urgent')
      expect((await source.get(h1.ref.id))?.priority).toBe('high')
      expect('priority' in ((await source.get(n1.ref.id)) ?? {})).toBe(false)

      const id = n2.ref.id
      await source.update(id, { priority: 'urgent' })
      const urgent = (await source.get(id))!
      expect(urgent.priority).toBe('urgent')
      expect(BigInt(urgent.revision)).toBe(BigInt(n2.revision) + 1n)
      await source.update(id, { priority: 'urgent' })
      expect((await source.get(id))?.revision).toBe(urgent.revision)

      await source.update(id, { title: 'N2 renamed' })
      const renamed = (await source.get(id))!
      expect(renamed.priority).toBe('urgent')
      expect(
        (await source.listReady({ state: 'Ready' })).tickets.map((ticket) => ticket.title),
      ).toEqual(['N2 renamed', 'U1', 'H1', 'N1', 'L1'])

      await expect(
        source.mutateIfRevision(id, urgent.revision, {
          kind: 'update',
          patch: { priority: 'normal' },
        }),
      ).rejects.toBeInstanceOf(TicketRevisionConflict)
      expect((await source.get(id))?.priority).toBe('urgent')
      await source.mutateIfRevision(id, renamed.revision, {
        kind: 'update',
        patch: { priority: 'normal' },
      })
      const cleared = (await source.get(id))!
      expect('priority' in cleared).toBe(false)
      expect(BigInt(cleared.revision)).toBe(BigInt(renamed.revision) + 1n)
    } finally {
      await database.close()
      await isolated.cleanup()
    }
  })

if (testUrl)
  test('revision checks serialize independent clients, batches roll back, and bigint versions stay exact', async () => {
    const isolated = await isolatedDatabase()
    const first = await openPostgresTicketDatabase(isolated.url)
    const second = await openPostgresTicketDatabase(isolated.url)
    const context = {
      repo: 'https://github.com/acme/revisions',
      teamKey: 'ENG',
      lifecycle: { triage: 'Triage', ready: 'Ready', doing: 'Doing', done: 'Done' },
    }
    const a = first.source(context)
    const b = second.source(context)
    try {
      const ticket = await a.create({ title: 'Original', body: 'Body' }, { state: 'Ready' })
      const id = ticket.ref.id
      const [stored] =
        await first.sql`SELECT id FROM ab_tickets WHERE repo = ${context.repo} AND readable_id = ${id}`
      const legacy = String(stored.id)
      const writes = await Promise.allSettled([
        a.mutateIfRevision(id.toLowerCase(), ticket.revision, {
          kind: 'update',
          patch: { title: 'First' },
        }),
        b.mutateIfRevision(legacy, ticket.revision, { kind: 'update', patch: { title: 'Second' } }),
      ])
      expect(writes.filter((result) => result.status === 'fulfilled')).toHaveLength(1)
      expect(writes.filter((result) => result.status === 'rejected')).toHaveLength(1)
      const current = (await a.get(id))!
      const one = await a.create({ title: 'Blocker one', body: 'Body' })
      const two = await a.create({ title: 'Blocker two', body: 'Body' })
      await expect(
        a.mutateIfRevision(id, current.revision, {
          kind: 'blockers',
          operation: 'block',
          ids: [one.ref.id, 'missing'],
        }),
      ).rejects.toThrow('unknown ticket')
      expect(await a.get(id)).toEqual(current)
      await expect(
        a.mutateIfRevision(id.toLowerCase(), current.revision, {
          kind: 'blockers',
          operation: 'block',
          ids: [legacy],
        }),
      ).rejects.toThrow('cannot block itself')
      expect(await a.get(legacy)).toEqual(current)
      await a.mutateIfRevision(id, current.revision, {
        kind: 'blockers',
        operation: 'block',
        ids: [one.ref.id, one.ref.id.toLowerCase(), two.ref.id],
      })
      const blocked = (await a.get(id))!
      expect(BigInt(blocked.revision)).toBe(BigInt(current.revision) + 1n)
      expect(blocked.blockedBy?.sort()).toEqual([one.ref.id, two.ref.id].sort())
      await expect(
        a.mutateIfRevision(id, current.revision, { kind: 'transition', state: 'Done' }),
      ).rejects.toThrow('current revision')
      await expect(
        a.mutateIfRevision(id, current.revision, {
          kind: 'blockers',
          operation: 'unblock',
          ids: [one.ref.id],
        }),
      ).rejects.toThrow('current revision')
      await a.comment(id, 'Separate comment')
      expect((await a.get(id))?.revision).toBe(blocked.revision)
      expect(await a.claim(id)).toBe(true)
      expect((await a.get(id))?.revision).not.toBe(blocked.revision)
      await first.sql`UPDATE ab_tickets SET revision = 9007199254740993 WHERE repo = ${context.repo} AND readable_id = ${id}`
      expect((await a.get(id))?.revision).toBe('9007199254740993')
      await b.mutateIfRevision(id, '9007199254740993', {
        kind: 'update',
        patch: { body: 'Exact bigint' },
      })
      expect((await a.get(id))?.revision).toBe('9007199254740994')
      expect((await a.listReady({})).tickets.find((t) => t.ref.id === id)?.revision).toBe(
        '9007199254740994',
      )
    } finally {
      await first.close()
      await second.close()
      await isolated.cleanup()
    }
  })

if (testUrl)
  test('get and list pair blocker sets with their revision during concurrent writes', async () => {
    const isolated = await isolatedDatabase()
    const database = await openPostgresTicketDatabase(isolated.url)
    const source = database.source({
      repo: 'https://github.com/acme/snapshots',
      teamKey: 'ENG',
      lifecycle: { triage: 'Triage', ready: 'Ready', doing: 'Doing', done: 'Done' },
    })
    try {
      const blocker = await source.create({ title: 'Blocker', body: 'Body' })
      const target = await source.create({ title: 'Target', body: 'Body' })
      const writer = async () => {
        for (let i = 0; i < 30; i++) {
          await source.addBlocker(target.ref.id, blocker.ref.id)
          await source.removeBlocker(target.ref.id, blocker.ref.id)
        }
      }
      const reader = async () => {
        for (let i = 0; i < 60; i++) {
          const single = (await source.get(target.ref.id))!
          const listed = (await source.listReady({})).tickets.find(
            (t) => t.ref.id === target.ref.id,
          )!
          for (const ticket of [single, listed])
            expect(ticket.blockedBy ?? []).toEqual(
              BigInt(ticket.revision) % 2n === 0n ? [blocker.ref.id] : [],
            )
        }
      }
      await Promise.all([writer(), reader()])
    } finally {
      await database.close()
      await isolated.cleanup()
    }
  })

import { PostgresProjectRegistry } from './projects'
import { PostgresTicketPolicyStore } from './ticket-policy'
import { PostgresTicketGrantStore } from './ticket-grants'

if (testUrl)
  test('ticket policy and grants persist independently, expire, and cannot revive after registration removal', async () => {
    const isolated = await isolatedDatabase()
    const sql = new SQL(isolated.url)
    const projects = new PostgresProjectRegistry(sql)
    const policies = new PostgresTicketPolicyStore(sql)
    const grants = new PostgresTicketGrantStore(sql)
    const repo = 'https://github.com/acme/independent'
    const now = new Date('2026-10-16T12:00:00Z')
    const policy = {
      version: 1 as const,
      tickets: {
        source: 'hosted' as const,
        teamKey: 'ENG',
        triageState: 'triage',
        readyState: 'ready',
        claimedState: 'doing',
        doneState: 'done',
        createState: 'triage',
        proposalState: 'triage',
      },
    }
    try {
      await projects.add(repo, 'owner')
      await Promise.all([policies.put(repo, policy, 'one'), policies.put(repo, policy, 'two')])
      expect(await new PostgresTicketPolicyStore(sql).get(repo)).toEqual(policy)
      expect((await sql`SELECT * FROM builds`).length).toBe(0)
      expect((await sql`SELECT * FROM repo_events`).length).toBe(0)
      const runner = await grants.issue(repo, 'execution', 'runner', null, now)
      const phase = await grants.issue(repo, 'execution', 'phase', runner.grant, now)
      expect(await new PostgresTicketGrantStore(sql).authenticate(phase.token, now)).toEqual(
        phase.grant,
      )
      expect(await grants.authenticate(runner.token, new Date(now.getTime() + 300_001))).toBeNull()
      await grants.renew(runner.grant.id, repo, new Date(now.getTime() + 240_000))
      expect(
        await grants.authenticate(phase.token, new Date(now.getTime() + 360_000)),
      ).not.toBeNull()
      await grants.revoke(runner.grant.id, repo)
      expect(await grants.authenticate(phase.token, now)).toBeNull()
      const active = await grants.issue(repo, 'other', 'runner', null, now)
      await projects.remove(repo, 'owner')
      await projects.add(repo, 'owner')
      expect(await policies.get(repo)).toBeNull()
      expect(await grants.authenticate(active.token, now)).toBeNull()
      await policies.put(repo, policy, 'owner')
      expect(await policies.get(repo)).toEqual(policy)
    } finally {
      await sql.close()
      await isolated.cleanup()
    }
  })

if (testUrl)
  test('durable custom states preserve purposes, role ordering, case variants and project isolation', async () => {
    const isolated = await isolatedDatabase()
    const db = await openPostgresTicketDatabase(isolated.url)
    const repo = 'https://github.com/acme/states'
    const lifecycle = { triage: 'Backlog', ready: 'Todo', doing: 'In Progress', done: 'Done' }
    const context = {
      repo,
      teamKey: 'ENG',
      lifecycle,
      createState: 'Draft',
      proposalState: 'Proposals',
    }
    const source = db.source(context)
    try {
      expect((await source.listStates()).map((s) => s.name)).toEqual([
        'Backlog',
        'Todo',
        'In Progress',
        'Done',
        'Draft',
        'Proposals',
      ])
      const concurrent = await Promise.allSettled([
        source.addState('icebox', { about: 'Deferred' }),
        db.source(context).addState('icebox', { about: 'Deferred' }),
      ])
      expect(concurrent.filter((r) => r.status === 'fulfilled')).toHaveLength(1)
      expect(concurrent.filter((r) => r.status === 'rejected')).toHaveLength(1)
      await source.addState('aaa')
      expect((await source.listStates()).map((s) => s.name)).toEqual([
        'Backlog',
        'Todo',
        'In Progress',
        'Done',
        'Draft',
        'Proposals',
        'aaa',
        'icebox',
      ])
      await source.addState('ready')
      expect((await source.listStates()).at(-1)?.name).toBe('ready')
      const peer = db.source(context)
      const ticket = await peer.create({ title: 'Deferred', body: 'Body' }, { state: 'ICEBOX' })
      expect(ticket.state).toBe('icebox')
      const [stored] =
        await db.sql`SELECT id FROM ab_tickets WHERE repo = ${repo} AND readable_id = ${ticket.ref.id}`
      const legacyId = String(stored.id)
      await source.mutateIfRevision(ticket.ref.id.toLowerCase(), ticket.revision, {
        kind: 'transition',
        state: 'AAA',
      })
      const moved = await peer.get(legacyId)
      expect(moved?.ref.id).toBe(ticket.ref.id)
      expect(moved?.state).toBe('aaa')
      expect(moved?.revision).not.toBe(ticket.revision)
      await expect(
        source.mutateIfRevision(ticket.ref.id, ticket.revision, {
          kind: 'transition',
          state: 'icebox',
        }),
      ).rejects.toThrow('current revision')
      await source.mutateIfRevision(legacyId, moved!.revision, {
        kind: 'transition',
        state: 'ICEBOX',
      })
      expect((await source.listStates()).find((s) => s.name === 'icebox')).toEqual({
        name: 'icebox',
        tickets: 1,
        about: 'Deferred',
      })
      await expect(source.addState('icebox', { about: 'Changed' })).rejects.toThrow(
        'already exists',
      )
      // Configured legacy names need not obey custom creation grammar.
      const legacy = db.source({
        repo,
        teamKey: 'ENG',
        lifecycle: { ...lifecycle, ready: 'ICEBOX' },
      })
      await legacy.listStates()
      await expect(source.addState('icebox')).rejects.toThrow('already exists')
      await expect(source.listReady({ state: 'Icebox' })).rejects.toThrow('ambiguous')
      expect((await source.listReady({ state: 'icebox' })).tickets).toHaveLength(1)
      for (const operation of [
        () => source.create({ title: 'Bad', body: 'Body' }, { state: 'unknown' }),
        () => source.transition(ticket.ref.id, 'unknown'),
        () => source.listReady({ state: 'unknown' }),
      ])
        await expect(operation()).rejects.toThrow('Backlog')
      expect((await source.get(ticket.ref.id))?.state).toBe('icebox')
      const changed = db.source({
        repo,
        teamKey: 'ENG',
        lifecycle: { ...lifecycle, triage: 'Inbox' },
      })
      const names = (await changed.listStates()).map((s) => s.name)
      expect(names.slice(0, 4)).toEqual(['Inbox', 'Todo', 'In Progress', 'Done'])
      expect(names).toContain('Backlog')
      await changed.transition(ticket.ref.id, 'Backlog')
      expect((await changed.listReady({ state: 'Backlog' })).tickets).toHaveLength(1)
      const shared = db.source({
        repo: 'https://github.com/acme/shared',
        teamKey: 'ENG',
        lifecycle: { triage: 'One', ready: 'One', doing: 'Two', done: 'Three' },
      })
      expect((await shared.listStates()).map((s) => s.name)).toEqual(['One', 'Two', 'Three'])
      await expect(shared.listReady({ state: 'icebox' })).rejects.toThrow('unknown state')
    } finally {
      await db.close()
      await isolated.cleanup()
    }
  })

if (testUrl)
  test('policy publication retains empty and populated former roles before any source access', async () => {
    const isolated = await isolatedDatabase()
    const db = await openPostgresTicketDatabase(isolated.url)
    const repo = 'https://github.com/acme/policy-states'
    const projects = new PostgresProjectRegistry(db.sql)
    const policies = new PostgresTicketPolicyStore(db.sql)
    const old = {
      version: 1 as const,
      tickets: {
        source: 'hosted' as const,
        teamKey: 'SAME',
        triageState: 'Old empty',
        readyState: 'Old populated',
        claimedState: 'Doing',
        doneState: 'Done',
        createState: 'Old empty',
        proposalState: 'Old empty',
      },
    }
    try {
      await projects.add(repo, 'owner')
      await policies.put(repo, old, 'owner')
      // Simulate an existing ticket without triggering source-side state seeding.
      await db.sql`INSERT INTO ab_tickets (repo,id,readable_id,ticket_number,title,body,state,labels,created_at,updated_at) VALUES (${repo},'existing','SAME-1',1,'Ticket','Body','Old populated','{}',now(),now())`
      const next = {
        ...old,
        tickets: {
          ...old.tickets,
          triageState: 'Inbox',
          readyState: 'Todo',
          createState: 'Draft',
          proposalState: 'Proposals',
        },
      }
      await policies.put(repo, next, 'owner')
      const source = db.source({
        repo,
        teamKey: 'ENG',
        lifecycle: { triage: 'Inbox', ready: 'Todo', doing: 'Doing', done: 'Done' },
        createState: 'Draft',
        proposalState: 'Proposals',
      })
      expect((await source.listStates()).map((s) => s.name)).toEqual([
        'Inbox',
        'Todo',
        'Doing',
        'Done',
        'Draft',
        'Old empty',
        'Old populated',
        'Proposals',
      ])
      expect((await source.listStates()).find((s) => s.name === 'Old empty')?.tickets).toBe(0)
      expect((await source.listReady({ state: 'Old populated' })).tickets).toHaveLength(1)
      await source.transition('existing', 'Old empty')
      expect((await source.get('existing'))?.state).toBe('Old empty')
    } finally {
      await db.close()
      await isolated.cleanup()
    }
  })

if (testUrl)
  test('requested numbers preserve identity, advance counters and remain project scoped', async () => {
    const isolated = await isolatedDatabase()
    const database = await openPostgresTicketDatabase(isolated.url)
    const one = database.source({
      teamKey: 'A.+',
      repo: 'one',
      lifecycle: { triage: 'triage', ready: 'ready', doing: 'doing', done: 'done' },
    })
    const two = database.source({
      teamKey: 'A.+',
      repo: 'two',
      lifecycle: { triage: 'triage', ready: 'ready', doing: 'doing', done: 'done' },
    })
    const draft = { title: 'Imported', body: 'Body' }
    try {
      const created = await one.create(draft, { requestedId: 'A.+-706', idempotencyKey: 'key' })
      expect(created.ref.id).toBe('A.+-706')
      expect((await one.create(draft)).ref.id).toBe('A.+-707')
      expect((await one.create(draft, { requestedId: 'A.+-2' })).ref.id).toBe('A.+-2')
      expect((await one.create(draft, { requestedId: 'FOREIGN-9999' })).ref.id).toBe('A.+-708')
      expect((await one.create(draft, { requestedId: 'A.+-01' })).ref.id).toBe('A.+-709')
      expect(
        (await one.create(draft, { requestedId: 'A.+-706', idempotencyKey: 'key' })).ref.id,
      ).toBe('A.+-706')
      await expect(
        one.create(draft, { requestedId: 'A.+-706', idempotencyKey: 'other' }),
      ).rejects.toThrow('occupied')
      await expect(one.create(draft, { requestedId: 'A.+-9223372036854775808' })).rejects.toThrow(
        'bigint',
      )
      expect((await one.create(draft)).ref.id).toBe('A.+-710')
      expect(
        (await two.create(draft, { requestedId: 'A.+-706', idempotencyKey: 'key' })).ref.id,
      ).toBe('A.+-706')
      // Simulate an old counter below occupied numbers: allocation must consult the inventory.
      const sql = new SQL(isolated.url)
      await sql`UPDATE ab_ticket_counters SET last_number = 1 WHERE repo = 'one'`
      await sql.close()
      expect((await one.create(draft)).ref.id).toBe('A.+-711')
    } finally {
      await database.close()
      await isolated.cleanup()
    }
  })

if (testUrl)
  test('integration tree persists, validates atomically and serializes concurrent graph writes', async () => {
    const isolated = await isolatedDatabase()
    const database = await openPostgresTicketDatabase(isolated.url)
    const other = await openPostgresTicketDatabase(isolated.url)
    const context = {
      repo: 'tree',
      teamKey: 'TREE',
      lifecycle: { triage: 'triage', ready: 'ready', doing: 'doing', done: 'done' },
    }
    const source = database.source(context)
    const concurrent = other.source(context)
    try {
      const a = await source.create({ title: 'A', body: 'Body', kind: 'node' })
      const b = await source.create({ title: 'B', body: 'Body', kind: 'node' })
      const child = await source.create({
        title: 'Child',
        body: 'Body',
        target: a.ref.id.toLowerCase(),
      })
      expect(child).toMatchObject({ kind: 'work', target: a.ref.id })
      await source.update(child.ref.id, { target: a.ref.id.toLowerCase(), kind: 'work' })
      expect((await source.get(child.ref.id))?.revision).toBe(child.revision)
      await source.transition(child.ref.id, 'done')
      await expect(source.update(a.ref.id, { title: 'Lost', kind: 'work' })).rejects.toThrow(
        'targets it',
      )
      expect((await source.get(a.ref.id))?.title).toBe('A')
      await expect(source.update(a.ref.id, { target: child.ref.id })).rejects.toThrow('not a node')
      await expect(source.update(a.ref.id, { target: a.ref.id })).rejects.toThrow('cycle')
      await expect(source.update(a.ref.id, { target: 'MISSING' })).rejects.toThrow('unknown')
      const foreign = database.source({ ...context, repo: 'foreign' })
      await expect(
        foreign.create({ title: 'Bad', body: 'Body', target: a.ref.id }),
      ).rejects.toThrow('unknown')
      const races = await Promise.allSettled([
        source.update(a.ref.id, { target: b.ref.id }),
        concurrent.update(b.ref.id, { target: a.ref.id }),
      ])
      expect(races.filter((r) => r.status === 'rejected')).toHaveLength(1)
      const all = await source.listAll()
      expect(all.tickets).toHaveLength(3)
      const ar = (await source.get(a.ref.id))!
      const br = (await source.get(b.ref.id))!
      expect(ar.target === b.ref.id && br.target === a.ref.id).toBe(false)
      await source.mutateIfRevision(child.ref.id, (await source.get(child.ref.id))!.revision!, {
        kind: 'update',
        patch: { target: null },
      })
      expect((await source.get(child.ref.id))?.target).toBeUndefined()
      await source.update(a.ref.id, { target: null })
      await source.update(b.ref.id, { target: null })
      const demotion = await Promise.allSettled([
        source.update(a.ref.id, { kind: 'work' }),
        concurrent.update(child.ref.id, { target: a.ref.id }),
      ])
      expect(demotion.filter((r) => r.status === 'rejected')).toHaveLength(1)
      const fresh = (await source.get(a.ref.id))!
      expect((await source.get(child.ref.id))?.target === a.ref.id && fresh.kind !== 'node').toBe(
        false,
      )
    } finally {
      await other.close()
      await database.close()
      await isolated.cleanup()
    }
  })

import { PostgresTicketSource } from './tickets'
import { PlanRetryRunner, type Exec } from './retry'

if (testUrl)
  test('native paging bounds SQL reads and preserves tied ordering, targets and blockers', async () => {
    const isolated = await isolatedDatabase()
    const database = await openPostgresTicketDatabase(isolated.url)
    const observations: { query: string; rows: number }[] = []
    class RecordingRetry extends PlanRetryRunner {
      override tx<T>(pool: SQL, body: (q: Exec) => Promise<T>): Promise<T> {
        return super.tx(pool, async (q) => {
          const recording = Object.assign(
            async (parts: TemplateStringsArray, ...values: unknown[]) => {
              const rows = await q(parts, ...values)
              observations.push({ query: parts.join('?'), rows: rows.length })
              return rows
            },
            { array: q.array, unsafe: q.unsafe },
          ) as Exec
          return body(recording)
        })
      }
    }
    const lifecycle = { triage: 'Inbox', ready: 'Ready', doing: 'Doing', done: 'Done' }
    const context = { repo: 'one', teamKey: 'AUT', lifecycle }
    const source = new PostgresTicketSource(database.sql, context, lifecycle, new RecordingRetry())
    try {
      const target = await source.create({ title: 'node', body: 'x'.repeat(100000), kind: 'node' })
      const secondTarget = await source.create({ title: 'second node', body: 'node', kind: 'node' })
      const unresolved = await source.create({ title: 'blocker', body: 'x'.repeat(100000) })
      const resolved = await source.create(
        { title: 'done blocker', body: 'x'.repeat(100000) },
        { state: 'Done' },
      )
      for (let i = 0; i < 5; i++)
        await source.create({
          title: String(i),
          body: 'page',
          labels: i % 2 ? ['page'] : ['page', 'second'],
          blockedBy: [unresolved.ref.id, resolved.ref.id],
        })
      await database
        .source({ ...context, repo: 'two' })
        .create({ title: 'foreign', body: 'foreign', labels: ['page'] })
      const foreign = database.source({ ...context, repo: 'two' })
      const foreignTarget = await foreign.create({
        title: 'foreign node',
        body: 'foreign',
        kind: 'node',
      })
      await foreign.create({
        title: 'foreign child',
        body: 'foreign',
        target: foreignTarget.ref.id,
        labels: ['page'],
      })
      await source.transition(target.ref.id, 'Ready')
      await source.transition(secondTarget.ref.id, 'Ready')
      await source.comment(target.ref.id, 'private comment')
      const measure = async () => {
        const counts: number[] = []
        for (const operation of [
          () => source.listReady({}),
          () => source.listReady({ state: 'inbox', labels: ['page', 'second'] }),
          () => source.listAll(),
        ]) {
          observations.length = 0
          const result = await operation()
          counts.push(observations.length)
          expect(
            observations.some(
              (o) => /SELECT \*,/.test(o.query) && !o.query.includes('AS blockers'),
            ),
          ).toBe(false)
          for (const ticket of result.tickets) {
            expect(ticket).not.toHaveProperty('comments')
            expect(ticket.title).not.toContain('foreign')
          }
        }
        return counts
      }
      const before = await measure()
      const children = (await source.listReady({ labels: ['page'] })).tickets
      for (const [i, child] of children.entries())
        await source.update(child.ref.id, { target: i % 2 ? secondTarget.ref.id : target.ref.id })
      expect(await measure()).toEqual(before)
      const all = await source.listAll()
      for (const [i, child] of children.entries())
        expect(all.tickets.find((t) => t.ref.id === child.ref.id)?.target).toBe(
          i % 2 ? secondTarget.ref.id : target.ref.id,
        )
      for (const ticket of all.tickets.filter((t) => !children.some((c) => c.ref.id === t.ref.id)))
        expect(ticket).not.toHaveProperty('target')
      expect((await source.listReady({ state: 'Done' })).tickets.map((t) => t.ref.id)).toEqual([
        resolved.ref.id,
      ])
      await database.sql`UPDATE ab_tickets SET created_at = '2026-01-01' WHERE repo = 'one'`
      const ordered =
        await database.sql`SELECT readable_id FROM ab_tickets WHERE repo = 'one' ORDER BY created_at, id`
      expect((await source.listAll()).tickets.map((t) => t.ref.id)).toEqual(
        ordered.map((r: { readable_id: string }) => String(r.readable_id)),
      )
      for (const labels of [['page'], ['page', 'second']])
        for (const order of ['oldest', 'newest'] as const) {
          const full = await source.listReady({ state: 'inbox', labels })
          for (const ticket of full.tickets) expect(ticket).not.toHaveProperty('blockersResolved')
          for (const offset of [0, 1, 99]) {
            observations.length = 0
            const page = await source.listPage(
              { state: 'inbox', labels },
              { limit: 2, offset, order },
            )
            const expected = order === 'newest' ? [...full.tickets].reverse() : full.tickets
            expect(page).toEqual({
              tickets: expected.slice(offset, offset + 2),
              diagnostics: [],
              total: full.tickets.length,
            })
            const reads = observations.filter((o) => o.query.includes('SELECT ab_tickets.*'))
            expect(reads).toHaveLength(1)
            expect(reads[0]!.query).toMatch(/LIMIT \? OFFSET \?/)
            expect(reads[0]!.rows).toBeLessThanOrEqual(2)
            expect(reads[0]!.query).toContain('SELECT t.readable_id')
            expect(observations.filter((o) => /SELECT \*/.test(o.query))).toEqual([])
            expect(
              observations
                .filter((o) => o.query.includes('count(*)'))
                .every((o) => !o.query.includes('body')),
            ).toBe(true)
          }
          observations.length = 0
          expect(await source.listPage({ labels }, { limit: 0 })).toEqual({
            tickets: [],
            diagnostics: [],
            total: full.tickets.length,
          })
          expect(observations.some((o) => o.query.includes('SELECT ab_tickets.*'))).toBe(false)
        }
      expect((await source.listReady({})).tickets.every((t) => !('blockersResolved' in t))).toBe(
        true,
      )
      expect(await source.dependencyStates([unresolved.ref.id, resolved.ref.id])).toMatchObject([
        { resolved: false },
        { resolved: true },
      ])
      await expect(source.listPage({ state: 'unknown' }, { limit: 1 })).rejects.toThrow('unknown')
    } finally {
      await database.close()
      await isolated.cleanup()
    }
  })

if (testUrl)
  test('initialized ticket operations complete while the project state lock is held', async () => {
    const isolated = await isolatedDatabase()
    const db = await openPostgresTicketDatabase(isolated.url)
    const locker = new SQL(isolated.url)
    const repo = 'initialized-lock'
    const source = db.source({
      repo,
      teamKey: 'FAST',
      lifecycle: {
        triage: 'Inbox',
        ready: 'Ready',
        doing: 'Doing',
        done: 'Done',
      },
    })
    let release!: () => void
    const gate = new Promise<void>((resolve) => {
      release = resolve
    })
    let acquired!: () => void
    const held = new Promise<void>((resolve) => {
      acquired = resolve
    })
    let transaction: Promise<unknown> | undefined
    try {
      const first = await source.create({ title: 'First', body: 'Body' })
      const second = await source.create({ title: 'Second', body: 'Body' })
      await source.transition(second.ref.id, 'Ready')
      transaction = locker.begin(async (tx) => {
        await tx`SELECT pg_advisory_xact_lock(hashtextextended(${repo}, 731926))`
        acquired()
        await gate
      })
      await held
      // Completion while the holder remains gated proves absence of lock acquisition.
      expect((await source.get(first.ref.id))?.title).toBe('First')
      expect(await source.claim(second.ref.id)).toBe(true)
      await source.create({ title: 'Third', body: 'Body' })
      expect((await source.listReady({})).tickets).toHaveLength(3)
      expect((await source.listReady({ state: 'Ready' })).tickets).toHaveLength(0)
      expect((await source.listStates()).find((s) => s.name === 'Doing')?.tickets).toBe(1)
    } finally {
      release()
      await transaction
      await locker.close()
      await db.close()
      await isolated.cleanup()
    }
  }, 15000)

if (testUrl)
  test('cold sources, custom collisions and policy publication preserve all committed names', async () => {
    const isolated = await isolatedDatabase()
    const db = await openPostgresTicketDatabase(isolated.url)
    const repo = 'https://github.com/acme/concurrent-states'
    const context = {
      repo,
      teamKey: 'COLD',
      lifecycle: {
        triage: 'Inbox',
        ready: 'Ready',
        doing: 'Ready',
        done: 'Done',
      },
    }
    const one = db.source(context)
    const two = db.source(context)
    try {
      await db.sql`INSERT INTO ab_ticket_states (repo, name) VALUES (${repo}, 'Inbox')`
      const holder = await db.sql.reserve()
      let cold: Promise<unknown> | undefined
      try {
        await holder`BEGIN`
        await holder`SELECT pg_advisory_xact_lock(hashtextextended(${repo}, 731926))`
        cold = Promise.all([one.get('missing'), two.listReady({})])
        // Observe both independent transactions waiting on this exact lock.
        const deadline = Date.now() + 10000
        for (;;) {
          const [row] = await holder`SELECT count(*)::integer AS waiting FROM pg_locks
            WHERE locktype = 'advisory' AND NOT granted AND (classid, objid) IN
              (SELECT classid, objid FROM pg_locks WHERE pid = pg_backend_pid() AND locktype = 'advisory')`
          if (row!.waiting === 2) break
          if (Date.now() > deadline) throw new Error('cold initializers did not reach state lock')
          await Bun.sleep(10)
        }
      } finally {
        await holder`ROLLBACK`
        holder.release()
        await cold
      }
      expect((await one.listStates()).map((s) => s.name).sort()).toEqual(['Done', 'Inbox', 'Ready'])
      const collisions = await Promise.allSettled([one.addState('custom'), two.addState('custom')])
      expect(collisions.filter((r) => r.status === 'fulfilled')).toHaveLength(1)
      await new PostgresProjectRegistry(db.sql).add(repo, 'owner')
      const policies = new PostgresTicketPolicyStore(db.sql)
      const policy = (name: string) => ({
        version: 1 as const,
        tickets: {
          source: 'hosted' as const,
          teamKey: 'COLD',
          triageState: name,
          readyState: name,
          claimedState: name,
          doneState: name,
          createState: name,
          proposalState: name,
        },
      })
      await Promise.all([
        policies.put(repo, policy('Historical one'), 'one'),
        policies.put(repo, policy('Historical two'), 'two'),
        db.source({ ...context, createState: 'Concurrent init' }).get('missing'),
      ])
      expect(['Historical one', 'Historical two']).toContain(
        (await policies.get(repo))!.tickets.triageState,
      )
      const names = (await one.listStates()).map((s) => s.name)
      for (const name of ['Historical one', 'Historical two', 'Concurrent init'])
        expect(names).toContain(name)
      await db.sql.unsafe(
        `CREATE FUNCTION reject_policy() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'forced publication failure'; END $$`,
      )
      await db.sql.unsafe(
        `CREATE TRIGGER reject_policy BEFORE UPDATE ON project_ticket_policy FOR EACH ROW EXECUTE FUNCTION reject_policy()`,
      )
      const previous = await policies.get(repo)
      await expect(policies.put(repo, policy('Rolled back'), 'failure')).rejects.toThrow(
        'forced publication failure',
      )
      expect(await policies.get(repo)).toEqual(previous)
      expect((await one.listStates()).map((s) => s.name)).not.toContain('Rolled back')
    } finally {
      await db.close()
      await isolated.cleanup()
    }
  }, 15000)

if (testUrl)
  test('a gated initialized ready-list transaction does not hold the state lock', async () => {
    const isolated = await isolatedDatabase()
    const db = await openPostgresTicketDatabase(isolated.url)
    let release!: () => void
    const gate = new Promise<void>((resolve) => {
      release = resolve
    })
    let arrived!: () => void
    const entered = new Promise<void>((resolve) => {
      arrived = resolve
    })
    class GatedRunner extends PlanRetryRunner {
      override tx<T>(pool: SQL, body: (q: Exec) => Promise<T>): Promise<T> {
        return super.tx(pool, (q) =>
          body(
            new Proxy(q, {
              apply(target, receiver, args) {
                if (
                  (args[0] as TemplateStringsArray)
                    .join('')
                    .includes(
                      "ORDER BY CASE priority WHEN 'urgent' THEN 0 WHEN 'high' THEN 1 WHEN 'normal' THEN 2 ELSE 3 END, created_at, id",
                    )
                ) {
                  return (async () => {
                    arrived()
                    await gate
                    return Reflect.apply(target, receiver, args)
                  })()
                }
                return Reflect.apply(target, receiver, args)
              },
            }),
          ),
        )
      }
    }
    const context = { repo: 'gated-ready', teamKey: 'GATE' }
    const lifecycle = { triage: 'Inbox', ready: 'Ready', doing: 'Doing', done: 'Done' }
    const source = db.source({ ...context, lifecycle })
    let listing: Promise<unknown> | undefined
    try {
      const ticket = await source.create({ title: 'Independent', body: 'Body' })
      await source.transition(ticket.ref.id, 'Ready')
      listing = new PostgresTicketSource(
        db.sql,
        { ...context, lifecycle },
        lifecycle,
        new GatedRunner(),
      ).listReady({})
      await entered
      expect(await source.get(ticket.ref.id)).not.toBeNull()
      expect(await source.claim(ticket.ref.id)).toBe(true)
      await source.create({ title: 'During listing', body: 'Body' })
      expect(await source.listStates()).toHaveLength(4)
    } finally {
      release()
      await listing
      await db.close()
      await isolated.cleanup()
    }
  }, 15000)

async function countsTable(sql: SQL): Promise<string[]> {
  const rows: { repo: string; state: string; tickets: number }[] =
    await sql`SELECT repo, state, tickets::integer AS tickets FROM ab_ticket_state_counts
      WHERE tickets > 0 ORDER BY repo, state`
  return rows.map((row) => `${row.repo} ${row.state} ${row.tickets}`)
}

async function countsTruth(sql: SQL): Promise<string[]> {
  const rows: { repo: string; state: string; tickets: number }[] =
    await sql`SELECT repo, state, count(*)::integer AS tickets FROM ab_tickets
      GROUP BY repo, state ORDER BY repo, state`
  return rows.map((row) => `${row.repo} ${row.state} ${row.tickets}`)
}

if (testUrl)
  test('maintained state counts match ticket rows across every mutation path', async () => {
    const isolated = await isolatedDatabase()
    const db = await openPostgresTicketDatabase(isolated.url)
    const lifecycle = { triage: 'Triage', ready: 'Ready', doing: 'Doing', done: 'Done' }
    const one = db.source({ teamKey: 'ONE', repo: 'https://github.com/acme/one', lifecycle })
    const two = db.source({ teamKey: 'TWO', repo: 'https://github.com/acme/two', lifecycle })
    try {
      expect(await one.countStates(['triage', 'Missing'])).toEqual([{ name: 'Triage', tickets: 0 }])
      const a = await one.create({ title: 'A', body: 'Body' })
      const b = await one.create({ title: 'B', body: 'Body' }, { state: 'Ready' })
      const c = await one.create({ title: 'C', body: 'Body' })
      await two.create({ title: 'D', body: 'Body' })
      expect(await one.claim(b.ref.id)).toBe(true)
      await one.transition(a.ref.id, 'Ready')
      await one.transition(a.ref.id, 'Triage')
      await one.update(c.ref.id, { title: 'C renamed' })
      const current = await one.get(c.ref.id)
      await one.mutateIfRevision(c.ref.id, current!.revision!, {
        kind: 'transition',
        state: 'Done',
      })
      expect(await countsTable(db.sql)).toEqual(await countsTruth(db.sql))
      const listed = await one.listStates()
      expect(await one.countStates(listed.map((state) => state.name))).toEqual(
        listed.map(({ name, tickets }) => ({ name, tickets })),
      )
      expect(await one.countStates(['TRIAGE'])).toEqual([{ name: 'Triage', tickets: 1 }])
      expect(await two.countStates(['Triage'])).toEqual([{ name: 'Triage', tickets: 1 }])
      // Project deletion removes tickets with one statement; the trigger follows.
      await db.sql`DELETE FROM ab_tickets WHERE repo = ${'https://github.com/acme/one'}`
      expect(await countsTable(db.sql)).toEqual(await countsTruth(db.sql))
      expect(await one.countStates(['Triage'])).toEqual([{ name: 'Triage', tickets: 0 }])
    } finally {
      await db.close()
      await isolated.cleanup()
    }
  })

if (testUrl)
  test('opposite concurrent state moves commit without deadlock and keep counts exact', async () => {
    const isolated = await isolatedDatabase()
    const db = await openPostgresTicketDatabase(isolated.url)
    const repo = 'https://github.com/acme/moves'
    const source = db.source({
      teamKey: 'MOV',
      repo,
      lifecycle: { triage: 'Triage', ready: 'Ready', doing: 'Doing', done: 'Done' },
    })
    const first = new SQL(isolated.url)
    const second = new SQL(isolated.url)
    try {
      const a = await source.create({ title: 'A', body: 'Body' })
      const b = await source.create({ title: 'B', body: 'Body' }, { state: 'Ready' })
      let release!: () => void
      const gate = new Promise<void>((resolve) => {
        release = resolve
      })
      const move = (sql: SQL, id: string, state: string) =>
        sql.begin(async (tx) => {
          await tx`UPDATE ab_tickets SET state = ${state} WHERE repo = ${repo} AND id = ${id}`
          await gate
        })
      const moves = Promise.all([move(first, a.ref.id, 'Ready'), move(second, b.ref.id, 'Triage')])
      await Bun.sleep(50)
      release()
      await moves
      expect(await countsTable(db.sql)).toEqual(await countsTruth(db.sql))
      expect(await source.countStates(['Triage', 'Ready'])).toEqual([
        { name: 'Triage', tickets: 1 },
        { name: 'Ready', tickets: 1 },
      ])
    } finally {
      await first.close()
      await second.close()
      await db.close()
      await isolated.cleanup()
    }
  })

if (testUrl)
  test('migration backfills maintained counts once for a pre-count database', async () => {
    const isolated = await isolatedDatabase()
    const db = await openPostgresTicketDatabase(isolated.url)
    const source = db.source({
      teamKey: 'OLD',
      repo: 'https://github.com/acme/old',
      lifecycle: { triage: 'Triage', ready: 'Ready', doing: 'Doing', done: 'Done' },
    })
    try {
      await db.sql.unsafe(`DROP TABLE ab_ticket_state_counts CASCADE;
        DROP TRIGGER ab_tickets_state_count ON ab_tickets;
        DROP FUNCTION ab_ticket_state_count()`)
      await source.create({ title: 'A', body: 'Body' })
      await source.create({ title: 'B', body: 'Body' })
      await source.create({ title: 'C', body: 'Body' }, { state: 'Ready' })
      await migratePostgres(isolated.url)
      expect(await countsTable(db.sql)).toEqual(await countsTruth(db.sql))
      await migratePostgres(isolated.url)
      expect(await countsTable(db.sql)).toEqual(await countsTruth(db.sql))
      const triggers =
        await db.sql`SELECT count(*)::integer AS n FROM pg_trigger WHERE tgname = 'ab_tickets_state_count' AND tgrelid = 'ab_tickets'::regclass`
      expect(triggers[0].n).toBe(1)
      await source.create({ title: 'D', body: 'Body' })
      expect(await source.countStates(['Triage', 'Ready'])).toEqual([
        { name: 'Triage', tickets: 3 },
        { name: 'Ready', tickets: 1 },
      ])
    } finally {
      await db.close()
      await isolated.cleanup()
    }
  })

if (testUrl)
  test('policy roles seed onto existing states, survive older publishers and never half-apply', async () => {
    const isolated = await isolatedDatabase()
    const sql = new SQL(isolated.url)
    const db = await openPostgresTicketDatabase(isolated.url)
    const projects = new PostgresProjectRegistry(sql)
    const policies = new PostgresTicketPolicyStore(sql)
    const repo = 'https://github.com/acme/roles'
    const base = {
      source: 'hosted' as const,
      teamKey: 'ENG',
      triageState: 'triage',
      readyState: 'ready',
      claimedState: 'doing',
      doneState: 'done',
      createState: 'triage',
      proposalState: 'triage',
    }
    const roles = { backlogState: 'ICEBOX', rejectedState: 'rejected' }
    const lifecycle = { triage: 'triage', ready: 'ready', doing: 'doing', done: 'done' }
    const states = async () =>
      (await sql`SELECT name FROM ab_ticket_states WHERE repo = ${repo} ORDER BY name`).map(
        (row: Record<string, unknown>) => String(row.name),
      )
    const row = async () =>
      (
        await sql`SELECT policy::text AS policy, writer, updated_at::text AS updated_at
        FROM project_ticket_policy WHERE repo = ${repo}`
      )[0]
    try {
      await projects.add(repo, 'owner')
      const source = db.source({ repo, teamKey: 'ENG', lifecycle })
      await source.addState('icebox', { about: 'Deferred' })
      const parked = await source.create({ title: 'Parked', body: 'Body' }, { state: 'icebox' })

      // A role mapped onto an existing state keeps it and its tickets; a
      // missing role state is created once.
      await policies.put(repo, { version: 1, tickets: { ...base, ...roles } }, 'current')
      expect(await states()).toEqual(['doing', 'done', 'icebox', 'ready', 'rejected', 'triage'])
      expect((await source.get(parked.ref.id))?.state).toBe('icebox')

      // An older publisher omits the roles; they are kept.
      expect(
        await policies.put(repo, { version: 1, tickets: { ...base, doneState: 'Done' } }, 'old', {
          mode: 'retain-roles',
        }),
      ).toEqual({})
      expect((await policies.get(repo))?.tickets).toMatchObject({ doneState: 'Done', ...roles })

      // A colliding older publish writes nothing at all.
      const before = { row: await row(), states: await states() }
      const kept = await policies.put(
        repo,
        { version: 1, tickets: { ...base, readyState: 'icebox' } },
        'collides',
        { mode: 'retain-roles' },
      )
      expect(kept.kept).toEqual([
        'legacy publish names readyState "icebox", which the saved backlogState holds',
      ])
      expect({ row: await row(), states: await states() }).toEqual(before)

      // Concurrent older and current publishes serialize and never lose the roles.
      await Promise.all([
        policies.put(repo, { version: 1, tickets: base }, 'old', { mode: 'retain-roles' }),
        policies.put(repo, { version: 1, tickets: { ...base, ...roles } }, 'current'),
      ])
      expect((await policies.get(repo))?.tickets).toMatchObject(roles)

      // A roles-aware publish without them clears the mapping; states remain.
      await policies.put(repo, { version: 1, tickets: base }, 'current')
      expect((await policies.get(repo))?.tickets).not.toHaveProperty('backlogState')
      expect(await states()).toContain('rejected')

      // A new registration never inherits a role.
      await policies.put(repo, { version: 1, tickets: { ...base, ...roles } }, 'current')
      await projects.remove(repo, 'owner')
      await projects.add(repo, 'owner')
      await policies.put(repo, { version: 1, tickets: base }, 'old', { mode: 'retain-roles' })
      expect((await policies.get(repo))?.tickets).not.toHaveProperty('backlogState')

      // A source opened with a role seeds its state on first read.
      const later = db.source({ repo, teamKey: 'ENG', lifecycle, backlogState: 'later' })
      expect((await later.listStates()).map((state) => state.name)).toContain('later')
    } finally {
      await db.close()
      await sql.close()
      await isolated.cleanup()
    }
  })

if (testUrl)
  test('targeted listing reads one indexed statement and only exact readable ids', async () => {
    const isolated = await isolatedDatabase()
    const database = await openPostgresTicketDatabase(isolated.url)
    const repo = 'https://github.com/acme/one'
    const source = database.source({
      teamKey: 'AUT',
      repo,
      lifecycle: { triage: 'Triage', ready: 'Ready', doing: 'Doing', done: 'Done' },
      rejectedState: 'Rejected',
    })
    const sql = new SQL(isolated.url)
    try {
      const node = await source.create({ title: 'Node', body: 'Body', kind: 'node' })
      const open = await source.create({ title: 'Open', body: 'Body', target: node.ref.id })
      const done = await source.create(
        { title: 'Done', body: 'Body', target: node.ref.id },
        { state: 'Done' },
      )
      const rejected = await source.create(
        { title: 'Rejected', body: 'Body', target: node.ref.id },
        { state: 'Rejected' },
      )
      await source.create({ title: 'Unrelated', body: 'Body' })
      const ids = async (id: string) =>
        (await source.listTargeting(id)).tickets.map((ticket) => ticket.ref.id).sort()
      expect(await ids(node.ref.id)).toEqual([open.ref.id, done.ref.id, rejected.ref.id].sort())
      expect(await ids(node.ref.id.toLowerCase())).toEqual([])
      expect(await ids('~negotiate')).toEqual([])
      // Index eligibility, independent of the planner's choice for tiny tables.
      await sql`ANALYZE ab_tickets`
      const plan = await sql.begin(async (tx) => {
        await tx`SET LOCAL enable_seqscan = off`
        return tx`EXPLAIN SELECT ab_tickets.* FROM ab_tickets
          WHERE repo = ${repo}
            AND target_id = (SELECT n.id FROM ab_tickets n
              WHERE n.repo = ${repo} AND lower(n.readable_id) = lower(${node.ref.id})
                AND n.readable_id = ${node.ref.id})`
      })
      const text = (plan as Record<string, string>[]).map((row) => Object.values(row)[0]).join('\n')
      expect(text).toContain('ab_tickets_target_idx')
    } finally {
      await sql.close()
      await database.close()
      await isolated.cleanup()
    }
  })

import { MemoryBlobStore } from '@defrex/autobuild/plugin-sdk'
import { openPostgresBuildStore } from './store'
if (testUrl)
  test('asset listings project the readable id for every spelling, current and historical', async () => {
    const isolated = await isolatedDatabase()
    const db = await openPostgresTicketDatabase(isolated.url)
    const store = await openPostgresBuildStore(isolated.url, new MemoryBlobStore())
    const source = db.source({
      repo: 'one',
      teamKey: 'ENG',
      lifecycle: { triage: 'Triage', ready: 'Ready', doing: 'Doing', done: 'Done' },
    })
    try {
      const ticket = await source.create({ title: 'One', body: 'Body' })
      const [row] =
        await db.sql`SELECT id FROM ab_tickets WHERE repo = 'one' AND readable_id = ${ticket.ref.id}`
      await store.putTicketAsset('one', ticket.ref.id, {
        kind: 'design',
        name: 'canvas',
        layout: 'file',
        entries: [{ type: 'file', path: 'canvas', content: new TextEncoder().encode('v0') }],
      })
      for (const id of [ticket.ref.id, ticket.ref.id.toLowerCase(), String(row.id)]) {
        for (const opts of [undefined, { revisions: true }]) {
          expect(
            (await store.listTicketAssets('one', id, opts)).map((a) => [a.ticketId, a.name]),
          ).toEqual([[ticket.ref.id, 'canvas']])
        }
      }
    } finally {
      await store.close()
      await db.close()
      await isolated.cleanup()
    }
  })

if (testUrl) {
  // The shared matcher (JS toLowerCase + String.includes) is the reference; a
  // C or libc default collation folds these drafts differently.
  test('search matches the shared matcher on real SQL, non-ASCII case folding included', async () => {
    const { FakeTicketSource, TicketSearchUnsupported } = await import(
      '@defrex/autobuild/plugin-sdk'
    )
    const isolated = await isolatedDatabase()
    const db = await openPostgresTicketDatabase(isolated.url)
    const lifecycle = { triage: 'Triage', ready: 'Ready', doing: 'Doing', done: 'Done' }
    const source = db.source({ repo: 'search', teamKey: 'ENG', lifecycle })
    const fake = new FakeTicketSource([], { doneState: 'Done' })
    const drafts: [string, string, string, string[]][] = [
      ['ÉCOLE NORMALE', 'plain', 'Ready', []],
      ['ΟΔΟΣ ΕΝΑ', 'plain', 'Ready', ['dup']],
      ['İstanbul trip', 'plain', 'Triage', []],
      ['STRAẞE', 'plain', 'Done', ['dup']],
      ['Plain', 'Body mentions ÜBERGRÖSSE here', 'Ready', []],
      ['Rate LIMIT auth', 'token BUCKET', 'Ready', ['dup']],
      ['percent 100% done', 'plain', 'Triage', []],
      ['snake a_b case', 'back\\slash', 'Done', []],
      ['aXb and 1000 done', 'plain', 'Ready', ['dup']],
    ]
    try {
      for (const [title, body, state, labels] of drafts) {
        await source.create({ title, body, labels }, { state })
        await fake.create({ title, body, labels }, { state })
      }
      const titles = async (
        target: typeof source | typeof fake,
        query: { text: string; state?: string; labels?: string[] },
      ) => {
        const found: string[] = []
        let cursor: string | undefined
        do {
          const page = await target.search!({
            ...query,
            limit: 2,
            ...(cursor !== undefined ? { cursor } : {}),
          })
          found.push(...page.tickets.map((hit) => hit.title))
          cursor = page.cursor
        } while (cursor !== undefined)
        return found.sort()
      }
      const [probe] = await db.sql`SELECT lower(${'ÉCOLE ΟΔΟΣ İstanbul'} COLLATE "C") AS c`
      expect(probe.c).not.toBe('ÉCOLE ΟΔΟΣ İstanbul'.toLowerCase())
      const icu = await db.sql`SELECT lower(${'ÉCOLE ΟΔΟΣ İstanbul'} COLLATE "und-x-icu") AS icu`
        .then((rows: { icu: string }[]) => rows[0]!.icu)
        .catch(() => undefined)
      if (icu === undefined) {
        await expect(source.search({ text: 'école', limit: 2 })).rejects.toBeInstanceOf(
          TicketSearchUnsupported,
        )
        return
      }
      expect(icu).toBe('ÉCOLE ΟΔΟΣ İstanbul'.toLowerCase())
      const queries = [
        { text: 'école' },
        { text: 'οδος' },
        { text: 'οδοσ' },
        { text: 'istanbul' },
        { text: 'straße' },
        { text: 'übergrösse' },
        { text: 'limit bucket' },
        { text: '100%' },
        { text: '0% done' },
        { text: 'a_b' },
        { text: '\\' },
        { text: 'done', labels: ['dup'] },
        { text: 'plain', state: 'Ready' },
        { text: 'e', state: 'Done', labels: ['dup'] },
      ]
      for (const query of queries)
        expect(await titles(source, query)).toEqual(await titles(fake, query))
      // Matches the expectation, not only the fake: these folds differ under C and libc.
      expect(await titles(source, { text: 'οδος' })).toEqual(['ΟΔΟΣ ΕΝΑ'])
      expect(await titles(source, { text: 'οδοσ' })).toEqual([])
      expect(await titles(source, { text: 'istanbul' })).toEqual([])
      expect(await titles(source, { text: 'a_b' })).toEqual(['snake a_b case'])
      await expect(source.search({ text: 'x', limit: 1, cursor: '0' })).rejects.toThrow(
        'invalid search cursor',
      )
    } finally {
      await db.close()
      await isolated.cleanup()
    }
  })

  test('search resolves its state filter as listReady does, in its own statement, seeding nothing', async () => {
    const isolated = await isolatedDatabase()
    const db = await openPostgresTicketDatabase(isolated.url)
    const lifecycle = { triage: 'Triage', ready: 'Ready', doing: 'Doing', done: 'Done' }
    try {
      const fresh = db.source({ repo: 'fresh', teamKey: 'ENG', lifecycle, backlogState: 'Icebox' })
      // Configured and role names resolve before any seed, and stay unseeded.
      expect((await fresh.search({ text: 'x', state: 'Ready', limit: 1 })).tickets).toEqual([])
      expect((await fresh.search({ text: 'x', state: 'icebox', limit: 1 })).tickets).toEqual([])
      expect(await db.sql`SELECT name FROM ab_ticket_states WHERE repo = 'fresh'`).toHaveLength(0)

      // A configured non-ASCII name folds as resolveState folds it, whatever
      // the database's default collation (C and libc leave É unfolded).
      const accented = db.source({
        repo: 'accented',
        teamKey: 'ENG',
        lifecycle: { ...lifecycle, ready: 'ÉCOLE' },
      })
      const école = await accented.create({ title: 'Needle', body: 'Body' }, { state: 'ÉCOLE' })
      expect((await accented.listReady({ state: 'école' })).tickets.map((t) => t.ref.id)).toEqual([
        école.ref.id,
      ])
      expect(
        (await accented.search({ text: 'needle', state: 'école', limit: 5 })).tickets.map(
          (hit) => hit.id,
        ),
      ).toEqual([école.ref.id])

      const source = db.source({ repo: 'states', teamKey: 'ENG', lifecycle })
      const ticket = await source.create({ title: 'Needle', body: 'Body' }, { state: 'Ready' })
      const hits = (state: string) =>
        source
          .search({ text: 'needle', state, limit: 5 })
          .then((page) => page.tickets.map((hit) => hit.id))
      expect(await hits('ready')).toEqual([ticket.ref.id])
      expect(await hits('Ready')).toEqual([ticket.ref.id])
      const refusal = (promise: Promise<unknown>) =>
        promise.then(
          () => '',
          (error: Error) => error.message,
        )
      for (const state of ['nonexistent', 'parked']) {
        if (state === 'parked')
          await db.sql`INSERT INTO ab_ticket_states (repo, name) VALUES ('states', 'Parked'), ('states', 'PARKED')`
        const listed = await refusal(source.listReady({ state }))
        expect(listed).toMatch(state === 'parked' ? /ambiguous state/ : /unknown state/)
        expect(await refusal(source.search({ text: 'needle', state, limit: 5 }))).toBe(listed)
      }
    } finally {
      await db.close()
      await isolated.cleanup()
    }
  })
}
