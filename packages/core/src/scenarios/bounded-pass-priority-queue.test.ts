/**
 * GitHub #1495 (from #1488, RFC 0008 §8): bounded dispatcher passes serve work
 * in priority-ordered places split at the #1460 admission/intake floor, poll
 * mid-pass wakes between items, and carry unreached work per place in unified
 * `dispatcher.pass-state`.
 *
 * In-memory: memory store, fakes, manual clock; each invocation is a fresh
 * Dispatcher with no process memory.
 */
import { describe, expect, test } from 'bun:test'
import { parseConfig } from '../config/load'
import type { EventWrite } from '../events/catalog'
import { DISPATCHER, KERNEL, agentActor, humanActor } from '../events/envelope'
import type { EventPayload, EventType } from '../events/payloads'
import { signalGitHubDelivery } from '../forge-signals/github'
import { sequentialIds } from '../ids'
import { FakeForge } from '../ports/forge/fake'
import { forgeRequestContext } from '../ports/forge-request-context'
import { FakeTicketSource } from '../ports/tickets/fake'
import { prioritySetPayload } from '../ports/tickets/priority'
import type { BuildPriority, Ticket, WorkspaceProvider } from '../ports/types'
import { Dispatcher, type TickOpts, type TickReport } from '../processes/dispatcher'
import type { PassState } from '../processes/pass-state'
import { currentStoreCaller, withDispatcherRun } from '../store/caller-attribution'
import { MemoryBuildStore } from '../store/memory'
import { manualClock } from '../testing/fixed'

const REPO = '/repos/origin'
const BASE = 'a'.repeat(40)
const WINDOW = 210_000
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

function harness(opts: { capacity?: number; ticketScanIntervalSeconds?: number } = {}) {
  const clock = manualClock()
  const store = new MemoryBuildStore({ clock })
  const tickets = new FakeTicketSource([])
  const forge = new FakeForge({})
  forge.seedBranch('main', BASE)
  const actions: string[] = []
  const observed: string[] = []
  const observeMs = new Map<string, number>()
  const forgeMs = new Map<string, number>()
  const onForge = new Map<string, () => Promise<void>>()
  const onLaunch = new Map<string, () => Promise<void>>()
  const remote = forge.remoteBranchSha.bind(forge)
  forge.remoteBranchSha = async (branch) => {
    const build = forgeRequestContext().build
    if (build !== undefined) {
      actions.push(`janitor:${build}`)
      const cost = forgeMs.get(build)
      if (cost !== undefined) clock.advance(cost)
      const hook = onForge.get(build)
      if (hook !== undefined) {
        onForge.delete(build)
        await hook()
      }
    }
    return remote(branch)
  }
  const workspaces: WorkspaceProvider = {
    name: 'remote-test',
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
        actions.push(`observe:${identity.workspaceRef}`)
        const cost = observeMs.get(identity.workspaceRef)
        if (cost !== undefined) clock.advance(cost)
        return { state: 'running' }
      },
    },
    async provision(input) {
      actions.push(`provision:${input.branch}`)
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
  const config = parseConfig(`
capacity = ${opts.capacity ?? 40}
ticketScanIntervalSeconds = ${opts.ticketScanIntervalSeconds ?? 60}

[tickets]
source = "file"
readyState = "Ready"
`)
  const ids = sequentialIds()
  const invoke = async (tickOpts: TickOpts = {}): Promise<TickReport> => {
    await store.ensureRepo(REPO)
    const dispatcher = new Dispatcher({
      store,
      tickets,
      workspaces,
      forge,
      config,
      repo: REPO,
      exec: async () => ({ stdout: `${BASE}\trefs/heads/main\n`, stderr: '', exitCode: 0 }),
      launchRunner: async (slug) => {
        actions.push(`launch:${slug}`)
        const hook = onLaunch.get(slug)
        if (hook !== undefined) {
          onLaunch.delete(slug)
          await hook()
        }
        await store.claimLease(slug, `${slug}-launched`, DAY)
        return 'scheduled'
      },
      ids,
      clock,
    })
    const deadlineAt = clock().getTime() + WINDOW
    const report = await dispatcher.tick({
      acceptNewWork: true,
      deadlineAt,
      ...tickOpts,
    })
    await dispatcher.drainProvisioning()
    clock.advance(1_000)
    return report
  }
  const append = <T extends EventType>(
    slug: string,
    type: T,
    payload: EventPayload<T>,
    actor = DISPATCHER,
  ) => store.append(slug, { actor, type, payload } as EventWrite)
  const latestPassState = async (): Promise<PassState | undefined> =>
    (await store.getRepoEvents(REPO)).findLast((e) => e.type === 'dispatcher.pass-state')
      ?.payload as PassState | undefined
  const place = (report: TickReport, name: string) =>
    report.places?.find((record) => record.place === name)
  return {
    clock,
    store,
    tickets,
    forge,
    actions,
    observed,
    observeMs,
    forgeMs,
    onForge,
    onLaunch,
    invoke,
    append,
    latestPassState,
    place,
  }
}

type Harness = ReturnType<typeof harness>

