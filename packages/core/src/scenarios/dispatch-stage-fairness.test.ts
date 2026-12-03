/**
 * GitHub #1409 (from #1404): no single stage may consume a bounded hosted
 * pass. The janitor visits every build with work and makes forge calls for
 * each; with enough builds those visits outlast the work window, and the
 * lease sweep and intake behind it never ran. Each stage now gets a share of
 * the window and owed loops serve their unreached identities next pass.
 * In-memory: memory store, fakes, logical workspaces, manual clock; each
 * invocation is a fresh Dispatcher with no process memory.
 */
import { describe, expect, test } from 'bun:test'
import type { PassState } from '../processes/pass-state'
import { parseConfig } from '../config/load'
import type { EventWrite } from '../events/catalog'
import { DISPATCHER, KERNEL, humanActor } from '../events/envelope'
import type { EventPayload, EventType } from '../events/payloads'
import type { JanitorPassRecord } from '../events/repository'
import { sequentialIds } from '../ids'
import { FakeForge } from '../ports/forge/fake'
import { forgeRequestContext } from '../ports/forge-request-context'
import { FakeTicketSource } from '../ports/tickets/fake'
import type { Ticket, WorkspaceProvider } from '../ports/types'
import { FakeWorkspaceProvider } from '../ports/workspace/fake'
import { Dispatcher, type TickOpts, type TickReport } from '../processes/dispatcher'
import { formatDeadlineStop } from '../processes/pass-stages'
import { readJanitorVisitSamples } from '../processes/janitor-visits'
import { MemoryBuildStore } from '../store/memory'
import { manualClock } from '../testing/fixed'
import { newerFact, seedNewerMemoryFact } from '../testing/newer-writer'
import { currentStoreCaller, withDispatcherRun } from '../store/caller-attribution'

const REPO = '/repos/origin'
const BASE = 'a'.repeat(40)
/** The hosted work window since #1380. */
const WINDOW = 250_000
/** One slow janitor visit's forge call. */
const SLOW = 40_000
const CONFIG = parseConfig(`
capacity = 20

[tickets]
source = "file"
readyState = "Ready"
`)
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

function ticket(id: string, state = 'Ready'): Ticket {
  return {
    revision: 'fixture',
    ref: { source: 'fake', id, title: id },
    title: id,
    body: BODY,
    state,
    resolved: false,
    labels: ['autobuild'],
  }
}

