/**
 * GitHub #1471: a conflicted integration node that holds its slot always gets
 * its conflict runner provisioned and launched within two bounded passes,
 * whichever visit recorded the restack conflict. The janitor visit that
 * replayed the conflict is not the only start path: the lease sweep starts a
 * held conflicted node with no runner, and a start a bounded pass cannot fit
 * is carried in `dispatcher.work-deferred` and runs first next pass. A slow
 * bounded first pass may instead stop before it reaches the node at all.
 *
 * The fake forge has no kernel repository capability, so every janitor
 * cascade visit returns before its transaction: each pass reproduces a
 * cascade that never reaches the launch. In-memory: memory store, fakes, a
 * recovery-capable remote provider, manual clock; each invocation is a fresh
 * Dispatcher with no process memory, inside the repository lease TTL.
 */
import { describe, expect, test } from 'bun:test'
import { parseConfig } from '../config/load'
import type { EventWrite } from '../events/catalog'
import { DISPATCHER, KERNEL } from '../events/envelope'
import type { EventPayload, EventType } from '../events/payloads'
import { sequentialIds } from '../ids'
import { FakeForge } from '../ports/forge/fake'
import { FakeTicketSource } from '../ports/tickets/fake'
import { FakeWorkspaceProvider } from '../ports/workspace/fake'
import type { WorkspaceProvider } from '../ports/types'
import { Dispatcher, type TickReport } from '../processes/dispatcher'
import { MemoryBuildStore } from '../store/memory'
import { manualClock } from '../testing/fixed'

const REPO = '/repos/origin'
const BASE = 'a'.repeat(40)
const WINDOW = 250_000
/** What the settlement stage spends observing the sibling, when slow. */
const SLOW_STAGE = 200_000
const PROVISION_NEEDS = 150_000
const SIBLING = 'a-slow-sibling'
const NODE = 'conflicted-node'
const RESTACK = 'rs-1'
/** The repository lease TTL the CLI passes as `leaseTtlMs`. */
const LEASE_TTL = 5 * 60_000
const DAY = 24 * 60 * 60_000

function harness(opts: { local?: boolean } = {}) {
  const config = parseConfig(`
capacity = 20

[tickets]
source = "file"
readyState = "Ready"
`)
  const clock = manualClock()
  const store = new MemoryBuildStore({ clock })
  const forge = new FakeForge({})
  forge.seedBranch('main', BASE)
  forge.seedBranch(`ab-node/${NODE}`, BASE)
  const calls: string[] = []
  const launches: string[] = []
  let slow = false
  const remote: WorkspaceProvider = {
    name: 'remote-test',
    provisionEstimateMs: PROVISION_NEEDS,
    preservation: async () => ({ outcome: 'preserved', heads: [] }),
    recovery: {
      fence: async () => ({ outcome: 'confirmed' }),
      reap: async () => ({ outcome: 'confirmed', snapshots: { outcome: 'confirmed', deleted: 0 } }),
    },
    buildExecution: {
      async start() {
        throw new Error('not used')
      },
      async observe(identity) {
        if (slow && identity.workspaceRef === `${SIBLING}-g0`) clock.advance(SLOW_STAGE)
        return { state: 'running' }
      },
    },
    async provision(input) {
      calls.push(`provision:${input.branch}`)
      return {
        provider: 'remote-test',
        ref: `${input.branch}-g${input.generation ?? 0}`,
        path: '/remote/workspace',
        branch: input.branch,
        base: { source: 'existing', sha: BASE },
      }
    },
    async release() {},
  }
  const local = new FakeWorkspaceProvider({ mode: 'logical' })
  const ids = sequentialIds()
  /** One bounded invocation (unbounded with `local`), a fresh Dispatcher. */
  const invoke = async (): Promise<TickReport> => {
    await store.ensureRepo(REPO)
    const dispatcher = new Dispatcher({
      store,
      tickets: new FakeTicketSource([]),
      workspaces: opts.local ? local : remote,
      forge,
      config,
      repo: REPO,
      exec: async () => ({ stdout: `${BASE}\trefs/heads/main\n`, stderr: '', exitCode: 0 }),
      launchRunner: async (slug) => {
        calls.push(`launch:${slug}`)
        launches.push(slug)
        await store.claimLease(slug, `${slug}-launched`, DAY)
        return 'scheduled'
      },
      ids,
      clock,
      opts: { leaseTtlMs: LEASE_TTL },
    })
    const report = await dispatcher.tick({
      acceptNewWork: false,
      ...(opts.local ? {} : { deadlineAt: clock().getTime() + WINDOW }),
    })
    await dispatcher.drainProvisioning()
    // Seconds, not the lease TTL: the first-claim grace stays live.
    clock.advance(5_000)
    return report
  }
  const append = <T extends EventType>(slug: string, type: T, payload: EventPayload<T>) =>
    store.append(slug, { actor: DISPATCHER, type, payload } as EventWrite)
  const hints = async () =>
    (await store.getRepoEvents(REPO))
      .filter((event) => event.type === 'dispatcher.work-deferred')
      .map((event) => (event.payload as { builds: unknown[] }).builds)
  const types = async (slug: string) => (await store.getEvents(slug)).map((event) => event.type)
  return {
    clock,
    store,
    calls,
    launches,
    local,
    invoke,
    append,
    hints,
    types,
    slow: (on: boolean) => {
      slow = on
    },
  }
}

