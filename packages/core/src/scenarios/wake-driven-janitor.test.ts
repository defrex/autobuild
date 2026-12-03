/**
 * GitHub #1493 (RFC 0008 §5): the janitor visits only builds that woke since
 * the recorded watermark, builds due by now, builds pending from an earlier
 * pass, builds that wait on the forge, and integration nodes fanned out from
 * child digests. A slow backstop sweep and full passes after a cold start or a
 * repository wake leave nothing stranded, and one `dispatcher.pass-state` fact
 * carries it all. In-memory: memory store, fakes, manual clock; each
 * invocation is a fresh Dispatcher with no process memory.
 */
import { describe, expect, test } from 'bun:test'
import { parseConfig } from '../config/load'
import type { EventWrite } from '../events/catalog'
import { DISPATCHER, KERNEL, humanActor } from '../events/envelope'
import type { EventPayload, EventType } from '../events/payloads'
import { sequentialIds } from '../ids'
import { FakeForge } from '../ports/forge/fake'
import { FakeTicketSource } from '../ports/tickets/fake'
import type { WorkspaceProvider } from '../ports/types'
import { Dispatcher, type TickOpts } from '../processes/dispatcher'
import type { PassState } from '../processes/pass-state'
import { MemoryBuildStore } from '../store/memory'
import { readBuildFacts } from '../store/reduced-reads'
import type { BuildStore } from '../store/types'
import { manualClock } from '../testing/fixed'

const REPO = '/repos/origin'
const BASE = 'a'.repeat(40)
const SQUASH = 'c'.repeat(40)
const HOUR = 60 * 60_000
/** A hosted invocation's work window. */
const WINDOW = 250_000
const CONFIG = parseConfig(`
[tickets]
source = "file"
readyState = "Ready"
`)

