/**
 * GitHub #1460: admission and intake came last in a bounded hosted pass and
 * got whatever the earlier stages left. On a busy repository the deadline
 * arrived during the sweep, admission or intake every pass: pending start
 * requests stayed pending for hours and the queue diagnostics went stale.
 * A bounded pass now reserves a floor at the end of its window for
 * admission and intake, and a start request it reads is decided in that
 * pass and honored by the end of the next. In-memory: memory store, fakes,
 * logical workspaces, manual clock; each invocation is a fresh Dispatcher
 * with no process memory.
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
import { MemoryBuildStore } from '../store/memory'
import { manualClock } from '../testing/fixed'

const REPO = '/repos/origin'
const BASE = 'a'.repeat(40)
/** The hosted default work window: a 240 s budget less 30 s of teardown. */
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

function harness(opts: { capacity: number; window?: number }) {
  const window = opts.window ?? WINDOW
  const clock = manualClock()
  const store = new MemoryBuildStore({ clock })
  const tickets = new FakeTicketSource([])
  const forge = new FakeForge({})
  forge.seedBranch('main', BASE)
  let deadlineAt = 0
  /** Offsets into the current window. */
  const at = (offset: number) => deadlineAt - window + offset
  /** Each janitor visit of these builds makes a forge call this long. */
  const slowJanitor = new Map<string, number>()
  const remote = forge.remoteBranchSha.bind(forge)
  forge.remoteBranchSha = async (branch) => {
    const build = forgeRequestContext().build
    const cost = build === undefined ? undefined : slowJanitor.get(build)
    if (cost !== undefined) clock.advance(cost)
    return remote(branch)
  }
  /** Settling one hand-back costs this long (the recovery stage). */
  let handbackMs = 0
  /** Where the pre-floor stages end: the recovery stage's first hand-back
   * settlement runs the clock to this offset into the window. */
  let preFloorEndsAt: number | undefined
  const appendRepo = store.appendRepo.bind(store)
  store.appendRepo = (async (...args: Parameters<typeof appendRepo>) => {
    if (args[1].type === 'ticket.handback-settled') {
      if (preFloorEndsAt !== undefined)
        clock.advance(Math.max(0, at(preFloorEndsAt) - clock().getTime()))
      else clock.advance(handbackMs)
    }
    return appendRepo(...args)
  }) as typeof appendRepo
  /** Each `tickets.get` of a ticket costs its lookup. Calls are counted only
   * while the ticket has no build: admission's lookups and a resume's own
   * check, not the janitor's observation of the build once it runs. */
  const lookupMs = new Map<string, number>()
  const gets = new Map<string, number>()
  const get = tickets.get.bind(tickets)
  tickets.get = async (id) => {
    if (!(await store.listBuilds()).some((record) => record.ticket?.id === id))
      gets.set(id, (gets.get(id) ?? 0) + 1)
    clock.advance(lookupMs.get(id) ?? 0)
    return get(id)
  }
  /** Each claim, the first step of a preparation, costs this long. */
  let claimMs = 0
  const claim = tickets.claim.bind(tickets)
  tickets.claim = async (...args: Parameters<typeof claim>) => {
    clock.advance(claimMs)
    return claim(...args)
  }
  const launches: string[] = []
  /** One-shot cost of the next runner launch of a build. */
  const launchMs = new Map<string, number>()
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
  const passes: { from: number; report: TickReport }[] = []
  const invoke = async (
    tick: { bounded?: boolean; acceptNewWork?: boolean } = {},
  ): Promise<TickReport> => {
    await store.ensureRepo(REPO)
    // Each pass with a pre-floor end has one hand-back to settle.
    if (preFloorEndsAt !== undefined) await handBack(`gone-${passes.length}`)
    const from = (await store.getRepoEvents(REPO)).length
    deadlineAt = clock().getTime() + window
    const bounded = tick.bounded !== false
    const dispatcher = new Dispatcher({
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
        launches.push(slug)
        await store.claimLease(slug, `${slug}-launched`, DAY)
        return 'scheduled'
      },
      ids,
      clock,
      opts: { preparationEstimateMs: P },
    })
    const report = await dispatcher.tick({
      acceptNewWork: tick.acceptNewWork ?? true,
      ...(bounded ? { deadlineAt } : {}),
    })
    passes.push({ from, report })
    clock.advance(60_000)
    return report
  }
  const handBack = async (build: string) => {
    await store.ensureRepo(REPO)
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
  /** The repository events pass `n` (from 1) appended. */
  const passEvents = async (n: number) => {
    const all = await store.getRepoEvents(REPO)
    return all.slice(passes[n - 1]!.from, passes[n]?.from ?? all.length)
  }
  const requestStart = async (id: string, priority: 'manual' | 'urgent' | 'normal' = 'manual') => {
    await store.ensureRepo(REPO)
    return (
      await store.appendRepo(REPO, {
        actor: humanActor('operator'),
        type: 'ticket.start-requested',
        payload: { ticket: { source: 'fake', id }, priority },
      })
    ).seq
  }
  /** Settled start requests by ticket id: outcome and the pass that settled it. */
  const settled = async () => {
    const out = new Map<string, { outcome: string; pass: number; detail?: string }>()
    for (let n = 1; n <= passes.length; n++)
      for (const event of await passEvents(n))
        if (event.type === 'ticket.start-settled') {
          const payload = event.payload as RepositoryEventPayload<'ticket.start-settled'>
          out.set(payload.ticket.id, {
            outcome: payload.outcome,
            pass: n,
            ...(payload.detail !== undefined ? { detail: payload.detail } : {}),
          })
        }
    return out
  }
  const hint = async () =>
    (await store.getRepoEvents(REPO)).findLast((event) => event.type === 'dispatcher.work-deferred')
      ?.payload as RepositoryEventPayload<'dispatcher.work-deferred'> | undefined
  const append = <T extends EventType>(slug: string, type: T, payload: EventPayload<T>) =>
    store.append(slug, { actor: DISPATCHER, type, payload } as EventWrite)
  return {
    clock,
    store,
    tickets,
    launches,
    launchMs,
    lookupMs,
    gets,
    slowJanitor,
    invoke,
    passEvents,
    requestStart,
    settled,
    hint,
    append,
    /** The pre-floor stages end at this offset into each window. */
    preFloorEndsAt: (offset: number | undefined) => {
      preFloorEndsAt = offset
    },
    handBack,
    handbacksCost: (ms: number) => {
      handbackMs = ms
    },
    claimsCost: (ms: number) => {
      claimMs = ms
    },
  }
}

