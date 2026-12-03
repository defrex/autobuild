/**
 * GitHub #1406 (from #1404): a bounded hosted invocation must never defer the
 * same deadline-gated work on every pass. Stages before the lease sweep take
 * most of the work window on every invocation, so a stopped-sandbox recovery
 * or a reprovision the sweep reaches late defers. The deferral is recorded in
 * `dispatcher.pass-state`, and the next invocation — a fresh Dispatcher
 * with no process memory — runs it first. In-memory: memory store, fakes, a
 * recovery-capable remote provider, manual clock.
 */
import { describe, expect, test } from 'bun:test'
import { parseConfig } from '../config/load'
import type { EventWrite } from '../events/catalog'
import { DISPATCHER, KERNEL } from '../events/envelope'
import type { EventPayload, EventType } from '../events/payloads'
import { sequentialIds } from '../ids'
import { FakeForge } from '../ports/forge/fake'
import { FakeTicketSource } from '../ports/tickets/fake'
import type { WorkspaceProvider } from '../ports/types'
import type {
  BuildExecutionIdentity,
  ExecutionObservation,
} from '../ports/workspace/build-execution'
import { WorkspaceRecoveryDeferred } from '../ports/workspace/recovery-step'
import { Dispatcher, type TickReport } from '../processes/dispatcher'
import type { PassState } from '../processes/pass-state'
import { MemoryBuildStore } from '../store/memory'
import { manualClock } from '../testing/fixed'

const REPO = '/repos/origin'
const BASE = 'a'.repeat(40)
/** The hosted work window since #1380. */
const WINDOW = 250_000
/** What the pre-sweep settlement stage spends observing the sibling: it
 * ends before the admission and intake floor (130 s into the window,
 * #1460), so the sweep still gets its first item, with 125 s left. */
const SLOW_STAGE = 125_000
/** A resume (70 s) plus the cleanup reserve (60 s). */
const RESUME_NEEDS = 130_000
const PROVISION_NEEDS = 200_000
const SIBLING = 'a-slow-sibling'

const CONFIG = parseConfig(`
[tickets]
source = "file"
readyState = "Ready"
`)

type Observe = (identity: BuildExecutionIdentity) => Promise<ExecutionObservation>
type Launch = (slug: string, remainingMs: number) => Promise<void>