function harness() {
  const clock = manualClock()
  const backing = new MemoryBuildStore({ clock })
  /** Slugs the wake feed and the due index never report: their progress is
   * deliberately treated as quiet, so only a full pass or the backstop finds
   * them. */
  const hidden = new Set<string>()
  const store: BuildStore = Object.create(backing)
  store.listBuildsChangedSince = async (...args) => {
    const feed = await backing.listBuildsChangedSince(...args)
    return { ...feed, builds: feed.builds.filter(({ slug }) => !hidden.has(slug)) }
  }
  store.listWorkBuilds = (async (...args: Parameters<BuildStore['listWorkBuilds']>) => {
    const work = await backing.listWorkBuilds(...args)
    const query = args[1]
    const due = query !== undefined && 'dueBy' in query
    return due ? work.filter(({ slug }) => !hidden.has(slug)) : work
  }) as BuildStore['listWorkBuilds']
  /** Store reads made to fail once, by method name. */
  const failOnce = new Set<string>()
  const failing = <K extends keyof BuildStore>(method: K, read: BuildStore[K]) =>
    (async (...args: unknown[]) => {
      if (failOnce.delete(method)) throw new Error(`${method} unavailable`)
      return (read as (...a: unknown[]) => unknown)(...args)
    }) as BuildStore[K]
  store.getRepoWakeHead = failing('getRepoWakeHead', backing.getRepoWakeHead.bind(backing))
  store.listWorkBuilds = failing('listWorkBuilds', store.listWorkBuilds)
  const forge = new FakeForge({})
  forge.seedBranch('main', BASE)
  const tickets = new FakeTicketSource([])
  /** Workspace releases that fail, by slug. */
  const failingRelease = new Set<string>()
  const released: string[] = []
  const workspaces: WorkspaceProvider = {
    name: 'remote-test',
    recovery: {
      fence: async () => ({ outcome: 'confirmed' }),
      reap: async (handle) => {
        const slug = handle.ref.replace(/-g0$/, '')
        if (failingRelease.has(slug)) throw new Error(`release of ${slug} failed`)
        released.push(slug)
        return { outcome: 'confirmed', snapshots: { outcome: 'confirmed', deleted: 0 } }
      },
    },
    async provision() {
      throw new Error('not used')
    },
    async release() {},
  }
  const ids = sequentialIds()
  /** Clock time each janitor visit takes. */
  let visitMs = 0
  const states = async () =>
    (await backing.getRepoEvents(REPO)).filter((event) => event.type === 'dispatcher.pass-state')
  /** One invocation: a fresh Dispatcher; returns the builds its janitor visited. */
  const invoke = async (
    tickOpts: TickOpts = {},
    advanceMs = 1_000,
    beforeTick?: () => Promise<unknown>,
  ) => {
    await backing.ensureRepo(REPO)
    const dispatcher = new Dispatcher({
      store,
      tickets,
      workspaces,
      forge,
      config: CONFIG,
      repo: REPO,
      exec: async () => ({ stdout: `${BASE}\trefs/heads/main\n`, stderr: '', exitCode: 0 }),
      launchRunner: async () => 'scheduled',
      ids,
      clock,
    })
    const visited: string[] = []
    const visit = Reflect.get(dispatcher, 'janitorVisit') as (...args: unknown[]) => unknown
    Reflect.set(
      dispatcher,
      'janitorVisit',
      (entry: { record: { slug: string } }, ...rest: unknown[]) => {
        visited.push(entry.record.slug)
        clock.advance(visitMs)
        return visit.call(dispatcher, entry, ...rest)
      },
    )
    const written = (await states()).length
    if (tickOpts.viewRefreshed === true) {
      // The view snapshot predates writes made directly on the backing store.
      await (Reflect.get(dispatcher, 'store') as { refresh(): Promise<void> }).refresh()
      await beforeTick?.()
    }
    const report = await dispatcher.tick({ acceptNewWork: false, ...tickOpts })
    const after = await states()
    clock.advance(advanceMs)
    return {
      report,
      visited,
      janitor: dispatcher.janitorPassSummary(),
      wrote: after.length - written,
      state: after.at(-1)?.payload as PassState | undefined,
      dispatcher,
    }
  }
  const append = <T extends EventType>(
    slug: string,
    type: T,
    payload: EventPayload<T>,
    actor = DISPATCHER,
  ) => backing.append(slug, { actor, type, payload } as EventWrite)
  /** A completed build whose PR merged while its workspace is open: a
   * terminal work entry (`releasePending`) that waits on nothing. */
  const seedReleasePending = async (slug: string, kind?: 'node') => {
    const ticket = { source: 'fake', id: `T-${slug}`, title: slug }
    await backing.createBuild({ slug, repo: REPO, ticket, branch: `ab/${slug}` })
    await append(slug, 'build.created', {
      ticket,
      repo: REPO,
      baseBranch: 'main',
      ...(kind ? { kind } : {}),
    })
    await append(slug, 'workspace.provisioned', {
      provider: 'remote-test',
      ref: `${slug}-g0`,
      path: '/remote/workspace',
      branch: `ab/${slug}`,
      base: { source: 'existing', sha: BASE },
    })
    if (kind) await append(slug, 'node.opened', { sha: BASE })
    await append(slug, 'pr.merged', { sha: SQUASH })
    await append(slug, 'build.completed', { outcome: 'merged' })
  }
  /** An aborted build: a terminal work entry whose cleanup visit fails
   * quietly (`build.janitor-attempt-failed`), so it is due only on backoff. */
  const seedAborted = async (slug: string, target?: string) => {
    const ticket = { source: 'fake', id: `T-${slug}`, title: slug }
    await backing.createBuild({ slug, repo: REPO, ticket, branch: `ab/${slug}` })
    await append(slug, 'build.created', {
      ticket,
      repo: REPO,
      baseBranch: 'main',
      ...(target ? { target: { ticket: { ...ticket, id: `T-${target}` }, build: target } } : {}),
    })
    await append(slug, 'build.aborted', {}, KERNEL)
  }
  /** A progress event: wakes `slug`. */
  const wake = (slug: string) => append(slug, 'target.moved', { branch: 'main', sha: BASE })
  /** Invocations until one visits nothing and records nothing. */
  const settle = async () => {
    for (let i = 0; i < 8; i++) {
      const pass = await invoke()
      if (pass.visited.length === 0 && pass.wrote === 0) return
    }
    throw new Error('the janitor never settled')
  }
  const digest = async (slug: string) => (await backing.getRepoBuildDigests(REPO)).get(slug)
  return {
    clock,
    store: backing,
    hidden,
    failOnce,
    failingRelease,
    released,
    invoke,
    append,
    seedReleasePending,
    seedAborted,
    /** Each janitor visit takes `ms` of the clock from here on. */
    slowVisits: (ms: number) => {
      visitMs = ms
    },
    wake,
    settle,
    digest,
    states,
  }
}

type Harness = ReturnType<typeof harness>

/** Push an aborted build's janitor backoff well past the tests' passes. */
async function backedOff(h: Harness, ...slugs: string[]) {
  for (const slug of slugs) await h.seedAborted(slug)
  // A full first pass visits each; their failures schedule backoff.
  const first = await h.invoke()
  expect(first.visited.toSorted()).toEqual(slugs.toSorted())
  await h.settle()
}

