/**
 * GitHub #1491 (from #1488): in a bounded hosted pass, recovery launched a
 * running build's next phase only with what the earlier stages left before
 * the admission and intake floor, while admission and intake still started
 * new tickets in their reserved time. A running build that holds its slot
 * and owes its next run (a continuation) is now launched ahead of every
 * waiting build's admission and every ticket claim, except urgent and manual
 * starts; what a pass cannot reach is carried to the next pass's first
 * stage. In-memory: memory store, fakes, logical workspaces, manual clock;
 * each invocation is a fresh Dispatcher with no process memory.
 */
import { describe, expect, test } from 'bun:test'
import { parseConfig } from '../config/load'
import type { EventWrite } from '../events/catalog'
import { DISPATCHER, KERNEL, humanActor } from '../events/envelope'
import type { EventPayload, EventType } from '../events/payloads'
import type { RepositoryEventPayload } from '../events/repository'
import { sequentialIds } from '../ids'
import { FakeForge } from '../ports/forge/fake'
import { forgeRequestContext } from '../ports/forge-request-context'
import { FakeTicketSource } from '../ports/tickets/fake'
import { prioritySetPayload } from '../ports/tickets/priority'
import type { Ticket } from '../ports/types'
import { FakeWorkspaceProvider } from '../ports/workspace/fake'
import { Dispatcher, type TickReport } from '../processes/dispatcher'
import type { PassState } from '../processes/pass-state'
import { MemoryBuildStore } from '../store/memory'
import { manualClock } from '../testing/fixed'

const REPO = '/repos/origin'
const BASE = 'a'.repeat(40)
/** The hosted default work window: floor at 105 s, `intakeAt` at 165 s. */
const WINDOW = 210_000
const P = 30_000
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

function ticket(id: string, state = 'Ready', extra: Partial<Ticket> = {}): Ticket {
  return {
    revision: 'fixture',
    ref: { source: 'fake', id, title: id },
    title: id,
    body: BODY,
    state,
    resolved: false,
    labels: ['autobuild'],
    ...extra,
  }
}

