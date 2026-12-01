/**
 * GitHub #1362 (from #1327): aborting a leaf with no live execution — queued,
 * paused or blocked, with or without pending workspace cleanup — is
 * acknowledged by the dispatcher itself. It never provisions a replacement
 * workspace or launches a runner just to write `build.aborted`, and abort's
 * workspace release never stalls on commit preservation. In-memory: memory
 * store, fakes, a recovery-capable remote provider, manual clock.
 */
import { describe, expect, test } from 'bun:test'
import { controlBuild } from '../cli/build-control'
import { parseConfig } from '../config/load'
import type { EventWrite } from '../events/catalog'
import { DISPATCHER, KERNEL, humanActor, type Actor } from '../events/envelope'
import type { EventPayload, EventType } from '../events/payloads'
import { sequentialIds } from '../ids'
import { ForgeCooldown } from '../kernel/guarded-forge'
import { ForgeRequestDeferred } from '../ports/forge-request-context'
import { FakeForge } from '../ports/forge/fake'
import { FakeTicketSource } from '../ports/tickets/fake'
import type { WorkspaceProvider } from '../ports/types'
import { Dispatcher } from '../processes/dispatcher'
import { MemoryBuildStore } from '../store/memory'
import { readBuildFacts } from '../store/reduced-reads'
import { manualClock } from '../testing/fixed'

const REPO = '/repos/origin'
const SLUG = 'stuck-leaf'
const TICKET = 'T-stuck'
const BASE = 'a'.repeat(40)
const REF = 'sandbox-g0'

const CONFIG = parseConfig(`
[tickets]
source = "file"
readyState = "Ready"
`)

type Preservation = 'ok' | 'error' | 'unknown-fence' | 'deferred' | 'cooldown'

function harness(opts: { preservation?: Preservation; provisionEstimateMs?: number } = {}) {
  const clock = manualClock()
  const store = new MemoryBuildStore({ clock })
  const tickets = new FakeTicketSource([
    {
      revision: 'r0',
      ref: { source: 'fake', id: TICKET, title: SLUG },
      title: SLUG,
      body: '## Acceptance criteria\n- stop\n\n## Out of scope\n- more',
      state: 'In Progress',
      resolved: false,
      labels: [],
    },
  ])
  const forge = new FakeForge({})
  forge.seedBranch('main', BASE)
  const calls = { provision: 0, preservation: 0, fence: 0, reap: 0, release: 0, launch: 0 }
  const preservation = opts.preservation ?? 'ok'
  const workspaces: WorkspaceProvider = {
    name: 'remote-test',
    ...(opts.provisionEstimateMs === undefined
      ? {}
      : { provisionEstimateMs: opts.provisionEstimateMs }),
    preservation: async () => {
      calls.preservation++
      if (preservation === 'error') throw new Error('sandbox unreachable')
      if (preservation === 'deferred') throw new ForgeRequestDeferred('forge request deferred')
      if (preservation === 'cooldown') throw new ForgeCooldown('forge cooling down')
      return { outcome: 'preserved', heads: [] }
    },
    recovery: {
      fence: async () => {
        calls.fence++
        return preservation === 'unknown-fence'
          ? { outcome: 'unknown', error: 'sandbox api timeout' }
          : { outcome: 'confirmed' }
      },
      reap: async () => {
        calls.reap++
        return { outcome: 'confirmed', snapshots: { outcome: 'confirmed', deleted: 0 } }
      },
    },
    async provision(input) {
      calls.provision++
      return {
        provider: 'remote-test',
        ref: `sandbox-g${calls.provision}`,
        path: '/remote/workspace',
        branch: input.branch,
        base: { source: 'existing', sha: BASE },
      }
    },
    async release() {
      calls.release++
    },
  }
  const dispatcher = new Dispatcher({
    store,
    tickets,
    workspaces,
    forge,
    config: CONFIG,
    repo: REPO,
    exec: async () => ({ stdout: `${BASE}\trefs/heads/main\n`, stderr: '', exitCode: 0 }),
    launchRunner: async () => {
      calls.launch++
      return 'scheduled'
    },
    ids: sequentialIds(),
    clock,
  })
  const append = <T extends EventType>(type: T, payload: EventPayload<T>, actor: Actor = KERNEL) =>
    store.append(SLUG, { actor, type, payload } as EventWrite)
  const events = () => store.getEvents(SLUG)
  const types = async () => (await events()).map((event) => event.type)
  const tick = (deadlineAt?: number) =>
    dispatcher.tick({ acceptNewWork: false, ...(deadlineAt ? { deadlineAt } : {}) })
  return { clock, store, tickets, forge, calls, append, events, types, tick }
}