async function seedLeaf(
  h: Harness,
  slug: string,
  opts: {
    lease?: boolean
    openExec?: 'observable' | 'non-observable' | 'ended' | 'none'
    priority?: BuildPriority
    openSession?: boolean
  } = {},
): Promise<void> {
  const ref = { source: 'fake', id: `T-${slug}`, title: slug }
  h.tickets.add(ticket(ref.id, 'In Progress'))
  await h.store.createBuild({ slug, repo: REPO, ticket: ref, branch: `ab/${slug}` })
  await h.append(slug, 'build.created', {
    ticket: ref,
    repo: REPO,
    baseBranch: 'main',
  })
  if (opts.priority && opts.priority !== 'normal') {
    await h.append(
      slug,
      'build.priority-set',
      prioritySetPayload(opts.priority),
      humanActor('operator'),
    )
  }
  await h.append(slug, 'workspace.provisioned', {
    provider: 'remote-test',
    ref: `${slug}-g0`,
    path: '/remote/workspace',
    branch: `ab/${slug}`,
    base: { source: 'existing', sha: BASE },
  })
  await h.append(slug, 'spec.imported', { artifact: { kind: 'spec', rev: 0 }, ticket: ref })
  await h.append(slug, 'target.moved', { branch: 'main', sha: BASE })
  await h.append(slug, 'slot.admitted', {})
  await h.append(slug, 'runner.attached', { instance: `${slug}-runner`, host: 'remote' }, KERNEL)
  await h.append(slug, 'plan.started', { round: 1 }, KERNEL)
  if (opts.openSession) {
    await h.append(
      slug,
      'session.started',
      {
        session: `${slug}-sess-1`,
        phase: 'plan',
        role: 'planner',
        runner: 'claude',
        model: 'claude-sonnet-4-6',
      },
      KERNEL,
    )
  }
  const execMode = opts.openExec ?? 'ended'
  if (execMode === 'observable') {
    await h.append(slug, 'execution.started', {
      provider: 'remote-test',
      workspaceRef: `${slug}-g0`,
      instance: `${slug}-runner`,
      commandId: `${slug}-cmd`,
    })
  } else if (execMode === 'non-observable') {
    await h.append(slug, 'execution.started', {
      provider: 'remote-test',
      workspaceRef: `${slug}-g0`,
      instance: `${slug}-runner`,
    })
  } else if (execMode === 'ended') {
    await h.append(slug, 'execution.started', {
      provider: 'remote-test',
      workspaceRef: `${slug}-g0`,
      instance: `${slug}-runner`,
      commandId: `${slug}-cmd`,
    })
    await h.append(slug, 'execution.ended', {
      instance: `${slug}-runner`,
      workspaceRef: `${slug}-g0`,
      outcome: 'completed',
      exitCode: 0,
    })
  }
  if (opts.lease) await h.store.claimLease(slug, `${slug}-runner`, DAY)
}

async function seedQueuedLeaf(h: Harness, slug: string): Promise<void> {
  const ref = { source: 'fake', id: `T-${slug}`, title: slug }
  h.tickets.add(ticket(ref.id, 'In Progress'))
  await h.store.createBuild({ slug, repo: REPO, ticket: ref, branch: `ab/${slug}` })
  await h.append(slug, 'build.created', { ticket: ref, repo: REPO, baseBranch: 'main' })
  await h.append(slug, 'workspace.provisioned', {
    provider: 'remote-test',
    ref: `${slug}-g0`,
    path: '/remote/workspace',
    branch: `ab/${slug}`,
    base: { source: 'existing', sha: BASE },
  })
  await h.append(slug, 'spec.imported', { artifact: { kind: 'spec', rev: 0 }, ticket: ref })
  await h.append(slug, 'target.moved', { branch: 'main', sha: BASE })
  await h.append(slug, 'slot.admitted', {})
}

async function seedParkedWaiter(h: Harness, slug: string): Promise<void> {
  await seedLeaf(h, slug, { openExec: 'ended', lease: false })
  await h.append(
    slug,
    'escalation.raised',
    { id: `esc_${slug}`, phase: 'plan', source: 'agent', question: 'which way?' },
    KERNEL,
  )
  await h.append(
    slug,
    'escalation.answered',
    { id: `esc_${slug}`, answer: 'this way', resolution: 'guidance' },
    humanActor('operator'),
  )
}

