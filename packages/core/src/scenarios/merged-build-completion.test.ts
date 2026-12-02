/**
 * GitHub #1443: a build whose PR merged completes promptly whatever state its
 * workspace is in. Before this, merged completion released the workspace
 * first, and release preserved commits by resuming a stopped remote sandbox;
 * a bounded pass with too little budget left deferred that resume, and the
 * janitor swallowed the deferral, so the merged build never completed. It sat
 * `QUEUED (verification)` on every later target move. In-memory: memory store,
 * fakes, a stopped-sandbox remote provider, manual clock.
 */
import { describe, expect, test } from 'bun:test'
import { parseConfig } from '../config/load'
import type { EventWrite } from '../events/catalog'
import { DISPATCHER, KERNEL } from '../events/envelope'
import type { EventPayload, EventType } from '../events/payloads'
import { sequentialIds } from '../ids'
import { capacityBuildFromFacts } from '../kernel/capacity-build'
import { occupiesCapacity, slotRequest } from '../kernel/dispatch-capacity'
import { FakeForge } from '../ports/forge/fake'
import { FakeTicketSource } from '../ports/tickets/fake'
import type { WorkspaceProvider } from '../ports/types'
import { WorkspaceRecoveryDeferred } from '../ports/workspace/recovery-step'
import { Dispatcher } from '../processes/dispatcher'
import { MemoryBuildStore } from '../store/memory'
import { readBuildFacts } from '../store/reduced-reads'
import { manualClock } from '../testing/fixed'

const REPO = '/repos/origin'
const BASE = 'a'.repeat(40)
const HEAD = 'b'.repeat(40)
const SQUASH = 'c'.repeat(40)
const OTHER = 'd'.repeat(40)
const MOVED = 'e'.repeat(40)
/** A bounded pass that has already spent most of its window. */
const WINDOW = 60_000
/** A resume (45 s) plus the cleanup reserve (60 s). */
const RESUME_NEEDS = 105_000
const SLUG = 'merged-leaf'
const PR = { number: 7, url: 'https://fake.forge/pr/7', headSha: HEAD }

const CONFIG = parseConfig(`
[tickets]
source = "file"
readyState = "Ready"
`)

type Reap = () => Promise<{
  outcome: 'confirmed'
  snapshots: { outcome: 'confirmed'; deleted: number }
}>
const reaped: Reap = async () => ({
  outcome: 'confirmed',
  snapshots: { outcome: 'confirmed', deleted: 0 },
})

function harness() {
  const clock = manualClock()
  const store = new MemoryBuildStore({ clock })
  const forge = new FakeForge({})
  forge.seedBranch('main', BASE)
  const tickets = new FakeTicketSource([])
  let deadlineAt = Number.POSITIVE_INFINITY
  const remaining = () => deadlineAt - clock().getTime()
  const calls = { preservation: 0, fence: 0, reap: 0, settle: 0, launch: 0 }
  /** The stopped sandbox: preserving its commits needs a resume. */
  const resumeGate = () => {
    if (remaining() < RESUME_NEEDS)
      throw new WorkspaceRecoveryDeferred('resume', {
        remainingMs: remaining(),
        requiredMs: RESUME_NEEDS,
      })
  }
  let reap: Reap = reaped
  const workspaces: WorkspaceProvider = {
    name: 'remote-test',
    preservation: async () => {
      calls.preservation += 1
      resumeGate()
      return { outcome: 'preserved', heads: [] }
    },
    recovery: {
      fence: async () => {
        calls.fence += 1
        return { outcome: 'confirmed' }
      },
      reap: async () => {
        calls.reap += 1
        return reap()
      },
    },
    async provision() {
      throw new Error('not used')
    },
    async release() {},
  }
  /** One hosted invocation: a fresh Dispatcher over the same store. */
  const invoke = async () => {
    await store.ensureRepo(REPO)
    const dispatcher = new Dispatcher({
      store,
      tickets,
      workspaces,
      forge,
      config: CONFIG,
      repo: REPO,
      exec: async () => ({ stdout: `${BASE}\trefs/heads/main\n`, stderr: '', exitCode: 0 }),
      launchRunner: async () => {
        calls.launch += 1
        return 'scheduled'
      },
      settlePublication: async () => {
        calls.settle += 1
        // Settling a pending publication resumes the stopped sandbox.
        resumeGate()
      },
      ids: sequentialIds(),
      clock,
    })
    deadlineAt = clock().getTime() + WINDOW
    const report = await dispatcher.tick({ acceptNewWork: false, deadlineAt })
    clock.advance(60 * 60_000)
    return report
  }
  const append = <T extends EventType>(type: T, payload: EventPayload<T>, actor = DISPATCHER) =>
    store.append(SLUG, { actor, type, payload } as EventWrite)
  const types = async () => (await store.getEvents(SLUG)).map((event) => event.type)
  const digest = async () => (await store.getRepoBuildDigests(REPO)).get(SLUG)
  return {
    clock,
    store,
    forge,
    tickets,
    calls,
    append,
    invoke,
    types,
    digest,
    setReap: (next: Reap) => {
      reap = next
    },
  }
}