type Harness = ReturnType<typeof harness>

/** A running leaf mid-plan with an admitted slot. `lease` keeps its runner
 * healthy; without one the lease sweep relaunches it. */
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
  if (lease) await h.store.claimLease(slug, `${slug}-runner`, DAY)
}

/** An urgent leaf whose escalation was answered: it released its slot and
 * requests one to resume. */
async function urgentResume(h: Harness, slug: string): Promise<void> {
  await seedLeaf(h, slug, false)
  await h.append(slug, 'execution.started', {
    provider: 'fake',
    workspaceRef: `/ws/ab/${slug}`,
    instance: `${slug}-runner`,
  })
  await h.append(slug, 'execution.ended', {
    instance: `${slug}-runner`,
    workspaceRef: `/ws/ab/${slug}`,
    outcome: 'completed',
    exitCode: 0,
  })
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
  await h.store.append(slug, {
    actor: humanActor('operator'),
    type: 'build.priority-set',
    payload: prioritySetPayload('urgent'),
  })
}

/** A held leaf whose runner died with its execution open: no end is
 * recorded, so it is no continuation (#1491) and the lease sweep relaunches
 * it in rotation. */
async function lostRunner(h: Harness, slug: string): Promise<void> {
  await seedLeaf(h, slug, false)
  await h.append(slug, 'execution.started', {
    provider: 'fake',
    workspaceRef: `/ws/ab/${slug}`,
    instance: `${slug}-runner`,
  })
}