describe('janitor visit selection (#1493)', () => {
  test('an idle pass visits nothing and records nothing', async () => {
    const h = harness()
    await h.seedReleasePending('released')
    // A terminal work entry that neither wakes nor comes due.
    await h.seedReleasePending('stuck')
    h.failingRelease.add('stuck')
    h.hidden.add('stuck')
    // No pass state yet: the first pass is full.
    const first = await h.invoke()
    expect(first.visited.toSorted()).toEqual(['released', 'stuck'])
    expect(h.released).toEqual(['released'])
    await h.settle()
    const idle = await h.invoke()
    expect(idle.visited).toEqual([])
    expect(idle.wrote).toBe(0)
    // #1481's meter: no janitor operation at all.
    expect(idle.janitor).toBeUndefined()
  })

  test('only the woken build is visited, and its quiet writes never re-queue it', async () => {
    const h = harness()
    await backedOff(h, 'x', 'y', 'z')
    await h.wake('y')
    const woken = await h.invoke()
    expect(woken.visited).toEqual(['y'])
    // The visit wrote only `build.janitor-attempt-failed`, a quiet event.
    const after = await h.invoke()
    expect(after.visited).toEqual([])
    expect(after.wrote).toBe(0)
  })

  test('a backed-off build is visited once its attempt is due, and not before', async () => {
    const h = harness()
    await backedOff(h, 'x')
    const { state } = (await readBuildFacts(h.store, 'x')).value
    const due = Date.parse(state.janitor!.nextAttemptAt)
    h.clock.advance(due - h.clock().getTime() - 2_000)
    expect((await h.invoke()).visited).toEqual([])
    h.clock.advance(2_000)
    expect((await h.invoke()).visited).toEqual(['x'])
  })

  test('woken builds a cut pass does not reach stay pending and go first next pass', async () => {
    const h = harness()
    await backedOff(h, 'a', 'b', 'c')
    for (const slug of ['c', 'a', 'b']) await h.wake(slug)
    const head = await h.store.getRepoWakeHead(REPO)
    // A bounded pass whose first janitor visit outlasts its window.
    h.slowVisits(WINDOW)
    const cut = await h.invoke({ deadlineAt: h.clock().getTime() + WINDOW })
    h.slowVisits(0)
    expect(cut.visited).toHaveLength(1)
    expect(cut.state?.watermark).toBe(head)
    const owed = ['a', 'b', 'c'].filter((slug) => !cut.visited.includes(slug))
    expect(cut.state?.placePending?.woken).toEqual(owed)
    const next = await h.invoke()
    expect(next.visited).toEqual(owed)
    expect(next.state?.placePending?.woken).toBeUndefined()
  })

  test('a fan-out visits the integration node a woken child targets', async () => {
    const h = harness()
    await h.seedReleasePending('node', 'node')
    h.failingRelease.add('node')
    h.hidden.add('node')
    await h.invoke()
    await h.settle()
    // A new child's creation wakes it; its digest names the node.
    await h.seedAborted('child-of-node', 'node')
    const pass = await h.invoke()
    expect(pass.visited).toEqual(['child-of-node', 'node'])
  })

  test('an open-PR leaf with no wake is safety-polled every pass', async () => {
    const h = harness()
    const ticket = { source: 'fake', id: 'T-leaf', title: 'leaf' }
    await h.store.createBuild({ slug: 'leaf', repo: REPO, ticket, branch: 'ab/leaf' })
    await h.append('leaf', 'build.created', { ticket, repo: REPO, baseBranch: 'main' })
    await h.append('leaf', 'spec.imported', { artifact: { kind: 'spec', rev: 0 }, ticket })
    await h.append(
      'leaf',
      'finalize.completed',
      { pr: { number: 1, url: 'https://fake.forge/pr/1', headSha: 'b'.repeat(40) } },
      KERNEL,
    )
    h.hidden.add('leaf')
    await h.invoke()
    for (let i = 0; i < 3; i++) expect((await h.invoke()).visited).toEqual(['leaf'])
  })
})