type Harness = ReturnType<typeof harness>

/** A settled leaf with an open PR, its remote sandbox stopped since its last
 * execution ended. */
async function seedSettledLeaf(h: Harness): Promise<void> {
  const ticket = await h.tickets.create(
    { title: SLUG, body: 'merged build', labels: [] },
    { requestedId: 'T-merged' },
  )
  await h.store.createBuild({ slug: SLUG, repo: REPO, ticket: ticket.ref, branch: `ab/${SLUG}` })
  await h.append('build.created', { ticket: ticket.ref, repo: REPO, baseBranch: 'main' })
  await h.append('workspace.provisioned', {
    provider: 'remote-test',
    ref: `${SLUG}-g0`,
    path: '/remote/workspace',
    branch: `ab/${SLUG}`,
    base: { source: 'existing', sha: BASE },
  })
  await h.append('spec.imported', { artifact: { kind: 'spec', rev: 0 }, ticket: ticket.ref })
  await h.append('target.moved', { branch: 'main', sha: BASE })
  await h.append('execution.started', {
    provider: 'remote-test',
    workspaceRef: `${SLUG}-g0`,
    instance: `${SLUG}-1`,
  })
  await h.append('finalize.completed', { pr: PR }, KERNEL)
  await h.append('execution.ended', {
    instance: `${SLUG}-1`,
    workspaceRef: `${SLUG}-g0`,
    outcome: 'completed',
    exitCode: 0,
  })
}

async function seedPendingPublication(h: Harness, sha: string): Promise<void> {
  await h.append(
    'publication.requested',
    {
      operation: 'implement',
      branch: `ab/${SLUG}`,
      sha,
      round: 1,
      base: BASE,
      artifact: { kind: 'plan', rev: 0 },
    },
    KERNEL,
  )
}

function merge(h: Harness): void {
  h.forge.setPrState(PR.number, { state: 'merged', sha: SQUASH, headSha: HEAD })
}

function expectCompletedWithoutResume(h: Harness, events: string[]): void {
  expect(events).toContain('build.completed')
  expect(h.calls.preservation).toBe(0)
  expect(h.calls.fence).toBe(0)
  expect(events).not.toContain('workspace.fenced')
}