function harness() {
  const clock = manualClock()
  const store = new MemoryBuildStore({ clock })
  const forge = new FakeForge({})
  forge.seedBranch('main', BASE)
  let deadlineAt = Number.POSITIVE_INFINITY
  const remaining = () => deadlineAt - clock().getTime()
  const launches: string[] = []
  const launchAttempts: string[] = []
  const observed: string[] = []
  const provisions: string[] = []
  /** Per-slug launch behaviour; default launches. */
  const onLaunch = new Map<string, Launch>()
  /** Per-workspace-ref observation; the sibling's eats the window. */
  const onObserve = new Map<string, Observe>()
  onObserve.set(`${SIBLING}-g0`, async () => {
    clock.advance(SLOW_STAGE)
    return { state: 'running' }
  })
  const workspaces: WorkspaceProvider = {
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
        observed.push(identity.workspaceRef)
        const observe = onObserve.get(identity.workspaceRef)
        return observe ? observe(identity) : { state: 'running' }
      },
    },
    async provision(input) {
      provisions.push(input.branch)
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
  /** One hosted invocation: a fresh Dispatcher (no per-process memory) over
   * the same store, bounded by the work window. */
  const invoke = async (
    workSignal?: AbortSignal,
    teardownWrite?: <T>(write: () => Promise<T>) => Promise<T>,
  ): Promise<TickReport> => {
    await store.ensureRepo(REPO)
    const dispatcher = new Dispatcher({
      store,
      tickets: new FakeTicketSource([]),
      workspaces,
      forge,
      config: CONFIG,
      repo: REPO,
      exec: async () => ({ stdout: `${BASE}\trefs/heads/main\n`, stderr: '', exitCode: 0 }),
      launchRunner: async (slug) => {
        launchAttempts.push(slug)
        await onLaunch.get(slug)?.(slug, remaining())
        launches.push(slug)
        // The launched runner holds a healthy lease from here on.
        await store.claimLease(slug, `${slug}-launched`, 24 * 60 * 60_000)
        return 'scheduled'
      },
      ids: sequentialIds(),
      clock,
    })
    deadlineAt = clock().getTime() + WINDOW
    const report = await dispatcher.tick({
      acceptNewWork: false,
      deadlineAt,
      ...(workSignal ? { workSignal } : {}),
      ...(teardownWrite ? { teardownWrite } : {}),
    })
    await dispatcher.drainProvisioning()
    // The next invocation starts a while later.
    clock.advance(60_000)
    return report
  }
  const append = <T extends EventType>(slug: string, type: T, payload: EventPayload<T>) =>
    store.append(slug, { actor: DISPATCHER, type, payload } as EventWrite)
  const states = async () =>
    (await store.getRepoEvents(REPO))
      .filter((event) => event.type === 'dispatcher.pass-state')
      .map((event) => event.payload as PassState)
  const hints = async () => (await states()).map((state) => state.placePending?.continuations ?? [])
  const settlementHints = async () =>
    (await states()).map((state) => state.placePending?.settlement ?? [])
  const types = async (slug: string) => (await store.getEvents(slug)).map((event) => event.type)
  return {
    clock,
    remaining,
    store,
    append,
    invoke,
    hints,
    settlementHints,
    types,
    launches,
    launchAttempts,
    observed,
    provisions,
    onLaunch,
    onObserve,
  }
}

type Harness = ReturnType<typeof harness>

/** A running leaf holding a slot, mid-plan, with a remote workspace `<slug>-g0`. */
async function seedLeaf(h: Harness, slug: string): Promise<string> {
  const ticket = { source: 'fake', id: `T-${slug}`, title: slug }
  await h.store.createBuild({ slug, repo: REPO, ticket, branch: slug })
  await h.append(slug, 'build.created', { ticket, repo: REPO, baseBranch: 'main' })
  await h.append(slug, 'workspace.provisioned', {
    provider: 'remote-test',
    ref: `${slug}-g0`,
    path: '/remote/workspace',
    branch: slug,
    base: { source: 'existing', sha: BASE },
  })
  await h.append(slug, 'spec.imported', { artifact: { kind: 'spec', rev: 0 }, ticket })
  await h.append(slug, 'target.moved', { branch: 'main', sha: BASE })
  await h.append(slug, 'slot.admitted', {})
  await h.store.append(slug, {
    actor: KERNEL,
    type: 'runner.attached',
    payload: { instance: `${slug}-runner`, host: 'remote' },
  })
  await h.store.append(slug, { actor: KERNEL, type: 'plan.started', payload: { round: 1 } })
  return slug
}

async function openExecution(h: Harness, slug: string, instance: string): Promise<void> {
  await h.append(slug, 'execution.started', {
    provider: 'remote-test',
    workspaceRef: `${slug}-g0`,
    instance,
    commandId: `${instance}-cmd`,
  })
}

/** An execution that ended with its publication still pending on a sandbox
 * that has since stopped. */
async function seedStoppedPublication(h: Harness, slug: string): Promise<void> {
  await seedLeaf(h, slug)
  await openExecution(h, slug, `${slug}-1`)
  await h.store.append(slug, {
    actor: KERNEL,
    type: 'publication.requested',
    payload: {
      operation: 'implement',
      branch: slug,
      sha: 'b'.repeat(40),
      round: 1,
      base: BASE,
      artifact: { kind: 'plan', rev: 0 },
    },
  })
  await h.append(slug, 'execution.ended', {
    instance: `${slug}-1`,
    workspaceRef: `${slug}-g0`,
    outcome: 'completed',
    exitCode: 0,
  })
}

