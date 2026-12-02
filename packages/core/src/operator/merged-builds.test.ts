import { expect, test } from 'bun:test'
import { DISPATCHER, KERNEL } from '../events/envelope'
import { MemoryBuildStore } from '../store/memory'
import { manualClock } from '../testing/fixed'
import { buildRegistry, type RegistryError } from './registry'

const REPO = 'https://github.com/acme/widgets'
const T0 = '2026-11-30T00:00:00.000Z'

async function seeded() {
  const clock = manualClock(T0)
  const store = new MemoryBuildStore({ clock })
  const ticket = (id: string) => ({ source: 'file', id, title: `Ticket ${id}` })
  const create = (slug: string, extra: Record<string, unknown> = {}) =>
    store.createBuild({
      slug,
      repo: REPO,
      ticket: ticket(slug),
      created: {
        actor: DISPATCHER,
        type: 'build.created',
        payload: { ticket: ticket(slug), repo: REPO, baseBranch: 'main', ...extra },
      },
    })
  const merge = (slug: string) =>
    store.append(slug, {
      actor: DISPATCHER,
      type: 'build.completed',
      payload: { outcome: 'merged' },
    })
  await create('node', { kind: 'node' })
  await create('child', { target: { build: 'node', ticket: ticket('node') } })
  await create('open')
  clock.advance(60_000)
  await store.append('child', {
    actor: DISPATCHER,
    type: 'pr.opened',
    payload: { pr: { number: 12, url: 'https://forge/pr/12', headSha: 'h' } },
  })
  await merge('child')
  clock.advance(60_000)
  await merge('node')
  clock.advance(60_000)
  // A post-merge write never moves the merge time.
  await store.append('child', {
    actor: KERNEL,
    type: 'observation.recorded',
    payload: { id: 'o1', kind: 'followup', summary: 'later' },
  })
  return { store, registry: buildRegistry({ store, clock }) }
}

test('builds.list scope merged pages merged builds with their merge facts', async () => {
  const { registry } = await seeded()
  const first = (await registry.call('builds.list', { repo: REPO, scope: 'merged', limit: 1 })) as {
    builds: unknown[]
    next: string | null
  }
  expect(first.builds).toEqual([
    {
      slug: 'node',
      mergedAt: '2026-11-30T00:02:00.000Z',
      kind: 'node',
      ticket: { source: 'file', id: 'node', title: 'Ticket node' },
    },
  ])
  expect(
    await registry.call('builds.list', {
      repo: REPO,
      scope: 'merged',
      limit: 1,
      cursor: first.next,
    }),
  ).toEqual({
    builds: [
      {
        slug: 'child',
        mergedAt: '2026-11-30T00:01:00.000Z',
        kind: 'leaf',
        ticket: { source: 'file', id: 'child', title: 'Ticket child' },
        pr: { number: 12, url: 'https://forge/pr/12' },
        target: { build: 'node', ticket: { source: 'file', id: 'node', title: 'Ticket node' } },
      },
    ],
    next: null,
  })
  const window = (since?: string, until?: string) =>
    registry
      .call('builds.list', {
        repo: REPO,
        scope: 'merged',
        ...(since ? { since } : {}),
        ...(until ? { until } : {}),
      })
      .then((page) => (page as { builds: { slug: string }[] }).builds.map((b) => b.slug))
  expect(await window('2026-11-30T00:02:00Z')).toEqual(['node'])
  expect(await window(undefined, '2026-11-30T00:02:00Z')).toEqual(['child'])
  expect(await window('2026-11-30T00:00:30+00:00', '2026-11-30T00:01:30Z')).toEqual(['child'])
  // Other scopes keep their array answer.
  expect(Array.isArray(await registry.call('builds.list', { repo: REPO, scope: 'all' }))).toBe(true)
})

test('builds.list refuses merged-only fields on other scopes and an invalid page', async () => {
  const { registry } = await seeded()
  const refusal = (input: Record<string, unknown>) =>
    registry.call('builds.list', { repo: REPO, ...input }).then(
      () => undefined,
      (error: unknown) => (error as RegistryError).body,
    )
  for (const input of [
    { scope: 'active', since: T0 },
    { limit: 5 },
    { scope: 'all', cursor: 'x' },
    { scope: 'merged', limit: 0 },
  ])
    expect(await refusal(input)).toMatchObject({ kind: 'validation' })
  for (const input of [
    { scope: 'merged', cursor: 'not-a-cursor' },
    { scope: 'merged', since: 'yesterday' },
    { scope: 'merged', since: '2026-11-30T00:02:00Z', until: T0 },
  ])
    expect(await refusal(input)).toMatchObject({ kind: 'validation', code: 'invalid-page' })
})
