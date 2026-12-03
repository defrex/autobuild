/**
 * GitHub #1415 (from #1404): every start a bounded hosted pass admits but
 * does not finish is carried in `dispatcher.pass-state` and runs first in
 * the next invocation — a first provision the budget gate defers right after
 * a claim, and a runner launch the work deadline cuts after its execution
 * lease was claimed. A cut launch's lease is released in teardown (after a
 * confirmed fence when the provider start was requested) or by the next
 * invocation's first stage; it never waits on its TTL. In-memory: memory
 * store, fakes, a recovery-capable remote provider, manual clock; each
 * invocation is a fresh Dispatcher with no process memory.
 */
import { describe, expect, test } from 'bun:test'
import { controlBuild } from '../cli/build-control'
import { parseConfig } from '../config/load'
import type { EventWrite } from '../events/catalog'
import { DISPATCHER, KERNEL, humanActor } from '../events/envelope'
import type { EventPayload, EventType } from '../events/payloads'
import { sequentialIds } from '../ids'
import { FakeForge } from '../ports/forge/fake'
import { FakeTicketSource } from '../ports/tickets/fake'
import type { Ticket, WorkspaceFenceOutcome, WorkspaceProvider } from '../ports/types'
import { WorkspaceRecoveryDeferred } from '../ports/workspace/recovery-step'
import { Dispatcher, type TickReport } from '../processes/dispatcher'
import type { PassState } from '../processes/pass-state'
import { LaunchCutByDeadline } from '../processes/launch-cut'
import { MemoryBuildStore } from '../store/memory'
import { manualClock } from '../testing/fixed'

const REPO = '/repos/origin'
const BASE = 'a'.repeat(40)
/** The hosted work window since #1380. */
const WINDOW = 250_000
/** What the settlement stage spends observing the sibling: it ends before
 * the admission and intake floor (130 s into the window, #1460), so the
 * sweep still gets its first item, with 125 s left. */
const SLOW_STAGE = 125_000
const PROVISION_NEEDS = 150_000
const SIBLING = 'a-slow-sibling'
/** The repository lease TTL the CLI passes as `leaseTtlMs`. */
const LEASE_TTL = 5 * 60_000
const DAY = 24 * 60 * 60_000
const BODY = [
  'Login attempts are currently unlimited; throttle repeated failures.',
  '',
  '## Acceptance criteria',
  '',
  '- a sixth failed login within five minutes returns 429',
  '',
  '## Out of scope',
  '',
  '- captcha',
  '',
].join('\n')

function ticket(id: string): Ticket {
  return {
    revision: 'fixture',
    ref: { source: 'fake', id, title: id },
    title: id,
    body: BODY,
    state: 'Ready',
    resolved: false,
    labels: ['autobuild'],
  }
}

type Fence = () => Promise<WorkspaceFenceOutcome>