function harness(
  opts: {
    /** Extend the logical workspace provider, e.g. with a harvest capability. */
    workspaces?: (base: WorkspaceProvider) => WorkspaceProvider
    config?: typeof CONFIG
  } = {},
) {
  const clock = manualClock()
  const store = new MemoryBuildStore({ clock })
  const tickets = new FakeTicketSource([])
  const forge = new FakeForge({})
  forge.seedBranch('main', BASE)
  /** Forge calls made inside a janitor visit of these builds cost `SLOW`. */
  const slow = new Set<string>()
  const visits: string[][] = []
  /** A janitor forge call held open until released: still in flight when
   * the work deadline abandons the pass. */
  let held: { slug: string; reached: () => void; gate: Promise<void> } | undefined
  const remote = forge.remoteBranchSha.bind(forge)
  forge.remoteBranchSha = async (branch) => {
    const build = forgeRequestContext().build
    if (build !== undefined && held?.slug === build) {
      const hold = held
      held = undefined
      visits.at(-1)!.push(build)
      hold.reached()
      await hold.gate
    } else if (build !== undefined && slow.has(build)) {
      visits.at(-1)!.push(build)
      clock.advance(SLOW)
    }
    return remote(branch)
  }
  // Each pass lists builds in a different order: coverage must not depend on it.
  let pass = 0
  const listBuilds = store.listBuilds.bind(store)
  store.listBuilds = async (...args: Parameters<typeof listBuilds>) => {
    const all = await listBuilds(...args)
    const shift = all.length === 0 ? 0 : (pass * 5) % all.length
    const rotated = [...all.slice(shift), ...all.slice(0, shift)]
    return pass % 2 === 0 ? rotated : rotated.reverse()
  }
  const launches: string[] = []
  let onLaunch: ((slug: string) => void) | undefined
  const base = new FakeWorkspaceProvider({
    root: '/ws',
    mode: 'logical',
    base: { source: 'remote', sha: BASE },
  })
  const workspaces = opts.workspaces ? opts.workspaces(base) : base
  let deadlineAt = 0
  let janitor: JanitorPassRecord | undefined
  // One id source across invocations, as a store's ids never repeat.
  const ids = sequentialIds()
  const dispatcher = () =>
    new Dispatcher({
      store,
      tickets,
      workspaces,
      forge,
      config: opts.config ?? CONFIG,
      repo: REPO,
      exec: async () => ({ stdout: `${BASE}\trefs/heads/main\n`, stderr: '', exitCode: 0 }),
      launchRunner: async (slug) => {
        onLaunch?.(slug)
        launches.push(slug)
        // The launched runner holds a healthy lease from here on.
        await store.claimLease(slug, `${slug}-launched`, 24 * 60 * 60_000)
        return 'scheduled'
      },
      ids,
      clock,
      opts: { janitorClock: () => clock().getTime() },
    })
  const invoke = async (tickOpts: TickOpts = {}): Promise<TickReport> => {
    await store.ensureRepo(REPO)
    visits.push([])
    deadlineAt = clock().getTime() + WINDOW
    const invoked = dispatcher()
    const report = await invoked.tick({ acceptNewWork: true, deadlineAt, ...tickOpts })
    janitor = invoked.janitorPassSummary()
    pass++
    // The next invocation starts a while later.
    clock.advance(60_000)
    return report
  }
  /** A hosted invocation the work deadline abandons while `slug`'s janitor
   * forge call is in flight: the pass is not awaited, and bounded teardown
   * records the live positions through its teardown scope. */
  const invokeAbandoned = async (slug: string): Promise<void> => {
    await store.ensureRepo(REPO)
    visits.push([])
    let release!: () => void
    const reached = new Promise<void>((resolve) => {
      held = { slug, reached: resolve, gate: new Promise((open) => (release = open)) }
    })
    const work = new AbortController()
    const abandoned = dispatcher()
    deadlineAt = clock().getTime() + WINDOW
    const ticking = abandoned
      .tick({
        acceptNewWork: true,
        deadlineAt,
        workSignal: work.signal,
        teardownWrite: (write) => write(),
        passStateInTeardown: true,
      })
      .catch(() => undefined)
    await reached
    clock.advance(deadlineAt - clock().getTime() + 1)
    work.abort()
    await abandoned.persistPassState()
    // Let the abandoned call return so it never races the next invocation.
    release()
    await ticking
    pass++
    clock.advance(60_000)
  }
  const append = <T extends EventType>(slug: string, type: T, payload: EventPayload<T>) =>
    store.append(slug, { actor: DISPATCHER, type, payload } as EventWrite)
  const repoEvents = async (type: string) =>
    (await store.getRepoEvents(REPO)).filter((event) => event.type === type)
  return {
    clock,
    store,
    tickets,
    forge,
    slow,
    visits,
    launches,
    invoke,
    invokeAbandoned,
    /** The last invocation's janitor breakdown (#1481). */
    janitor: () => janitor,
    append,
    repoEvents,
    /** Run past the current invocation's work deadline. */
    pastDeadline: () => clock.advance(deadlineAt - clock().getTime() + 1),
    onLaunch: (hook: (slug: string) => void) => {
      onLaunch = hook
    },
  }
}

type Harness = ReturnType<typeof harness>

/** A running leaf mid-plan with a local workspace. `lease` keeps its runner
 * healthy; without one the lease sweep must relaunch it. */
async function seedLeaf(h: Harness, slug: string, lease: boolean): Promise<void> {
  const ref = { source: 'fake', id: `T-${slug}`, title: slug }
  h.tickets.add(ticket(ref.id, 'In Progress'))
  await h.store.createBuild({ slug, repo: REPO, ticket: ref, branch: `ab/${slug}` })
  await h.append(slug, 'build.created', { ticket: ref, repo: REPO, baseBranch: 'main' })
  await h.append(slug, 'workspace.provisioned', {
    provider: 'fake',
    ref: `/ws/ab/${slug}`,
    branch: `ab/${slug}`,
    base: { source: 'remote', sha: BASE },
  })
  await h.append(slug, 'spec.imported', { artifact: { kind: 'spec', rev: 0 }, ticket: ref })
  await h.append(slug, 'target.moved', { branch: 'main', sha: BASE })
  await h.append(slug, 'slot.admitted', {})
  await h.store.append(slug, {
    actor: KERNEL,
    type: 'runner.attached',
    payload: { instance: `${slug}-runner`, host: 'local' },
  })
  await h.store.append(slug, { actor: KERNEL, type: 'plan.started', payload: { round: 1 } })
  if (lease) await h.store.claimLease(slug, `${slug}-runner`, 24 * 60 * 60_000)
}

