/**
 * GitHub #1452: a verify session left open after its agent recorded
 * `verify.completed` outlived its execution and held the leaf's landing
 * decision ("session … is still open") with a clean, mergeable PR. The
 * dispatcher now settles an ended execution's open sessions in place, without
 * a runner. In-memory: memory store, fakes, logical workspaces, manual clock.
 */
import { describe, expect, test } from 'bun:test'
import { parseConfig } from '../config/load'
import type { EventWrite } from '../events/catalog'
import { DISPATCHER, KERNEL, agentActor, humanActor, type Actor } from '../events/envelope'
import type { EventPayload, EventType } from '../events/payloads'
import { sequentialIds } from '../ids'
import { decideNextFromFacts } from '../kernel/engine'
import { FakeForge } from '../ports/forge/fake'
import { FakeTicketSource } from '../ports/tickets/fake'
import { FakeWorkspaceProvider } from '../ports/workspace/fake'
import { Dispatcher } from '../processes/dispatcher'
import { MemoryBuildStore } from '../store/memory'
import { detailFromFacts, projectBuildDecision } from '../cli/status'
import {
  BUILD_EFFECTIVE_CONFIG_ARTIFACT,
  effectiveBuildConfigContent,
} from '../processes/build-execution-state'
import { readBuildFacts } from '../store/reduced-reads'
import { manualClock } from '../testing/fixed'

const REPO = '/repos/origin'
const SLUG = 'link-merges-keep'
const TICKET = 'T-1452'
const sha = (c: string) => c.repeat(40)
const BASE = sha('a')
const HEAD = sha('b')
const handle = {
  version: 1 as const,
  runner: 'claude',
  nativeId: 'native',
  host: 'worker',
  workspacePath: `/ws/ab/${SLUG}`,
}

const CONFIG = parseConfig(`
[verify]
steps = ["acceptance"]

[verify.acceptance]
kind = "agent"
skill = "verify-acceptance"

[tickets]
source = "file"
readyState = "Ready"
`)

function harness() {
  const clock = manualClock()
  const store = new MemoryBuildStore({ clock })
  const tickets = new FakeTicketSource([])
  const forge = new FakeForge({})
  forge.seedBranch('main', BASE)
  const launches: string[] = []
  const dispatcher = new Dispatcher({
    store,
    tickets,
    workspaces: new FakeWorkspaceProvider({
      root: '/ws',
      mode: 'logical',
      base: { source: 'remote', sha: BASE },
    }),
    forge,
    config: CONFIG,
    repo: REPO,
    exec: async () => ({ stdout: `${BASE}\trefs/heads/main\n`, stderr: '', exitCode: 0 }),
    launchRunner: async (slug) => {
      launches.push(slug)
      return 'scheduled'
    },
    ids: sequentialIds(),
    clock,
  })
  const append = <T extends EventType>(type: T, payload: EventPayload<T>, actor: Actor = KERNEL) =>
    store.append(SLUG, { actor, type, payload } as EventWrite)
  const events = () => store.getEvents(SLUG)
  const tick = () => dispatcher.tick({ acceptNewWork: false })
  return { store, tickets, forge, launches, append, events, tick }
}
type Harness = ReturnType<typeof harness>