const stage = (report: TickReport, name: string) =>
  report.stages?.find((record) => record.stage === name)

const types = (events: { type: string }[]) => events.map((event) => event.type)

/** Ready tickets with a pending manual start, each lookup costing `lookup`. */
async function startRequests(h: Harness, ids: string[], lookup = 0): Promise<number[]> {
  const seqs: number[] = []
  for (const id of ids) {
    h.tickets.add(ticket(id))
    h.lookupMs.set(id, lookup)
    seqs.push(await h.requestStart(id))
  }
  return seqs
}

const journaled = (events: { type: string; payload: unknown }[], id: string) =>
  events.some(
    (event) =>
      event.type === 'ticket-preparation.intended' &&
      (event.payload as { ticket: { id: string }; claimDeferred?: boolean }).ticket.id === id &&
      (event.payload as { claimDeferred?: boolean }).claimDeferred === true,
  )

describe('admission and intake run in every bounded pass (#1460)', () => {
  test('earlier stages that would fill the window still leave admission and intake their floor', async () => {
    const h = harness({ capacity: 20 })
    // Twelve healthy builds whose janitor visits take 60 s each, and
    // hand-backs whose settlement takes 70 s each: before the floor, these
    // reached the deadline in admission every pass.
    for (let i = 0; i < 12; i++) {
      await seedLeaf(h, `busy-${String(i).padStart(2, '0')}`, true)
      h.slowJanitor.set(`busy-${String(i).padStart(2, '0')}`, 60_000)
    }
    for (let i = 0; i < 6; i++) await h.handBack(`gone-${i}`)
    h.handbacksCost(70_000)
    h.tickets.add(ticket('READY-1'))
    await startRequests(h, ['START-1'])
    h.tickets.add(ticket('NODE-1', 'Triage', { kind: 'node' }))
    h.tickets.add(ticket('CHILD-1', 'Ready', { target: 'NODE-1' }))
    await h.requestStart('CHILD-1')

    for (const n of [1, 2]) {
      const report = await h.invoke()
      expect(stage(report, 'admission')).toBeDefined()
      expect(stage(report, 'intake')).toBeDefined()
      expect(stage(report, 'janitor')!.stopped).toBe('share')
      // The scan was due in the first pass, and completed in it.
      if (n === 1)
        expect(types(await h.passEvents(n))).toContain('dispatcher.ticket-scan-completed')
    }
    const settled = await h.settled()
    expect(settled.get('START-1')).toMatchObject({ outcome: 'started', pass: 1 })
    expect(settled.get('CHILD-1')?.outcome).toBe('blocked')
    expect(settled.get('CHILD-1')?.detail).toContain('target node NODE-1 is not yet')
    expect(h.tickets.claims).toContain('READY-1')
  })

  test('admission starts no preparation past intake reserve, and intake still scans', async () => {
    for (const overrun of [0, 10_000]) {
      const h = harness({ capacity: 8 })
      await seedLeaf(h, 'busy-0', true)
      await seedLeaf(h, 'busy-1', true)
      h.preFloorEndsAt(105_000)
      h.claimsCost(P)
      await startRequests(h, ['S-A', 'S-B', 'S-C'])
      h.tickets.add(ticket('READY-1'))
      // The second start's preparation overruns its estimate.
      const claim = h.tickets.claim.bind(h.tickets)
      h.tickets.claim = async (...args) => {
        if (args[0] === 'S-B') h.clock.advance(overrun)
        return claim(...args)
      }

      await h.invoke()
      const first = await h.settled()
      expect([...first.values()].filter(({ pass }) => pass === 1)).toHaveLength(2)
      const events = await h.passEvents(1)
      expect(types(events)).toContain('dispatcher.ticket-scan-completed')
      expect(h.tickets.claims.includes('READY-1') || journaled(events, 'READY-1')).toBe(true)

      await h.invoke()
      expect((await h.settled()).get('S-C')).toMatchObject({ outcome: 'started', pass: 2 })
    }
  })
})

