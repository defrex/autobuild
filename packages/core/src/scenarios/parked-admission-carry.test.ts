/**
 * GitHub #1435: a bounded hosted pass defers a non-urgent parked admission
 * until its intake has evaluated ticket claims, and retries it only after
 * intake. When intake reaches the work deadline in every pass, the retry
 * never ran and the parked leaf was never readmitted, however many slots
 * were free. The pass now carries the deferral, with the occupancy it
 * measured, and the next bounded pass decides it first, against the latest
 * durable claim demand. In-memory: memory store, fakes, logical workspaces,
 * manual clock; each invocation is a fresh Dispatcher with no process memory.
 */
import { describe, expect, test } from 'bun:test'
import { parseConfig } from '../config/load'
import type { EventWrite } from '../events/catalog'
import { DISPATCHER, KERNEL, humanActor } from '../events/envelope'
import type { EventPayload, EventType } from '../events/payloads'
import type { RepositoryEventPayload } from '../events/repository'
import { sequentialIds } from '../ids'
import { FakeForge } from '../ports/forge/fake'
import { FakeTicketSource } from '../ports/tickets/fake'
import { prioritySetPayload } from '../ports/tickets/priority'
import type { BuildPriority, Ticket } from '../ports/types'
import { FakeWorkspaceProvider } from '../ports/workspace/fake'
import { Dispatcher, type TickReport } from '../processes/dispatcher'
import { formatPassPlaces, type PassAdmission } from '../processes/pass-stages'
import type { PassState } from '../processes/pass-state'
import { MemoryBuildStore } from '../store/memory'
import { manualClock } from '../testing/fixed'

const REPO = '/repos/origin'
const BASE = 'a'.repeat(40)
const WINDOW = 250_000
const DAY = 24 * 60 * 60_000

function ticket(id: string, state = 'In Progress'): Ticket {
  return {
    revision: 'fixture',
    ref: { source: 'fake', id, title: id },
    title: id,
    body: 'body',
    state,
    resolved: false,
    labels: ['autobuild'],
  }
}

function harness(opts: { capacity: number; intake?: 'fails' | 'completes' }) {
  const clock = manualClock()
  const store = new MemoryBuildStore({ clock })
  const tickets = new FakeTicketSource([])
  let deadlineAt: number | undefined
  if (opts.intake !== 'completes') {
    // Intake reaches the work deadline in every bounded pass: the ready
    // listing returns after it, so claims are never evaluated.
    const listReady = tickets.listReady.bind(tickets)
    tickets.listReady = async (...args: Parameters<typeof listReady>) => {
      if (deadlineAt !== undefined) clock.advance(Math.max(0, deadlineAt - clock().getTime() + 1))
      return listReady(...args)
    }
  }
  const forge = new FakeForge({})
  forge.seedBranch('main', BASE)
  const workspaces = new FakeWorkspaceProvider({
    root: '/ws',
    mode: 'logical',
    base: { source: 'remote', sha: BASE },
  })
  const launches: string[] = []
  const ids = sequentialIds()
  const config = parseConfig(`
capacity = ${opts.capacity}

[tickets]
source = "file"
readyState = "Ready"
`)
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
        launches.push(slug)
        await store.claimLease(slug, `${slug}-launched`, DAY)
        return 'scheduled'
      },
      ids,
      clock,
    })
  /** One hosted invocation; `bounded: false` is a watch-mode tick. */
  const invoke = async (bounded = true): Promise<TickReport> => {
    await store.ensureRepo(REPO)
    deadlineAt = bounded ? clock().getTime() + WINDOW : undefined
    const report = await dispatcher().tick({
      acceptNewWork: true,
      ...(deadlineAt !== undefined ? { deadlineAt } : {}),
    })
    deadlineAt = undefined
    clock.advance(60_000)
    return report
  }
  const append = <T extends EventType>(slug: string, type: T, payload: EventPayload<T>) =>
    store.append(slug, { actor: DISPATCHER, type, payload } as EventWrite)
  const hints = async () =>
    (await store.getRepoEvents(REPO)).flatMap((event) =>
      event.type === 'dispatcher.pass-state' ? [event.payload as PassState] : [],
    )
  return { clock, store, tickets, launches, invoke, append, hints }
}

type Harness = ReturnType<typeof harness>

/** A leaf mid-plan with a workspace and an admitted slot. `lease` keeps its
 * runner healthy, so it holds its slot and is left alone. */
