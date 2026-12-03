import { describe, expect, test } from 'bun:test'
import type { EventWrite } from '../events/catalog'
import { DISPATCHER, KERNEL } from '../events/envelope'
import type { TicketMigrations } from '../kernel/ticket-migrations'
import type { TicketRef } from '../ontology'
import { readPersistedBuildDigest } from '../store/reduced-reads'
import { MemoryBuildStore } from '../store/memory'
import {
  ActiveTicketLookup,
  candidateRefs,
  identityNeed,
  matchesTicket,
  resolveActiveRef,
  ticketPreimageIndex,
  type TicketIdentities,
} from './active-tickets'

const REPO = 'acme/app'
const clock = () => new Date('2026-12-03T00:00:00.000Z')

type Migration = TicketMigrations['migrations'][number]
const migration = (from: string, to: string, mapping: Record<string, string>): Migration => ({
  identity: `${from}->${to}:${Object.keys(mapping).join(',')}`,
  from,
  to,
  mapping,
})

interface Fixture {
  slug: string
  ticket: TicketRef
  end?: 'completed' | 'aborted'
}

async function seed(fixtures: readonly Fixture[]) {
  const store = new MemoryBuildStore({ clock })

  for (const { slug, ticket, end } of fixtures) {
    await store.createBuild({
      slug,
      repo: REPO,
      ticket,
      created: {
        actor: DISPATCHER,
        type: 'build.created',
        payload: { ticket, repo: REPO, baseBranch: 'main', kind: 'work' },
      } as unknown as EventWrite<'build.created'>,
    })
    if (end === 'completed')
      await store.append(slug, {
        actor: DISPATCHER,
        type: 'build.completed',
        payload: { outcome: 'merged' },
      } as unknown as EventWrite)
    if (end === 'aborted')
      await store.append(slug, {
        actor: KERNEL,
        type: 'build.aborted',
        payload: {},
      } as unknown as EventWrite)
  }
  return store
}

/** The pass-wide algorithm this module replaced: list every build, keep
 * the nonterminal ones, resolve each under the catch policy, and match with
 * the start pass's predicate. */
async function oracle(
  store: MemoryBuildStore,
  requested: TicketRef,
  migrations: TicketMigrations,
  identities: TicketIdentities,
  destination = 'hosted',
): Promise<string[]> {
  const matches: { slug: string; createdAt: string }[] = []
  for (const record of await store.listBuilds()) {
    if (record.repo !== REPO || record.ticket === undefined) continue
    const { value } = await readPersistedBuildDigest(store, record.slug)
    if (value.terminal !== undefined) continue
    const ref = resolveActiveRef(migrations, record.ticket, destination, record.slug)
    const hosted = requested.source === 'hosted'
    const same = (a: string, b: string) => (hosted ? a.toLowerCase() === b.toLowerCase() : a === b)
    const identity = identities[record.slug]
    if (
      ref.source === requested.source &&
      (same(ref.id, requested.id) ||
        (hosted && identity?.recorded === ref.id && same(identity.canonical, requested.id)))
    )
      matches.push(record)
  }
  return matches
    .sort(
      (a, b) => Date.parse(a.createdAt) - Date.parse(b.createdAt) || a.slug.localeCompare(b.slug),
    )
    .map(({ slug }) => slug)
}

const MIGRATIONS: TicketMigrations = {
  migrations: [
    migration('file', 'hosted', {
      'F-5': 'ENG-5',
      'ENG-6': 'ENG-6',
      'F-7': 'ENG-7',
      'F-11': 'ticket-1111',
      'Y-12': 'ticket-2222',
      'F-13': 'eng-13',
      'F-14': 'eng-14',
    }),
    migration('fake', 'file', { 'X-7': 'F-7', 'X-12': 'Y-12' }),
  ],
}

const FIXTURES: Fixture[] = [
  { slug: 'canon', ticket: { source: 'hosted', id: 'ENG-1' } },
  { slug: 'unrelated', ticket: { source: 'github', id: 'ENG-1' } },
  { slug: 'case', ticket: { source: 'hosted', id: 'eng-2' } },
  { slug: 'internal', ticket: { source: 'hosted', id: 'ticket-3333' } },
  { slug: 'database', ticket: { source: 'database', id: 'ENG-4' } },
  { slug: 'remap', ticket: { source: 'file', id: 'F-5' } },
  { slug: 'same-id', ticket: { source: 'file', id: 'ENG-6' } },
  { slug: 'chain', ticket: { source: 'fake', id: 'X-7' } },
  { slug: 'aborted', ticket: { source: 'hosted', id: 'ENG-8' }, end: 'aborted' },
  { slug: 'completed', ticket: { source: 'hosted', id: 'ENG-9' }, end: 'completed' },
  { slug: 'combined', ticket: { source: 'file', id: 'F-11' } },
  { slug: 'combined-chain', ticket: { source: 'fake', id: 'X-12' } },
  { slug: 'case-migrated', ticket: { source: 'file', id: 'F-13' } },
  { slug: 'case-projected', ticket: { source: 'file', id: 'F-14' } },
  { slug: 'canon-2', ticket: { source: 'hosted', id: 'ENG-1' } },
]