/** Plan through code review; `review` decides round 1's code review. */
async function seed(h: Harness, review: 'approve' | 'revise') {
  await h.tickets.create({ title: SLUG, body: 'body', labels: [] }, { requestedId: TICKET })
  const ticket = { source: 'fake', id: TICKET, title: SLUG }
  await h.store.createBuild({ slug: SLUG, repo: REPO, ticket, branch: `ab/${SLUG}` })
  await h.append('build.created', { ticket, repo: REPO, baseBranch: 'main' }, DISPATCHER)
  await h.append(
    'workspace.provisioned',
    {
      provider: 'fake',
      ref: `/ws/ab/${SLUG}`,
      branch: `ab/${SLUG}`,
      base: { source: 'remote', sha: BASE },
    },
    DISPATCHER,
  )
  await h.append('spec.imported', { artifact: { kind: 'spec', rev: 0 }, ticket }, DISPATCHER)
  await h.append('target.moved', { branch: 'main', sha: BASE }, DISPATCHER)
  await h.store.putArtifact(SLUG, {
    kind: BUILD_EFFECTIVE_CONFIG_ARTIFACT,
    content: effectiveBuildConfigContent(CONFIG),
  })
  await h.append('runner.attached', { instance: 'runner-1', host: 'worker' })
  await h.append(
    'execution.started',
    { provider: 'fake', workspaceRef: `/ws/ab/${SLUG}`, instance: 'runner-1' },
    DISPATCHER,
  )
  await h.append('plan.started', { round: 1 })
  await h.append(
    'plan.completed',
    { round: 1, artifact: { kind: 'plan', rev: 0 } },
    agentActor('plan', 's_plan'),
  )
  await h.append('plan-review.started', { round: 1 })
  await h.append(
    'plan-review.verdict',
    { round: 1, verdict: 'approve', findings: [], artifact: { kind: 'plan-review', rev: 0 } },
    agentActor('plan-review', 's_plan_review'),
  )
  await h.append('implement.started', { round: 1 })
  await h.append(
    'implement.completed',
    {
      round: 1,
      commits: { base: BASE, head: HEAD },
      artifact: { kind: 'implement-notes', rev: 0 },
    },
    agentActor('implement', 's_implement'),
  )
  await h.append('code-review.started', { round: 1 })
  await h.append(
    'code-review.verdict',
    {
      round: 1,
      verdict: review,
      findings:
        review === 'approve'
          ? []
          : [{ id: 'f_1', severity: 'blocking', summary: 'fix it', persists: [] }],
      artifact: { kind: 'code-review', rev: 0 },
    },
    agentActor('code-review', 's_review'),
  )
}

const endExecution = (h: Harness, exitCode: number) =>
  h.append(
    'execution.ended',
    { instance: 'runner-1', workspaceRef: `/ws/ab/${SLUG}`, outcome: 'completed', exitCode },
    DISPATCHER,
  )

const facts = async (h: Harness) => (await readBuildFacts(h.store, SLUG)).value

/** Implement round 2 is running in a session with a native handle. */
async function openImplementRound2(h: Harness) {
  await seed(h, 'revise')
  await h.append('implement.started', { round: 2 })
  await h.append('session.started', {
    session: 's_implement_2',
    role: 'implement',
    runner: 'claude',
    phase: 'implement',
    round: 2,
  })
  await h.append('session.native-handle-recorded', {
    session: 's_implement_2',
    phase: 'implement',
    round: 2,
    handle,
  })
}

const sessionEvents = async (h: Harness) =>
  (await h.events()).filter((e) => e.type === 'session.suspended' || e.type === 'session.ended')