const BUSY = Array.from({ length: 12 }, (_, i) => `busy-${String(i).padStart(2, '0')}`)

/** Twelve leaves whose janitor visits each outlast a sixth of the window,
 * and a parked leaf with no live runner. */
async function seedSaturated(h: Harness): Promise<void> {
  for (const slug of BUSY) {
    await seedLeaf(h, slug, true)
    h.slow.add(slug)
  }
  await seedLeaf(h, 'parked', false)
}

/** An opened integration node whose failed verification cycle has no
 * `integration.verification-failed` receipt yet. */
async function seedFailedNode(h: Harness, slug: string): Promise<void> {
  const ref = { source: 'fake', id: `T-${slug}`, title: slug }
  h.tickets.add({ ...ticket(ref.id, 'In Progress'), kind: 'node' })
  await h.store.createBuild({ slug, repo: REPO, ticket: ref, branch: `ab-node/${slug}` })
  await h.append(slug, 'build.created', {
    ticket: ref,
    repo: REPO,
    baseBranch: 'main',
    kind: 'node',
  })
  await h.append(slug, 'node.opened', { sha: BASE })
  const head = 'c'.repeat(40)
  await h.append(slug, 'node.compared', { headSha: head, parentSha: BASE, ahead: 1 })
  await h.append(slug, 'integration.prepared', {
    id: 'first',
    head,
    parent: BASE,
    config: '{"verify":{"steps":["unit"]}}',
  })
  await h.store.append(slug, {
    actor: KERNEL,
    type: 'verify.completed',
    payload: {
      step: 'unit',
      attempt: 1,
      outcome: 'fail',
      restackId: 'first',
      headSha: head,
      baseSha: BASE,
    },
  })
}

const stage = (report: TickReport, name: string) =>
  report.stages?.find((record) => record.stage === name)

async function claimed(h: Harness, id: string): Promise<boolean> {
  return (await h.store.listBuilds()).some((record) => record.ticket?.id === id)
}