type Harness = ReturnType<typeof harness>

async function seed(h: Harness) {
  const ticket = { source: 'fake', id: TICKET, title: SLUG }
  await h.store.createBuild({ slug: SLUG, repo: REPO, ticket, branch: `ab/${SLUG}` })
  await h.append('build.created', { ticket, repo: REPO, baseBranch: 'main' }, DISPATCHER)
  await h.append(
    'workspace.provisioned',
    {
      provider: 'remote-test',
      ref: REF,
      path: '/remote/workspace',
      branch: `ab/${SLUG}`,
      base: { source: 'existing', sha: BASE },
    },
    DISPATCHER,
  )
  await h.append('spec.imported', { artifact: { kind: 'spec', rev: 0 }, ticket }, DISPATCHER)
  await h.append('runner.attached', { instance: 'runner-1', host: 'remote' })
  await h.append('plan.started', { round: 1 })
}

async function block(h: Harness) {
  await h.append(
    'escalation.raised',
    { id: 'esc_stuck', phase: 'plan', source: 'agent', question: 'which way?' },
    KERNEL,
  )
}

async function abort(h: Harness, to?: 'ready') {
  await controlBuild({
    store: h.store,
    repo: REPO,
    slug: SLUG,
    user: 'operator',
    action: { kind: 'abort', reason: 'stuck', ...(to ? { to } : {}) },
  })
}

async function expectNoProvisioning(h: Harness) {
  expect(await h.types()).not.toContain('workspace.provision-started')
  expect(h.calls.provision).toBe(0)
  expect(h.calls.launch).toBe(0)
}

/** The full dispatcher-acknowledged saga, in order, plus the repository hand-back. */
async function expectAborted(h: Harness, role: 'triage' | 'ready' = 'triage') {
  const events = await h.events()
  const aborted = events.find((event) => event.type === 'build.aborted')
  expect(aborted?.actor).toEqual(DISPATCHER)
  const order = [
    'build.aborted',
    'abort.remote-branch-deleted',
    'abort.ticket-returned',
    'build.completed',
  ].map((type) => events.findIndex((event) => event.type === type))
  expect(order.every((index) => index >= 0)).toBe(true)
  expect([...order].sort((a, b) => a - b)).toEqual(order)
  expect(events.find((event) => event.type === 'abort.ticket-returned')?.payload).toMatchObject({
    role,
    state: role === 'ready' ? 'Ready' : expect.any(String),
  })
  expect(events.at(-1)).toMatchObject({
    type: 'build.completed',
    payload: { outcome: 'abandoned' },
  })
  const { state } = (await readBuildFacts(h.store, SLUG)).value
  expect(state).toMatchObject({ status: 'done', outcome: 'abandoned' })
  expect((await h.tickets.get(TICKET))?.state).toBe(role === 'ready' ? 'Ready' : 'Triage')
  expect(
    (await h.store.getRepoEvents(REPO)).filter((event) => event.type === 'ticket.handed-back'),
  ).toHaveLength(1)
  expect((await h.store.getBuild(SLUG))?.lease).toBeUndefined()
}