const IDENTITIES: TicketIdentities = {
  case: { recorded: 'eng-2', canonical: 'ENG-2' },
  internal: { recorded: 'ticket-3333', canonical: 'ENG-3' },
  combined: { recorded: 'ticket-1111', canonical: 'ENG-11' },
  'combined-chain': { recorded: 'ticket-2222', canonical: 'ENG-12' },
  'case-projected': { recorded: 'eng-14', canonical: 'ENG-14' },
}

const lookup = (
  store: MemoryBuildStore,
  identities = IDENTITIES,
  migrations = MIGRATIONS,
  destination = 'hosted',
) => new ActiveTicketLookup(store, { repo: REPO, destination, migrations, identities })

describe('active-ticket identity lookups (#1520)', () => {
  test('pre-images walk chains backwards, alias the database source and probe same ids', () => {
    const preimages = ticketPreimageIndex(MIGRATIONS, 'hosted')
    const keys = (ref: TicketRef) => preimages(ref).map(({ source, id }) => `${source}:${id}`)
    expect(keys({ source: 'hosted', id: 'ENG-7' }).sort()).toEqual(
      ['hosted:ENG-7', 'database:ENG-7', 'file:ENG-7', 'fake:ENG-7', 'file:F-7', 'fake:X-7'].sort(),
    )
    // A hosted mapping value matches case-insensitively.
    expect(keys({ source: 'hosted', id: 'ENG-13' })).toContain('file:F-13')
    // A non-hosted destination is exact and has no database alias.
    expect(ticketPreimageIndex({ migrations: [] }, 'file')({ source: 'file', id: 'A' })).toEqual([
      { source: 'file', id: 'A' },
    ])
  })

  test('equal to the pass-wide scan for every fixture, alias and migration combined', async () => {
    const store = await seed(FIXTURES)
    const active = lookup(store)
    const tickets = Array.from({ length: 15 }, (_, i) => ({
      ref: { source: 'hosted', id: `ENG-${i + 1}` },
    }))
    const expected: Record<string, string[]> = {
      'ENG-1': ['canon', 'canon-2'],
      'ENG-2': ['case'],
      'ENG-3': ['internal'],
      'ENG-4': ['database'],
      'ENG-5': ['remap'],
      'ENG-6': ['same-id'],
      'ENG-7': ['chain'],
      'ENG-11': ['combined'],
      'ENG-12': ['combined-chain'],
      'ENG-13': ['case-migrated'],
      'ENG-14': ['case-projected'],
    }
    for (const { ref } of tickets) {
      const found = (await active.find(ref)).map(({ slug }) => slug)
      expect(found).toEqual(await oracle(store, ref, MIGRATIONS, IDENTITIES))
      expect(found).toEqual(expected[ref.id] ?? [])
    }
    expect([...(await active.activeKeys(tickets))].sort()).toEqual(
      Object.keys(expected)
        .map((id) => `hosted:${id}`)
        .sort(),
    )
    // Without its projection, an internal-id build is not this ticket's.
    expect(await lookup(store, {}).find({ source: 'hosted', id: 'ENG-3' })).toEqual([])
  })

  test('the database destination uses the same hosted aliases and projection duty', async () => {
    const store = await seed([{ slug: 'legacy', ticket: { source: 'hosted', id: 'ticket-1' } }])
    const identities = { legacy: { recorded: 'ticket-1', canonical: 'ENG-1' } }
    expect(
      identityNeed(
        { slug: 'legacy', ticket: { source: 'hosted', id: 'ticket-1' } },
        {},
        {},
        { migrations: [] },
        'database',
      ),
    ).toEqual({ need: 'project', ref: { source: 'database', id: 'ticket-1' } })
    expect(
      (
        await lookup(store, identities, { migrations: [] }, 'database').find({
          source: 'database',
          id: 'eng-1',
        })
      ).map(({ slug }) => slug),
    ).toEqual(['legacy'])
  })

  test('an uncovered same-id claim fails closed; an unrelated uncovered claim blocks nothing', async () => {
    const store = await seed([
      { slug: 'canon', ticket: { source: 'hosted', id: 'ENG-1' } },
      { slug: 'uncovered', ticket: { source: 'file', id: 'ENG-10' } },
      { slug: 'stray', ticket: { source: 'file', id: 'F-99' } },
    ])
    const active = lookup(store)
    await expect(active.find({ source: 'hosted', id: 'ENG-10' })).rejects.toThrow(
      'ab ticket migration record',
    )
    expect((await active.find({ source: 'hosted', id: 'ENG-1' })).map(({ slug }) => slug)).toEqual([
      'canon',
    ])
  })

  test('an empty listing reads nothing; each candidate ref is one indexed query', async () => {
    const store = await seed(FIXTURES)
    const calls: string[] = []
    const spy = {
      listWorkBuilds: (repo: string, query?: Parameters<MemoryBuildStore['listWorkBuilds']>[1]) => {
        calls.push(`work:${JSON.stringify(query)}`)
        return store.listWorkBuilds(repo, query)
      },
      getBuild: (slug: string) => {
        calls.push(`get:${slug}`)
        return store.getBuild(slug)
      },
      getReducerValue: store.getReducerValue.bind(store),
    }
    const active = new ActiveTicketLookup(spy, {
      repo: REPO,
      destination: 'hosted',
      migrations: { migrations: [] },
      identities: {},
    })
    expect(await active.activeKeys([])).toEqual(new Set())
    expect(calls).toEqual([])
    await active.find({ source: 'hosted', id: 'ENG-1' })
    await active.find({ source: 'hosted', id: 'ENG-1' })
    expect(calls.filter((call) => call.startsWith('work:'))).toHaveLength(2)
    expect(calls.filter((call) => call.startsWith('get:')).sort()).toEqual([
      'get:canon',
      'get:canon-2',
    ])
  })

  test('identity need: project open hosted builds once, release terminal ones', () => {
    const migrations = MIGRATIONS
    const open = {}
    const need = (
      ticket: TicketRef,
      slug = 'b',
      identities: TicketIdentities = {},
      digest = open,
    ) => identityNeed({ slug, ticket }, digest, identities, migrations, 'hosted')
    expect(need({ source: 'hosted', id: 'ticket-1' })).toEqual({
      need: 'project',
      ref: { source: 'hosted', id: 'ticket-1' },
    })
    expect(need({ source: 'file', id: 'F-11' })).toEqual({
      need: 'project',
      ref: { source: 'hosted', id: 'ticket-1111' },
    })
    const projected = { b: { recorded: 'ticket-1111', canonical: 'ENG-11' } }
    expect(need({ source: 'file', id: 'F-11' }, 'b', projected).need).toBe('none')
    expect(need({ source: 'github', id: '1' }).need).toBe('none')
    expect(need({ source: 'file', id: 'uncovered' }).need).toBe('none')
    expect(need({ source: 'hosted', id: 'x' }, 'b', projected, { terminal: 'done' }).need).toBe(
      'release',
    )
    expect(
      identityNeed({ slug: 'b', ticket: { source: 'file', id: 'F' } }, open, {}, migrations, 'file')
        .need,
    ).toBe('none')
  })

  test('closure cross-check: a build matches exactly when its stored ref is a candidate', () => {
    // Chains of one to three migrations into hosted, mapping values in
    // canonical, case-variant or internal form, with or without a projection.
    const chains: { stored: TicketRef; migrations: Migration[]; value: string }[] = []
    const forms = ['ENG-1', 'eng-1', 'ticket-9']
    for (const value of forms) {
      chains.push({
        stored: { source: 'a', id: 'A-1' },
        migrations: [migration('a', 'hosted', { 'A-1': value })],
        value,
      })
      chains.push({
        stored: { source: 'b', id: 'B-1' },
        migrations: [
          migration('b', 'a', { 'B-1': 'A-1' }),
          migration('a', 'hosted', { 'A-1': value }),
        ],
        value,
      })
      chains.push({
        stored: { source: 'c', id: 'C-1' },
        migrations: [
          migration('c', 'b', { 'C-1': 'B-1' }),
          migration('b', 'a', { 'B-1': 'A-1' }),
          migration('a', 'hosted', { 'A-1': value }),
        ],
        value,
      })
    }
    const requested = { source: 'hosted', id: 'ENG-1' }
    for (const { stored, migrations: list, value } of chains)
      for (const projected of [false, true]) {
        const migrations = { migrations: list }
        const identities: TicketIdentities = projected
          ? { b: { recorded: value, canonical: 'ENG-1' } }
          : {}
        const resolved = resolveActiveRef(migrations, stored, 'hosted', 'b')
        const old = matchesTicket(requested, resolved, 'b', identities)
        const preimages = ticketPreimageIndex(migrations, 'hosted')
        const candidate = candidateRefs(requested, identities, preimages).some(
          (ref) => ref.source === stored.source && ref.id === stored.id,
        )
        expect(old).toBe(value !== 'ticket-9' || projected)
        expect(candidate && old).toBe(old)
      }
  })
})

test('lookups read the index per candidate ref, never a listing, at every fleet size (#1520)', async () => {
  const { activeTicketIdentityReadBudget } = await import('../testing/reduced-read-budget')
  await activeTicketIdentityReadBudget()
})
