/**
 * GitHub #1431: a bounded hosted pass whose earlier stages leave intake less
 * time than one ticket preparation never hands the ticket back for it. Intake
 * either journals the admission without a claim (too little time left) or
 * carries a preparation the work deadline cut; the next invocation resumes
 * the same attempt first, before settlement. In-memory: memory store, fakes,
 * a recovery-capable remote provider, manual clock; each invocation is a
 * fresh Dispatcher with no process memory.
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
import type { Ticket, WorkspaceProvider } from '../ports/types'
import { Dispatcher, type TickReport } from '../processes/dispatcher'
import { MemoryBuildStore } from '../store/memory'
import { manualClock } from '../testing/fixed'

const REPO = '/repos/origin'
const BASE = 'a'.repeat(40)
const WINDOW = 250_000
const ESTIMATE = 30_000
/** Settlement leaves intake more than the estimate, but less than a slow
 * claim takes. It ends before the admission and intake floor (130 s into
 * the window, #1460), so preparation recovery still gets its turn. */
const LEAVES_ENOUGH = 100_000
/** Settlement leaves intake less than the estimate. */
const LEAVES_TOO_LITTLE = 235_000
const SIBLING = 'a-slow-sibling'
const ID = 'T-1490'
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
  const calls: string[] = []
  /** What the sibling's observation costs the settlement stage. */
  let slowStage = LEAVES_ENOUGH
  let work = new AbortController()
  let deadlineAt = 0
  let failTeardown = false
  /** Cut the invocation at the work deadline: the clock passes it and the
   * work signal aborts, as `boundedPass` does. */
  const cut = (what: string): never => {
    clock.advance(Math.max(0, deadlineAt - clock().getTime()) + 1)
    work.abort()
    throw new Error(`work deadline cancelled ${what}`)
  }
  const workspaces: WorkspaceProvider = {
    name: 'remote-test',
    provisionEstimateMs: 150_000,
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
        calls.push(`observe:${identity.workspaceRef}`)
        if (identity.workspaceRef === `${SIBLING}-g0`) clock.advance(slowStage)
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
  /** One-shot behaviour of the next claim call. */
  let onClaim: (() => Promise<void>) | undefined
  const claim = tickets.claim.bind(tickets)
  tickets.claim = async (id) => {
    calls.push(`claim:${id}`)
    const hook = onClaim
    onClaim = undefined
    await hook?.()
    return claim(id)
  }
  const createBuild = store.createBuild.bind(store)
  store.createBuild = async (input) => {
    calls.push(`create:${input.slug}`)
    return createBuild(input)
  }
  const ids = sequentialIds()
  const invoke = async (
    opts: { bounded?: boolean } = {},
  ): Promise<TickReport & { teardown: string[] }> => {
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
        calls.push(`launch:${slug}`)
        await store.claimLease(slug, `${slug}-launched`, DAY)
        return 'scheduled'
      },
      ids,
      clock,
      opts: { leaseTtlMs: 5 * 60_000, preparationEstimateMs: ESTIMATE },
    })
    deadlineAt = clock().getTime() + WINDOW
    const report = await dispatcher.tick(
      opts.bounded === false
        ? { acceptNewWork: true }
        : {
            acceptNewWork: true,
            deadlineAt,
            workSignal: work.signal,
            teardownWrite: async (write) => {
              if (failTeardown) throw new Error('teardown write failed')
              return write()
            },
          },
    )
    const teardown = await dispatcher.settleCutStarts()
    await dispatcher.drainProvisioning()
    clock.advance(60_000)
    return { ...report, teardown }
  }
  const append = <T extends EventType>(slug: string, type: T, payload: EventPayload<T>) =>
    store.append(slug, { actor: DISPATCHER, type, payload } as EventWrite)
  const repoEvents = () => store.getRepoEvents(REPO)
  const preparation = async () =>
    (await repoEvents()).filter((event) => event.type.startsWith('ticket-preparation.'))
  const hint = async () =>
    (
      (await repoEvents()).findLast((event) => event.type === 'dispatcher.pass-state')?.payload as
        | RepositoryEventPayload<'dispatcher.pass-state'>
        | undefined
    )?.deferred
  const builds = async () =>
    (await store.listBuilds()).map((record) => record.slug).filter((slug) => slug !== SIBLING)
  return {
    clock,
    store,
    tickets,
    calls,
    invoke,
    append,
    repoEvents,
    preparation,
    hint,
    builds,
    cut,
    claimOnce: (hook: () => Promise<void>) => {
      onClaim = hook
    },
    leave: (ms: number) => {
      slowStage = ms
    },
    failTeardown: (fail: boolean) => {
      failTeardown = fail
    },
  }
}

