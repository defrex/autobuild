/**
 * GitHub #1481: every janitor visit records what each of its operations cost
 * — time, and forge, store, git, provider and tracker calls — and whether the
 * operation found a change. The pass aggregate is the dispatcher's pass summary,
 * which the dispatch session records on the tick fact, in
 * bounded and unbounded passes alike; each pass's per-build samples are one
 * retention-managed repository artifact `ab build status` reads.
 * In-memory: memory store, fakes, logical workspaces, manual clock.
 */
import { describe, expect, test } from 'bun:test'
import { parseConfig } from '../config/load'
import type { EventWrite } from '../events/catalog'
import { DISPATCHER, KERNEL } from '../events/envelope'
import type { EventPayload, EventType } from '../events/payloads'
import type { JanitorPassRecord } from '../events/repository'
import { sequentialIds } from '../ids'
import { FakeForge } from '../ports/forge/fake'
import { FakeTicketSource } from '../ports/tickets/fake'
import { FakeWorkspaceProvider } from '../ports/workspace/fake'
import { Dispatcher, type TickOpts } from '../processes/dispatcher'
import { readJanitorVisitSamples } from '../processes/janitor-visits'
import { MemoryBuildStore } from '../store/memory'
import { JANITOR_VISITS_ARTIFACT } from '../store/retention'
import { manualClock } from '../testing/fixed'

const REPO = '/repos/origin'
const BASE = 'a'.repeat(40)
const CONFIG = parseConfig(`
capacity = 20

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
  const gitCommands: string[][] = []
  const workspaces = new FakeWorkspaceProvider({
    root: '/ws',
    mode: 'logical',
    base: { source: 'remote', sha: BASE },
  })
  const dispatcher = new Dispatcher({
    store,
    tickets,
    workspaces,
    forge,
    config: CONFIG,
    repo: REPO,
    exec: async (cmd) => {
      if (cmd[0] === 'git') gitCommands.push(cmd)
      return { stdout: `${BASE}\trefs/heads/main\n`, stderr: '', exitCode: 0 }
    },
    launchRunner: async () => 'scheduled',
    ids: sequentialIds(),
    clock,
    opts: { janitorClock: () => clock().getTime() },
  })
  const tick = async (opts: TickOpts = {}) => {
    await store.ensureRepo(REPO)
    return dispatcher.tick(opts)
  }
  const append = <T extends EventType>(slug: string, type: T, payload: EventPayload<T>) =>
    store.append(slug, { actor: DISPATCHER, type, payload } as EventWrite)
  /** A leaf mid-plan with a healthy runner, tracking `main`. */
  const seedLeaf = async (slug: string, lease = true) => {
    const ref = { source: 'fake', id: `T-${slug}`, title: slug }
    tickets.add({
      revision: 'fixture',
      ref,
      title: slug,
      body: 'Fixture.',
      state: 'In Progress',
      resolved: false,
      labels: ['autobuild'],
    })
    await store.createBuild({ slug, repo: REPO, ticket: ref, branch: `ab/${slug}` })
    await append(slug, 'build.created', { ticket: ref, repo: REPO, baseBranch: 'main' })
    await append(slug, 'workspace.provisioned', {
      provider: 'fake',
      ref: `/ws/ab/${slug}`,
      branch: `ab/${slug}`,
      base: { source: 'remote', sha: BASE },
    })
    await append(slug, 'spec.imported', { artifact: { kind: 'spec', rev: 0 }, ticket: ref })
    await append(slug, 'target.moved', { branch: 'main', sha: BASE })
    await append(slug, 'slot.admitted', {})
    await store.append(slug, {
      actor: KERNEL,
      type: 'runner.attached',
      payload: { instance: `${slug}-runner`, host: 'local' },
    })
    await store.append(slug, { actor: KERNEL, type: 'plan.started', payload: { round: 1 } })
    if (lease) await store.claimLease(slug, `${slug}-runner`, 24 * 60 * 60_000)
  }
  const seedPr = (slug: string, number: number) =>
    append(slug, 'pr.opened', {
      pr: { number, url: `https://forge/pr/${number}`, headSha: 'b'.repeat(40) },
    })
  return { clock, store, forge, tickets, dispatcher, tick, seedLeaf, seedPr, gitCommands }
}

const op = (record: JanitorPassRecord | undefined, name: string) =>
  record?.operations.find((entry) => entry.op === name)