describe('a pending start request that cannot be evaluated never holds back waiting work', () => {
  test('urgent resumes are admitted when the window is too short to prepare a start', async () => {
    const h = harness({ capacity: 4, window: 40_000 })
    await seedLeaf(h, 'busy-0', true)
    await seedLeaf(h, 'busy-1', true)
    await urgentResume(h, 'r-1')
    await urgentResume(h, 'r-2')
    await startRequests(h, ['S-A', 'S-B', 'S-C'])

    await h.invoke()
    expect(h.launches.sort()).toEqual(['r-1', 'r-2'])
    const hints = (await h.store.getRepoEvents(REPO)).filter(
      (event) => event.type === 'dispatcher.work-deferred',
    ).length
    await h.invoke()
    expect(
      (await h.store.getRepoEvents(REPO)).filter(
        (event) => event.type === 'dispatcher.work-deferred',
      ),
    ).toHaveLength(hints)
  })

  test('waiting work deferred behind unread starts is admitted after intake; read starts keep priority', async () => {
    for (const overrun of [true, false]) {
      const h = harness({ capacity: 4 })
      await seedLeaf(h, 'busy-0', true)
      // Holds its slot and lost its runner mid-execution: the sweep
      // relaunches it last.
      await lostRunner(h, 'zz-runner')
      await urgentResume(h, 'r-1')
      await urgentResume(h, 'r-2')
      const seqs = await startRequests(h, ['S-A', 'S-B'])
      // The relaunch runs the sweep past intake's reserve: admission reads nothing.
      if (overrun) h.launchMs.set('zz-runner', 170_000)

      const first = await h.invoke()
      const sweep = stage(first, 'sweep')!.admissions ?? []
      expect(sweep.map(({ slug, outcome }) => [slug, outcome])).toEqual([
        ['r-1', 'deferred'],
        ['r-2', 'deferred'],
      ])
      if (!overrun) {
        // Both starts were read and honored; the resumes keep waiting.
        expect([...(await h.settled()).values()].map(({ outcome }) => outcome)).toEqual([
          'started',
          'started',
        ])
        expect(h.launches).not.toContain('r-1')
        expect(h.launches).not.toContain('r-2')
        continue
      }
      expect(h.gets.get('S-A') ?? 0).toBe(0)
      const intake = stage(first, 'intake')!.admissions ?? []
      expect(intake.map(({ slug, outcome, part }) => [slug, outcome, part])).toEqual([
        ['r-1', 'admitted', 'parked'],
        ['r-2', 'admitted', 'parked'],
      ])
      expect((await h.hint())?.starts).toEqual(seqs)
      expect(first.deferredDiagnostics).toContain(
        'start requests carried to the next pass: S-A, S-B',
      )

      // Read first next pass: no slot, so they wait as evaluated, uncarried.
      await h.invoke()
      expect(h.gets.get('S-A')).toBe(1)
      expect((await h.settled()).size).toBe(0)
      expect((await h.hint())?.starts).toBeUndefined()
    }
  })

  test('start-deferred retries run after intake scans, and a retry the cut stops is carried', async () => {
    const h = harness({ capacity: 4 })
    await seedLeaf(h, 'busy-0', true)
    await lostRunner(h, 'zz-runner')
    await urgentResume(h, 'r-1')
    await urgentResume(h, 'r-2')
    // Starts that cannot be honored: read next pass, they settle not-ready.
    for (const id of ['S-A', 'S-B']) {
      h.tickets.add(ticket(id, 'Triage'))
      await h.requestStart(id)
    }
    h.tickets.add(ticket('READY-1'))
    h.launchMs.set('zz-runner', 170_000)
    h.launchMs.set('r-1', 36_000)

    await h.invoke()
    const events = await h.passEvents(1)
    const scan = types(events).indexOf('dispatcher.ticket-scan-completed')
    expect(scan).toBeGreaterThanOrEqual(0)
    expect(h.launches).toEqual(['zz-runner', 'r-1'])
    expect((await h.hint())?.parked?.slugs).toEqual(['r-2'])
    const admitted = (await h.store.getEvents('r-1')).findLast((e) => e.type === 'slot.admitted')
    const scanned = events[scan]!
    expect(Date.parse(admitted!.ts)).toBeGreaterThanOrEqual(Date.parse(scanned.ts))

    await h.invoke()
    expect(h.launches).toContain('r-2')
    expect([...(await h.settled()).values()].map(({ outcome }) => outcome)).toEqual([
      'not-ready',
      'not-ready',
    ])
  })
})