describe('a non-running leaf abort is acknowledged by the dispatcher', () => {
  test('blocked leaf with an open workspace: one tick, no provisioning, no launch', async () => {
    const h = harness()
    await seed(h)
    await block(h)
    await abort(h)

    const report = await h.tick()
    expect(report.abandoned).toBe(1)
    await expectAborted(h)
    const types = await h.types()
    expect(types.indexOf('workspace.released')).toBeGreaterThan(types.indexOf('build.aborted'))
    expect((await h.events()).find((e) => e.type === 'workspace.released')?.payload).toEqual({
      ref: REF,
      reason: 'abort',
    })
    expect(h.calls.reap).toBe(1)
    await expectNoProvisioning(h)

    const before = (await h.events()).length
    await h.tick()
    expect(await h.events()).toHaveLength(before)
    await expectNoProvisioning(h)
  })

  for (const preservation of ['error', 'unknown-fence', 'deferred', 'cooldown'] as const)
    test(`blocked leaf with cleanupPending and failing preservation (${preservation})`, async () => {
      const h = harness({ preservation })
      await seed(h)
      await h.append(
        'infrastructure.failed',
        {
          provider: 'remote-test',
          workspaceRef: REF,
          instance: 'runner-1',
          operation: 'start',
          cause: 'provider-error',
          attempt: 1,
          retryable: false,
          error: 'sandbox gone',
          cleanupPending: true,
        },
        DISPATCHER,
      )
      await block(h)
      await abort(h)

      const report = await h.tick()
      expect(report.janitorFailed).toBe(0)
      await expectAborted(h)
      const events = await h.events()
      const lost = events.findIndex((e) => e.type === 'workspace.commits-lost')
      const released = events.findIndex((e) => e.type === 'workspace.released')
      expect(lost).toBeGreaterThanOrEqual(0)
      expect(lost).toBeLessThan(released)
      expect(events[lost]?.payload).toMatchObject({
        inventory: 'additional-shas-unavailable',
        reason: expect.stringMatching(/^abort: commit preservation failed — /),
      })
      expect(events[released]?.payload).toEqual({ ref: REF, reason: 'abort' })
      expect(h.calls.reap).toBe(1)
      if (preservation === 'unknown-fence') expect(h.calls.preservation).toBe(0)
      else expect(h.calls.preservation).toBe(1)
      await expectNoProvisioning(h)
    })

  test('a repository-wide forge cooldown releases the workspace and defers only branch cleanup', async () => {
    const h = harness({ preservation: 'cooldown' })
    await seed(h)
    await block(h)
    await abort(h)
    const deleteBranch = h.forge.deleteBranch.bind(h.forge)
    let cooling = true
    h.forge.deleteBranch = async (path, branch) => {
      if (cooling) throw new ForgeCooldown('forge cooling down')
      return deleteBranch(path, branch)
    }

    await h.tick()
    let types = await h.types()
    expect(types).toContain('workspace.commits-lost')
    expect(types).toContain('workspace.released')
    expect(types).not.toContain('abort.remote-branch-deleted')
    expect(types).not.toContain('abort.ticket-returned')
    expect(h.calls).toMatchObject({ preservation: 1, reap: 1 })

    cooling = false
    h.clock.advance(60 * 60_000)
    await h.tick()
    await expectAborted(h)
    types = await h.types()
    expect(types.filter((type) => type === 'workspace.released')).toHaveLength(1)
    expect(h.calls).toMatchObject({ preservation: 1, reap: 1 })
    await expectNoProvisioning(h)
  })

  test('blocked leaf whose workspace was already released (#1327), under a short deadline', async () => {
    const h = harness({ provisionEstimateMs: 10 * 60_000 })
    await seed(h)
    await h.append('workspace.released', { ref: REF, reason: 'blocked' }, DISPATCHER)
    await block(h)
    await abort(h)

    await h.tick(h.clock().getTime() + 60_000)
    await expectAborted(h)
    expect(h.calls.reap).toBe(0)
    await expectNoProvisioning(h)
  })

  test('paused leaf with no live execution returns its ticket to ready', async () => {
    const h = harness()
    await seed(h)
    await h.append('build.pause-requested', {}, humanActor('operator'))
    await h.append('build.paused', {})
    expect((await readBuildFacts(h.store, SLUG)).value.state.status).toBe('paused')
    await abort(h, 'ready')

    await h.tick()
    await expectAborted(h, 'ready')
    await expectNoProvisioning(h)
  })

  test('a live execution lease keeps the dispatcher out until it drops', async () => {
    const h = harness()
    await seed(h)
    await block(h)
    expect(await h.store.claimLease(SLUG, 'runner-1', 60_000)).toBe(true)
    await abort(h)

    await h.tick()
    const types = await h.types()
    for (const type of ['build.aborted', 'workspace.released', 'workspace.commits-lost'])
      expect(types).not.toContain(type)
    expect(h.calls.reap).toBe(0)
    await expectNoProvisioning(h)

    await h.store.releaseLease(SLUG, 'runner-1')
    await h.tick()
    await expectAborted(h)
    await expectNoProvisioning(h)
  })
})