function harness(opts: { capacity: number }) {
  const clock = manualClock()
  const store = new MemoryBuildStore({ clock })
  const tickets = new FakeTicketSource([])
  const forge = new FakeForge({})
  forge.seedBranch('main', BASE)
  let deadlineAt = 0
  const at = (offset: number) => deadlineAt - WINDOW + offset
  /** Every action that starts work, in order, while a pass runs. */
  const actions: string[] = []
  let ticking = false
  /** Each janitor visit of these builds makes a forge call this long. */
  const slowJanitor = new Map<string, number>()
  const remote = forge.remoteBranchSha.bind(forge)
  forge.remoteBranchSha = async (branch) => {
    const build = forgeRequestContext().build
    const cost = build === undefined ? undefined : slowJanitor.get(build)
    if (cost !== undefined) clock.advance(cost)
    return remote(branch)
  }
  /** Where the pre-floor stages end: the recovery stage's first hand-back
   * settlement runs the clock to this offset into the window. */
  let preFloorEndsAt: number | undefined
  const appendRepo = store.appendRepo.bind(store)
  store.appendRepo = (async (...args: Parameters<typeof appendRepo>) => {
    if (args[1].type === 'ticket.handback-settled' && preFloorEndsAt !== undefined)
      clock.advance(Math.max(0, at(preFloorEndsAt) - clock().getTime()))
    return appendRepo(...args)
  }) as typeof appendRepo
  /** A waiting build's or node's admission; a holder's launch record
   * (`slot.admitted` with no request) is not one. */
  const noteAdmission = (slug: string, write: { type: string; payload?: unknown }) => {
    if (
      ticking &&
      write.type === 'slot.admitted' &&
      (write.payload as { request?: string } | undefined)?.request !== undefined
    )
      actions.push(`admit:${slug}`)
  }
  const append = store.append.bind(store)
  store.append = (async (...args: Parameters<typeof append>) => {
    noteAdmission(args[0], args[1])
    return append(...args)
  }) as typeof append
  const appendIfCurrent = store.appendIfCurrent.bind(store)
  store.appendIfCurrent = (async (...args: Parameters<typeof appendIfCurrent>) => {
    noteAdmission(args[0], args[2])
    return appendIfCurrent(...args)
  }) as typeof appendIfCurrent
  /** The first reduced read of these builds in a pass costs this long. */
  const readMs = new Map<string, number>()
  const charged = new Set<string>()
  /** Holds a build's nth reduced read of a pass (1-based) pending, when set. */
  let onRead: ((slug: string, nth: number) => Promise<void> | undefined) | undefined
  const reads = new Map<string, number>()
  const getReducerValue = store.getReducerValue.bind(store)
  store.getReducerValue = (async (...args: Parameters<typeof getReducerValue>) => {
    const [scope, { reducer }] = args
    if (scope.kind === 'build' && reducer === 'buildReadFacts') {
      const nth = (reads.get(scope.slug) ?? 0) + 1
      reads.set(scope.slug, nth)
      if (!charged.has(scope.slug)) {
        charged.add(scope.slug)
        clock.advance(readMs.get(scope.slug) ?? 0)
      }
      await onRead?.(scope.slug, nth)
    }
    return getReducerValue(...args)
  }) as typeof getReducerValue
  /** Intake's ready listing returns past the work deadline: claims are never
   * evaluated, so a parked admission the sweep deferred is carried (#1435). */
  let intakeOverruns = false
  const listReady = tickets.listReady.bind(tickets)
  tickets.listReady = async (...args: Parameters<typeof listReady>) => {
    if (intakeOverruns) clock.advance(Math.max(0, deadlineAt - clock().getTime() + 1))
    return listReady(...args)
  }
  /** Each `tickets.get` of a ticket costs its lookup. */
  const lookupMs = new Map<string, number>()
  const get = tickets.get.bind(tickets)
  tickets.get = async (id) => {
    clock.advance(lookupMs.get(id) ?? 0)
    return get(id)
  }
  const claim = tickets.claim.bind(tickets)
  tickets.claim = async (...args: Parameters<typeof claim>) => {
    actions.push(`claim:${args[0]}`)
    return claim(...args)
  }
  /** One-shot cost of the next runner launch of a build. */
  const launchMs = new Map<string, number>()
  let onLaunch: ((slug: string) => void) | undefined
  const workspaces = new FakeWorkspaceProvider({
    root: '/ws',
    mode: 'logical',
    base: { source: 'remote', sha: BASE },
  })
  const config = parseConfig(`
capacity = ${opts.capacity}

[tickets]
source = "file"
readyState = "Ready"
`)
  const ids = sequentialIds()
  const dispatcher = () =>
    new Dispatcher({
      store,
      tickets,
      workspaces,
      forge,
      config,
      repo: REPO,
      exec: async () => ({ stdout: `${BASE}\trefs/heads/main\n`, stderr: '', exitCode: 0 }),
      launchRunner: async (slug) => {
        clock.advance(launchMs.get(slug) ?? 0)
        launchMs.delete(slug)
        actions.push(`launch:${slug}`)
        onLaunch?.(slug)
        await store.claimLease(slug, `${slug}-launched`, DAY)
        return 'scheduled'
      },
      ids,
      clock,
      opts: { preparationEstimateMs: P },
    })
  const begin = async () => {
    await store.ensureRepo(REPO)
    // Each pass with a pre-floor end has one hand-back to settle.
    if (preFloorEndsAt !== undefined) await handBack(`gone-${clock().getTime()}`)
    deadlineAt = clock().getTime() + WINDOW
    charged.clear()
    reads.clear()
    actions.push('pass')
    ticking = true
  }
  const end = () => {
    ticking = false
    clock.advance(60_000)
  }
  const invoke = async (tick: { bounded?: boolean } = {}): Promise<TickReport> => {
    await begin()
    try {
      return await dispatcher().tick({
        acceptNewWork: true,
        ...(tick.bounded === false ? {} : { deadlineAt }),
      })
    } finally {
      end()
    }
  }
  /** A pass the work deadline abandons inside `slug`'s launch, or with its
   * first reduced read (its classification) pending: the tick is never
   * awaited, and bounded teardown persists what the pass carried. */
  /** Abandon a pass while `slug` is held: in its runner start (`launch`), its
   * classification read (`read`), or its serve's read before the start
   * (`serve`). */
  const invokeAbandoned = async (slug: string, at: 'launch' | 'read' | 'serve' = 'launch') => {
    await begin()
    const work = new AbortController()
    let reached!: () => void
    const inLaunch = new Promise<void>((resolve) => (reached = resolve))
    let release!: () => void
    const gate = new Promise<void>((resolve) => (release = resolve))
    const abandoned = dispatcher()
    const previous = onLaunch
    if (at === 'launch')
      onLaunch = (launched) => {
        if (launched !== slug) return
        reached()
        return gate as never
      }
    else
      onRead = (read, nth) => {
        if (read !== slug || nth !== (at === 'read' ? 1 : 2)) return undefined
        reached()
        // The work signal cancels a serve's read, as the budgeted transport
        // does, so the abandoned pass never finishes that launch.
        return at === 'read'
          ? gate
          : gate.then(() => {
              throw new Error('the work deadline cancelled the read')
            })
      }
    const ticking = abandoned
      .tick({
        acceptNewWork: true,
        deadlineAt,
        workSignal: work.signal,
        teardownWrite: (write) => write(),
        passStateInTeardown: true,
      })
      .catch(() => undefined)
    await inLaunch
    onLaunch = previous
    onRead = undefined
    clock.advance(deadlineAt - clock().getTime() + 1)
    work.abort()
    const writes = (await hints()).length
    await abandoned.persistPassState()
    await abandoned.persistPassState()
    const written = (await hints()).length - writes
    const summary = abandoned.passReport()
    release()
    await ticking
    end()
    return { written, summary }
  }
  const handBack = async (build: string) => {
    await store.appendRepo(REPO, {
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
  }
  const hints = async () =>
    (await store.getRepoEvents(REPO)).filter((event) => event.type === 'dispatcher.pass-state')
  const hint = async () => (await hints()).at(-1)?.payload as PassState | undefined
  const requestStart = async (id: string, priority: 'manual' | 'urgent' | 'normal') => {
    await store.ensureRepo(REPO)
    await store.appendRepo(REPO, {
      actor: humanActor('operator'),
      type: 'ticket.start-requested',
      payload: { ticket: { source: 'fake', id }, priority },
    })
  }
  const write = <T extends EventType>(slug: string, type: T, payload: EventPayload<T>) =>
    append(slug, { actor: DISPATCHER, type, payload } as EventWrite)
  /** The actions of pass `n` (from 1). */
  const pass = (n: number) => {
    const starts = actions.flatMap((action, index) => (action === 'pass' ? [index] : []))
    return actions.slice(starts[n - 1]! + 1, starts[n] ?? actions.length)
  }
  return {
    clock,
    store,
    tickets,
    forge,
    actions,
    readMs,
    lookupMs,
    launchMs,
    slowJanitor,
    invoke,
    invokeAbandoned,
    hint,
    hints,
    requestStart,
    write,
    pass,
    preFloorEndsAt: (offset: number | undefined) => {
      preFloorEndsAt = offset
    },
    intakeOverruns: (on: boolean) => {
      intakeOverruns = on
    },
  }
}

type Harness = ReturnType<typeof harness>

/** A running leaf mid-plan holding its slot. With `lease` its runner is
 * healthy; otherwise its last execution ended and it owes its next run. */
async function seedLeaf(h: Harness, slug: string, lease = false): Promise<void> {
  const ref = { source: 'fake', id: `T-${slug}`, title: slug }
  h.tickets.add(ticket(ref.id, 'In Progress'))
  await h.store.createBuild({ slug, repo: REPO, ticket: ref, branch: `ab/${slug}` })
  await h.write(slug, 'build.created', { ticket: ref, repo: REPO, baseBranch: 'main' })
  await h.write(slug, 'workspace.provisioned', {
    provider: 'fake',
    ref: `/ws/ab/${slug}`,
    branch: `ab/${slug}`,
    base: { source: 'remote', sha: BASE },
  })
  await h.write(slug, 'spec.imported', { artifact: { kind: 'spec', rev: 0 }, ticket: ref })
  await h.write(slug, 'target.moved', { branch: 'main', sha: BASE })
  await h.write(slug, 'slot.admitted', {})
  await h.store.append(slug, {
    actor: KERNEL,
    type: 'runner.attached',
    payload: { instance: `${slug}-runner`, host: 'local' },
  })
  await h.store.append(slug, { actor: KERNEL, type: 'plan.started', payload: { round: 1 } })
  if (lease) await h.store.claimLease(slug, `${slug}-runner`, DAY)
  else await endExecution(h, slug, `${slug}-runner`)
}

/** The runner's execution ran and ended: its phase completed. */
async function endExecution(h: Harness, slug: string, instance: string): Promise<void> {
  await h.write(slug, 'execution.started', {
    provider: 'fake',
    workspaceRef: `/ws/ab/${slug}`,
    instance,
  })
  await h.write(slug, 'execution.ended', {
    instance,
    workspaceRef: `/ws/ab/${slug}`,
    outcome: 'completed',
    exitCode: 0,
  })
}

/** A leaf whose answered escalation released its slot: it waits to resume. */
async function waiter(h: Harness, slug: string, level: 'urgent' | 'normal'): Promise<void> {
  await seedLeaf(h, slug)
  await h.store.append(slug, {
    actor: KERNEL,
    type: 'escalation.raised',
    payload: { id: `esc_${slug}`, phase: 'plan', source: 'agent', question: 'which way?' },
  })
  await h.store.append(slug, {
    actor: humanActor('operator'),
    type: 'escalation.answered',
    payload: { id: `esc_${slug}`, answer: 'this way', resolution: 'guidance' },
  })
  if (level === 'urgent')
    await h.store.append(slug, {
      actor: humanActor('operator'),
      type: 'build.priority-set',
      payload: prioritySetPayload('urgent'),
    })
}

/** A node admitted to reconcile a restack conflict, with no runner and no
 * workspace (#1471). */
async function heldConflictNode(h: Harness, slug: string): Promise<void> {
  const ref = { source: 'fake', id: `T-${slug}`, title: slug }
  h.tickets.add(ticket(ref.id, 'In Progress', { kind: 'node' }))
  h.forge.seedBranch(`ab-node/${slug}`, BASE)
  await h.store.createBuild({ slug, repo: REPO, ticket: ref, branch: `ab-node/${slug}` })
  await h.write(slug, 'build.created', {
    ticket: ref,
    repo: REPO,
    baseBranch: 'main',
    kind: 'node',
  })
  await h.write(slug, 'node.opened', { sha: BASE })
  const restack = { id: 'rs-1', base: 'b'.repeat(40) }
  await h.store.append(slug, {
    actor: KERNEL,
    type: 'node.writer-reserved',
    payload: {
      id: restack.id,
      operation: 'restack',
      expected: BASE,
      parent: restack.base,
      oldBase: BASE,
      archive: 'archive',
      changes: [{ sha: 'c'.repeat(40) }],
      upstreamBuilds: [],
      merges: [],
    },
  })
  await h.store.append(slug, {
    actor: KERNEL,
    type: 'node.item-prepared',
    payload: { id: restack.id, index: 0, base: restack.base },
  })
  await h.store.append(slug, {
    actor: KERNEL,
    type: 'node.item-conflicted',
    payload: { id: restack.id, index: 0, base: restack.base, files: ['src/a.ts'] },
  })
  await h.write(slug, 'slot.admitted', { request: 'reconcile', need: `reconcile:${restack.id}` })
}

const place = (report: TickReport, name: string) =>
  report.places?.find((record) => record.place === name)

/** Continuations launched and carried, summed over Place 2 (`continuations`)
 * and Place 8 (`floor-continuations`). */
const continuations = (report: TickReport) => {
  const pre = place(report, 'continuations')
  const floor = place(report, 'floor-continuations')
  return {
    launched: (pre?.finished ?? 0) + (floor?.finished ?? 0),
    carried: floor?.carried ?? pre?.carried ?? 0,
  }
}

/** `first` happens before `second` in `actions`. */
function before(actions: string[], first: string, second: string): void {
  expect(actions).toContain(first)
  expect(actions).toContain(second)
  expect([first, actions.indexOf(first) < actions.indexOf(second)]).toEqual([first, true])
}

const launches = (actions: string[]) =>
  actions.filter((action) => action.startsWith('launch:')).map((action) => action.slice(7))

describe('continuations launch ahead of admissions and claims (#1491)', () => {
  test('in the first stage, after carried manual starts and before other carried preparations', async () => {
    const h = harness({ capacity: 8 })
    await seedLeaf(h, 'implementing', true)
    // Pass 1 journals a manual start in early-starts, and a normal start and a
    // ready ticket in intake, with no time left to prepare any of them.
    h.preFloorEndsAt(140_000)
    h.tickets.add(ticket('MANUAL-1'))
    h.lookupMs.set('MANUAL-1', 10_000)
    await h.requestStart('MANUAL-1', 'manual')
    h.tickets.add(ticket('NORMAL-1'))
    h.lookupMs.set('NORMAL-1', 35_000)
    await h.requestStart('NORMAL-1', 'normal')
    h.tickets.add(ticket('READY-1'))
    await h.invoke()
    expect((await h.hint())?.tickets?.map(({ ticket }) => ticket.id)).toEqual(
      expect.arrayContaining(['MANUAL-1', 'NORMAL-1', 'READY-1']),
    )

    // Between passes the implementing leaf's execution ends.
    await h.store.releaseLease('implementing', 'implementing-runner')
    await endExecution(h, 'implementing', 'implementing-runner-1')
    h.preFloorEndsAt(undefined)
    h.lookupMs.clear()
    const second = await h.invoke()
    const actions = h.pass(2)
    // `implementing` runs in Place 2 (`continuations`), ahead of floor
    // admission (`NORMAL-1`, `READY-1`); `MANUAL-1` runs in Place 7
    // (`early-starts`), ahead of `NORMAL-1` and `READY-1` (and ahead of
    // Place 8 `floor-continuations`, covered below).
    before(actions, 'launch:implementing', 'claim:NORMAL-1')
    before(actions, 'launch:implementing', 'claim:READY-1')
    before(actions, 'claim:MANUAL-1', 'claim:NORMAL-1')
    before(actions, 'claim:MANUAL-1', 'claim:READY-1')
    expect(place(second, 'continuations')?.finished).toBe(1)
  })

  test('in the first stage, before a carried parked admission', async () => {
    const h = harness({ capacity: 8 })
    await seedLeaf(h, 'implementing', true)
    await waiter(h, 'parked', 'normal')
    h.intakeOverruns(true)
    await h.invoke()
    expect((await h.hint())?.parked?.slugs).toEqual(['parked'])

    await h.store.releaseLease('implementing', 'implementing-runner')
    await endExecution(h, 'implementing', 'implementing-runner-1')
    h.intakeOverruns(false)
    await h.invoke()
    expect(h.pass(2).slice(0, 3)).toEqual(['launch:implementing', 'admit:parked', 'launch:parked'])
  })

  test('across the pass, with a node, ahead of a waiter’s admission and intake', async () => {
    const h = harness({ capacity: 10 })
    await seedLeaf(h, 'leaf-a')
    await seedLeaf(h, 'leaf-b')
    await heldConflictNode(h, 'node-c')
    await waiter(h, 'urgent-w', 'urgent')
    h.tickets.add(ticket('READY-1'))

    const report = await h.invoke()
    const actions = h.pass(1)
    for (const slug of ['leaf-a', 'leaf-b', 'node-c']) {
      before(actions, `launch:${slug}`, 'admit:urgent-w')
      before(actions, `launch:${slug}`, 'claim:READY-1')
    }
    expect(place(report, 'continuations')?.finished).toBe(3)
  })

  test('reached only in the floor, after a manual start and before intake', async () => {
    const h = harness({ capacity: 10 })
    // The first classification read runs past the floor.
    await seedLeaf(h, 'a-slow')
    h.readMs.set('a-slow', 110_000)
    await seedLeaf(h, 'leaf-a')
    await seedLeaf(h, 'leaf-b')
    h.tickets.add(ticket('MANUAL-1'))
    await h.requestStart('MANUAL-1', 'manual')
    h.tickets.add(ticket('READY-1'))

    const report = await h.invoke()
    const actions = h.pass(1)
    for (const slug of ['a-slow', 'leaf-a', 'leaf-b']) {
      before(actions, 'claim:MANUAL-1', `launch:${slug}`)
      before(actions, `launch:${slug}`, 'claim:READY-1')
    }
    expect(place(report, 'floor-continuations')?.finished).toBe(3)
  })
})

describe('slow earlier stages delay a continuation by at most one pass (#1491)', () => {
  test('deferred, settlement and janitor fill the time before the floor; six continuations still launch first', async () => {
    const h = harness({ capacity: 20 })
    for (let i = 0; i < 6; i++) await seedLeaf(h, `cont-${i}`)
    // A janitor visit of each busy build outlasts the stage's share.
    for (let i = 0; i < 4; i++) {
      await seedLeaf(h, `busy-${i}`, true)
      h.slowJanitor.set(`busy-${i}`, 60_000)
    }
    h.tickets.add(ticket('READY-1'))

    const report = await h.invoke()
    const actions = h.pass(1)
    expect(launches(actions).filter((slug) => slug.startsWith('cont-'))).toHaveLength(6)
    for (let i = 0; i < 6; i++) before(actions, `launch:cont-${i}`, 'claim:READY-1')
    expect(continuations(report)).toEqual({ launched: 6, carried: 0 })
    expect(place(report, 'due')?.stopped).toBe('limit')
  })

  test('launches cut by the floor are carried and launched first next pass', async () => {
    const h = harness({ capacity: 20 })
    const slugs = ['cont-0', 'cont-1', 'cont-2', 'cont-3', 'cont-4']
    for (const slug of slugs) {
      await seedLeaf(h, slug)
      h.launchMs.set(slug, 60_000)
    }
    h.tickets.add(ticket('READY-1'))

    const first = await h.invoke()
    // Two 60 s launches start before the floor at 105 s, and one in the
    // floor before `intakeAt` at 165 s.
    expect(launches(h.pass(1))).toEqual(slugs.slice(0, 3))
    expect((await h.hint())?.placePending?.continuations).toEqual(
      slugs.slice(3).map((slug) => ({ slug, step: 'launch' })),
    )
    expect(continuations(first)).toEqual({ launched: 3, carried: 2 })
    expect(first.deferredDiagnostics).toContain(
      'build cont-3: launch deferred by the invocation budget; the next invocation runs it first — its next run did not fit this pass',
    )
    // Continuations are counted on their place records, not as recovery deferrals.
    expect(first.recoveryDeferred).toBe(0)

    const second = await h.invoke()
    expect(h.pass(2).slice(0, 2)).toEqual(['launch:cont-3', 'launch:cont-4'])
    expect(place(second, 'continuations')?.finished).toBe(2)
    expect((await h.hint())?.placePending?.continuations).toBeUndefined()
  })

  test('classification cut by the floor carries the unreached; the next pass serves only due ones', async () => {
    const h = harness({ capacity: 20 })
    // Each classification read costs 60 s: two fit before the floor and
    // one more before `intakeAt`.
    for (const slug of ['a-due', 'b-due', 'c-due']) {
      await seedLeaf(h, slug)
      h.readMs.set(slug, 60_000)
    }
    // Unreached as well, but no continuation: a waiter.
    await waiter(h, 'd-waiter', 'normal')
    h.tickets.add(ticket('READY-1'))

    const first = await h.invoke()
    expect(launches(h.pass(1))).toEqual([])
    const carried = (await h.hint())?.placePending?.continuations?.map(({ slug }) => slug)
    // Classified and due first, then the unreached in classification order.
    expect(carried).toEqual(['a-due', 'b-due', 'c-due', 'd-waiter'])
    expect(continuations(first).carried).toBe(4)

    h.readMs.clear()
    await h.invoke()
    const second = h.pass(2)
    expect(second.slice(0, 3)).toEqual(['launch:a-due', 'launch:b-due', 'launch:c-due'])
    // The waiter was retired, then admitted in its ordinary turn, after them.
    before(second, 'launch:c-due', 'admit:d-waiter')
  })

  test('candidates past the hint bound are still reached in the next pass’s first stage', async () => {
    const h = harness({ capacity: 100 })
    const slugs = Array.from({ length: 70 }, (_, i) => `cont-${String(i).padStart(2, '0')}`)
    for (const slug of slugs) await seedLeaf(h, slug)
    // The first read runs past `intakeAt`: nothing else is classified.
    h.readMs.set(slugs[0]!, 170_000)

    await h.invoke()
    expect((await h.hint())?.placePending?.continuations).toHaveLength(64)
    h.readMs.clear()
    h.tickets.add(ticket('READY-1'))
    const second = await h.invoke()
    const actions = h.pass(2)
    expect(launches(actions).filter((slug) => slug.startsWith('cont-'))).toHaveLength(70)
    for (const slug of slugs.slice(64)) before(actions, `launch:${slug}`, 'claim:READY-1')
    expect(place(second, 'continuations')?.finished).toBe(70)
  })

  test('an abandoned pass carries its unreached continuations once, in teardown', async () => {
    const h = harness({ capacity: 20 })
    for (const slug of ['cont-0', 'cont-1', 'cont-2']) await seedLeaf(h, slug)

    const { written, summary } = await h.invokeAbandoned('cont-0')
    expect(written).toBe(1)
    expect((await h.hint())?.placePending?.continuations).toEqual([
      { slug: 'cont-1', step: 'launch' },
      { slug: 'cont-2', step: 'launch' },
    ])
    expect(summary && continuations(summary).carried).toBe(2)

    await h.invoke()
    expect(h.pass(2).slice(0, 2)).toEqual(['launch:cont-1', 'launch:cont-2'])
  })

  test('an abandoned pass carries the continuation whose classification read is pending, and those after it', async () => {
    const h = harness({ capacity: 20 })
    for (const slug of ['cont-0', 'cont-1']) await seedLeaf(h, slug)

    const { written } = await h.invokeAbandoned('cont-0', 'read')
    expect(written).toBe(1)
    expect((await h.hint())?.placePending?.continuations).toEqual([
      { slug: 'cont-0', step: 'launch' },
      { slug: 'cont-1', step: 'launch' },
    ])

    await h.invoke()
    expect(h.pass(2).slice(0, 2)).toEqual(['launch:cont-0', 'launch:cont-1'])
  })

  test('an abandoned pass carries the continuation whose serve it cut before the runner start', async () => {
    const h = harness({ capacity: 20 })
    for (const slug of ['cont-0', 'cont-1']) await seedLeaf(h, slug)

    const { written } = await h.invokeAbandoned('cont-0', 'serve')
    expect(written).toBe(1)
    expect((await h.hint())?.placePending?.continuations).toEqual([
      { slug: 'cont-0', step: 'launch' },
      { slug: 'cont-1', step: 'launch' },
    ])

    await h.invoke()
    expect(h.pass(2).slice(0, 2)).toEqual(['launch:cont-0', 'launch:cont-1'])
  })
})

describe('admission and intake still run', () => {
  test('with continuations and time left, a start request is honored and intake claims and scans', async () => {
    const h = harness({ capacity: 10 })
    await seedLeaf(h, 'leaf-a')
    await seedLeaf(h, 'leaf-b')
    h.tickets.add(ticket('START-1'))
    await h.requestStart('START-1', 'manual')
    h.tickets.add(ticket('READY-1'))

    await h.invoke()
    const actions = h.pass(1)
    expect(actions).toContain('claim:START-1')
    expect(actions).toContain('claim:READY-1')
    expect(
      (await h.store.getRepoEvents(REPO)).some(
        (event) => event.type === 'dispatcher.ticket-scan-completed',
      ),
    ).toBe(true)
  })

  test('an unbounded pass records no places and serves no continuation early', async () => {
    const h = harness({ capacity: 10 })
    await seedLeaf(h, 'leaf-a')
    h.tickets.add(ticket('READY-1'))
    const report = await h.invoke({ bounded: false })
    expect(report.places).toBeUndefined()
    // The lease sweep relaunches it before intake claims, as before; nothing
    // is carried.
    before(h.pass(1), 'launch:leaf-a', 'claim:READY-1')
    expect((await h.hint())?.placePending?.continuations ?? []).toEqual([])
  })
})