type Harness = ReturnType<typeof harness>

/** A node whose restack replay conflicted on a foreign change. */
async function seedConflictedNode(h: Harness): Promise<void> {
  await h.store.ensureRepo(REPO)
  const ref = { source: 'fake', id: `T-${NODE}`, title: NODE }
  await h.store.createBuild({ slug: NODE, repo: REPO, ticket: ref, branch: `ab-node/${NODE}` })
  await h.append(NODE, 'build.created', {
    ticket: ref,
    repo: REPO,
    baseBranch: 'main',
    kind: 'node',
  })
  await h.append(NODE, 'node.opened', { sha: BASE })
  await h.store.append(NODE, {
    actor: KERNEL,
    type: 'node.writer-reserved',
    payload: {
      id: RESTACK,
      operation: 'restack',
      expected: BASE,
      parent: 'b'.repeat(40),
      oldBase: BASE,
      archive: 'archive',
      changes: [{ sha: 'c'.repeat(40) }],
      upstreamBuilds: [],
      merges: [],
    },
  })
  await h.store.append(NODE, {
    actor: KERNEL,
    type: 'node.item-prepared',
    payload: { id: RESTACK, index: 0, base: 'b'.repeat(40) },
  })
  await h.store.append(NODE, {
    actor: KERNEL,
    type: 'node.item-conflicted',
    payload: { id: RESTACK, index: 0, base: 'b'.repeat(40), files: ['src/a.ts'] },
  })
}

/** The node's reconcile admission, recorded after the conflict. */
const admit = (h: Harness) =>
  h.append(NODE, 'slot.admitted', { request: 'reconcile', need: `reconcile:${RESTACK}` })

/** A leaf holding a slot whose live runner the settlement stage observes. */
async function seedSlowSibling(h: Harness): Promise<void> {
  const ref = { source: 'fake', id: `T-${SIBLING}`, title: SIBLING }
  await h.store.createBuild({ slug: SIBLING, repo: REPO, ticket: ref, branch: SIBLING })
  await h.append(SIBLING, 'build.created', { ticket: ref, repo: REPO, baseBranch: 'main' })
  await h.append(SIBLING, 'workspace.provisioned', {
    provider: 'remote-test',
    ref: `${SIBLING}-g0`,
    path: '/remote/workspace',
    branch: SIBLING,
    base: { source: 'existing', sha: BASE },
  })
  await h.append(SIBLING, 'slot.admitted', {})
  await h.append(SIBLING, 'execution.started', {
    provider: 'remote-test',
    workspaceRef: `${SIBLING}-g0`,
    instance: `${SIBLING}-1`,
    commandId: `${SIBLING}-1-cmd`,
  })
  expect(await h.store.claimLease(SIBLING, `${SIBLING}-1`, DAY)).toBe(true)
}

const nodeCalls = (h: Harness) => h.calls.filter((call) => call.includes(NODE))
const provisions = async (h: Harness) =>
  (await h.types(NODE)).filter((type) => type === 'workspace.provisioned').length