describe('merged completion (#1443)', () => {
  test('a stopped workspace with too little budget left still completes in one visit', async () => {
    const h = harness()
    await seedSettledLeaf(h)
    merge(h)

    const report = await h.invoke()
    const events = await h.types()
    expect(report.merged).toBe(1)
    expectCompletedWithoutResume(h, events)
    expect(events.indexOf('build.completed')).toBeLessThan(events.indexOf('workspace.released'))
    expect(h.calls.reap).toBe(1)
    expect((await h.tickets.get('T-merged'))?.state).toBe('Done')
    expect((await h.digest())?.releasePending).toBeUndefined()
  })

  test('a deferred cleanup leaves the build completed and is retried later', async () => {
    const h = harness()
    await seedSettledLeaf(h)
    merge(h)
    h.setReap(async () => {
      throw new WorkspaceRecoveryDeferred('cleanup', { remainingMs: 0 })
    })

    await h.invoke()
    let events = await h.types()
    expectCompletedWithoutResume(h, events)
    expect(events).not.toContain('workspace.released')
    expect(events).not.toContain('infrastructure.cleanup-attempted')
    expect((await h.digest())?.releasePending).toBe(true)

    h.setReap(reaped)
    await h.invoke()
    events = await h.types()
    expect(events.filter((type) => type === 'build.completed')).toHaveLength(1)
    expect(events.at(-1)).toBe('workspace.released')
    expect((await h.digest())?.releasePending).toBeUndefined()
  })

  test('a failed cleanup is a janitor episode on the completed build, retried after backoff', async () => {
    const h = harness()
    await seedSettledLeaf(h)
    merge(h)
    h.setReap(async () => {
      throw new Error('sandbox delete failed')
    })

    await h.invoke()
    let events = await h.types()
    expectCompletedWithoutResume(h, events)
    expect(events).toContain('infrastructure.cleanup-attempted')
    expect(events).toContain('build.janitor-attempt-failed')
    expect(events).not.toContain('infrastructure.failed')
    expect((await h.digest())?.releasePending).toBe(true)

    h.setReap(reaped)
    await h.invoke()
    events = await h.types()
    expect(events).toContain('workspace.released')
    expect(events).toContain('build.janitor-recovered')
  })

  for (const visit of ['first observation', 'revisit'] as const)
    test(`a pending publication below a squash-merged head is covered (${visit})`, async () => {
      const h = harness()
      const below = OTHER
      h.forge.seedCommit(BASE)
      h.forge.seedCommit(below, [BASE])
      h.forge.seedCommit(HEAD, [below])
      h.forge.seedCommit(SQUASH, [BASE])
      await seedSettledLeaf(h)
      await seedPendingPublication(h, below)
      merge(h)
      if (visit === 'revisit') {
        // An earlier runtime recorded the merge and stopped before completing.
        await h.append('pr.merged', { sha: SQUASH })
      }

      await h.invoke()
      const events = await h.types()
      expectCompletedWithoutResume(h, events)
      expect(h.calls.settle).toBe(0)
      const lost = (await h.store.getEvents(SLUG)).find((e) => e.type === 'publication.lost')
      expect(lost?.payload).toMatchObject({ sha: below })
      expect(events.indexOf('publication.lost')).toBeLessThan(events.indexOf('workspace.released'))
    })

  test('an uncovered pending publication is settled; its deferral only delays cleanup', async () => {
    const h = harness()
    h.forge.seedCommit(BASE)
    h.forge.seedCommit(OTHER, [BASE])
    h.forge.seedCommit(HEAD, [BASE])
    h.forge.seedCommit(SQUASH, [BASE])
    await seedSettledLeaf(h)
    await seedPendingPublication(h, OTHER)
    merge(h)

    await h.invoke()
    const events = await h.types()
    expect(h.calls.settle).toBe(1)
    expect(events).toContain('build.completed')
    expect(events).not.toContain('publication.lost')
    expect(events).not.toContain('workspace.released')
    expect((await h.digest())?.releasePending).toBe(true)
  })

  test('a merged build observes no target move and holds or requests no slot', async () => {
    const h = harness()
    await seedSettledLeaf(h)
    merge(h)
    // An earlier runtime recorded the merge and stopped before completing.
    await h.append('pr.merged', { sha: SQUASH })
    h.forge.seedBranch('main', MOVED)
    h.setReap(async () => {
      throw new WorkspaceRecoveryDeferred('cleanup', { remainingMs: 0 })
    })

    const facts = (await readBuildFacts(h.store, SLUG)).value
    const build = capacityBuildFromFacts((await h.store.getBuild(SLUG))!, facts)
    expect(occupiesCapacity(build, h.clock())).toBe(false)
    expect(slotRequest(build, h.clock())).toBeUndefined()

    await h.invoke()
    const events = await h.types()
    expect(events.slice(events.indexOf('pr.merged'))).not.toContain('target.moved')
    expect(events).toContain('build.completed')
  })

  test('a merged leaf with unfinished phase work is never admitted or launched', async () => {
    const h = harness()
    await seedSettledLeaf(h)
    // A spec revision restarts the pipeline, then the PR merges; completion
    // fails on a tracker outage, so the build stays merged and nonterminal.
    await h.append(
      'spec.revised',
      { artifact: { kind: 'spec', rev: 1 }, operator: { user: 'operator' } },
      KERNEL,
    )
    await h.append('pr.merged', { sha: SQUASH })
    merge(h)
    h.tickets.transition = async () => {
      throw new Error('temporary tracker outage')
    }

    await h.invoke()
    const events = await h.types()
    expect(events).toContain('build.janitor-attempt-failed')
    expect(events).not.toContain('build.completed')
    expect(events.slice(events.indexOf('pr.merged'))).not.toContain('slot.admitted')
    expect(h.calls.launch).toBe(0)
  })

  test('closed-unmerged completion keeps preservation', async () => {
    const h = harness()
    await seedSettledLeaf(h)
    h.forge.setPrState(PR.number, { state: 'closed' })

    await h.invoke()
    const events = await h.types()
    // Unchanged: the release preserves first, and the stopped sandbox's
    // resume defers it.
    expect(h.calls.fence).toBe(1)
    expect(h.calls.preservation).toBe(1)
    expect(events).not.toContain('workspace.released')
  })
})

test('a pending merged release costs the same at any log length and nothing once released', async () => {
  const { mergedReleaseReadBudget } = await import('../testing/reduced-read-budget')
  await mergedReleaseReadBudget()
})

test('a completed merged node with a pending release is revisited until it lands', async () => {
  const h = harness()
  const ticket = { source: 'fake', id: 'T-node', title: 'node' }
  await h.store.createBuild({ slug: SLUG, repo: REPO, ticket, branch: `ab/${SLUG}` })
  await h.append('build.created', { ticket, repo: REPO, baseBranch: 'main', kind: 'node' })
  await h.append('workspace.provisioned', {
    provider: 'remote-test',
    ref: `${SLUG}-g0`,
    path: '/remote/workspace',
    branch: `ab/${SLUG}`,
    base: { source: 'existing', sha: BASE },
  })
  await h.append('node.opened', { sha: BASE })
  await h.append('pr.merged', { sha: SQUASH })
  await h.append('build.completed', { outcome: 'merged' })
  expect((await h.digest())?.releasePending).toBe(true)

  await h.invoke()
  expect((await h.types()).at(-1)).toBe('workspace.released')
  expectCompletedWithoutResume(h, await h.types())
  expect((await h.digest())?.releasePending).toBeUndefined()
})