/** A leaf whose workspace was released: it needs a fresh provision. */
async function seedReleased(h: Harness, slug: string): Promise<void> {
  await seedLeaf(h, slug)
  await h.append(slug, 'workspace.released', { ref: `${slug}-g0`, reason: 'replacement' })
}

/** Settlement's resume gate: a launch that has to resume the stopped sandbox
 * first defers unless a resume plus its cleanup still fits. */
const resumeGate: Launch = async (_slug, remainingMs) => {
  if (remainingMs < RESUME_NEEDS)
    throw new WorkspaceRecoveryDeferred('resume', { remainingMs, requiredMs: RESUME_NEEDS })
}

/** Stages before the sweep take most of the window on every invocation: a
 * sibling with a live execution the settlement stage observes slowly. */
async function seedSlowSibling(h: Harness): Promise<void> {
  await seedLeaf(h, SIBLING)
  await openExecution(h, SIBLING, `${SIBLING}-1`)
  expect(await h.store.claimLease(SIBLING, `${SIBLING}-1`, 24 * 60 * 60_000)).toBe(true)
}

/** A sibling continuation (#1491) that waited longest, so the first stage
 * launches it first, and whose launch spends as much as the slow stage. */
async function seedSlowContinuation(h: Harness): Promise<void> {
  await seedLeaf(h, SIBLING)
  await openExecution(h, SIBLING, `${SIBLING}-1`)
  await h.append(SIBLING, 'execution.ended', {
    instance: `${SIBLING}-1`,
    workspaceRef: `${SIBLING}-g0`,
    outcome: 'completed',
    exitCode: 0,
  })
  h.onLaunch.set(SIBLING, async () => {
    h.clock.advance(SLOW_STAGE)
  })
}

/** Lease grace for the seeded builds has passed. */
function settle(h: Harness): void {
  h.clock.advance(60 * 60_000)
}

function expectNothingCharged(events: string[]): void {
  expect(events).not.toContain('infrastructure.failed')
  expect(events).not.toContain('escalation.raised')
}