type Harness = ReturnType<typeof harness>

/** A leaf whose running execution the settlement stage observes slowly. */
async function seedSlowSibling(h: Harness): Promise<void> {
  await h.store.ensureRepo(REPO)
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
  await h.append(SIBLING, 'spec.imported', { artifact: { kind: 'spec', rev: 0 }, ticket: ref })
  await h.append(SIBLING, 'target.moved', { branch: 'main', sha: BASE })
  await h.append(SIBLING, 'slot.admitted', {})
  await h.store.append(SIBLING, {
    actor: KERNEL,
    type: 'runner.attached',
    payload: { instance: `${SIBLING}-runner`, host: 'remote' },
  })
  await h.store.append(SIBLING, { actor: KERNEL, type: 'plan.started', payload: { round: 1 } })
  await h.append(SIBLING, 'execution.started', {
    provider: 'remote-test',
    workspaceRef: `${SIBLING}-g0`,
    instance: `${SIBLING}-1`,
    commandId: `${SIBLING}-1-cmd`,
  })
  expect(await h.store.claimLease(SIBLING, `${SIBLING}-1`, DAY)).toBe(true)
}

async function world(leave: number, capacity?: number): Promise<Harness> {
  const h = harness(capacity)
  await seedSlowSibling(h)
  h.clock.advance(60 * 60_000)
  h.leave(leave)
  h.tickets.add(ticket(ID))
  return h
}

/** Nothing reported a failure or handed the ticket back. */
async function expectNeverHandedBack(h: Harness): Promise<void> {
  const events = await h.repoEvents()
  const types = events.map((event) => event.type)
  expect(types).not.toContain('ticket.handed-back')
  expect(types).not.toContain('ticket-preparation.failed')
  const resolved = events.filter((event) => event.type === 'ticket-preparation.resolved')
  expect(resolved.map((event) => (event.payload as { outcome: string }).outcome)).not.toContain(
    'abandoned',
  )
  expect(resolved.map((event) => (event.payload as { outcome: string }).outcome)).not.toContain(
    'lost-claim',
  )
  expect(h.tickets.transitions).toEqual([])
}

/** The next invocation claims and creates the ticket's build before
 * settlement observes the sibling, and provisions and launches it, under the
 * one attempt. Provisioning is a continuation the tick never awaits, so its
 * provider call may follow settlement's first observation (#1510). */
async function expectPreparedFirst(h: Harness, attempt: string): Promise<void> {
  h.calls.length = 0
  await h.invoke()
  const sibling = h.calls.indexOf(`observe:${SIBLING}-g0`)
  const [slug] = await h.builds()
  expect(slug).toBeDefined()
  expect(h.calls.indexOf(`create:${slug}`)).toBeGreaterThanOrEqual(0)
  expect(h.calls.indexOf(`create:${slug}`)).toBeLessThan(sibling)
  expect(h.calls).toContain(`provision:ab/${slug}`)
  expect(h.calls).toContain(`launch:${slug}`)
  expect(await h.builds()).toHaveLength(1)
  const owned = (await h.preparation()).filter(
    (event) =>
      event.type === 'ticket-preparation.resolved' &&
      (event.payload as { outcome: string }).outcome === 'owned',
  )
  expect(owned.map((event) => (event.payload as { attempt: string }).attempt)).toEqual([attempt])
  expect((await h.hint())?.tickets).toBeUndefined()
}

const attemptOf = async (h: Harness): Promise<string> =>
  ((await h.preparation())[0]!.payload as { attempt: string }).attempt