async function seedLeaf(h: Harness, slug: string, lease: boolean): Promise<void> {
  const ref = { source: 'fake', id: `T-${slug}`, title: slug }
  h.tickets.add(ticket(ref.id))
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

async function setLevel(h: Harness, slug: string, level: BuildPriority): Promise<void> {
  if (level === 'normal') return
  await h.store.append(slug, {
    actor: humanActor('operator'),
    type: 'build.priority-set',
    payload: prioritySetPayload(level),
  })
}

/** A leaf whose escalation was answered: it released its slot and requests
 * one to `resume`. */
async function resumeWaiter(h: Harness, slug: string, level: BuildPriority): Promise<void> {
  await seedLeaf(h, slug, false)
  // Its runner ran and ended, so the answer releases the slot.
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
  await setLevel(h, slug, level)
}

/** A finished, settled leaf whose verify configuration was superseded: it
 * released its slot at settlement and requests one to re-verify. */
async function verificationWaiter(h: Harness, slug: string, level: BuildPriority): Promise<void> {
  await seedLeaf(h, slug, false)
  const finalized = await h.store.append(slug, {
    actor: KERNEL,
    type: 'finalize.completed',
    payload: { pr: { number: 1, url: 'https://fake.forge/pr/1', headSha: 'b'.repeat(40) } },
  })
  await h.append(slug, 'pipeline.settled', { cycle: finalized.seq })
  await h.store.append(slug, {
    actor: KERNEL,
    type: 'verify.config-superseded',
    payload: { captureSeq: 1, head: 'b'.repeat(40), identity: 'superseded' },
  })
  await setLevel(h, slug, level)
}

const BUSY = ['busy-0', 'busy-1', 'busy-2']

async function seedBusy(h: Harness): Promise<void> {
  for (const slug of BUSY) await seedLeaf(h, slug, true)
}

/** An opened integration node collecting children: no runner need, so it
 * holds no slot and requests none. */
async function seedIdleNode(h: Harness, slug: string): Promise<void> {
  const ref = { source: 'fake', id: `T-${slug}`, title: slug }
  h.tickets.add({ ...ticket(ref.id), kind: 'node' })
  await h.store.createBuild({ slug, repo: REPO, ticket: ref, branch: `ab-node/${slug}` })
  await h.append(slug, 'build.created', {
    ticket: ref,
    repo: REPO,
    baseBranch: 'main',
    kind: 'node',
  })
  await h.append(slug, 'node.opened', { sha: BASE })
}

/** The latest admission scan found `level` claims waiting for a slot. */
async function recordDemand(h: Harness, level: 'urgent' | 'high' | 'normal'): Promise<void> {
  await h.store.ensureRepo(REPO)
  await h.store.appendRepo(REPO, {
    actor: DISPATCHER,
    type: 'dispatcher.ticket-scan-completed',
    payload: {
      startedAt: new Date(h.clock().getTime()).toISOString(),
      readinessFingerprint: 'r',
      criteriaFingerprint: 'c',
      mode: 'admission',
      queued: 1,
      invalidTickets: 0,
      ticketDiagnostics: [],
      dependencyBlocked: 0,
      dependencyDiagnostics: [],
      creationWithheld: 0,
      creationDiagnostics: [],
      [`${level}Waiting`]: 1,
    },
  })
}

const admissions = (report: TickReport, place: string): Omit<PassAdmission, 'part'>[] =>
  (report.places?.find((record) => record.place === place)?.admissions ?? []).map(
    ({ slug, level, outcome }) => ({ slug, level, outcome }),
  )

const admittedRequests = async (h: Harness, slug: string) =>
  (await h.store.getEvents(slug)).flatMap((event) =>
    event.type === 'slot.admitted' && 'request' in event.payload ? [event.payload.request] : [],
  )

describe('a parked admission deferred by a bounded pass is carried to the next pass', () => {
  for (const [request, level] of [
    ['resume', 'high'],
    ['resume', 'normal'],
    ['verification', 'normal'],
  ] as const)
    test(`${request} at ${level}: admitted within two passes while intake never completes`, async () => {
      const h = harness({ capacity: 8 })
      await seedBusy(h)
      const slug = 'waiter'
      if (request === 'resume') await resumeWaiter(h, slug, level)
      else await verificationWaiter(h, slug, level)

      const first = await h.invoke()
      expect(h.launches).toEqual([])
      expect(admissions(first, 'admission')).toEqual([{ slug, level, outcome: 'deferred' }])
      expect(admissions(first, 'intake')).toEqual([{ slug, level, outcome: 'carried' }])
      expect(first.deferredDiagnostics).toContain(
        `build ${slug} (${level}): parked admission carried to the next pass — this pass's intake did not decide claims`,
      )
      const carried = (await h.hints()).at(-1)?.parked
      expect(carried?.slugs).toEqual([slug])
      expect(carried?.witness?.holders).toEqual(BUSY)
      expect(carried?.witness?.waiters).toEqual([{ slug, level }])

      const second = await h.invoke()
      expect(h.launches).toEqual([slug])
      expect(await admittedRequests(h, slug)).toEqual([request])
      expect(admissions(second, 'admission')).toEqual([{ slug, level, outcome: 'admitted' }])
      expect((await h.hints()).at(-1)?.parked).toBeUndefined()

      await h.invoke()
      expect(h.launches).toEqual([slug])
    })

  test('an idle collecting node is neither read nor reserved: the last free slot is admitted', async () => {
    for (const request of ['resume', 'verification'] as const) {
      const h = harness({ capacity: 4 })
      await seedBusy(h)
      await seedIdleNode(h, 'collecting-node')
      if (request === 'resume') await resumeWaiter(h, 'waiter', 'normal')
      else await verificationWaiter(h, 'waiter', 'normal')
      await h.invoke()
      expect((await h.hints()).at(-1)?.parked?.witness?.volatile).toEqual([])

      const getReducerValue = h.store.getReducerValue.bind(h.store)
      const reads: string[] = []
      h.store.getReducerValue = (async (...args: Parameters<typeof getReducerValue>) => {
        const [scope, { reducer }] = args
        if (scope.kind === 'build' && reducer === 'buildReadFacts') reads.push(scope.slug)
        return getReducerValue(...args)
      }) as typeof getReducerValue
      const second = await h.invoke()
      expect(h.launches).toEqual(['waiter'])
      expect(admissions(second, 'admission')).toEqual([
        { slug: 'waiter', level: 'normal', outcome: 'admitted' },
      ])
      // The carried admission reads its holders and waiter, without reading
      // the collecting node as part of that measurement.
      expect(reads[0]).toBe('collecting-node')
      const firstHolder = reads.indexOf(BUSY[0]!)
      expect(firstHolder).toBeGreaterThan(0)
      const admissionReads = reads.slice(firstHolder, reads.indexOf('waiter', firstHolder) + 1)
      expect(admissionReads).toContain(BUSY[0]!)
      expect(admissionReads).not.toContain('collecting-node')
    }
  })
})

describe('the documented admission order still holds for a carried waiter', () => {
  test('it yields to recorded higher-level demand that fills the free slot', async () => {
    const h = harness({ capacity: 4 })
    await seedBusy(h)
    await resumeWaiter(h, 'waiter', 'normal')
    await h.invoke()
    expect((await h.hints()).at(-1)?.parked?.slugs).toEqual(['waiter'])
    // A later admission scan recorded a high claim waiting.
    await recordDemand(h, 'high')

    const second = await h.invoke()
    expect(h.launches).toEqual([])
    expect(admissions(second, 'admission')).toEqual([])
    // Decided `wait`: the carry is retired, not repeated.
    expect((await h.hints()).at(-1)?.parked).toBeUndefined()
  })

  test('without recorded higher-level demand it takes the free slot', async () => {
    const h = harness({ capacity: 4 })
    await seedBusy(h)
    await resumeWaiter(h, 'waiter', 'normal')
    await h.invoke()
    // Recorded demand at the waiter's own level goes behind it.
    await recordDemand(h, 'normal')
    await h.invoke()
    expect(h.launches).toEqual(['waiter'])
  })

  test('a slot taken between passes is seen through the change feed: no over-admission', async () => {
    const h = harness({ capacity: 4 })
    await seedBusy(h)
    await resumeWaiter(h, 'waiter', 'normal')
    await resumeWaiter(h, 'other', 'normal')
    await h.invoke()
    expect((await h.hints()).at(-1)?.parked?.slugs).toEqual(['other', 'waiter'])
    // Another writer admits one waiter into the last free slot.
    await h.append('other', 'slot.admitted', { request: 'resume' })
    await h.store.claimLease('other', 'other-runner', DAY)

    await h.invoke()
    expect(h.launches).toEqual([])
    expect(await admittedRequests(h, 'waiter')).toEqual([])
  })

  test('five free slots admit exactly five of twelve carried waiters, all named', async () => {
    const h = harness({ capacity: 8 })
    await seedBusy(h)
    const waiters = Array.from({ length: 12 }, (_, i) => `w-${String(i).padStart(2, '0')}`)
    for (const slug of waiters) await resumeWaiter(h, slug, 'normal')

    const first = await h.invoke()
    expect(admissions(first, 'admission').map((entry) => entry.outcome)).toEqual(
      waiters.map(() => 'deferred'),
    )
    expect(admissions(first, 'intake')).toEqual(
      waiters.map((slug) => ({ slug, level: 'normal', outcome: 'carried' })),
    )
    const line = formatPassPlaces(first.places!)
    for (const slug of waiters) expect(line).toContain(`${slug} normal`)

    const second = await h.invoke()
    expect(h.launches).toEqual(waiters.slice(0, 5))
    expect(admissions(second, 'admission')).toEqual(
      waiters.slice(0, 5).map((slug) => ({ slug, level: 'normal', outcome: 'admitted' })),
    )
  })
})

describe('the carry is bounded and bounded-only', () => {
  test('without a witness the sweep decides the carried waiter with its boundary closed', async () => {
    const h = harness({ capacity: 8 })
    await seedBusy(h)
    await resumeWaiter(h, 'waiter', 'normal')
    await h.store.ensureRepo(REPO)
    await h.store.appendRepo(REPO, {
      actor: DISPATCHER,
      type: 'dispatcher.work-deferred',
      payload: { builds: [], parked: { slugs: ['waiter'] } },
    })
    const feed = h.store.listBuildsChangedSince.bind(h.store)
    let witnessFeedCalls = 0
    h.store.listBuildsChangedSince = async (...args: Parameters<typeof feed>) => {
      if (!args[2]?.wake) witnessFeedCalls++
      return feed(...args)
    }
    const report = await h.invoke()
    expect(witnessFeedCalls).toBe(0)
    expect(h.launches).toEqual(['waiter'])
    expect(admissions(report, 'admission')).toEqual([
      { slug: 'waiter', level: 'normal', outcome: 'admitted' },
    ])
  })

  test('a pass whose intake completes retries in the same pass and carries nothing', async () => {
    const h = harness({ capacity: 8, intake: 'completes' })
    await seedBusy(h)
    await resumeWaiter(h, 'waiter', 'normal')
    const report = await h.invoke()
    expect(h.launches).toEqual(['waiter'])
    expect(admissions(report, 'intake')).toEqual([
      { slug: 'waiter', level: 'normal', outcome: 'admitted' },
    ])
    expect((await h.hints()).some((hint) => hint.parked !== undefined)).toBe(false)
  })

  test('unbounded dispatch carries nothing and keeps its admission behavior', async () => {
    const h = harness({ capacity: 8 })
    await seedBusy(h)
    await resumeWaiter(h, 'waiter', 'normal')
    const report = await h.invoke(false)
    expect(report.places).toBeUndefined()
    expect(h.launches).toEqual(['waiter'])
    expect((await h.hints()).some((hint) => hint.parked !== undefined)).toBe(false)
  })

  test('the hint is written when the carry changes, never again for an unchanged one', async () => {
    const h = harness({ capacity: 8 })
    await seedBusy(h)
    await resumeWaiter(h, 'waiter', 'normal')
    // Pass 1 carries, pass 2 admits and clears, pass 3 has nothing to carry.
    // The pass state is also written for janitor progress (#1493); its
    // carries change only twice.
    const changes = async () =>
      (await h.hints())
        .map((hint) => JSON.stringify(hint.parked ?? null))
        .filter((hint, i, all) => i === 0 || hint !== all[i - 1]).length
    await h.invoke()
    expect(await changes()).toBe(1)
    await h.invoke()
    expect(await changes()).toBe(2)
    await h.invoke()
    expect(await changes()).toBe(2)
  })

  test('the boundary stays open for a newly parked waiter beside a carried one', async () => {
    const h = harness({ capacity: 8 })
    await seedBusy(h)
    await resumeWaiter(h, 'carried', 'normal')
    await h.invoke()
    await resumeWaiter(h, 'fresh', 'normal')
    h.clock.advance(1)

    const second = await h.invoke()
    expect(h.launches).toEqual(['carried'])
    expect(admissions(second, 'admission')).toEqual([
      { slug: 'carried', level: 'normal', outcome: 'admitted' },
      { slug: 'fresh', level: 'normal', outcome: 'deferred' },
    ])
    expect((await h.hints()).at(-1)?.parked?.slugs).toEqual(['fresh'])
  })
})