describe('a start request a pass reads is decided in it and honored by the end of the next', () => {
  async function world(lookup: number, ids: string[], capacity = 8) {
    const h = harness({ capacity })
    await seedLeaf(h, 'busy-0', true)
    await seedLeaf(h, 'busy-1', true)
    h.preFloorEndsAt(105_000)
    const seqs = await startRequests(h, ids, lookup)
    return { h, seqs }
  }

  test('one 40 s lookup: journaled in pass 1, honored in pass 2 without a second lookup', async () => {
    const { h } = await world(40_000, ['S-A'])
    await h.invoke()
    const events = await h.passEvents(1)
    expect(journaled(events, 'S-A')).toBe(true)
    expect((await h.hint())?.starts).toBeUndefined()
    expect(types(events)).toContain('dispatcher.ticket-scan-completed')

    // A start request is honored whatever intake says: its journaled
    // admission is never released for intake being off.
    await h.invoke({ acceptNewWork: false })
    expect((await h.settled()).get('S-A')).toMatchObject({ outcome: 'started', pass: 2 })
    // The admission lookup, then the resume's own Ready check.
    expect(h.gets.get('S-A')).toBe(2)
    await h.invoke()
    expect(types(await h.passEvents(3))).not.toContain('ticket-preparation.intended')
  })

  test('a 70 s lookup that ends past intakeAt is still journaled before intake scans', async () => {
    const { h } = await world(70_000, ['S-A'])
    await h.invoke()
    const events = types(await h.passEvents(1))
    const intended = events.indexOf('ticket-preparation.intended')
    expect(intended).toBeGreaterThanOrEqual(0)
    expect(intended).toBeLessThan(events.indexOf('dispatcher.ticket-scan-completed'))
    await h.invoke()
    expect((await h.settled()).get('S-A')).toMatchObject({ outcome: 'started', pass: 2 })
  })

  test('two 40 s lookups are both honored in pass 2', async () => {
    const { h } = await world(40_000, ['S-A', 'S-B'])
    await h.invoke()
    const events = await h.passEvents(1)
    expect(journaled(events, 'S-A') && journaled(events, 'S-B')).toBe(true)
    expect(types(events).lastIndexOf('ticket-preparation.intended')).toBeLessThan(
      types(events).indexOf('dispatcher.ticket-scan-completed'),
    )

    const second = await h.invoke()
    const settled = await h.settled()
    expect(settled.get('S-A')).toMatchObject({ outcome: 'started', pass: 2 })
    expect(settled.get('S-B')).toMatchObject({ outcome: 'started', pass: 2 })
    expect(stage(second, 'admission')).toBeDefined()
    expect(stage(second, 'intake')).toBeDefined()
  })

  test('a third 40 s lookup is carried, decided in pass 2 and honored in pass 3 with one lookup', async () => {
    const { h, seqs } = await world(40_000, ['S-A', 'S-B', 'S-C'])
    h.tickets.add(ticket('READY-1'))
    await h.invoke()
    const first = await h.passEvents(1)
    expect((await h.hint())?.starts).toEqual(seqs.slice(2))
    // Intake leaves the carried request's ticket to admission.
    expect(journaled(first, 'S-C')).toBe(false)
    expect(h.tickets.claims).not.toContain('S-C')
    expect(types(first)).toContain('dispatcher.ticket-scan-completed')

    await h.invoke()
    expect(journaled(await h.passEvents(2), 'S-C')).toBe(true)
    expect((await h.hint())?.starts).toBeUndefined()
    await h.invoke()
    const settled = await h.settled()
    expect(
      [1, 2, 3].map((n) => [...settled.values()].filter(({ pass }) => pass === n).length),
    ).toEqual([0, 2, 1])
    expect(settled.get('S-C')).toMatchObject({ outcome: 'started', pass: 3 })
    expect(h.gets.get('S-C')).toBe(2)
  })

  test('three requests with 1 s lookups are all honored within two passes', async () => {
    const { h } = await world(1_000, ['S-A', 'S-B', 'S-C'])
    h.claimsCost(P)
    await h.invoke()
    await h.invoke()
    const settled = await h.settled()
    for (const id of ['S-A', 'S-B', 'S-C']) expect(settled.get(id)?.outcome).toBe('started')
  })

  test('a late start journaled inside intake holds its slot against intake claims', async () => {
    const h = harness({ capacity: 1 })
    // Intake begins with 25 s before its cut: no late start fits, so none is
    // reserved when intake samples its budgets.
    h.preFloorEndsAt(180_000)
    h.tickets.add(ticket('START-1'))
    h.tickets.add(ticket('READY-1'))
    await h.requestStart('START-1', 'normal')

    await h.invoke()
    const events = await h.passEvents(1)
    expect(journaled(events, 'START-1')).toBe(true)
    expect(journaled(events, 'READY-1')).toBe(false)
    expect(h.tickets.claims).not.toContain('READY-1')
    await h.invoke()
    expect((await h.settled()).get('START-1')).toMatchObject({ outcome: 'started', pass: 2 })
  })

  test('the journal budget carries what the next pass could not resume before its floor', async () => {
    const ids = Array.from({ length: 8 }, (_, i) => `S-${i}`)
    const { h, seqs } = await world(1_000, ids, 10)
    h.claimsCost(P)
    await h.invoke()
    const first = await h.passEvents(1)
    expect(ids.filter((id) => journaled(first, id))).toEqual(ids.slice(1, 5))
    expect((await h.hint())?.starts).toEqual(seqs.slice(5))

    await h.invoke()
    expect(h.gets.get('S-5')).toBe(1)
    await h.invoke()
    const settled = await h.settled()
    // Each request is honored by the end of the pass after the one that read it.
    const readIn = (id: string) => (ids.indexOf(id) < 5 ? 1 : 2)
    for (const id of ids) {
      expect(settled.get(id)?.outcome).toBe('started')
      expect(settled.get(id)!.pass).toBeLessThanOrEqual(readIn(id) + 1)
    }
  })
})

describe('unbounded dispatch is unchanged', () => {
  test('waiting work stays behind every manual reservation and nothing is carried', async () => {
    const h = harness({ capacity: 4, window: 40_000 })
    await seedLeaf(h, 'busy-0', true)
    await seedLeaf(h, 'busy-1', true)
    await urgentResume(h, 'r-1')
    await urgentResume(h, 'r-2')
    await startRequests(h, ['S-A', 'S-B', 'S-C'])

    const report = await h.invoke({ bounded: false })
    expect(report.stages).toBeUndefined()
    expect(h.launches).not.toContain('r-1')
    expect(h.launches).not.toContain('r-2')
    expect((await h.hint())?.starts).toBeUndefined()
  })
})
