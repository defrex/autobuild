/**
 * GitHub #1509 (RFC 0008 §6.3): while a repository's GitHub webhook delivery
 * is verified, a build that waits on the forge is safety-polled once per
 * `policy.forgeSafetyPollSeconds`, and a signal wakes it at once. A safety
 * poll that observes a change no matching `forge.signaled` announced since
 * the build's previous visit records `forge.webhook-unannounced`; the third
 * within 24 hours degrades delivery, which reverts the poll to every pass
 * until a delivery after the 24-hour hold recovers it. In-memory: memory
 * store, fakes, manual clock; each invocation is a fresh Dispatcher.
 */
import { describe, expect, test } from 'bun:test'
import { repositoryNeedsAttention } from '../cli/attention'
import { projectRepositoryStatus, renderRepositoryStatus } from '../cli/repository-status'
import { parseConfig } from '../config/load'
import type { EventWrite } from '../events/catalog'
import { DISPATCHER, KERNEL } from '../events/envelope'
import type { EventPayload, EventType } from '../events/payloads'
import type { RepositoryEvent } from '../events/repository'
import { WEBHOOK_ACTOR } from '../forge-signals/github'
import { sequentialIds } from '../ids'
import { FakeForge } from '../ports/forge/fake'
import { FakeTicketSource } from '../ports/tickets/fake'
import type { WorkspaceProvider } from '../ports/types'
import { Dispatcher } from '../processes/dispatcher'
import { MemoryBuildStore } from '../store/memory'
import { manualClock } from '../testing/fixed'

const REPO = '/repos/origin'
const BASE = 'a'.repeat(40)
const MOVED = 'd'.repeat(40)
const SQUASH = 'c'.repeat(40)
const POLL = 600_000
const DAY = 24 * 60 * 60_000
const CONFIG = parseConfig(`
[tickets]
source = "file"
readyState = "Ready"
`)

type Signal = Pick<EventPayload<'forge.signaled'>, 'event' | 'action' | 'subject'>
const closed = (number: number): Signal => ({
  event: 'pull_request',
  action: 'closed',
  subject: { kind: 'pull-request', number },
})