function harness(capacity = 20) {
  const config = parseConfig(`
capacity = ${capacity}

[tickets]
source = "file"
readyState = "Ready"
`)
  const clock = manualClock()
  const store = new MemoryBuildStore({ clock })
  const tickets = new FakeTicketSource([])
  const forge = new FakeForge({})
  forge.seedBranch('main', BASE)
  /** Every provider call and lease release, in order. */
  const calls: string[] = []
  const launches: string[] = []
  let fence: Fence = async () => ({ outcome: 'confirmed' })
  let inTeardown = false
  let teardownWrites = 0
  /** Calls made from inside the teardown scope. */
  const teardownCalls: string[] = []
  const log = (call: string) => {
    calls.push(call)
    if (inTeardown) teardownCalls.push(call)
  }
  const workspaces: WorkspaceProvider = {
    name: 'remote-test',
    provisionEstimateMs: PROVISION_NEEDS,
    preservation: async () => ({ outcome: 'preserved', heads: [] }),
    recovery: {
      fence: async (handle) => {
        log(`fence:${handle.ref}`)
        return fence()
      },
      reap: async () => ({ outcome: 'confirmed', snapshots: { outcome: 'confirmed', deleted: 0 } }),
    },
    buildExecution: {
      async start() {
        throw new Error('not used')
      },
      async observe(identity) {
        log(`observe:${identity.workspaceRef}`)
        if (identity.workspaceRef === `${SIBLING}-g0`) clock.advance(SLOW_STAGE)
        return { state: 'running' }
      },
    },
    async provision(input) {
      log(`provision:${input.branch}`)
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
  const releaseLease = store.releaseLease.bind(store)
  let releaseFailures = 0
  store.releaseLease = async (slug, holder) => {
    log(`release:${slug}:${holder}`)
    if (releaseFailures > 0) {
      releaseFailures--
      throw new Error('store unavailable')
    }
    return releaseLease(slug, holder)
  }
  /** Per-slug launch behaviour; default launches. */
  const onLaunch = new Map<string, (slug: string) => Promise<void>>()
  let work = new AbortController()
  let deadlineAt = 0
  const ids = sequentialIds()
  /** One hosted invocation: a fresh Dispatcher over the same store, bounded
   * by the work window, with the CLI's teardown scope and its awaited
   * settlement of starts the work deadline cut. */
  const invoke = async (acceptNewWork = false): Promise<TickReport & { teardown: string[] }> => {
    await store.ensureRepo(REPO)
    work = new AbortController()
    const dispatcher = new Dispatcher({
      store,
      tickets,
      workspaces,
      forge,
      config,
      repo: REPO,
      exec: async () => ({ stdout: `${BASE}\trefs/heads/main\n`, stderr: '', exitCode: 0 }),
      launchRunner: async (slug) => {
        log(`launch:${slug}`)
        const hook = onLaunch.get(slug)
        if (hook !== undefined) {
          onLaunch.delete(slug)
          await hook(slug)
        }
        launches.push(slug)
        await store.claimLease(slug, `${slug}-launched`, DAY)
        return 'scheduled'
      },
      ids,
      clock,
      opts: { leaseTtlMs: LEASE_TTL },
    })
    deadlineAt = clock().getTime() + WINDOW
    const report = await dispatcher.tick({
      acceptNewWork,
      deadlineAt,
      workSignal: work.signal,
      teardownWrite: async (write) => {
        teardownWrites++
        inTeardown = true
        try {
          return await write()
        } finally {
          inTeardown = false
        }
      },
    })
    const teardown = await dispatcher.settleCutStarts()
    await dispatcher.drainProvisioning()
    // The next invocation starts within the cut lease's TTL.
    clock.advance(60_000)
    return { ...report, teardown }
  }
  /** The next launch of `slug` claims its lease as `<slug>-cut`, then the
   * work deadline cuts it. */
  const cutLaunch = (slug: string, startRequested: boolean, before?: () => Promise<void>) =>
    onLaunch.set(slug, async () => {
      await store.claimLease(slug, `${slug}-cut`, DAY)
      await before?.()
      work.abort()
      throw new LaunchCutByDeadline({
        slug,
        instance: `${slug}-cut`,
        startRequested,
        workspace: { provider: 'remote-test', ref: `${slug}-g0` },
      })
    })
  const append = <T extends EventType>(slug: string, type: T, payload: EventPayload<T>) =>
    store.append(slug, { actor: DISPATCHER, type, payload } as EventWrite)
  const hints = async () =>
    (await store.getRepoEvents(REPO))
      .filter((event) => event.type === 'dispatcher.pass-state')
      .map((event) => {
        const state = event.payload as PassState
        const conts = state.placePending?.continuations ?? []
        const storeSettle = (state.placePending?.storeSettlement ?? []).map((entry) => ({
          slug: entry.slug,
          step: 'launch',
          ...(entry.instance !== undefined ? { instance: entry.instance } : {}),
        }))
        return [...storeSettle, ...conts]
      })
  const types = async (slug: string) => (await store.getEvents(slug)).map((event) => event.type)
  const holder = async (slug: string) => (await store.getBuild(slug))?.lease?.holder
  return {
    clock,
    store,
    tickets,
    calls,
    launches,
    teardownCalls,
    invoke,
    cutLaunch,
    append,
    hints,
    types,
    holder,
    onLaunch,
    teardownWrites: () => teardownWrites,
    setFence: (next: Fence) => {
      fence = next
    },
    failReleases: (count: number) => {
      releaseFailures = count
    },
  }
}

type Harness = ReturnType<typeof harness>

/** A leaf holding a slot whose last execution ended: the lease sweep
 * relaunches it in its remote workspace `<slug>-g0`. */
async function seedLeaf(h: Harness, slug: string, ended = true): Promise<void> {
  const ref = { source: 'fake', id: `T-${slug}`, title: slug }
  await h.store.createBuild({ slug, repo: REPO, ticket: ref, branch: slug })
  await h.append(slug, 'build.created', { ticket: ref, repo: REPO, baseBranch: 'main' })
  await h.append(slug, 'workspace.provisioned', {
    provider: 'remote-test',
    ref: `${slug}-g0`,
    path: '/remote/workspace',
    branch: slug,
    base: { source: 'existing', sha: BASE },
  })
  await h.append(slug, 'spec.imported', { artifact: { kind: 'spec', rev: 0 }, ticket: ref })
  await h.append(slug, 'target.moved', { branch: 'main', sha: BASE })
  await h.append(slug, 'slot.admitted', {})
  await h.store.append(slug, {
    actor: KERNEL,
    type: 'runner.attached',
    payload: { instance: `${slug}-runner`, host: 'remote' },
  })
  await h.store.append(slug, { actor: KERNEL, type: 'plan.started', payload: { round: 1 } })
  await h.append(slug, 'execution.started', {
    provider: 'remote-test',
    workspaceRef: `${slug}-g0`,
    instance: `${slug}-1`,
    commandId: `${slug}-1-cmd`,
  })
  if (ended)
    await h.append(slug, 'execution.ended', {
      instance: `${slug}-1`,
      workspaceRef: `${slug}-g0`,
      outcome: 'completed',
      exitCode: 0,
    })
}

/** Settlement takes most of the window on every invocation. */
async function seedSlowSibling(h: Harness): Promise<void> {
  await h.store.ensureRepo(REPO)
  await seedLeaf(h, SIBLING, false)
  expect(await h.store.claimLease(SIBLING, `${SIBLING}-1`, DAY)).toBe(true)
}

function expectNothingCharged(events: string[]): void {
  expect(events).not.toContain('infrastructure.failed')
  expect(events).not.toContain('escalation.raised')
}

describe('a first provision deferred after a claim', () => {
  async function claimLate(h: Harness): Promise<string> {
    await seedSlowSibling(h)
    h.clock.advance(60 * 60_000)
    h.tickets.add(ticket('T-new'))
    const first = await h.invoke(true)
    const slug = (await h.store.listBuilds())
      .map((record) => record.slug)
      .find((candidate) => candidate !== SIBLING)!
    expect(await h.types(slug)).toContain('build.created')
    expect(await h.types(slug)).not.toContain('workspace.provision-started')
    expect(first.provisioningDeferred).toBe(1)
    expect((await h.hints()).at(-1)).toEqual([{ slug, step: 'provision' }])
    return slug
  }

  test('is provisioned and launched first in the next invocation', async () => {
    const h = harness()
    const slug = await claimLate(h)

    h.calls.length = 0
    await h.invoke()
    // Before settlement observes the sibling: the deferred stage runs first.
    expect(h.calls[0]).toBe(`provision:ab/${slug}`)
    expect(h.calls.indexOf(`launch:${slug}`)).toBeGreaterThan(0)
    expect(h.launches).toContain(slug)
    expect((await h.hints()).at(-1)).toEqual([])
    expectNothingCharged(await h.types(slug))
  })

  test('is carried when the deadline cuts its claim after the build was created', async () => {
    const h = harness()
    h.tickets.add(ticket('T-gap'))
    const appendRepo = h.store.appendRepo.bind(h.store)
    let cut = false
    h.store.appendRepo = async (repo, write) => {
      if (
        !cut &&
        write.type === 'ticket-preparation.resolved' &&
        (write.payload as { outcome?: string }).outcome === 'owned'
      ) {
        cut = true
        h.clock.advance(WINDOW)
        throw new Error('work deadline cancelled preparation resolution')
      }
      return appendRepo(repo, write)
    }
    await h.invoke(true).catch(() => {})
    const [record] = await h.store.listBuilds()
    const slug = record!.slug
    expect(await h.types(slug)).toContain('build.created')
    expect(h.launches).toEqual([])
    expect((await h.hints()).at(-1)).toEqual([{ slug, step: 'provision' }])

    h.calls.length = 0
    await h.invoke()
    expect(h.calls[0]).toBe(`provision:ab/${slug}`)
    expect(h.launches).toContain(slug)
    expect((await h.hints()).at(-1)).toEqual([])
    expectNothingCharged(await h.types(slug))
  })

  test('is carried when the deadline cuts the acknowledgement of its committed create', async () => {
    const h = harness()
    h.tickets.add(ticket('T-ack'))
    const create = h.store.createBuild.bind(h.store)
    let cut = false
    h.store.createBuild = async (input) => {
      const record = await create(input)
      if (!cut) {
        cut = true
        h.clock.advance(WINDOW)
        throw new Error('work deadline cancelled the create acknowledgement')
      }
      return record
    }
    await h.invoke(true).catch(() => {})
    const [record] = await h.store.listBuilds()
    const slug = record!.slug
    expect(await h.types(slug)).toContain('build.created')
    expect(h.launches).toEqual([])
    expect((await h.hints()).at(-1)).toEqual([{ slug, step: 'provision' }])
    // The preparation resolved as owned: no hand-back, no failure.
    const preparation = (await h.store.getRepoEvents(REPO))
      .filter((event) => event.type.startsWith('ticket-preparation.'))
      .map((event) => event.type)
    expect(preparation).not.toContain('ticket-preparation.failed')
    expect(preparation.at(-1)).toBe('ticket-preparation.resolved')

    h.calls.length = 0
    await h.invoke()
    expect(h.calls[0]).toBe(`provision:ab/${slug}`)
    expect(h.launches).toContain(slug)
    expect((await h.hints()).at(-1)).toEqual([])
    expectNothingCharged(await h.types(slug))
  })

  test('keeps its slot while carried', async () => {
    // The sibling and the carried build fill both slots.
    const h = harness(2)
    const slug = await claimLate(h)
    h.tickets.add(ticket('T-second'))

    await h.invoke(true)
    expect(h.tickets.claims).toEqual(['T-new'])
    expect(h.launches).toContain(slug)
  })

  const retirements: [string, (h: Harness, slug: string) => Promise<void>][] = [
    [
      'an abort',
      async (h, slug) => {
        await controlBuild({
          store: h.store,
          repo: REPO,
          slug,
          user: 'operator',
          action: { kind: 'abort', reason: 'not needed' },
        })
      },
    ],
    [
      'a repository pause',
      async (h) => {
        await h.store.appendRepo(REPO, {
          actor: humanActor('operator'),
          type: 'dispatcher.pause-set',
          payload: { enabled: true },
        })
      },
    ],
  ]
  for (const [name, retire] of retirements)
    test(`retires without launching after ${name}`, async () => {
      const h = harness()
      const slug = await claimLate(h)
      await retire(h, slug)

      h.calls.length = 0
      await h.invoke()
      expect(h.calls.filter((call) => call.endsWith(slug))).toEqual([])
      expect(h.launches).not.toContain(slug)
      expect((await h.hints()).at(-1)).toEqual([])
    })
})

describe('a launch the work deadline cut after its lease claim', () => {
  const SLUG = 'cut-leaf'
  const CUT = `${SLUG}-cut`

  async function cutWorld(): Promise<Harness> {
    const h = harness()
    await seedSlowSibling(h)
    await seedLeaf(h, SLUG)
    h.clock.advance(60 * 60_000)
    return h
  }

  /** Invocation 2 settles and launches the cut build before settlement
   * observes the sibling, and leaves no lease with the cut holder. */
  async function expectLaunchedFirst(h: Harness, expected: string[]): Promise<void> {
    h.calls.length = 0
    h.launches.length = 0
    await h.invoke()
    const sibling = h.calls.indexOf(`observe:${SIBLING}-g0`)
    expect(h.calls.slice(0, expected.length)).toEqual(expected)
    if (sibling >= 0) expect(sibling).toBeGreaterThanOrEqual(expected.length)
    expect(h.launches).toContain(SLUG)
    expect(await h.holder(SLUG)).toBe(`${SLUG}-launched`)
    expect((await h.hints()).at(-1)).toEqual([])
  }

  test('before its provider start: released in teardown without a fence', async () => {
    const h = await cutWorld()
    h.cutLaunch(SLUG, false)

    const first = await h.invoke()
    expect(h.calls).not.toContain(`fence:${SLUG}-g0`)
    expect(h.teardownCalls).toEqual([`release:${SLUG}:${CUT}`])
    expect(await h.holder(SLUG)).toBeUndefined()
    expect((await h.hints()).at(-1)).toEqual([{ slug: SLUG, step: 'launch' }])
    expect([...first.deferredDiagnostics, ...first.teardown]).toEqual([
      expect.stringMatching(new RegExp(`^build ${SLUG}: launch deferred by the invocation budget`)),
    ])
    expect(first.recoveryDeferred).toBe(1)

    await expectLaunchedFirst(h, [`launch:${SLUG}`])
    expectNothingCharged(await h.types(SLUG))
  })

  test('after its provider start: fenced, then released, in teardown', async () => {
    const h = await cutWorld()
    h.cutLaunch(SLUG, true)

    await h.invoke()
    expect(h.teardownCalls).toEqual([`fence:${SLUG}-g0`, `release:${SLUG}:${CUT}`])
    expect(await h.holder(SLUG)).toBeUndefined()
    expect((await h.hints()).at(-1)).toEqual([{ slug: SLUG, step: 'launch' }])

    await expectLaunchedFirst(h, [`launch:${SLUG}`])
    expectNothingCharged(await h.types(SLUG))
  })

  test('a fence the cleanup deadline defers is finished first next invocation', async () => {
    const h = await cutWorld()
    h.cutLaunch(SLUG, true)
    h.setFence(async () => {
      throw new WorkspaceRecoveryDeferred('fence', { remainingMs: 0 })
    })

    await h.invoke()
    expect(await h.holder(SLUG)).toBe(CUT)
    expect((await h.hints()).at(-1)).toEqual([{ slug: SLUG, step: 'fence', instance: CUT }])

    h.setFence(async () => ({ outcome: 'confirmed' }))
    await expectLaunchedFirst(h, [`fence:${SLUG}-g0`, `release:${SLUG}:${CUT}`, `launch:${SLUG}`])
    expectNothingCharged(await h.types(SLUG))
  })

  test('a failed release is retried first next invocation, never fenced twice', async () => {
    const h = await cutWorld()
    // The guest attached before the fence confirmed its stop (f_bb8f1b4e).
    h.cutLaunch(SLUG, true, async () => {
      await h.store.append(SLUG, {
        actor: KERNEL,
        type: 'runner.attached',
        payload: { instance: CUT, host: 'remote' },
      })
    })
    h.failReleases(1)

    await h.invoke()
    expect(h.teardownCalls).toEqual([`fence:${SLUG}-g0`, `release:${SLUG}:${CUT}`])
    expect(await h.holder(SLUG)).toBe(CUT)
    expect((await h.hints()).at(-1)).toEqual([{ slug: SLUG, step: 'launch', instance: CUT }])

    // The lease is still live and the attach names the cut instance: the
    // entry's step alone decides, so only the release is owed.
    await expectLaunchedFirst(h, [`release:${SLUG}:${CUT}`, `launch:${SLUG}`])
    expectNothingCharged(await h.types(SLUG))
  })

  test('a fence owed with the guest attached fences first', async () => {
    const h = await cutWorld()
    await h.store.claimLease(SLUG, CUT, DAY)
    await h.store.append(SLUG, {
      actor: KERNEL,
      type: 'runner.attached',
      payload: { instance: CUT, host: 'remote' },
    })
    await h.store.appendRepo(REPO, {
      actor: DISPATCHER,
      type: 'dispatcher.work-deferred',
      payload: { builds: [{ slug: SLUG, step: 'fence', instance: CUT }] },
    })

    await expectLaunchedFirst(h, [`fence:${SLUG}-g0`, `release:${SLUG}:${CUT}`, `launch:${SLUG}`])
  })

  test('an unconfirmed fence keeps the lease and the entry, and starts nothing', async () => {
    const h = await cutWorld()
    h.cutLaunch(SLUG, true)
    h.setFence(async () => ({ outcome: 'unknown', error: 'stop not acknowledged' }))

    await h.invoke()
    await h.invoke()
    expect(h.calls.filter((call) => call.startsWith(`fence:${SLUG}`))).toHaveLength(2)
    expect(h.calls).not.toContain(`release:${SLUG}:${CUT}`)
    expect(h.launches).not.toContain(SLUG)
    expect(await h.holder(SLUG)).toBe(CUT)
    expect((await h.hints()).at(-1)).toEqual([{ slug: SLUG, step: 'fence', instance: CUT }])
    const failures = (await h.store.getEvents(SLUG)).filter(
      (event) => event.type === 'infrastructure.failed',
    )
    expect(failures.length).toBeGreaterThan(0)
    expect(JSON.stringify(failures[0]!.payload)).toContain('fence')
  })

  test("a carried instance never touches another holder's lease", async () => {
    const h = await cutWorld()
    await h.store.claimLease(SLUG, 'someone-else', DAY)
    await h.store.appendRepo(REPO, {
      actor: DISPATCHER,
      type: 'dispatcher.work-deferred',
      payload: { builds: [{ slug: SLUG, step: 'fence', instance: CUT }] },
    })

    await h.invoke()
    expect(h.calls.filter((call) => call.includes(SLUG))).toEqual([])
    expect(await h.holder(SLUG)).toBe('someone-else')
    expect((await h.hints()).at(-1)).toEqual([])
  })
})