describe('full passes', () => {
  test('a watermark above the wake head, and a repository wake, visit every work build', async () => {
    const h = harness()
    await backedOff(h, 'a', 'b')
    const state = (await h.invoke()).dispatcher
    expect(state).toBeDefined()
    const recorded = (await h.states()).at(-1)!.payload as PassState
    await h.store.appendRepo(REPO, {
      actor: DISPATCHER,
      type: 'dispatcher.pass-state',
      payload: { ...recorded, watermark: '999999' },
    })
    const reset = await h.invoke()
    expect(reset.visited.toSorted()).toEqual(['a', 'b'])
    expect(reset.state?.watermark).toBe(await h.store.getRepoWakeHead(REPO))
    await h.settle()
    for (const enabled of [true, false])
      await h.store.appendRepo(REPO, {
        actor: humanActor('operator'),
        type: 'dispatcher.pause-set',
        payload: { enabled },
      })
    expect((await h.invoke()).visited.toSorted()).toEqual(['a', 'b'])
    await h.settle()
  })

  test('a full pass cut by the deadline drains over later passes and loses no build', async () => {
    const h = harness()
    // Terminal work entries that never wake or come due: only the sweep a
    // full pass owes reaches them, one per pass here.
    const slugs = ['a', 'b', 'c', 'd']
    for (const slug of slugs) {
      await h.seedReleasePending(slug)
      h.failingRelease.add(slug)
      h.hidden.add(slug)
    }
    h.slowVisits(WINDOW)
    const visits: string[][] = []
    for (const _ of slugs) {
      const pass = await h.invoke({ deadlineAt: h.clock().getTime() + WINDOW })
      visits.push(pass.visited)
      expect(pass.state?.pending).toEqual([])
    }
    expect(visits).toEqual(slugs.map((slug) => [slug]))
    expect((await h.states()).at(-1)?.payload).not.toHaveProperty('sweep')
    h.slowVisits(0)
    expect((await h.invoke()).visited).toEqual([])
  })
})

describe('backstop', () => {
  test('a build whose progress is treated as quiet is acted on within one interval', async () => {
    const h = harness()
    await backedOff(h, 'quiet')
    h.hidden.add('quiet')
    await h.wake('quiet')
    // Its janitor backoff is capped at five minutes: hidden from the due
    // index too, nothing but the backstop reaches it.
    h.clock.advance(30 * 60_000)
    expect((await h.invoke()).visited).toEqual([])
    h.clock.advance(HOUR - 30 * 60_000)
    expect((await h.invoke()).visited).toEqual(['quiet'])
  })

  test('a completed build whose workspace release failed is retried', async () => {
    const h = harness()
    await h.seedReleasePending('merged')
    h.failingRelease.add('merged')
    h.hidden.add('merged')
    await h.invoke()
    expect((await h.store.getEvents('merged')).at(-1)?.type).toBe('build.janitor-attempt-failed')
    await h.settle()
    h.failingRelease.delete('merged')
    h.clock.advance(30 * 60_000)
    await h.invoke()
    expect(h.released).toEqual([])
    h.clock.advance(HOUR - 30 * 60_000)
    await h.invoke()
    expect(h.released).toEqual(['merged'])
    expect((await h.digest('merged'))?.releasePending).toBeUndefined()
  })
})

describe('one pass-state write', () => {
  test('a pass writes at most once, and in teardown when asked to', async () => {
    const h = harness()
    await backedOff(h, 'a')
    await h.wake('a')
    const deferred = await h.invoke({ passStateInTeardown: true })
    expect(deferred.visited).toEqual(['a'])
    expect(deferred.wrote).toBe(0)
    const before = (await h.states()).length
    await deferred.dispatcher.persistPassState()
    await deferred.dispatcher.persistPassState()
    expect((await h.states()).length).toBe(before + 1)
  })
})

describe('wake reads and the view snapshot', () => {
  test('a build created after the view refreshed is visited in the pass that reads its wake', async () => {
    const h = harness()
    await backedOff(h, 'x')
    let head: string | undefined
    const pass = await h.invoke({ viewRefreshed: true }, 1_000, async () => {
      await h.seedAborted('late')
      head = await h.store.getRepoWakeHead(REPO)
    })
    expect(pass.visited).toEqual(['late'])
    // The watermark is the head the pass read, before its own visit's writes.
    expect(pass.state?.watermark).toBe(head)
  })

  test('a failed full-pass index read commits no watermark, and the next pass is still full', async () => {
    const h = harness()
    for (const slug of ['a', 'b']) await h.seedAborted(slug)
    // The first listWorkBuilds is the full pass's index reconciliation.
    h.failOnce.add('listWorkBuilds')
    const failed = await h.invoke()
    expect(failed.wrote).toBe(1)
    expect(failed.state?.watermark).toBeUndefined()
    expect(failed.visited.toSorted()).toEqual(['a', 'b'])
    const full = await h.invoke()
    expect(full.visited.toSorted()).toEqual(['a', 'b'])
    expect(full.state?.watermark).toBe(await h.store.getRepoWakeHead(REPO))
  })

  test('unavailable wake reads visit every work build and keep the watermark', async () => {
    const h = harness()
    await backedOff(h, 'a', 'b')
    const watermark = ((await h.states()).at(-1)!.payload as PassState).watermark
    h.failOnce.add('getRepoWakeHead')
    const degraded = await h.invoke()
    expect(degraded.visited.toSorted()).toEqual(['a', 'b'])
    expect(degraded.report.deferredDiagnostics ?? []).toEqual([])
    expect(((await h.states()).at(-1)!.payload as PassState).watermark).toBe(watermark)
  })
})