describe('a ticket preparation the work deadline would cut', () => {
  test('a claim the deadline cuts is carried, never handed back, and prepared first next', async () => {
    const h = await world(LEAVES_ENOUGH)
    h.claimOnce(async () => h.cut('the claim'))

    const first = await h.invoke()
    expect(h.calls).toContain(`claim:${ID}`)
    const attempt = await attemptOf(h)
    expect((await h.hint())?.tickets).toEqual([
      { ticket: { source: 'fake', id: ID, title: ID }, attempt },
    ])
    expect(first.preparationsCarried).toBe(1)
    await expectNeverHandedBack(h)

    await expectPreparedFirst(h, attempt)
    // The resumed claim ran before settlement too.
    expect(h.calls.indexOf(`claim:${ID}`)).toBeLessThan(h.calls.indexOf(`observe:${SIBLING}-g0`))
    await expectNeverHandedBack(h)
  })

  test('intake journals an admission it has no time to prepare, without a claim', async () => {
    const h = await world(LEAVES_TOO_LITTLE)

    const first = await h.invoke()
    expect(h.tickets.claims).toEqual([])
    const intended = (await h.preparation()).map((event) => event)
    expect(intended).toHaveLength(1)
    expect(intended[0]!.payload).toMatchObject({ claimDeferred: true })
    expect(intended[0]!.payload).toHaveProperty('workDeadlineAt')
    const line = expect.stringMatching(
      new RegExp(`^ticket ${ID}: preparation carried by the invocation budget`),
    )
    expect([...first.deferredDiagnostics, ...first.teardown]).toEqual([line])
    expect(first.preparationsCarried).toBe(1)
    const intake = first.stages?.find((stage) => stage.stage === 'intake')
    expect(intake?.parts?.find((part) => part.part === 'tickets')?.carried).toEqual([ID])

    await expectPreparedFirst(h, await attemptOf(h))
    expect(h.calls.indexOf(`claim:${ID}`)).toBeLessThan(h.calls.indexOf(`observe:${SIBLING}-g0`))
    await expectNeverHandedBack(h)
  })

  for (const [from, leave] of [
    ['intake', LEAVES_ENOUGH],
    ['a deferred admission', LEAVES_TOO_LITTLE],
  ] as const)
    test(`a claim from ${from} that applied before the deadline cut its confirmation is confirmed next`, async () => {
      const h = await world(leave)
      const appendRepo = h.store.appendRepo.bind(h.store)
      let armed = true
      h.store.appendRepo = async (repo, write) => {
        if (armed && write.type === 'ticket-preparation.claimed') {
          armed = false
          h.cut('the claim confirmation')
        }
        return appendRepo(repo, write)
      }
      if (from === 'a deferred admission') {
        await h.invoke()
        expect(h.tickets.claims).toEqual([])
        h.leave(LEAVES_ENOUGH)
      }
      await h.invoke()
      expect(h.tickets.claims).toEqual([ID])
      expect((await h.tickets.get(ID))?.state).toBe('Doing')
      expect(await h.builds()).toEqual([])

      await expectPreparedFirst(h, await attemptOf(h))
      expect(h.tickets.claims).toEqual([ID])
      await expectNeverHandedBack(h)
    })

  test('a deferred admission whose ticket left Ready is released without a tracker call', async () => {
    const h = await world(LEAVES_TOO_LITTLE)
    await h.invoke()
    await h.tickets.transition(ID, 'Backlog')
    h.tickets.transitions.length = 0

    const next = await h.invoke()
    expect(h.tickets.claims).toEqual([])
    expect(h.tickets.transitions).toEqual([])
    const resolved = (await h.preparation()).at(-1)!
    expect(resolved.type).toBe('ticket-preparation.resolved')
    expect(resolved.payload).toMatchObject({ outcome: 'lost-claim' })
    expect(next.janitorDiagnostics.filter((line) => line.includes(ID))).toEqual([])
    expect(await h.builds()).toEqual([])
  })

  test('a carry whose hint write was lost resumes from its deadline stamp', async () => {
    const h = await world(LEAVES_ENOUGH)
    h.failTeardown(true)
    h.claimOnce(async () => h.cut('the claim'))
    await h.invoke()
    expect((await h.hint())?.tickets).toBeUndefined()
    h.failTeardown(false)

    await h.invoke()
    expect(await h.builds()).toHaveLength(1)
    await expectNeverHandedBack(h)
  })

  test('a cut start request resumes at the level its request admitted', async () => {
    const h = await world(LEAVES_ENOUGH)
    await h.store.appendRepo(REPO, {
      actor: humanActor('operator'),
      type: 'ticket.start-requested',
      payload: { ticket: { source: 'fake', id: ID }, priority: 'urgent' },
    })
    h.claimOnce(async () => h.cut('the claim'))

    await h.invoke()
    expect(h.calls).toContain(`claim:${ID}`)
    expect(await h.builds()).toEqual([])

    await expectPreparedFirst(h, await attemptOf(h))
    const [slug] = await h.builds()
    const created = (await h.store.getEvents(slug!)).find((event) => event.type === 'build.created')
    expect(created?.payload).toMatchObject({ priority: 'urgent' })
    await expectNeverHandedBack(h)
  })

  test('a carried admission keeps its slot while a ticket outage stalls its resume', async () => {
    // The sibling and the carried admission fill both slots.
    const h = await world(LEAVES_TOO_LITTLE, 2)
    h.tickets.add(ticket('T-second'))
    await h.invoke()
    expect(h.tickets.claims).toEqual([])

    const get = h.tickets.get.bind(h.tickets)
    h.tickets.get = async (id) => {
      if (id === ID) throw new Error('tracker unavailable')
      return get(id)
    }
    h.leave(LEAVES_ENOUGH)
    const stalled = await h.invoke()
    expect(stalled.janitorDiagnostics.join('\n')).toContain('tracker unavailable')
    expect(h.tickets.claims).toEqual([])
    expect(await h.builds()).toEqual([])

    h.tickets.get = get
    await h.invoke()
    expect(h.tickets.claims).toEqual([ID])
    const [slug] = await h.builds()
    expect(await h.builds()).toHaveLength(1)
    expect((await h.store.getBuild(slug!))?.ticket?.id).toBe(ID)
    await expectNeverHandedBack(h)
  })

  test('a real failure with time left still hands the ticket back', async () => {
    const h = await world(0)
    h.store.createBuild = async () => {
      throw new Error('store rejected the build')
    }

    await h.invoke().catch(() => {})
    const types = (await h.repoEvents()).map((event) => event.type)
    expect(types).toContain('ticket-preparation.failed')
    const handedBack = (await h.repoEvents()).find((event) => event.type === 'ticket.handed-back')
    expect(handedBack?.payload).toMatchObject({ cause: 'preparation-failed' })
    expect(h.tickets.transitions).toEqual([{ id: ID, state: 'Ready' }])
  })
})