describe('sessions an ended execution left open (#1452)', () => {
  test('a finished verify session no longer holds the landing decision', async () => {
    const h = harness()
    await seed(h, 'approve')
    // The observed sequence: the acceptance agent reports, the bracket never
    // closes, finalize runs and ends, and the execution ends.
    await h.append('verify.started', { step: 'acceptance', attempt: 1 })
    await h.append('session.started', {
      session: 's_acceptance',
      role: 'verify-acceptance',
      runner: 'claude',
      phase: 'verify:acceptance',
      round: 1,
    })
    await h.append(
      'verify.completed',
      { step: 'acceptance', attempt: 1, outcome: 'pass' },
      agentActor('verify-acceptance', 's_acceptance'),
    )
    await h.append('finalize.started', {})
    await h.append('session.started', {
      session: 's_finalize',
      role: 'finalize',
      runner: 'claude',
      phase: 'finalize',
    })
    await h.append('finalize.completed', {
      pr: { number: 1, url: 'https://fake.forge/pr/1', headSha: HEAD },
    })
    await h.append('session.ended', {
      session: 's_finalize',
      outcome: 'reclaimed',
      reclaimedBy: { instance: 'runner-1', resumedFromSeq: 1 },
    })
    await endExecution(h, 0)
    h.forge.setPrState(1, { state: 'open', mergeable: true })

    const before = await facts(h)
    expect(decideNextFromFacts(before.state, before.log, CONFIG)).toEqual({
      kind: 'wait',
      reason: 'awaiting-pr',
    })
    const record = (await h.store.getBuild(SLUG))!
    const decision = await projectBuildDecision(SLUG, before, h.store)
    expect(detailFromFacts(record, before, new Date(), undefined, decision).landingUndecided).toBe(
      'session s_acceptance (verify:acceptance) is still open',
    )

    await h.tick()
    const events = await h.events()
    expect(
      events.flatMap((e) =>
        e.type === 'session.ended' && e.payload.session === 's_acceptance' ? [e.payload] : [],
      ),
    ).toMatchObject([{ outcome: 'reclaimed' }])
    expect((await facts(h)).state.sessions.open).toEqual([])
    expect(events.filter((e) => e.type === 'landing.decided')).toHaveLength(1)
    expect(h.launches).toEqual([])

    // Settled once: a later visit writes nothing more.
    const lastSeq = events.at(-1)!.seq
    await h.tick()
    expect((await h.events()).at(-1)!.seq).toBe(lastSeq)
  })

  test('the next occurrence with a native handle is suspended as resumable', async () => {
    const h = harness()
    await openImplementRound2(h)
    await endExecution(h, 1)
    const before = await facts(h)
    expect(decideNextFromFacts(before.state, before.log, CONFIG)).toMatchObject({
      kind: 'run-phase',
      phase: 'implement',
      round: 2,
    })

    await h.tick()
    const events = await h.events()
    const suspended = events.flatMap((e) => (e.type === 'session.suspended' ? [e.payload] : []))
    expect(suspended).toEqual([
      {
        session: 's_implement_2',
        phase: 'implement',
        round: 2,
        handle,
        cause: 'shutdown',
        activeMs: expect.any(Number),
        transcript: { kind: 'transcript', rev: expect.any(Number) },
        execution: { instance: 'runner-1', outcome: 'completed' },
      },
    ])
    expect(events.some((e) => e.type === 'session.ended')).toBe(false)
    const { sessions } = (await facts(h)).state
    expect(sessions.open).toEqual([])
    expect(sessions.suspended).toMatchObject([
      {
        session: 's_implement_2',
        suspendedExecution: { instance: 'runner-1', outcome: 'completed' },
      },
    ])
    // The engine still runs implement, so the normal path launches a runner.
    expect(h.launches).toEqual([SLUG])
  })
  for (const hold of ['paused', 'blocked', 'escalated by its agent'] as const)
    test(`a held build settles without a runner (${hold})`, async () => {
      const h = harness()
      await openImplementRound2(h)
      if (hold === 'paused') {
        await h.append('build.pause-requested', {}, humanActor('operator'))
        await h.append('build.paused', {})
      } else
        await h.append(
          'escalation.raised',
          { id: 'hold', phase: 'implement', source: 'agent', question: 'Which API?' },
          hold === 'blocked' ? KERNEL : agentActor('implement', 's_implement_2'),
        )
      await endExecution(h, 1)
      const status = (await facts(h)).state.status
      expect(status).toBe(hold === 'paused' ? 'paused' : 'blocked')

      await h.tick()
      await h.tick()
      const settled = await sessionEvents(h)
      expect(h.launches).toEqual([])
      expect((await facts(h)).state.sessions.open).toEqual([])
      expect((await facts(h)).state.status).toBe(status)
      if (hold === 'escalated by its agent')
        // Its escalation was the occurrence's terminal: nothing to resume.
        expect(settled.map((e) => e.payload)).toMatchObject([
          { session: 's_implement_2', outcome: 'reclaimed' },
        ])
      // Unfinished: the native continuation survives the hold.
      else
        expect(settled.map((e) => [e.type, e.payload])).toMatchObject([
          [
            'session.suspended',
            {
              session: 's_implement_2',
              handle,
              cause: 'shutdown',
              execution: { instance: 'runner-1', outcome: 'completed' },
            },
          ],
        ])
    })
  for (const terminal of ['aborted', 'abort pending while paused'] as const)
    test(`an ${terminal} build's leftover session is ended without a runner`, async () => {
      const h = harness()
      await openImplementRound2(h)
      if (terminal === 'aborted') await h.append('build.aborted', {}, DISPATCHER)
      else {
        await h.append('build.pause-requested', {}, humanActor('operator'))
        await h.append('build.paused', {})
        await h.append('build.abort-requested', {}, humanActor('operator'))
      }
      await endExecution(h, 1)

      await h.tick()
      await h.tick()
      // Nothing resumes on an abort: the native session is reclaimed, never
      // suspended, and the abort itself is acknowledged.
      expect((await sessionEvents(h)).map((e) => [e.type, e.payload])).toMatchObject([
        ['session.ended', { session: 's_implement_2', outcome: 'reclaimed' }],
      ])
      expect(await facts(h)).toMatchObject({ state: { sessions: { open: [], suspended: [] } } })
      expect(h.launches).toEqual([])
      // Settled ahead of the abort cleanup that completes the build.
      const types = (await h.events()).map((e) => e.type)
      expect(types.indexOf('session.ended')).toBeLessThan(types.indexOf('build.completed'))
      expect((await facts(h)).state.status).toBe('done')
    })
})