describe('bounded pass priority queue (#1495)', () => {
  test('AC 9 continuation latency: completed phase launches next pass ahead of slow settlement and 35 parked builds', async () => {
    const h = harness({ capacity: 50 })
    // 35 parked waiting builds
    for (let i = 0; i < 35; i++) await seedParkedWaiter(h, `parked-${String(i).padStart(2, '0')}`)
    // Slow provider settlement (open observable execution + slow hand-backs)
    await seedLeaf(h, 'a-slow-exec', { lease: true, openExec: 'observable' })
    h.observeMs.set('a-slow-exec-g0', 60_000)
    await h.store.ensureRepo(REPO)
    for (let i = 0; i < 4; i++) {
      await h.store.appendRepo(REPO, {
        actor: DISPATCHER,
        type: 'ticket.handed-back',
        payload: {
          ticket: { source: 'fake', id: `T-hb-${i}` },
          build: `hb-${i}`,
          cause: 'abort',
          state: 'Ready',
          role: 'ready',
        },
      })
    }
    // Running build whose phase just completed
    await seedLeaf(h, 'z-cont', { lease: false, openExec: 'ended' })

    const report = await h.invoke({ acceptNewWork: false })
    expect(h.actions[0]).toBe('launch:z-cont')
    expect(h.actions.indexOf('launch:z-cont')).toBeLessThan(
      h.actions.indexOf('observe:a-slow-exec-g0'),
    )
    expect(h.place(report, 'continuations')).toMatchObject({ started: 1, finished: 1 })
  })

  test('AC 1 store-only settlement reveals continuations in Place 1 before slow Place 3 settlement', async () => {
    const h = harness({ capacity: 10 })
    await seedLeaf(h, 'a-slow-exec', { lease: true, openExec: 'observable' })
    h.observeMs.set('a-slow-exec-g0', 90_000)
    // Ended execution with an open session still recorded in store
    await seedLeaf(h, 'z-session-cont', { lease: false, openExec: 'ended', openSession: true })

    const report = await h.invoke({ acceptNewWork: false })
    const events = (await h.store.getEvents('z-session-cont')).map((e) => e.type)
    expect(events).toContain('session.ended')
    expect(h.place(report, 'store-settlement')).toMatchObject({ started: 1, finished: 1 })
    expect(h.place(report, 'continuations')).toMatchObject({ started: 1, finished: 1 })
    // Store-only settlement and continuation launch both ran ahead of slow Place 3 observation.
    expect(h.actions.indexOf('launch:z-session-cont')).toBeLessThan(
      h.actions.indexOf('observe:a-slow-exec-g0'),
    )
  })

  test('AC 1 expired non-observable lease relaunches in Place 2 continuations ahead of settlement and parked builds', async () => {
    const h = harness({ capacity: 10 })
    await seedLeaf(h, 'a-slow-exec', { lease: true, openExec: 'observable' })
    h.observeMs.set('a-slow-exec-g0', 90_000)
    await seedParkedWaiter(h, 'a-parked')
    // Non-observable open execution (no commandId) whose lease has expired
    await seedLeaf(h, 'z-expired-local', { lease: false, openExec: 'non-observable' })

    const report = await h.invoke({ acceptNewWork: false })
    // Place 2 kicks off replacement provisioning for the expired non-observable
    // lease ahead of slow Place 3 settlement and parked builds, then launches.
    expect(h.actions[0]).toBe('provision:ab/z-expired-local')
    expect(h.actions.indexOf('provision:ab/z-expired-local')).toBeLessThan(
      h.actions.indexOf('observe:a-slow-exec-g0'),
    )
    expect(h.actions).toContain('launch:z-expired-local')
    expect(h.place(report, 'continuations')).toMatchObject({ started: 1, finished: 1 })
  })

  test('AC 4 mid-pass signals: woken continuation and urgent build are served in same pass in priority order', async () => {
    const h = harness({ capacity: 10 })
    // Seed builds and settle pass 1 so pass 2 starts with a warm watermark.
    await seedLeaf(h, 'a-normal-1', { lease: true, openExec: 'none' })
    await seedLeaf(h, 'b-normal-2', { lease: true, openExec: 'none' })
    await seedLeaf(h, 'z-urgent', { lease: true, openExec: 'none', priority: 'urgent' })
    await seedLeaf(h, 'mid-cont', { lease: true, openExec: 'none' })
    await h.invoke({ acceptNewWork: false })
    h.actions.length = 0

    // Wake normal builds and an urgent build before pass 2: urgent must run
    // ahead of normal in Place 5 (`woken`), despite sorting later by slug.
    await h.append('a-normal-1', 'target.moved', { branch: 'main', sha: BASE })
    await h.append('b-normal-2', 'target.moved', { branch: 'main', sha: BASE })
    await h.append('z-urgent', 'target.moved', { branch: 'main', sha: BASE })

    // While Place 5 visits `z-urgent`, `mid-cont` finishes its phase mid-pass.
    h.onForge.set('z-urgent', async () => {
      await h.store.releaseLease('mid-cont', 'mid-cont-runner')
      await h.append('mid-cont', 'execution.started', {
        provider: 'remote-test',
        workspaceRef: 'mid-cont-g0',
        instance: 'mid-cont-runner',
      })
      await h.append('mid-cont', 'execution.ended', {
        instance: 'mid-cont-runner',
        workspaceRef: 'mid-cont-g0',
        outcome: 'completed',
        exitCode: 0,
      })
    })

    const report = await h.invoke({ acceptNewWork: false })
    const janitorVisits = h.actions.filter((a) => a.startsWith('janitor:'))
    expect(janitorVisits[0]).toBe('janitor:z-urgent')
    expect(h.actions).toContain('launch:mid-cont')
    // `mid-cont` preempted Place 5 (`woken`) before `a-normal-1` / `b-normal-2`
    expect(h.actions.indexOf('launch:mid-cont')).toBeLessThan(
      h.actions.indexOf('janitor:a-normal-1'),
    )
    expect(h.place(report, 'continuations')).toMatchObject({ started: 1, finished: 1 })
  })

  describe('AC 1 & AC 4 mixed mid-pass repository + build wakes (repo wake before build wake in same interval)', () => {
    test('Case A: paused -> unpaused mid-pass before a build wake serves both woken build and newly unpaused continuation in same pass', async () => {
      const h = harness({ capacity: 10 })
      await h.store.ensureRepo(REPO)
      await seedLeaf(h, 'a-woken', { lease: true, openExec: 'none' })
      await seedLeaf(h, 'b-other', { lease: true, openExec: 'none' })
      // Queued build held by repository pause (`heldByRepositoryPause`).
      await seedQueuedLeaf(h, 'c-paused-queued')
      // Start paused and settle pass 1.
      await h.store.appendRepo(REPO, {
        actor: humanActor('operator'),
        type: 'dispatcher.pause-set',
        payload: { enabled: true },
      })
      await h.invoke({ acceptNewWork: false })
      expect(h.actions).not.toContain('launch:c-paused-queued')
      h.actions.length = 0

      // Wake `a-woken` for pass 2; while `a-woken`'s janitor visit runs,
      // append repo wake (`pause-set: false`) BEFORE a build wake (`b-other`)
      // in the same interval so `feed.builds` is non-empty.
      await h.append('a-woken', 'target.moved', { branch: 'main', sha: BASE })
      let unpauseSeq = 0
      h.onForge.set('a-woken', async () => {
        unpauseSeq = (
          await h.store.appendRepo(REPO, {
            actor: humanActor('operator'),
            type: 'dispatcher.pause-set',
            payload: { enabled: false },
          })
        ).seq
        await h.append('b-other', 'target.moved', { branch: 'main', sha: BASE })
      })

      await h.invoke({ acceptNewWork: false })
      expect(h.actions).toContain('launch:c-paused-queued')
      expect(h.actions).toContain('janitor:b-other')
      expect((await h.latestPassState())?.repositoryWakeSeq).toBe(unpauseSeq)
    })

    test('Case B: unpaused -> paused mid-pass before a build wake halts further launches while keeping woken bookkeeping', async () => {
      const h = harness({ capacity: 10 })
      await h.store.ensureRepo(REPO)
      await seedQueuedLeaf(h, 'a-queued')
      await seedQueuedLeaf(h, 'b-queued')
      await seedLeaf(h, 'c-woken', { lease: true, openExec: 'none' })

      // While `a-queued` launches, append repo pause BEFORE build wake (`c-woken`).
      h.onLaunch.set('a-queued', async () => {
        await h.store.appendRepo(REPO, {
          actor: humanActor('operator'),
          type: 'dispatcher.pause-set',
          payload: { enabled: true },
        })
        await h.append('c-woken', 'target.moved', { branch: 'main', sha: BASE })
      })

      await h.invoke({ acceptNewWork: false })
      expect(h.actions).toContain('launch:a-queued')
      expect(h.actions).not.toContain('launch:b-queued')
      expect(h.actions).toContain('janitor:c-woken')
    })

    test('Case C: intake disabled -> enabled mid-pass before a build wake refreshes tickAcceptsNewWork and claims in Place 10 same pass', async () => {
      const h = harness({ capacity: 10 })
      await h.store.ensureRepo(REPO)
      await seedLeaf(h, 'a-woken', { lease: true, openExec: 'none' })
      await seedLeaf(h, 'b-other', { lease: true, openExec: 'none' })
      await h.store.appendRepo(REPO, {
        actor: humanActor('operator'),
        type: 'dispatcher.intake-set',
        payload: { enabled: false },
      })
      await h.invoke({ acceptNewWork: false })
      h.actions.length = 0

      h.tickets.add(ticket('READY-MIDPASS'))
      await h.append('a-woken', 'target.moved', { branch: 'main', sha: BASE })
      h.onForge.set('a-woken', async () => {
        await h.store.appendRepo(REPO, {
          actor: humanActor('operator'),
          type: 'dispatcher.intake-set',
          payload: { enabled: true },
        })
        await h.append('b-other', 'target.moved', { branch: 'main', sha: BASE })
      })

      // Pass starts with `acceptNewWork: false` matching `intake-set { enabled: false }`,
      // as `cli/dispatch.ts` supplies.
      const report = await h.invoke({ acceptNewWork: false })
      expect(h.tickets.claims).toContain('READY-MIDPASS')
      expect(report.dispatched).toBe(1)
    })
  })

  test('AC 1 & AC 3 ticket waits run in Place 4 before floor even when intake is off, respect interval cadence, and allow first item past half-time-left', async () => {
    const h = harness({ capacity: 10, ticketScanIntervalSeconds: 60 })
    // Seed a waiting build waiting on blocker ticket T-BLOCKER (still open).
    h.tickets.add(ticket('T-BLOCKER', 'In Progress'))
    await seedLeaf(h, 'waiter-1', { lease: false, openExec: 'ended' })
    await h.append(
      'waiter-1',
      'wait.requested',
      {
        id: 'wait-1',
        phase: 'plan',
        round: 1,
        tickets: ['T-BLOCKER'],
        reason: 'blocked on T-BLOCKER',
      },
      agentActor('planner', 'sess-1'),
    )
    await h.append(
      'waiter-1',
      'escalation.raised',
      {
        id: 'esc-wait-1',
        phase: 'plan',
        source: 'agent',
        question: 'Waiting on T-BLOCKER',
      },
      KERNEL,
    )
    await h.append('waiter-1', 'wait.entered', {
      id: 'wait-1',
      escalation: 'esc-wait-1',
      tickets: [{ source: 'fake', id: 'T-BLOCKER' }],
      reason: 'blocked on T-BLOCKER',
      question: 'Waiting on T-BLOCKER',
    })

    // Also add a slow pre-floor settlement item that advances past half-time-left
    // (60 s > 52.5 s) while staying before `floorAt` (105 s), and verify Place 4
    // still runs its first item!
    await seedLeaf(h, 'a-slow-exec', { lease: true, openExec: 'observable' })
    h.observeMs.set('a-slow-exec-g0', 60_000)

    let trackerReads = 0
    let depListMs = 0
    const origDepStates = h.tickets.dependencyStates.bind(h.tickets)
    h.tickets.dependencyStates = async (ids) => {
      trackerReads++
      if (depListMs > 0) h.clock.advance(depListMs)
      return origDepStates(ids)
    }

    // Pass 1: intake is OFF (`acceptNewWork: false`), Place 4 checks waits and records `waitsCheckedAt`.
    await h.invoke({ acceptNewWork: false })
    expect(trackerReads).toBe(1)
    const checkedAt = (await h.latestPassState())?.waitsCheckedAt
    expect(checkedAt).toBeDefined()

    // Pass 2 (within 60 s interval): zero tracker reads for T-BLOCKER.
    h.observeMs.delete('a-slow-exec-g0')
    h.clock.advance(10_000)
    await h.invoke({ acceptNewWork: false })
    expect(trackerReads).toBe(1)

    // Pass 3 (past 60 s interval, blocker resolved): Place 3 advances to 60 s,
    // Place 4 starts at 60 s (half-time-left before floorAt 105 s is 82.5 s),
    // and dependencyStates takes 30 s -> now is 90 s (> 82.5 s, still < 105 s).
    // Place 4's first-item exemption still starts and finishes the release.
    h.observeMs.set('a-slow-exec-g0', 60_000)
    h.tickets.add({ ...ticket('T-BLOCKER', 'Done'), resolved: true })
    depListMs = 30_000
    h.clock.advance(60_000)
    const pass3 = await h.invoke({ acceptNewWork: false })
    expect(trackerReads).toBe(2)
    expect(h.place(pass3, 'waits')).toMatchObject({ started: 1, finished: 1 })
    const events = (await h.store.getEvents('waiter-1')).map((e) => e.type)
    expect(events).toContain('wait.ended')
  })

  test('ordinary intake polls mid-pass wakes between ready ticket preparations and stops on mid-pass pause or intake disable', async () => {
    for (const signal of ['pause', 'intake-off'] as const) {
      const h = harness({ capacity: 10 })
      await h.store.ensureRepo(REPO)
      h.tickets.add(ticket('READY-1'))
      h.tickets.add(ticket('READY-2'))

      let wakeHeadReads = 0
      const origWakeHead = h.store.getRepoWakeHead.bind(h.store)
      h.store.getRepoWakeHead = async (repo) => {
        wakeHeadReads++
        return origWakeHead(repo)
      }

      const origClaim = h.tickets.claim.bind(h.tickets)
      h.tickets.claim = async (id) => {
        const claimed = await origClaim(id)
        if (id === 'READY-1') {
          await h.store.appendRepo(
            REPO,
            signal === 'pause'
              ? {
                  actor: humanActor('operator'),
                  type: 'dispatcher.pause-set',
                  payload: { enabled: true },
                }
              : {
                  actor: humanActor('operator'),
                  type: 'dispatcher.intake-set',
                  payload: { enabled: false },
                },
          )
        }
        return claimed
      }

      const report = await h.invoke({ acceptNewWork: true })
      expect(report.dispatched).toBe(1)
      expect(h.tickets.claims).toEqual(['READY-1'])
      // At least pass-start + post-READY-1 mid-pass poll.
      expect(wakeHeadReads).toBeGreaterThanOrEqual(2)
    }
  })

  test('mid-pass pause during first manual start request halts the second start request', async () => {
    const h = harness({ capacity: 10 })
    await h.store.ensureRepo(REPO)
    h.tickets.add(ticket('START-A'))
    h.tickets.add(ticket('START-B'))
    for (const id of ['START-A', 'START-B']) {
      await h.store.appendRepo(REPO, {
        actor: humanActor('operator'),
        type: 'ticket.start-requested',
        payload: { ticket: { source: 'fake', id }, priority: 'manual' },
      })
    }

    const lookedUp: string[] = []
    const origGet = h.tickets.get.bind(h.tickets)
    h.tickets.get = async (id) => {
      lookedUp.push(id)
      return origGet(id)
    }
    const origClaim = h.tickets.claim.bind(h.tickets)
    h.tickets.claim = async (id) => {
      const claimed = await origClaim(id)
      if (id === 'START-A') {
        await h.store.appendRepo(REPO, {
          actor: humanActor('operator'),
          type: 'dispatcher.pause-set',
          payload: { enabled: true },
        })
      }
      return claimed
    }

    const report = await h.invoke({ acceptNewWork: true })
    expect(report.dispatched).toBe(1)
    expect(h.tickets.claims).toEqual(['START-A'])
    expect(lookedUp).toContain('START-A')
    expect(lookedUp).not.toContain('START-B')
  })

  test('unchanged parked ticket waits incur zero per-waiter reads inside cadence while newly woken wait.requested is serviced immediately', async () => {
    const h = harness({ capacity: 10, ticketScanIntervalSeconds: 60 })
    await h.store.ensureRepo(REPO)
    // Verify webhook delivery so forge safety polls stay on their 15 min
    // cadence and idle passes exercise the waits cadence gate in isolation.
    await h.store.appendRepo(REPO, {
      actor: { kind: 'ingester', source: 'github-webhook' },
      type: 'forge.webhook-received',
      payload: { forge: 'github', event: 'push', deliveryId: 'verified' },
    })
    h.tickets.add(ticket('T-BLOCKER', 'In Progress'))
    h.tickets.add(ticket('T-NEW-BLOCKER', 'In Progress'))
    for (let i = 0; i < 5; i++) {
      const slug = `parked-wait-${i}`
      await seedLeaf(h, slug, { lease: false, openExec: 'ended' })
      await h.append(
        slug,
        'wait.requested',
        {
          id: `wait-${i}`,
          phase: 'plan',
          round: 1,
          tickets: ['T-BLOCKER'],
          reason: 'blocked on T-BLOCKER',
        },
        agentActor('planner', `sess-${i}`),
      )
      await h.append(
        slug,
        'escalation.raised',
        {
          id: `esc-wait-${i}`,
          phase: 'plan',
          source: 'agent',
          question: 'Waiting on T-BLOCKER',
        },
        KERNEL,
      )
      await h.append(slug, 'wait.entered', {
        id: `wait-${i}`,
        escalation: `esc-wait-${i}`,
        tickets: [{ source: 'fake', id: 'T-BLOCKER' }],
        reason: 'blocked on T-BLOCKER',
        question: 'Waiting on T-BLOCKER',
      })
    }

    // Pass 1: settles initial full sweep and records `waitsCheckedAt`.
    await h.invoke({ acceptNewWork: false })
    const checkedAt = (await h.latestPassState())?.waitsCheckedAt
    expect(checkedAt).toBeDefined()

    const getBuildSlugs: string[] = []
    const origGetBuild = h.store.getBuild.bind(h.store)
    h.store.getBuild = async (slug) => {
      getBuildSlugs.push(slug)
      return origGetBuild(slug)
    }
    const depIds: string[] = []
    const origDepStates = h.tickets.dependencyStates.bind(h.tickets)
    h.tickets.dependencyStates = async (ids) => {
      depIds.push(...ids)
      return origDepStates(ids)
    }
    let repoWrites = 0
    const origAppendRepo = h.store.appendRepo.bind(h.store)
    h.store.appendRepo = async (repo, event) => {
      repoWrites++
      return origAppendRepo(repo, event)
    }

    // Pass 2 (10 s later, inside 60 s cadence): zero per-waiter getBuild reads,
    // zero dependencyStates reads, zero pass-state writes; waitsCheckedAt kept.
    h.clock.advance(10_000)
    await h.invoke({ acceptNewWork: false })
    expect(getBuildSlugs).toEqual([])
    expect(depIds).toEqual([])
    expect(repoWrites).toBe(0)
    expect((await h.latestPassState())?.waitsCheckedAt).toBe(checkedAt)

    // Pass 3 (still inside 60 s cadence): a brand-new `wait.requested` on
    // `waiter-new` is serviced immediately without reading the 5 unchanged waits
    // or polling their `T-BLOCKER`.
    await seedLeaf(h, 'waiter-new', { lease: false, openExec: 'ended' })
    await h.append(
      'waiter-new',
      'wait.requested',
      {
        id: 'wait-new',
        phase: 'plan',
        round: 1,
        tickets: ['T-NEW-BLOCKER'],
        reason: 'blocked on T-NEW-BLOCKER',
      },
      agentActor('planner', 'sess-new'),
    )
    getBuildSlugs.length = 0
    depIds.length = 0
    h.clock.advance(5_000)
    await h.invoke({ acceptNewWork: false })
    expect(depIds).not.toContain('T-BLOCKER')
    expect(getBuildSlugs.every((slug) => slug === 'waiter-new')).toBe(true)
    expect(getBuildSlugs).toContain('waiter-new')
    const newEvents = (await h.store.getEvents('waiter-new')).map((e) => e.type)
    expect(newEvents).toContain('wait.entered')
    expect((await h.latestPassState())?.waitsCheckedAt).toBe(checkedAt)
  })

  test('slow per-build hydration in Place 4 services bounded chunks and releases all completed waits across fresh passes without starvation', async () => {
    const h = harness({ capacity: 10, ticketScanIntervalSeconds: 60 })
    await h.store.ensureRepo(REPO)
    await h.store.appendRepo(REPO, {
      actor: { kind: 'ingester', source: 'github-webhook' },
      type: 'forge.webhook-received',
      payload: { forge: 'github', event: 'push', deliveryId: 'verified' },
    })
    h.tickets.add(ticket('T-DONE-BLOCKER', 'In Progress'))
    // 20 waits at 6 s per backing getBuild = 120 s > floorAt (105 s), so
    // unchunked batch hydration would starve at started=0, carried=20 forever.
    const total = 20
    for (let i = 0; i < total; i++) {
      const slug = `waiter-${String(i).padStart(3, '0')}`
      await seedLeaf(h, slug, { lease: false, openExec: 'ended' })
      await h.append(
        slug,
        'wait.requested',
        {
          id: `wait-${i}`,
          phase: 'plan',
          round: 1,
          tickets: ['T-DONE-BLOCKER'],
          reason: 'blocked on T-DONE-BLOCKER',
        },
        agentActor('planner', `sess-${i}`),
      )
      await h.append(
        slug,
        'escalation.raised',
        {
          id: `esc-wait-${i}`,
          phase: 'plan',
          source: 'agent',
          question: 'Waiting on T-DONE-BLOCKER',
        },
        KERNEL,
      )
      await h.append(slug, 'wait.entered', {
        id: `wait-${i}`,
        escalation: `esc-wait-${i}`,
        tickets: [{ source: 'fake', id: 'T-DONE-BLOCKER' }],
        reason: 'blocked on T-DONE-BLOCKER',
        question: 'Waiting on T-DONE-BLOCKER',
      })
    }

    // Settle initial pass-state so Places 1-3 are idle and Place 4 runs on the
    // cadence scan, then resolve T-DONE-BLOCKER and advance to the cadence boundary.
    await h.invoke({ acceptNewWork: false })
    h.tickets.add({ ...ticket('T-DONE-BLOCKER', 'Done'), resolved: true })
    h.clock.advance(60_000)

    // Simulate 6 s per backing getBuild in the `waits` place (20 * 6 s = 120 s > floorAt 105 s).
    const inWaitsPlace = () => {
      const caller = currentStoreCaller()
      return caller?.kind === 'dispatcher' && caller.stage === 'waits'
    }
    let getBuildMs = 6_000
    const origGetBuild = h.store.getBuild.bind(h.store)
    h.store.getBuild = async (slug) => {
      if (getBuildMs > 0 && inWaitsPlace()) h.clock.advance(getBuildMs)
      return origGetBuild(slug)
    }
    let depCalls = 0
    const origDepStates = h.tickets.dependencyStates.bind(h.tickets)
    h.tickets.dependencyStates = async (ids) => {
      depCalls++
      return origDepStates(ids)
    }
    const runWaitsPass = () =>
      withDispatcherRun('waits-progress', () => h.invoke({ acceptNewWork: false }))

    const releasedCount = async () => {
      let count = 0
      for (let i = 0; i < total; i++) {
        const slug = `waiter-${String(i).padStart(3, '0')}`
        const events = await h.store.getEvents(slug)
        if (events.some((e) => e.type === 'wait.ended')) count++
      }
      return count
    }

    // Pass 1 must make immediate release progress (not stall at started=0, carried=120)
    // and query the shared blocker only once across chunks.
    const pass1 = await runWaitsPass()
    const waits1 = h.place(pass1, 'waits')
    expect(waits1).toBeDefined()
    expect(waits1!.started).toBeGreaterThan(0)
    expect(waits1!.finished).toBe(waits1!.started)
    expect(waits1!.carried).toBeLessThan(total)
    expect(depCalls).toBe(1)
    const afterPass1 = await releasedCount()
    expect(afterPass1).toBe(waits1!.finished)

    // Subsequent fresh passes drain all remaining waiters to completion without starvation.
    let prev = afterPass1
    for (let p = 2; p <= 6 && prev < total; p++) {
      depCalls = 0
      const pass = await runWaitsPass()
      const waits = h.place(pass, 'waits')
      expect(waits?.finished).toBeGreaterThan(0)
      expect(depCalls).toBe(1)
      const nowReleased = await releasedCount()
      expect(nowReleased).toBeGreaterThan(prev)
      prev = nowReleased
    }
    expect(prev).toBe(total)

    // Extreme single-read latency (60 s > half-time-left 52.5 s, still < floorAt 105 s):
    // first waiter still hydrates, releases via first-item exemption, and carries the rest.
    getBuildMs = 0
    h.tickets.add(ticket('T-SLOW-BLOCKER', 'In Progress'))
    for (let i = 0; i < 3; i++) {
      const slug = `slow-waiter-${i}`
      await seedLeaf(h, slug, { lease: false, openExec: 'ended' })
      await h.append(
        slug,
        'wait.requested',
        {
          id: `slow-wait-${i}`,
          phase: 'plan',
          round: 1,
          tickets: ['T-SLOW-BLOCKER'],
          reason: 'blocked on T-SLOW-BLOCKER',
        },
        agentActor('planner', `slow-sess-${i}`),
      )
      await h.append(
        slug,
        'escalation.raised',
        {
          id: `esc-slow-${i}`,
          phase: 'plan',
          source: 'agent',
          question: 'Waiting on T-SLOW-BLOCKER',
        },
        KERNEL,
      )
      await h.append(slug, 'wait.entered', {
        id: `slow-wait-${i}`,
        escalation: `esc-slow-${i}`,
        tickets: [{ source: 'fake', id: 'T-SLOW-BLOCKER' }],
        reason: 'blocked on T-SLOW-BLOCKER',
        question: 'Waiting on T-SLOW-BLOCKER',
      })
    }
    await runWaitsPass()
    h.tickets.add({ ...ticket('T-SLOW-BLOCKER', 'Done'), resolved: true })
    getBuildMs = 60_000
    h.clock.advance(60_000)
    const slowPass = await runWaitsPass()
    expect(h.place(slowPass, 'waits')).toMatchObject({ started: 1, finished: 1, carried: 2 })
    expect((await h.store.getEvents('slow-waiter-0')).some((e) => e.type === 'wait.ended')).toBe(
      true,
    )
    expect((await h.store.getEvents('slow-waiter-1')).some((e) => e.type === 'wait.ended')).toBe(
      false,
    )
  })

  test('AC 4 mid-pass priority change repositions unvisited fresh wakes while preserving carried-first and tier arrival order', async () => {
    const h = harness({ capacity: 10 })
    // Seed builds and settle pass 1 so pass 2 starts with a warm watermark.
    await seedLeaf(h, 'p1-slow', { lease: true, openExec: 'none', priority: 'urgent' })
    await seedLeaf(h, 'carried-1', { lease: true, openExec: 'none', priority: 'low' })
    await seedLeaf(h, 'carried-2', { lease: true, openExec: 'none', priority: 'low' })
    await seedLeaf(h, 'u-existing', { lease: true, openExec: 'none', priority: 'urgent' })
    await seedLeaf(h, 'h-demote', { lease: true, openExec: 'none', priority: 'high' })
    await seedLeaf(h, 'n-first', { lease: true, openExec: 'none' })
    await seedLeaf(h, 'n-second', { lease: true, openExec: 'none' })
    await seedLeaf(h, 'n-promote', { lease: true, openExec: 'none' })
    await h.invoke({ acceptNewWork: false })
    h.actions.length = 0

    // Pass 2: `p1-slow` consumes past half-time-left in Place 5 (`woken`), carrying
    // `carried-1` and `carried-2` into `placePending.woken`.
    await h.append('p1-slow', 'target.moved', { branch: 'main', sha: BASE })
    await h.append('carried-1', 'target.moved', { branch: 'main', sha: BASE })
    await h.append('carried-2', 'target.moved', { branch: 'main', sha: BASE })
    h.forgeMs.set('p1-slow', 60_000)
    await h.invoke({ acceptNewWork: false })
    expect((await h.latestPassState())?.placePending?.woken).toEqual(['carried-1', 'carried-2'])
    h.forgeMs.clear()
    h.actions.length = 0

    // Before pass 3, wake fresh builds across priority tiers.
    await h.append('u-existing', 'target.moved', { branch: 'main', sha: BASE })
    await h.append('h-demote', 'target.moved', { branch: 'main', sha: BASE })
    await h.append('n-first', 'target.moved', { branch: 'main', sha: BASE })
    await h.append('n-second', 'target.moved', { branch: 'main', sha: BASE })
    await h.append('n-promote', 'target.moved', { branch: 'main', sha: BASE })

    // While Place 5 visits `carried-1`, change priorities of already-queued
    // unvisited fresh wakes and re-wake `n-first` at its existing normal tier:
    // - `n-promote` promoted normal -> urgent (must jump ahead of `n-first`/`n-second`,
    //   stay behind unvisited carried `carried-2` and earlier urgent `u-existing`);
    // - `h-demote` demoted high -> low (must move behind `n-first`/`n-second`);
    // - `n-first` gets a same-priority wake (must stay ahead of `n-second`).
    h.onForge.set('carried-1', async () => {
      await h.append(
        'n-promote',
        'build.priority-set',
        prioritySetPayload('urgent'),
        humanActor('operator'),
      )
      await h.append(
        'h-demote',
        'build.priority-set',
        prioritySetPayload('low'),
        humanActor('operator'),
      )
      await h.append('n-first', 'target.moved', { branch: 'main', sha: BASE })
    })

    const report = await h.invoke({ acceptNewWork: false })
    expect(h.place(report, 'woken')).toMatchObject({ started: 7, finished: 7, carried: 0 })
    const visits = h.actions.filter((a) => a.startsWith('janitor:'))
    expect(visits.slice(0, 7)).toEqual([
      'janitor:carried-1',
      'janitor:carried-2',
      'janitor:u-existing',
      'janitor:n-promote',
      'janitor:n-first',
      'janitor:n-second',
      'janitor:h-demote',
    ])
  })

  test('mid-pass GitHub webhook signal settles a merged PR build in the same running pass (#1497)', async () => {
    const h = harness({ capacity: 10 })
    const headSha = 'b'.repeat(40)
    const squashSha = 'c'.repeat(40)
    await seedLeaf(h, 'a-busy', { lease: true, openExec: 'none' })

    // Seed a settled open-PR build waiting only on the forge.
    const prTicket = { source: 'fake', id: 'T-b-pr', title: 'b-pr' }
    h.tickets.add(ticket(prTicket.id, 'In Progress'))
    await h.store.createBuild({ slug: 'b-pr', repo: REPO, ticket: prTicket, branch: 'ab/b-pr' })
    await h.append('b-pr', 'build.created', { ticket: prTicket, repo: REPO, baseBranch: 'main' })
    await h.append('b-pr', 'workspace.provisioned', {
      provider: 'remote-test',
      ref: 'b-pr-g0',
      path: '/remote/workspace',
      branch: 'ab/b-pr',
      base: { source: 'existing', sha: BASE },
    })
    await h.append('b-pr', 'spec.imported', {
      artifact: { kind: 'spec', rev: 0 },
      ticket: prTicket,
    })
    await h.append('b-pr', 'target.moved', { branch: 'main', sha: BASE })
    await h.append('b-pr', 'slot.admitted', {})
    await h.append('b-pr', 'runner.attached', { instance: 'b-pr-1', host: 'remote' }, KERNEL)
    await h.append('b-pr', 'execution.started', {
      provider: 'remote-test',
      workspaceRef: 'b-pr-g0',
      instance: 'b-pr-1',
    })
    await h.append(
      'b-pr',
      'plan.completed',
      { round: 1, artifact: { kind: 'plan', rev: 0 } },
      agentActor('planner', 'b-pr-s1'),
    )
    await h.append(
      'b-pr',
      'plan-review.verdict',
      { round: 1, verdict: 'approve', findings: [], artifact: { kind: 'plan-review', rev: 0 } },
      agentActor('plan-reviewer', 'b-pr-s2'),
    )
    await h.append(
      'b-pr',
      'implement.completed',
      {
        round: 1,
        commits: { base: BASE, head: headSha },
        artifact: { kind: 'implement-notes', rev: 0 },
      },
      agentActor('implementer', 'b-pr-s3'),
    )
    await h.append(
      'b-pr',
      'code-review.verdict',
      { round: 1, verdict: 'approve', findings: [], artifact: { kind: 'code-review', rev: 0 } },
      agentActor('code-reviewer', 'b-pr-s4'),
    )
    await h.append('b-pr', 'pr.opened', {
      pr: { number: 7, url: 'https://fake.forge/pr/7', headSha },
    })
    const finalized = await h.append(
      'b-pr',
      'finalize.completed',
      { pr: { number: 7, url: 'https://fake.forge/pr/7', headSha } },
      KERNEL,
    )
    await h.append('b-pr', 'pipeline.settled', { cycle: finalized.seq })
    await h.append('b-pr', 'execution.ended', {
      instance: 'b-pr-1',
      workspaceRef: 'b-pr-g0',
      outcome: 'completed',
      exitCode: 0,
    })
    h.forge.setPrState(7, { state: 'open', mergeable: true })

    // Record a verified webhook ping and settle pass 1 so pass 2 starts warm
    // and `b-pr` is not due for a safety poll.
    await h.store.ensureRepo(REPO)
    await h.store.appendRepo(REPO, {
      actor: { kind: 'ingester', source: 'github-webhook' },
      type: 'forge.webhook-received',
      payload: { forge: 'github', event: 'ping', deliveryId: 'd-init' },
    })
    await h.invoke({ acceptNewWork: false })
    await h.invoke({ acceptNewWork: false })
    h.actions.length = 0

    // Before pass 2: wake `a-busy` and hold a live repository lease (as a running
    // hosted pass does when the webhook endpoint skips triggering).
    await h.append('a-busy', 'target.moved', { branch: 'main', sha: BASE })
    expect(await h.store.claimRepoLease(REPO, 'running-pass', 60_000)).toBe(true)

    // Mid-pass: while `a-busy` is being visited (after pass 2 already read its
    // initial wake head and planned `janitorPlan`), PR #7 merges and GitHub
    // delivers the webhook signal.
    h.onForge.set('a-busy', async () => {
      h.forge.setPrState(7, { state: 'merged', sha: squashSha, headSha })
      const delivered = await signalGitHubDelivery(h.store, REPO, {
        event: 'pull_request',
        deliveryId: 'd-mid-merge',
        payload: {
          action: 'closed',
          pull_request: { number: 7, head: { sha: headSha } },
        },
      })
      expect(delivered.signaled).toEqual(['b-pr'])
    })

    await h.invoke({ acceptNewWork: false })
    const bPrEvents = (await h.store.getEvents('b-pr')).map((event) => event.type)
    expect(bPrEvents).toContain('forge.signaled')
    expect(bPrEvents).toContain('pr.merged')
    expect(bPrEvents).toContain('build.completed')
  })
})