describe('unbounded dispatch', () => {
  test('claims however late, writing no stamp, deferral or carry', async () => {
    const h = await world(LEAVES_TOO_LITTLE)

    await h.invoke({ bounded: false })
    expect(await h.builds()).toHaveLength(1)
    const intended = (await h.preparation()).find(
      (event) => event.type === 'ticket-preparation.intended',
    )
    expect(intended?.payload).not.toHaveProperty('workDeadlineAt')
    expect(intended?.payload).not.toHaveProperty('claimDeferred')
    expect((await h.hint())?.tickets).toBeUndefined()
  })

  test('still hands back an interrupted attempt no deadline stamped', async () => {
    const h = await world(0)
    await h.store.ensureRepo(REPO)
    const ref = { source: 'fake', id: ID, title: ID }
    await h.store.appendRepo(REPO, {
      actor: DISPATCHER,
      type: 'ticket-preparation.intended',
      payload: { attempt: 'prep_old', ticket: ref, readyState: 'Ready', claimedState: 'Doing' },
    })
    expect(await h.tickets.claim(ID)).toBe(true)
    await h.store.appendRepo(REPO, {
      actor: DISPATCHER,
      type: 'ticket-preparation.claimed',
      payload: { attempt: 'prep_old', ticket: ref },
    })

    await h.invoke({ bounded: false })
    expect(h.tickets.transitions[0]).toEqual({ id: ID, state: 'Ready' })
    const handedBack = (await h.repoEvents()).find((event) => event.type === 'ticket.handed-back')
    expect(handedBack?.payload).toMatchObject({ cause: 'preparation-failed', attempt: 'prep_old' })
  })
})