describe('a held conflicted node with no runner', () => {
  test('a provision the conflict visit deferred runs first in the next pass', async () => {
    const h = harness()
    await seedSlowSibling(h)
    await seedConflictedNode(h)
    await admit(h)
    // What the conflict visit's budget gate notes before it returns.
    await h.store.appendRepo(REPO, {
      actor: DISPATCHER,
      type: 'dispatcher.work-deferred',
      payload: { builds: [{ slug: NODE, step: 'provision' }] },
    })
    h.slow(true)

    await h.invoke()
    expect(h.calls[0]).toBe(`provision:ab-node/${NODE}`)
    expect(nodeCalls(h)).toEqual([`provision:ab-node/${NODE}`, `launch:${NODE}`])
    expect(await provisions(h)).toBe(1)
    expect((await h.hints()).at(-1)).toEqual([])
  })

  for (const deferred of [false, true])
    test(`admitted after the conflict, it starts within two passes${deferred ? ' when the first defers' : ''}`, async () => {
      const h = harness()
      await seedSlowSibling(h)
      await seedConflictedNode(h)
      await h.invoke()
      expect(nodeCalls(h)).toEqual([])

      await admit(h)
      h.slow(deferred)
      const first = await h.invoke()
      if (deferred) {
        // The slow pass cannot fit the node's start. It either reaches the
        // provision and defers it into a hint, or, under the bounded pass's
        // reserved admission and intake floor, never reaches the node. Either
        // way nothing for the node starts in this pass.
        expect(nodeCalls(h)).toEqual([])
        expect(await provisions(h)).toBe(0)
        const hint = ((await h.hints()).at(-1) ?? []) as Array<{ slug: string; step?: string }>
        if (first.provisioningDeferred === 0) {
          expect(hint.filter((entry) => entry.slug === NODE)).toEqual([])
        } else {
          expect(first.provisioningDeferred).toBe(1)
          expect(hint).toEqual([{ slug: NODE, step: 'provision' }])
        }
      }
      h.slow(false)
      await h.invoke()
      expect(nodeCalls(h)).toEqual([`provision:ab-node/${NODE}`, `launch:${NODE}`])
      expect(await provisions(h)).toBe(1)
      expect((await h.hints()).at(-1) ?? []).toEqual([])
    })

  test('with its workspace still provisioned, it relaunches in place', async () => {
    const h = harness()
    await seedConflictedNode(h)
    await admit(h)
    await h.append(NODE, 'workspace.provisioned', {
      provider: 'remote-test',
      ref: `ab-node/${NODE}-g0`,
      path: '/remote/workspace',
      branch: `ab-node/${NODE}`,
      base: { source: 'existing', sha: BASE },
    })
    await h.append(NODE, 'execution.started', {
      provider: 'remote-test',
      workspaceRef: `ab-node/${NODE}-g0`,
      instance: `${NODE}-1`,
      commandId: `${NODE}-1-cmd`,
    })
    await h.append(NODE, 'execution.ended', {
      instance: `${NODE}-1`,
      workspaceRef: `ab-node/${NODE}-g0`,
      outcome: 'completed',
      exitCode: 0,
    })

    await h.invoke()
    expect(nodeCalls(h)).toEqual([`launch:${NODE}`])
    expect(await provisions(h)).toBe(1)
  })

  test('on a local workspace, an unbounded pass provisions inline and launches', async () => {
    const h = harness({ local: true })
    await seedConflictedNode(h)
    await admit(h)

    await h.invoke()
    await h.invoke()
    expect(h.local.provisions.map((entry) => entry.branch)).toEqual([`ab-node/${NODE}`])
    expect(h.launches).toEqual([NODE])
  })
})

describe('the sweep starts no conflict runner', () => {
  const guards: [string, (h: Harness) => Promise<void>][] = [
    ['for a node that only requests its slot', async () => {}],
    [
      'for a node blocked on an open escalation',
      async (h) => {
        await admit(h)
        await h.store.append(NODE, {
          actor: KERNEL,
          type: 'escalation.raised',
          payload: { id: 'esc-1', phase: 'reconcile', source: 'agent', question: 'which side?' },
        })
      },
    ],
    [
      'for a node whose runner holds a live lease',
      async (h) => {
        await admit(h)
        expect(await h.store.claimLease(NODE, 'live-runner', DAY)).toBe(true)
      },
    ],
    [
      'while a fresh provision marker is in flight',
      async (h) => {
        await admit(h)
        await h.append(NODE, 'workspace.provision-started', {
          provider: 'remote-test',
          branch: `ab-node/${NODE}`,
          generation: 0,
        })
      },
    ],
  ]
  for (const [name, seed] of guards)
    test(name, async () => {
      const h = harness()
      await seedConflictedNode(h)
      await seed(h)
      const before = (await h.types(NODE)).length

      await h.invoke()
      await h.invoke()
      expect(nodeCalls(h)).toEqual([])
      // Janitor observations only: no admission, provision or execution.
      const starts = (await h.types(NODE))
        .slice(before)
        .filter((type) => /^(slot|workspace|execution|escalation)\./.test(type))
      expect(starts).toEqual([])
    })
})