describe('deadline-deferred work runs first in the next invocation', () => {
  test('a pending publication on a stopped sandbox settles and launches within two invocations', async () => {
    const h = harness()
    await seedSlowContinuation(h)
    await seedStoppedPublication(h, 'stopped-publication')
    h.onLaunch.set('stopped-publication', resumeGate)
    settle(h)

    const first = await h.invoke()
    expect(h.launches).not.toContain('stopped-publication')
    expect(first.recoveryDeferred).toBe(1)
    expect(first.deferredDiagnostics).toEqual([
      expect.stringMatching(/^build stopped-publication: resume deferred by the invocation budget/),
    ])
    expect(await h.hints()).toEqual([[{ slug: 'stopped-publication', step: 'resume' }]])

    const second = await h.invoke()
    expect(h.launches).toContain('stopped-publication')
    expect(second.recoveryDeferred).toBe(0)
    // Swept once: the early stage took it, the lease sweep skipped it.
    expect(h.launchAttempts.filter((slug) => slug === 'stopped-publication')).toHaveLength(2)
    expect((await h.hints()).at(-1)).toEqual([])
    expectNothingCharged(await h.types('stopped-publication'))

    // Nothing deferred and nothing carried: no hint write.
    await h.invoke()
    expect(await h.hints()).toHaveLength(2)
  })

  test('a released workspace reprovisions and launches within two invocations', async () => {
    const h = harness()
    await seedSlowContinuation(h)
    await seedReleased(h, 'reprovision')
    settle(h)

    const first = await h.invoke()
    expect(first.provisioningDeferred).toBe(1)
    expect(first.recoveryDeferred).toBe(0)
    expect(first.deferredDiagnostics).toEqual([
      expect.stringMatching(/^build reprovision: provision deferred by the invocation budget/),
    ])
    expect(h.provisions).toEqual([])
    expect(await h.hints()).toEqual([[{ slug: 'reprovision', step: 'provision' }]])

    await h.invoke()
    expect(h.provisions).toEqual(['reprovision'])
    expect(h.launches).toContain('reprovision')
    expect((await h.hints()).at(-1)).toEqual([])
    expectNothingCharged(await h.types('reprovision'))
  })

  test('an open execution on a stopped sandbox is observed first next invocation', async () => {
    const h = harness()
    await seedSlowContinuation(h)
    const slug = await seedLeaf(h, 'stopped-open')
    await openExecution(h, slug, 'stopped-open-1')
    // The exit-record gate: a resume to read the record must fit.
    h.onObserve.set('stopped-open-g0', async () => {
      return h.remaining() < RESUME_NEEDS
        ? { state: 'running', deferred: { step: 'resume', detail: 'exit record needs a resume' } }
        : { state: 'ended', exitCode: 0 }
    })
    settle(h)

    const first = await h.invoke()
    expect(first.recoveryDeferred).toBe(1)
    expect(first.deferredDiagnostics).toEqual([
      expect.stringMatching(/^build stopped-open: resume deferred .* exit record needs a resume$/),
    ])
    expect(await h.settlementHints()).toEqual([[{ kind: 'execution', id: slug, step: 'resume' }]])
    expect(await h.types(slug)).not.toContain('execution.ended')
    expectNothingCharged(await h.types(slug))

    // Even with a slow sibling that sorts alphabetically ahead of it in Place 3,
    // the carried open execution is observed first in the next invocation.
    await seedLeaf(h, 'a-slow-open')
    await openExecution(h, 'a-slow-open', 'a-slow-open-1')
    expect(await h.store.claimLease('a-slow-open', 'a-slow-open-1', 24 * 60 * 60_000)).toBe(true)
    h.onObserve.set('a-slow-open-g0', async () => {
      h.clock.advance(SLOW_STAGE)
      return { state: 'running' }
    })

    const observedBefore = h.observed.filter((ref) => ref === 'stopped-open-g0').length
    await h.invoke()
    const events = await h.types(slug)
    expect(events).toContain('execution.ended')
    expect(h.launches).toContain(slug)
    // Observed once in the second invocation: Place 3 settles it first and promotes it to Place 2.
    expect(h.observed.filter((ref) => ref === 'stopped-open-g0').length).toBe(observedBefore + 1)
    expectNothingCharged(events)
  })

  test('a first deferral noted after the work deadline is recorded in teardown', async () => {
    const h = harness()
    await seedStoppedPublication(h, 'late-deferral')
    settle(h)
    // The recovery's cleanup stop runs past the work deadline before the
    // deferral is reported.
    const work = new AbortController()
    h.onLaunch.set('late-deferral', async () => {
      work.abort()
      throw new WorkspaceRecoveryDeferred('resume', { remainingMs: 0 })
    })
    let teardownWrites = 0
    const first = await h.invoke(work.signal, (write) => {
      teardownWrites++
      return write()
    })
    expect(first.recoveryDeferred).toBe(1)
    // The deferral hint. The build is a continuation (#1491), so the pass
    // ends in its first stage and no janitor visit leaves samples (#1481).
    expect(teardownWrites).toBe(1)
    expect(await h.hints()).toEqual([[{ slug: 'late-deferral', step: 'resume' }]])

    h.onLaunch.delete('late-deferral')
    await h.invoke()
    expect(h.launches).toEqual(['late-deferral'])
    expect((await h.hints()).at(-1)).toEqual([])
  })

  describe('a multi-entry hint', () => {
    async function seedFour(h: Harness) {
      await h.store.ensureRepo(REPO)
      for (const slug of ['a-leaf', 'c-leaf', 'd-leaf']) await seedStoppedPublication(h, slug)
      await seedReleased(h, 'b-leaf')
      await h.store.appendRepo(REPO, {
        actor: DISPATCHER,
        type: 'dispatcher.work-deferred',
        payload: {
          builds: [
            { slug: 'gone', step: 'resume' },
            { slug: 'a-leaf', step: 'resume' },
            { slug: 'b-leaf', step: 'provision' },
            { slug: 'c-leaf', step: 'resume' },
            { slug: 'd-leaf', step: 'resume' },
          ],
        },
      })
      // a-leaf leaves too little for b-leaf's provision; c-leaf's first
      // recovery runs into the deadline; d-leaf is never reached.
      h.onLaunch.set('a-leaf', async () => {
        h.clock.advance(WINDOW - PROVISION_NEEDS + 10_000)
      })
      let cAttempts = 0
      h.onLaunch.set('c-leaf', async (_slug, remainingMs) => {
        if (cAttempts++ > 0) return
        h.clock.advance(remainingMs + 1)
        throw new WorkspaceRecoveryDeferred('resume', { remainingMs: 0 })
      })
      settle(h)
    }

    test('keeps unvisited entries first and retires only finished ones', async () => {
      const h = harness()
      await seedFour(h)

      await h.invoke()
      expect(h.launches).toEqual(['a-leaf'])
      expect((await h.hints()).at(-1)).toEqual([
        { slug: 'd-leaf', step: 'resume' },
        { slug: 'b-leaf', step: 'provision' },
        { slug: 'c-leaf', step: 'resume' },
      ])

      h.launchAttempts.length = 0
      await h.invoke()
      expect(h.launchAttempts[0]).toBe('d-leaf')
      expect(h.launches).toEqual(expect.arrayContaining(['d-leaf', 'b-leaf', 'c-leaf']))
      expect((await h.hints()).at(-1)).toEqual([])
    })

    test('a work signal aborted before any write leaves every unretired entry durable', async () => {
      const h = harness()
      await seedFour(h)
      const work = new AbortController()
      h.onLaunch.set('a-leaf', async () => {
        work.abort()
      })

      await h.invoke(work.signal)
      // No late write without a teardown scope: the seeded carry stays the
      // durable one the next pass loads.
      const durable = (await h.store.getRepoEvents(REPO)).findLast(
        (event) =>
          event.type === 'dispatcher.pass-state' || event.type === 'dispatcher.work-deferred',
      )!.payload as {
        builds?: { slug: string }[]
        placePending?: { continuations?: { slug: string }[] }
      }
      const latest = (durable.placePending?.continuations ?? durable.builds ?? []).map(
        ({ slug }) => slug,
      )
      expect(latest).toEqual(expect.arrayContaining(['b-leaf', 'c-leaf', 'd-leaf']))
    })
  })

  test('carried continuations use all time before the floor rather than stopping at half the window (#1495)', async () => {
    // Replaces #1406's half-window share on carried provisioning/recovery:
    // continuations outrank all pre-floor polling while the #1460 floor
    // protects admission and intake, so Place 2 runs until `floorAt`.
    const h = harness()
    await seedStoppedPublication(h, 'c-first')
    await seedStoppedPublication(h, 'c-second')
    await h.store.ensureRepo(REPO)
    await h.store.appendRepo(REPO, {
      actor: DISPATCHER,
      type: 'dispatcher.pass-state',
      payload: {
        pending: [],
        placePending: {
          continuations: [
            { slug: 'c-first', step: 'resume' },
            { slug: 'c-second', step: 'resume' },
          ],
        },
      },
    })
    // First continuation spends 80 s (> half of the 130 s pre-floor window,
    // still < 130 s floorAt); second continuation still runs in the same pass.
    h.onLaunch.set('c-first', async () => {
      h.clock.advance(80_000)
    })
    settle(h)

    await h.invoke()
    expect(h.launches).toEqual(['c-first', 'c-second'])
    expect((await h.hints()).at(-1)).toEqual([])
  })
})