describe('every stage of a bounded pass gets a share of the window', () => {
  test('the sweep and intake run in every pass while the janitor alone would fill it', async () => {
    const h = harness()
    await seedSaturated(h)
    h.tickets.add(ticket('READY-1'))

    const first = await h.invoke()
    // Within the pass the ticket became claimable in, and the parked leaf
    // relaunched by the sweep.
    expect(await claimed(h, 'READY-1')).toBe(true)
    expect(h.launches).toContain('parked')
    const janitor = stage(first, 'janitor')!
    expect(janitor.stopped).toBe('share')
    expect(janitor.items).toBeLessThan(janitor.total!)
    expect(stage(first, 'sweep')).toBeDefined()
    expect(stage(first, 'intake')).toBeDefined()

    // A ticket that becomes ready later is claimed in the next pass.
    h.tickets.add(ticket('READY-2'))
    const second = await h.invoke()
    expect(await claimed(h, 'READY-2')).toBe(true)
    expect(stage(second, 'janitor')!.stopped).toBe('share')
    expect(stage(second, 'intake')).toBeDefined()
  })

  test('a janitor cut short continues next pass, so every build is visited within ⌈12/2⌉ passes', async () => {
    const h = harness()
    await seedSaturated(h)
    // The floor leaves the earlier stages 130 s of the 250 s window (#1460):
    // each pass starts at least ⌈65 s / 40 s⌉ = 2 slow visits.
    const BOUND = Math.ceil(BUSY.length / 2)
    for (let i = 0; i < BOUND; i++) await h.invoke()
    expect(new Set(h.visits.slice(0, BOUND).flat())).toEqual(new Set(BUSY))
    // Visits continue where the last pass stopped, never restarting.
    expect(h.visits[1]![0]).not.toBe(h.visits[0]![0])

    // Once the janitor reaches every build in one pass, nothing stays
    // pending (#1493); a pass that changes nothing then writes no state.
    h.slow.clear()
    await h.invoke()
    const states = await h.repoEvents('dispatcher.pass-state')
    expect((states.at(-1)!.payload as PassState).pending).toEqual([])
    await h.invoke()
    expect(await h.repoEvents('dispatcher.pass-state')).toHaveLength(states.length)
  })

  test('a visit the work deadline abandons in flight is not retried first next pass', async () => {
    const h = harness()
    await seedSaturated(h)
    // A full first pass starts at the first key. The visit in flight stays
    // owed as a retry (#1493), served after every build the pass never
    // reached.
    await h.invokeAbandoned('busy-00')
    const states = await h.repoEvents('dispatcher.pass-state')
    const recorded = states.at(-1)!.payload as PassState
    expect(recorded.retry).toEqual(['busy-00'])
    expect(recorded.pending).not.toContain('busy-00')
    await h.invoke()
    expect(h.visits[1]![0]).toBe('busy-01')
    expect(h.visits[1]).not.toContain('busy-00')
  })

  test('a start request whose lookup outlasts the admission share is still claimed', async () => {
    const h = harness()
    await seedSaturated(h)
    h.tickets.add(ticket('START-1'))
    await h.store.ensureRepo(REPO)
    await h.store.appendRepo(REPO, {
      actor: humanActor('operator'),
      type: 'ticket.start-requested',
      payload: { ticket: { source: 'fake', id: 'START-1' }, priority: 'manual' },
    })
    // The request's own ticket lookup takes longer than admission's share.
    const get = h.tickets.get.bind(h.tickets)
    h.tickets.get = async (id: string) => {
      if (id === 'START-1') h.clock.advance(30_000)
      return get(id)
    }

    // Intake is off: only the start pass can claim it, within one pass.
    await h.invoke({ acceptNewWork: false })
    expect(await claimed(h, 'START-1')).toBe(true)
    expect(await h.repoEvents('ticket.start-settled')).toHaveLength(1)
  })

  test('slow integration receipt recovery is bounded by the janitor share', async () => {
    const h = harness()
    const NODES = Array.from({ length: 10 }, (_, i) => `node-${i}`)
    for (const slug of NODES) await seedFailedNode(h, slug)
    // Recording a receipt takes as long as a slow janitor visit.
    const append = h.store.appendIfCurrent.bind(h.store)
    h.store.appendIfCurrent = (async (...args: Parameters<typeof append>) => {
      if (args[2].type === 'integration.verification-failed') h.clock.advance(SLOW)
      return append(...args)
    }) as typeof append
    h.tickets.add(ticket('READY-1'))

    const first = await h.invoke()
    expect(await claimed(h, 'READY-1')).toBe(true)
    expect(stage(first, 'sweep')).toBeDefined()
    expect(stage(first, 'janitor')!.stopped).toBe('share')
    // Each pass records at least ⌈65 s / 40 s⌉ = 2 receipts: the janitor's
    // share of the 130 s before the floor (#1460).
    const BOUND = Math.ceil(NODES.length / 2)
    for (let i = 1; i < BOUND; i++) await h.invoke()
    for (const slug of NODES)
      expect((await h.store.getEvents(slug)).map((event) => event.type)).toContain(
        'integration.verification-failed',
      )
  })

  test('slow hand-back settlement is bounded by the recovery share', async () => {
    const h = harness()
    await h.store.ensureRepo(REPO)
    const GONE = Array.from({ length: 10 }, (_, i) => `gone-${i}`)
    for (const build of GONE)
      await h.store.appendRepo(REPO, {
        actor: DISPATCHER,
        type: 'ticket.handed-back',
        payload: {
          ticket: { source: 'fake', id: `T-${build}` },
          build,
          cause: 'abort',
          state: 'Ready',
          role: 'ready',
        },
      })
    const appendRepo = h.store.appendRepo.bind(h.store)
    h.store.appendRepo = (async (...args: Parameters<typeof appendRepo>) => {
      if (args[1].type === 'ticket.handback-settled') h.clock.advance(SLOW)
      return appendRepo(...args)
    }) as typeof appendRepo
    h.tickets.add(ticket('READY-1'))

    const first = await h.invoke()
    expect(await claimed(h, 'READY-1')).toBe(true)
    const recovery = stage(first, 'recovery')!
    expect(recovery.parts?.find((part) => part.part === 'handbacks')?.stopped).toBe('share')
    // Each pass settles at least one hand-back: the recovery share of the
    // 130 s before the floor is 32.5 s (#1460).
    const BOUND = GONE.length
    for (let i = 1; i < BOUND; i++) await h.invoke()
    expect((await h.repoEvents('ticket.handback-settled')).map((e) => e.payload)).toEqual(
      expect.arrayContaining(GONE.map((build) => ({ build }))),
    )
  })

  test('settlement reaches every open execution behind a persistent slow first observation (#1510)', async () => {
    let ends = false
    const observed: string[] = []
    const h = harness({
      workspaces: (base) =>
        Object.assign(Object.create(base) as WorkspaceProvider, {
          buildExecution: {
            observe: async ({ commandId }: { commandId: string }) => {
              const slug = commandId.slice('cmd-'.length)
              observed.push(slug)
              // Past settlement's share of the time before the floor.
              if (slug === 'exec-a') h.clock.advance(SLOW)
              return slug === 'exec-c' && ends
                ? { state: 'ended' as const, exitCode: 0 }
                : { state: 'running' as const }
            },
          },
        }),
    })
    for (const slug of ['exec-a', 'exec-b', 'exec-c']) {
      await seedLeaf(h, slug, true)
      await h.append(slug, 'execution.started', {
        provider: 'fake',
        workspaceRef: `/ws/ab/${slug}`,
        instance: `${slug}-runner`,
        commandId: `cmd-${slug}`,
      })
    }
    const owed = async () =>
      ((await h.repoEvents('dispatcher.pass-state')).at(-1)?.payload as PassState | undefined)?.owed
    const first = await h.invoke({ acceptNewWork: false })
    const executions = stage(first, 'settlement')!.parts!.find((p) => p.part === 'executions')!
    expect(executions).toMatchObject({ items: 1, total: 3, stopped: 'share' })
    expect(await owed()).toEqual({ executions: ['exec-b', 'exec-c'] })
    // An unbounded pass reaches every execution and keeps what is owed.
    await h.invoke({ acceptNewWork: false, deadlineAt: undefined })
    expect(await owed()).toEqual({ executions: ['exec-b', 'exec-c'] })
    // The owed executions come first: the slow one no longer starves them.
    ends = true
    observed.length = 0
    await h.invoke({ acceptNewWork: false })
    expect(observed.slice(0, 2)).toEqual(['exec-b', 'exec-c'])
    const types = (slug: string) =>
      h.store.getEvents(slug).then((events) => events.map((event) => event.type))
    expect(await types('exec-c')).toContain('execution.ended')
    expect(await types('exec-a')).not.toContain('execution.ended')
    // A pass that reached every execution owes none.
    expect((await owed())?.executions).toBeUndefined()
  })

  test('the lease sweep reaches every holder-less build behind a persistent slow first visit (#1510)', async () => {
    const h = harness()
    const blocked = async (slug: string) => {
      await seedLeaf(h, slug, false)
      await h.store.append(slug, {
        actor: KERNEL,
        type: 'escalation.raised',
        payload: { id: `esc_${slug}`, phase: 'plan', source: 'agent', question: 'which way?' },
      })
    }
    for (const slug of ['sweep-a', 'sweep-b', 'sweep-c']) await blocked(slug)
    // Its runner ended and its answered escalation released its slot: only
    // the sweep admits it to resume, since it is no continuation.
    await blocked('sweep-d')
    await h.append('sweep-d', 'execution.started', {
      provider: 'fake',
      workspaceRef: '/ws/ab/sweep-d',
      instance: 'sweep-d-runner',
    })
    await h.append('sweep-d', 'execution.ended', {
      instance: 'sweep-d-runner',
      workspaceRef: '/ws/ab/sweep-d',
      outcome: 'completed',
      exitCode: 0,
    })
    await h.store.append('sweep-d', {
      actor: humanActor('operator'),
      type: 'escalation.answered',
      payload: { id: 'esc_sweep-d', answer: 'this way', resolution: 'guidance' },
    })
    // Reading sweep-a's facts in the sweep outlasts the sweep's share of the
    // 130 s before the floor.
    let slow = true
    const sweeping = () => {
      const caller = currentStoreCaller()
      return caller?.kind === 'dispatcher' && caller.stage === 'sweep'
    }
    const read = h.store.getReducerValue.bind(h.store)
    h.store.getReducerValue = async (...args: Parameters<typeof read>) => {
      const [scope, request] = args
      if (
        scope.kind === 'build' &&
        scope.slug === 'sweep-a' &&
        request.reducer === 'buildReadFacts' &&
        sweeping() &&
        slow
      )
        h.clock.advance(2 * SLOW)
      return read(...args)
    }
    const invoke = () => withDispatcherRun('fairness', () => h.invoke({ acceptNewWork: false }))
    const owed = async () =>
      ((await h.repoEvents('dispatcher.pass-state')).at(-1)!.payload as PassState).owed
    const settled = async () => h.launches.includes('sweep-d')
    const first = await invoke()
    const sweep = stage(first, 'sweep')!.parts!.find((part) => part.part === 'sweep')!
    expect(sweep).toMatchObject({ items: 1, total: 4, stopped: 'share' })
    expect(await owed()).toEqual({ sweep: ['sweep-b', 'sweep-c', 'sweep-d'] })
    expect(await settled()).toBe(false)
    // Unreached candidates are served next pass. The parked sweep-a was
    // reached already and has no new wake or obligation, so it is not reread.
    await invoke()
    expect(await settled()).toBe(true)
    expect((await owed())?.sweep).toBeUndefined()
    // A pass that reaches every candidate owes none.
    slow = false
    await invoke()
    expect((await owed())?.sweep).toBeUndefined()
  })

  test('a final item that crosses the work deadline still names its stage and part', async () => {
    // The janitor's only visit crosses the deadline: no later gate marks it.
    const single = harness()
    await seedLeaf(single, 'only', true)
    const remote = single.forge.remoteBranchSha.bind(single.forge)
    single.forge.remoteBranchSha = async (branch) => {
      if (forgeRequestContext().build === 'only') single.pastDeadline()
      return remote(branch)
    }
    const janitor = await single.invoke({ acceptNewWork: false })
    expect(formatDeadlineStop(janitor.stages!)).toBe(
      'work deadline reached during janitor (1 of 1)',
    )

    // In a grouped stage, the part whose last item crossed it: a held leaf
    // with no runner is a continuation, launched in the first stage (#1491).
    const grouped = harness()
    await seedLeaf(grouped, 'r-only', false)
    grouped.onLaunch(() => grouped.pastDeadline())
    const deferred = await grouped.invoke({ acceptNewWork: false })
    expect(formatDeadlineStop(deferred.stages!)).toBe(
      'work deadline reached during deferred: continuations 1 of 1 (1 of 1 overall)',
    )
  })

  test('a grouped stage reports the part the work deadline stopped in flight', async () => {
    const h = harness()
    for (const slug of ['r-1', 'r-2', 'r-3']) await seedLeaf(h, slug, false)
    let launches = 0
    h.onLaunch(() => {
      if (launches++ === 0) h.pastDeadline()
    })

    // The work happens only in the first stage's continuations (#1491).
    const report = await h.invoke({ acceptNewWork: false })
    const deferred = stage(report, 'deferred')!
    expect(deferred.parts).toEqual([
      { part: 'deferred', items: 0, total: 0 },
      { part: 'continuations', items: 1, total: 3, stopped: 'deadline' },
    ])
    expect(deferred).toMatchObject({ items: 1, total: 3, stopped: 'deadline' })
    expect(formatDeadlineStop(report.stages!)).toBe(
      'work deadline reached during deferred: continuations 1 of 3 (1 of 3 overall)',
    )
    expect(stage(report, 'settlement')).toBeUndefined()
  })

  test('harvest settlement names the stopped part and serves its owed suffix next pass', async () => {
    const observed: string[] = []
    const h = harness({
      workspaces: (base) =>
        Object.assign(Object.create(base) as WorkspaceProvider, {
          harvestExecution: {
            observe: async (input: { environmentId: string }) => {
              observed.push(input.environmentId)
              h.pastDeadline()
              return { state: 'running' as const }
            },
          },
        }),
    })
    await seedLeaf(h, 'worker', true)
    await h.store.ensureRepo(REPO)
    for (const execution of ['h-1', 'h-2', 'h-3'])
      await h.store.appendRepo(REPO, {
        actor: DISPATCHER,
        type: 'harvest.execution.started',
        payload: { execution, provider: 'fake', environmentId: `env-${execution}`, commandId: 'c' },
      })

    const report = await h.invoke({ acceptNewWork: false })
    // The worker has no open execution, so execution settlement lists none
    // (#1510): only the harvest executions count.
    expect(formatDeadlineStop(report.stages!)).toBe(
      'work deadline reached during settlement: harvest 1 of 3 (1 of 3 overall)',
    )
    await h.invoke({ acceptNewWork: false })
    await h.invoke({ acceptNewWork: false })
    expect(observed).toEqual(['env-h-1', 'env-h-2', 'env-h-3'])
    const latest = (await h.repoEvents('dispatcher.pass-state')).at(-1)!.payload as PassState
    expect(latest.owed?.harvest).toEqual(['"h-1"', '"h-2"'])
    expect(latest.cursors).toEqual({})
    for (const execution of ['h-1', 'h-2', 'h-3'])
      await h.store.appendRepo(REPO, {
        actor: DISPATCHER,
        type: 'harvest.execution.released',
        payload: {
          execution,
          environmentId: `env-${execution}`,
          snapshots: { outcome: 'confirmed' },
        },
      })
    await h.invoke({ acceptNewWork: false })
    expect(
      ((await h.repoEvents('dispatcher.pass-state')).at(-1)!.payload as PassState).owed?.harvest,
    ).toBeUndefined()
  })

  test('sandbox settlement serves its owed identities behind a persistent slow first stop', async () => {
    const stopped: string[] = []
    const h = harness({
      config: { ...CONFIG, orchestrator: { ...CONFIG.orchestrator, enabled: true } },
      workspaces: (base) =>
        Object.assign(Object.create(base) as WorkspaceProvider, {
          orchestratorSandbox: {
            stop: async ({ environmentId }: { environmentId: string }) => {
              stopped.push(environmentId)
              h.pastDeadline()
              return { outcome: 'unsupported' as const }
            },
          },
        }),
    })
    await h.store.ensureRepo(REPO)
    for (const environmentId of ['env-a', 'env-b', 'env-c'])
      await h.store.appendRepo(REPO, {
        actor: humanActor('operator'),
        type: 'orchestrator.sandbox.provisioned',
        payload: { operator: 'operator', environmentId, provider: 'fake', workspacePath: '/ws' },
      })
    h.clock.advance(31 * 60_000)
    for (let i = 0; i < 3; i++) await h.invoke({ acceptNewWork: false })
    expect(stopped).toEqual(['env-a', 'env-b', 'env-c'])
  })

  test('no listing scans the fleet for mixed-version deferral before intake claims', async () => {
    const h = harness()
    // Settled builds a newer writer left decisive facts on: reading one costs
    // 10 s, and a fleet scan of all 30 would outlast the window.
    const SETTLED = Array.from({ length: 30 }, (_, i) => `settled-${String(i).padStart(2, '0')}`)
    for (const slug of SETTLED) {
      const ref = { source: 'fake', id: `T-${slug}` }
      await h.store.createBuild({ slug, repo: REPO, ticket: ref, branch: `ab/${slug}` })
      await h.append(slug, 'build.created', { ticket: ref, repo: REPO, baseBranch: 'main' })
      await h.append(slug, 'build.completed', { outcome: 'merged' })
      seedNewerMemoryFact(h.store, newerFact(3, 'decisive', slug))
    }
    // Live leaves carrying decisive facts: this runtime must not act on them.
    const MIXED = ['mixed-1', 'mixed-2', 'mixed-3']
    for (const slug of MIXED) {
      await seedLeaf(h, slug, false)
      seedNewerMemoryFact(
        h.store,
        newerFact((await h.store.getEvents(slug)).length + 1, 'decisive', slug),
      )
    }
    // A node carrying one, and a ticket that targets it.
    const node = { source: 'fake', id: 'T-mixed-node', title: 'mixed node' }
    h.tickets.add({ ...ticket(node.id, 'In Progress'), kind: 'node' })
    await h.store.createBuild({ slug: 'mixed-node', repo: REPO, ticket: node, branch: 'ab-node/x' })
    await h.append('mixed-node', 'build.created', {
      ticket: node,
      repo: REPO,
      baseBranch: 'main',
      kind: 'node',
    })
    await h.append('mixed-node', 'node.opened', { sha: BASE })
    seedNewerMemoryFact(h.store, newerFact(3, 'decisive', 'mixed-node'))
    await seedLeaf(h, 'parked', false)
    h.tickets.add(ticket('READY-1'))
    h.tickets.add({ ...ticket('READY-CHILD'), target: node.id })
    const before = new Map<string, number>()
    for (const slug of [...MIXED, 'mixed-node'])
      before.set(slug, (await h.store.getEvents(slug)).length)

    let settledReads = 0
    const read = h.store.getReducerValue.bind(h.store)
    h.store.getReducerValue = async (...args: Parameters<typeof read>) => {
      const [scope, request] = args
      if (
        scope.kind === 'build' &&
        request.reducer === 'buildReadFacts' &&
        SETTLED.includes(scope.slug)
      ) {
        settledReads++
        h.clock.advance(10_000)
      }
      return read(...args)
    }

    const first = await h.invoke()
    expect(await claimed(h, 'READY-1')).toBe(true)
    expect(h.launches).toContain('parked')
    expect(stage(first, 'sweep')).toBeDefined()
    expect(stage(first, 'intake')).toBeDefined()
    // The targeted ticket waits on its deferred node, and nothing is
    // created under it.
    expect(first.dependencyDiagnostics).toContainEqual(
      expect.stringMatching(/^ticket READY-CHILD: target node T-mixed-node is deferred: /),
    )
    expect(await claimed(h, 'READY-CHILD')).toBe(false)

    // Within two passes every live decisive build records its deferral once
    // per boundary, and receives no other write; none is ever launched.
    await h.invoke()
    expect(settledReads).toBe(0)
    for (const slug of [...MIXED, 'mixed-node']) {
      const added = (await h.store.getEvents(slug)).slice(before.get(slug)!)
      expect(added.map((event) => event.type)).toEqual(['build.compatibility-deferred'])
    }
    expect(h.launches.filter((slug) => MIXED.includes(slug))).toEqual([])
  })

  test('an unbounded pass keeps its order, its receipt pre-loop and writes no positions', async () => {
    const h = harness()
    await seedSaturated(h)
    for (const slug of ['node-a', 'node-b']) await seedFailedNode(h, slug)
    /** Busy builds visited when each receipt was recorded. */
    const visitedAtReceipt: number[] = []
    const append = h.store.appendIfCurrent.bind(h.store)
    h.store.appendIfCurrent = (async (...args: Parameters<typeof append>) => {
      if (args[2].type === 'integration.verification-failed')
        visitedAtReceipt.push(h.visits.at(-1)!.length)
      return append(...args)
    }) as typeof append
    const listed = (await h.store.listBuilds())
      .map((record) => record.slug)
      .filter((slug) => h.slow.has(slug))

    const report = await h.invoke({ deadlineAt: undefined })
    expect(report.stages).toBeUndefined()
    // Every busy build, in listing order, after every receipt.
    expect(h.visits[0]).toEqual(listed)
    expect(visitedAtReceipt).toEqual([0, 0])
    // An unbounded pass saves no loop position.
    for (const state of await h.repoEvents('dispatcher.pass-state'))
      expect((state.payload as PassState).cursors).toEqual({})
  })

  test('an unbounded pass charges its receipt pre-loop to each node’s one visit sample (#1481)', async () => {
    const h = harness()
    await seedSaturated(h)
    for (const slug of ['node-a', 'node-b']) await seedFailedNode(h, slug)
    const visitedAtReceipt: number[] = []
    const append = h.store.appendIfCurrent.bind(h.store)
    h.store.appendIfCurrent = (async (...args: Parameters<typeof append>) => {
      if (args[2].type === 'integration.verification-failed') {
        visitedAtReceipt.push(h.visits.at(-1)!.length)
        h.clock.advance(5_000)
      }
      return append(...args)
    }) as typeof append

    await h.invoke({ deadlineAt: undefined })
    expect(visitedAtReceipt).toEqual([0, 0])
    const receipts = h.janitor()!.operations.find((entry) => entry.op === 'receipt recovery')!
    expect(receipts.ms).toBeGreaterThanOrEqual(10_000)
    expect(receipts).toMatchObject({ visits: 2, changed: 2 })
    expect(receipts.calls.store).toBeGreaterThanOrEqual(4)
    // Each node counts once though recovery and its visit are two segments.
    expect(h.janitor()!.visits).toBe(BUSY.length + 3)
    const samples = (await readJanitorVisitSamples(h.store, REPO, 'node-a'))!
    expect(samples).toHaveLength(1)
    const ops = new Map(samples[0]!.operations.map((entry) => [entry.op, entry]))
    expect(ops.get('receipt recovery')).toMatchObject({ changed: true })
    expect(ops.get('receipt recovery')!.ms).toBeGreaterThanOrEqual(5_000)
    expect(ops.has('build read')).toBe(true)
  })

  test('a receipt another writer recorded first is a call, not a change (#1481)', async () => {
    const h = harness()
    await seedFailedNode(h, 'node-a')
    const append = h.store.appendIfCurrent.bind(h.store)
    let raced = false
    h.store.appendIfCurrent = (async (...args: Parameters<typeof append>) => {
      if (args[2].type === 'integration.verification-failed' && !raced) {
        raced = true
        // A concurrent writer records the same receipt; this stale call misses.
        await append(args[0], args[1], args[2])
      }
      return append(...args)
    }) as typeof append

    await h.invoke({ deadlineAt: undefined })
    expect(raced).toBe(true)
    const receipts = h.janitor()!.operations.find((entry) => entry.op === 'receipt recovery')!
    expect(receipts.changed).toBe(0)
    expect(receipts.calls.store).toBeGreaterThanOrEqual(3)
    const [sample] = (await readJanitorVisitSamples(h.store, REPO, 'node-a'))!
    expect(
      sample!.operations.find((entry) => entry.op === 'receipt recovery')!.changed,
    ).toBeUndefined()
  })
})