describe('every janitor visit records its cost per operation', () => {
  test('a bounded pass attributes time, calls and changes, and deposits one sample artifact', async () => {
    const h = harness()
    await h.seedLeaf('open-pr')
    await h.seedPr('open-pr', 1)
    h.forge.setPrState(1, { state: 'open', mergeable: true })
    await h.seedLeaf('merged-pr', false)
    await h.seedPr('merged-pr', 2)
    h.forge.setPrState(2, { state: 'merged', sha: 'd'.repeat(40) })
    await h.seedLeaf('broken-pr')
    await h.seedPr('broken-pr', 3)
    const getPrState = h.forge.getPrState.bind(h.forge)
    h.forge.getPrState = async (path, number) => {
      if (number === 1) h.clock.advance(40_000)
      if (number === 3) throw new Error('forge exploded')
      return getPrState(path, number)
    }

    await h.tick({ deadlineAt: h.clock().getTime() + 250_000 })
    const janitor = h.dispatcher.janitorPassSummary()!
    expect(janitor.visits).toBe(3)
    expect(janitor.failed).toBe(1)
    const prCheck = op(janitor, 'PR check')!
    expect(prCheck.ms).toBeGreaterThanOrEqual(40_000)
    expect(prCheck.calls.forge).toBeGreaterThanOrEqual(3)
    expect(prCheck.calls.store).toBeGreaterThanOrEqual(1)
    expect(op(janitor, 'merge settlement')!.changed).toBe(1)
    expect(op(janitor, 'ticket target observation')!.calls.tracker).toBe(3)
    expect(op(janitor, 'target observation')!.calls.forge).toBeGreaterThanOrEqual(1)
    expect(op(janitor, 'target distance')!.calls.git).toBeGreaterThanOrEqual(1)
    expect(op(janitor, 'episode settlement')!.visits).toBe(1)
    // The visit time is fully partitioned across its operations.
    expect(janitor.operations.reduce((sum, entry) => sum + entry.ms, 0)).toBe(janitor.ms)

    const deposits = await h.store.listRepoArtifacts(REPO, JANITOR_VISITS_ARTIFACT)
    expect(deposits).toHaveLength(1)
    expect(new Set(deposits[0]!.metadata.builds as string[])).toEqual(
      new Set(['open-pr', 'merged-pr', 'broken-pr']),
    )
    const [broken] = (await readJanitorVisitSamples(h.store, REPO, 'broken-pr'))!
    expect(broken!.failed).toBe(true)
    const [open] = (await readJanitorVisitSamples(h.store, REPO, 'open-pr'))!
    expect(open!.operations.find((entry) => entry.op === 'PR check')!.ms).toBeGreaterThanOrEqual(
      40_000,
    )
  })

  test('teardown shares the pass’s in-flight deposit, so one pass never writes twice', async () => {
    const h = harness()
    await h.seedLeaf('leaf')
    let puts = 0
    let reached!: () => void
    const pending = new Promise<void>((resolve) => (reached = resolve))
    let fail!: (error: Error) => void
    const put = h.store.putRepoArtifact.bind(h.store)
    h.store.putRepoArtifact = (async (...args: Parameters<typeof put>) => {
      if (args[1].kind !== JANITOR_VISITS_ARTIFACT) return put(...args)
      puts++
      if (puts > 1) return put(...args)
      reached()
      // An ambiguous failure: the request may or may not have landed.
      await new Promise<void>((_resolve, reject) => (fail = reject))
    }) as typeof put

    const ticking = h.tick({ deadlineAt: h.clock().getTime() + 250_000 })
    await pending
    // Bounded teardown deposits while the tick's own write is in flight.
    const teardown = h.dispatcher.persistJanitorVisits()
    fail(new Error('connection reset'))
    const report = await ticking
    await teardown
    // And again after the attempt failed.
    await h.dispatcher.persistJanitorVisits()
    expect(puts).toBe(1)
    expect(report.janitorDiagnostics.join('\n')).toContain('janitor visit samples not recorded')

    // The samples the failed attempt kept go out with the next pass.
    await h.tick({ deadlineAt: h.clock().getTime() + 250_000 })
    expect(puts).toBe(2)
    expect((await readJanitorVisitSamples(h.store, REPO, 'leaf'))!).toHaveLength(1)
  })

  test('an unbounded loop records the same breakdown and deposits at most once a minute', async () => {
    const h = harness()
    await h.seedLeaf('leaf')
    const deposits = async () =>
      (await h.store.listRepoArtifacts(REPO, JANITOR_VISITS_ARTIFACT)).length

    const first = await h.tick()
    expect(first.stages).toBeUndefined()
    const pass = h.dispatcher.janitorPassSummary()
    expect(pass?.visits).toBe(1)
    expect(op(pass, 'target observation')).toBeDefined()
    expect(await deposits()).toBe(1)

    h.clock.advance(10_000)
    await h.tick()
    expect(h.dispatcher.janitorPassSummary()?.visits).toBe(1)
    expect(await deposits()).toBe(1)

    h.clock.advance(60_000)
    await h.tick()
    expect(await deposits()).toBe(2)
    const samples = (await readJanitorVisitSamples(h.store, REPO, 'leaf'))!
    expect(samples).toHaveLength(2)
    expect(Date.parse(samples[0]!.at)).toBeGreaterThan(Date.parse(samples[1]!.at))
  })
})