function harness() {
  const clock = manualClock()
  const store = new MemoryBuildStore({ clock })
  const forge = new FakeForge({})
  let main = BASE
  forge.seedBranch('main', main)
  forge.seedCommit(BASE)
  forge.seedCommit(MOVED, [BASE])
  const workspaces: WorkspaceProvider = {
    name: 'remote-test',
    async provision() {
      throw new Error('not used')
    },
    async release() {},
  }
  const ids = sequentialIds()
  let deliveries = 0
  /** Runs inside a visit of `slug`, before the visit's first facts read. */
  let beforeVisit: ((slug: string) => Promise<unknown>) | undefined
  const invoke = async () => {
    await store.ensureRepo(REPO)
    const dispatcher = new Dispatcher({
      store,
      tickets: new FakeTicketSource([]),
      workspaces,
      forge,
      config: CONFIG,
      repo: REPO,
      exec: async () => ({ stdout: `${main}\trefs/heads/main\n`, stderr: '', exitCode: 0 }),
      launchRunner: async () => 'scheduled',
      ids,
      clock,
    })
    const visited: string[] = []
    const visit = Reflect.get(dispatcher, 'janitorVisit') as (...args: unknown[]) => unknown
    Reflect.set(
      dispatcher,
      'janitorVisit',
      async (entry: { record: { slug: string } }, ...rest: unknown[]) => {
        visited.push(entry.record.slug)
        await beforeVisit?.(entry.record.slug)
        return visit.call(dispatcher, entry, ...rest)
      },
    )
    const before = (await store.getRepoEvents(REPO)).length
    const report = await dispatcher.tick({ acceptNewWork: false })
    const wrote = (await store.getRepoEvents(REPO)).slice(before)
    clock.advance(1_000)
    return { report, visited, wrote }
  }
  const append = <T extends EventType>(
    slug: string,
    type: T,
    payload: EventPayload<T>,
    actor = DISPATCHER,
  ) => store.append(slug, { actor, type, payload } as EventWrite)
  /** A settled leaf with an open PR: it waits on the forge and nothing else. */
  const seedLeaf = async (slug: string, pr: number) => {
    const ticket = { source: 'fake', id: `T-${slug}`, title: slug }
    await store.createBuild({ slug, repo: REPO, branch: `ab/${slug}` })
    await append(slug, 'build.created', { ticket, repo: REPO, baseBranch: 'main' })
    await append(slug, 'workspace.provisioned', {
      provider: 'remote-test',
      ref: `${slug}-g0`,
      path: '/remote/workspace',
      branch: `ab/${slug}`,
      base: { source: 'existing', sha: BASE },
    })
    await append(slug, 'spec.imported', { artifact: { kind: 'spec', rev: 0 }, ticket })
    await append(slug, 'target.moved', { branch: 'main', sha: BASE })
    await append(slug, 'slot.admitted', {})
    await append(slug, 'runner.attached', { instance: `${slug}-1`, host: 'local' }, KERNEL)
    await append(slug, 'execution.started', {
      provider: 'remote-test',
      workspaceRef: `${slug}-g0`,
      instance: `${slug}-1`,
    })
    await append(
      slug,
      'finalize.completed',
      { pr: { number: pr, url: `https://fake.forge/pr/${pr}`, headSha: 'b'.repeat(40) } },
      KERNEL,
    )
    await append(slug, 'execution.ended', {
      instance: `${slug}-1`,
      workspaceRef: `${slug}-g0`,
      outcome: 'completed',
      exitCode: 0,
    })
    forge.setPrState(pr, { state: 'open', mergeable: true })
  }
  /** A verified webhook delivery or ping. */
  const deliver = async (event = 'ping') => {
    await store.ensureRepo(REPO)
    return store.appendRepo(REPO, {
      actor: WEBHOOK_ACTOR,
      type: 'forge.webhook-received',
      payload: { forge: 'github', event, deliveryId: `d-${++deliveries}` },
    })
  }
  const signal = (slug: string, { event, action, subject }: Signal) =>
    store.append(slug, {
      actor: WEBHOOK_ACTOR,
      type: 'forge.signaled',
      payload: {
        forge: 'github',
        deliveryId: `d-${++deliveries}`,
        event,
        ...(action !== undefined ? { action } : {}),
        subject,
      },
    } as EventWrite)
  /** Invocations until one visits nothing and records nothing. */
  const settle = async () => {
    for (let i = 0; i < 8; i++) {
      const pass = await invoke()
      if (pass.visited.length === 0 && pass.wrote.length === 0) return
    }
    throw new Error('the janitor never settled')
  }
  const merge = (pr: number) => forge.setPrState(pr, { state: 'merged', sha: SQUASH })
  const types = async (slug: string) => (await store.getEvents(slug)).map((event) => event.type)
  const repoEvents = async <T extends RepositoryEvent['type']>(type: T) =>
    (await store.getRepoEvents(REPO)).filter(
      (event): event is Extract<RepositoryEvent, { type: T }> => event.type === type,
    )
  return {
    clock,
    store,
    forge,
    invoke,
    seedLeaf,
    deliver,
    signal,
    settle,
    merge,
    types,
    repoEvents,
    moveMain: () => {
      main = MOVED
      forge.seedBranch('main', MOVED)
    },
    beforeVisit: (hook: typeof beforeVisit) => {
      beforeVisit = hook
    },
  }
}

describe('forge safety poll (#1509)', () => {
  test('unverified delivery polls every pass; verified widens the poll', async () => {
    const h = harness()
    await h.seedLeaf('leaf', 1)
    await h.invoke()
    await h.invoke()
    for (let i = 0; i < 2; i++) expect((await h.invoke()).visited).toEqual(['leaf'])
    await h.deliver()
    await h.settle()
    expect((await h.invoke()).visited).toEqual([])
    h.clock.advance(POLL)
    expect((await h.invoke()).visited).toEqual(['leaf'])
    expect((await h.invoke()).visited).toEqual([])
  })

  test('a merge signal settles the merge in the next pass, without a safety poll', async () => {
    const h = harness()
    await h.seedLeaf('leaf', 1)
    await h.deliver()
    await h.settle()
    expect((await h.invoke()).visited).toEqual([])
    h.merge(1)
    await h.signal('leaf', closed(1))
    const pass = await h.invoke()
    expect(pass.visited).toEqual(['leaf'])
    expect(await h.types('leaf')).toContain('pr.merged')
    expect(await h.types('leaf')).toContain('build.completed')
    expect(await h.repoEvents('forge.webhook-unannounced')).toEqual([])
  })
})

describe('unannounced changes (#1509)', () => {
  test('a safety poll that finds an unsignaled merge records it', async () => {
    const h = harness()
    await h.seedLeaf('leaf', 1)
    await h.deliver()
    await h.settle()
    h.merge(1)
    h.clock.advance(POLL)
    const pass = await h.invoke()
    expect(pass.visited).toEqual(['leaf'])
    expect(await h.types('leaf')).toContain('pr.merged')
    const unannounced = await h.repoEvents('forge.webhook-unannounced')
    expect(unannounced.map((event) => event.payload)).toEqual([
      { forge: 'github', slug: 'leaf', changes: ['merge'] },
    ])
  })

  test('a matching signal that lands after wake selection still announces the change', async () => {
    for (const late of ['before facts read', 'during the visit'] as const) {
      const h = harness()
      await h.seedLeaf('leaf', 1)
      await h.deliver()
      await h.settle()
      h.merge(1)
      h.clock.advance(POLL)
      if (late === 'before facts read') h.beforeVisit(() => h.signal('leaf', closed(1)))
      else {
        // The signal lands while the visit reads the PR from the forge.
        const read = h.forge.getPrState.bind(h.forge)
        h.forge.getPrState = async (...args) => {
          h.forge.getPrState = read
          await h.signal('leaf', closed(1))
          return read(...args)
        }
      }
      const pass = await h.invoke()
      expect(pass.visited).toEqual(['leaf'])
      expect(await h.types('leaf')).toContain('pr.merged')
      expect(await h.repoEvents('forge.webhook-unannounced')).toEqual([])
    }
  })

  test('an unrelated late signal does not announce a target move; a push does', async () => {
    for (const late of ['check_suite', 'push'] as const) {
      const h = harness()
      await h.seedLeaf('leaf', 1)
      await h.deliver()
      await h.settle()
      h.moveMain()
      h.clock.advance(POLL)
      h.beforeVisit(() =>
        h.signal(
          'leaf',
          late === 'push'
            ? { event: 'push', subject: { kind: 'branch', branch: 'main', sha: MOVED } }
            : {
                event: 'check_suite',
                action: 'completed',
                subject: { kind: 'commit', sha: 'b'.repeat(40) },
              },
        ),
      )
      const pass = await h.invoke()
      expect(pass.visited).toEqual(['leaf'])
      expect(await h.types('leaf')).toContain('target.moved')
      const unannounced = (await h.repoEvents('forge.webhook-unannounced')).map(
        (event) => event.payload,
      )
      expect(unannounced).toEqual(
        late === 'push' ? [] : [{ forge: 'github', slug: 'leaf', changes: ['target'] }],
      )
    }
  })

  test('a safety poll with no recorded previous visit counts nothing', async () => {
    const h = harness()
    await h.seedLeaf('leaf', 1)
    await h.invoke()
    await h.invoke()
    // The first verified pass's safety poll has no previous-visit position.
    await h.deliver()
    h.merge(1)
    const pass = await h.invoke()
    expect(pass.visited).toEqual(['leaf'])
    expect(await h.types('leaf')).toContain('pr.merged')
    expect(await h.repoEvents('forge.webhook-unannounced')).toEqual([])
  })
})

describe('delivery degradation (#1509)', () => {
  test('three unannounced changes degrade delivery once; a later delivery recovers it', async () => {
    const h = harness()
    for (const [index, slug] of ['a', 'b', 'c', 'd'].entries()) await h.seedLeaf(slug, index + 1)
    await h.seedLeaf('open', 9)
    await h.deliver()
    await h.settle()
    for (const pr of [1, 2, 3, 4]) h.merge(pr)
    h.clock.advance(POLL)
    const pass = await h.invoke()
    expect(pass.visited.toSorted()).toEqual(['a', 'b', 'c', 'd', 'open'])
    expect((await h.repoEvents('forge.webhook-unannounced')).map((e) => e.payload.slug)).toEqual([
      'a',
      'b',
      'c',
    ])
    const [degraded, ...more] = await h.repoEvents('forge.webhook-degraded')
    expect(more).toEqual([])
    expect(degraded!.payload.unannounced.map((entry) => entry.slug)).toEqual(['a', 'b', 'c'])
    expect(repositoryNeedsAttention(degraded!)).toBe(true)
    const status = projectRepositoryStatus(REPO, await h.store.getRepoEvents(REPO))
    expect(status.webhookDelivery?.status).toBe('degraded')
    expect(renderRepositoryStatus(status).join('\n')).toContain('webhook delivery: degraded since')
    // Degraded: every pass polls the open build.
    for (let i = 0; i < 2; i++) expect((await h.invoke()).visited).toEqual(['open'])
    // A delivery inside the 24-hour hold does not recover it.
    await h.deliver()
    expect((await h.invoke()).wrote.map((e) => e.type)).not.toContain('forge.webhook-recovered')
    h.clock.advance(DAY)
    await h.deliver()
    const recovered = await h.invoke()
    expect(recovered.wrote.map((e) => e.type)).toContain('forge.webhook-recovered')
    expect(recovered.visited).toEqual(['open'])
    expect((await h.invoke()).visited).toEqual([])
    expect(
      projectRepositoryStatus(REPO, await h.store.getRepoEvents(REPO)).webhookDelivery?.status,
    ).toBe('verified')
  })
})
