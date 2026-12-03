/**
 * The wake index's shared contract (SPEC §7.2, RFC 0008 §5.1–§5.3): the wake
 * feed and head, the work-build index's duties and due times, and the forge
 * mapping. `describeBuildStoreContract` runs it, so every adapter — memory,
 * SQLite, Postgres, and the remote client over each — answers identically.
 */
import { describe, expect, test } from 'bun:test'
import { reverseClosure, storeLandingSource } from '../kernel/change-presence'
import type { EventWrite } from '../events/catalog'
import { DISPATCHER, humanActor, KERNEL } from '../events/envelope'
import type { Objective } from '../objective'
import { manualClock } from '../testing/fixed'
import { BuildFeedValidationError, compareChangePositions } from './build-feed'
import type { BuildStoreFactory } from './contract'
import type { BuildStore, Clock } from './types'

const T0 = '2026-07-15T12:00:00.000Z'
const SHA = (char: string) => char.repeat(40)
const TICKET = { source: 'file', id: 'T-1' }

type ManualClock = Clock & { advance(ms: number): void; set(iso: string): void }

const at = (minutes: number) => new Date(Date.parse(T0) + minutes * 60_000).toISOString()

async function withClockedStore(
  factory: BuildStoreFactory,
  run: (store: BuildStore, clock: ManualClock) => Promise<void>,
): Promise<void> {
  const clock = manualClock(T0)
  const { store, cleanup } = await factory({ clock })
  try {
    await run(store, clock)
  } finally {
    await store.close()
    await cleanup?.()
  }
}

const write = (type: string, payload: unknown, actor = DISPATCHER) =>
  ({ actor, type, payload }) as unknown as EventWrite

const created = (kind: 'work' | 'node' = 'work', baseBranch = 'main', node?: string) =>
  ({
    actor: DISPATCHER,
    type: 'build.created',
    payload: {
      ticket: TICKET,
      repo: 'acme/app',
      baseBranch,
      kind,
      ...(node !== undefined ? { target: { ticket: TICKET, build: node } } : {}),
    },
  }) as EventWrite<'build.created'>

const quiet = (branch = 'main') =>
  write('target.distance', { branch, sha: SHA('a'), head: SHA('b'), count: 1 })
const wake = () => write('build.priority-set', { priority: 'urgent' }, humanActor('operator'))
const completed = (outcome = 'merged') => write('build.completed', { outcome })
const aborted = () => write('build.aborted', {}, KERNEL)
const provisioned = (slug: string) =>
  write('workspace.provisioned', {
    provider: 'p',
    ref: 'w',
    branch: `ab/${slug}`,
    base: { source: 'remote', sha: SHA('a') },
  })
const hosted = () =>
  write(
    'pr-attachment.hosted',
    {
      designationSeq: 1,
      asset: {
        provider: 'github-release',
        repository: 'acme/assets',
        releaseId: 1,
        assetId: 2,
        url: 'https://example.invalid/a.png',
      },
    },
    KERNEL,
  )
const settled = (proposal: string, outcome = 'declined') =>
  write('attempt.settled', { attempt: { proposal, ticket: TICKET }, outcome })
const rejected = (proposal: string) =>
  write('attempt.ticket-rejected', { proposal, ticket: TICKET, state: 'rejected' })
const started = (instance: string) =>
  write('execution.started', { provider: 'local', workspaceRef: '/ws', instance })
const ended = (instance: string) =>
  write('execution.ended', { instance, workspaceRef: '/ws', outcome: 'completed' })
const parent = (node: string | null) => ({
  target: node === null ? null : { ticket: TICKET, build: node },
  branch: node === null ? 'main' : `ab/${node}`,
})
const parentMove = (
  type: 'node.parent-requested' | 'node.parent-accepted',
  from: string | null,
  to: string | null,
) => write(type, { id: `pc-${type}`, old: parent(from), next: parent(to), revision: 'r1' })
const prOpened = (number: number) =>
  write('pr.opened', {
    pr: { number, url: `https://example.invalid/${number}`, headSha: SHA('a') },
  })
const waitRequested = (id: string) =>
  write(
    'wait.requested',
    { id, phase: 'implement', round: 1, tickets: ['T-2'], reason: 'needs T-2' },
    { kind: 'agent', role: 'implementer', session: 's' } as never,
  )
const waitEntered = (id: string, escalation: string) =>
  write('wait.entered', {
    id,
    escalation,
    tickets: [{ source: 'file', id: 'T-2' }],
    reason: 'needs T-2',
    question: 'end the wait?',
  })
const pollChecked = (unchangedSince: string, after = 600, poll = 120) =>
  write('node.poll-checked', {
    activityKey: 'k',
    unchangedSince,
    nodeIdleAfterSeconds: after,
    nodeIdlePollSeconds: poll,
  })

function objective(maxHours: number): Objective {
  return {
    purpose: 'p95 latency',
    metric: {
      kind: 'command',
      command: 'bun bench.ts',
      direction: 'minimize',
      samples: 3,
      harness: ['bench/**'],
    },
    target: { epsilon: { relative: 0.03 } },
    budget: { maxHours },
    stop: { mode: 'abort' },
    proposer: { concurrency: 2 },
  }
}

async function entry(store: BuildStore, repo: string, slug: string) {
  return (await store.listWorkBuilds(repo)).find((build) => build.slug === slug)
}

const slugs = (builds: readonly { slug: string }[]) => builds.map((build) => build.slug)

/**
 * A mixed history touching every dispatch fact, for the SQL adapters'
 * backfill tests: they rebuild the wake index from the log and compare it
 * with the trigger-maintained rows. `clock` must be the store's clock.
 * Returns the builds whose latest write is quiet, which the migration rule
 * initializes at wake position 0.
 */
export async function seedWakeHistory(
  store: BuildStore,
  clock: { set(iso: string): void },
  repo: string,
): Promise<{ quietLast: string[] }> {
  let minute = 0
  const step = () => clock.set(at(++minute))
  const append = async (slug: string, event: EventWrite) => {
    step()
    await store.append(slug, event)
  }
  const create = async (slug: string, kind: 'work' | 'node' = 'work') => {
    step()
    await store.createBuild({
      slug,
      repo,
      ticket: { source: 'github', id: slug },
      branch: `ab/${slug}`,
      created: created(kind),
    })
  }
  await create('h-open')
  await append(
    'h-open',
    write('pr.opened', { pr: { number: 7, url: 'https://example.invalid/7', headSha: SHA('a') } }),
  )
  expect(await store.claimLease('h-open', 'runner', 60_000)).toBe(true)
  await create('h-merged')
  await append('h-merged', provisioned('h-merged'))
  await append(
    'h-merged',
    write(
      'publication.requested',
      {
        operation: 'implement',
        branch: 'ab/h-merged',
        sha: SHA('b'),
        base: SHA('0'),
        round: 1,
        artifact: { kind: 'implement-notes', rev: 0 },
      },
      KERNEL,
    ),
  )
  await append('h-merged', write('pr.merged', { sha: SHA('c') }))
  await append('h-merged', completed())
  await create('h-reclaim')
  await append('h-reclaim', hosted())
  step()
  const second = await store.append('h-reclaim', hosted())
  await append('h-reclaim', write('pr-attachment.reclaimed', { hostedSeq: second.seq }))
  await append('h-reclaim', completed('abandoned'))
  await create('h-reject')
  await append('h-reject', settled('p1'))
  await append('h-reject', settled('p2'))
  await append('h-reject', rejected('p1'))
  await append('h-reject', completed('abandoned'))
  await create('h-exec')
  await append('h-exec', started('i1'))
  await create('h-janitor')
  await append('h-janitor', completed('abandoned'))
  await append(
    'h-janitor',
    write('build.janitor-attempt-failed', {
      firstFailureAt: at(0),
      attempt: 1,
      message: 'boom',
      nextAttemptAt: at(500),
    }),
  )
  await create('h-node', 'node')
  await append('h-node', write('node.opened', { sha: SHA('f') }))
  await append(
    'h-node',
    write('node.rewritten', { id: 'tx', previous: SHA('f'), head: SHA('9') }, KERNEL),
  )
  await append(
    'h-node',
    write('node.parent-accepted', {
      id: 'pc',
      old: { target: null, branch: 'main' },
      next: { target: null, branch: 'release' },
      revision: 'r1',
    }),
  )
  const compared = { parentSha: SHA('a'), headSha: SHA('b'), ahead: 1 }
  await append('h-node', write('node.compared', compared))
  await append('h-node', pollChecked(at(0)))
  await append('h-node', write('node.compared', { ...compared, ahead: 2 }))
  await append(
    'h-node',
    write('optimization.objective-accepted', {
      objective: objective(1),
      revision: 1,
      harnessPin: SHA('a'),
      specRev: 0,
    }),
  )
  await append('h-node', started('n1'))
  // Ticket waits, live PRs, children and reparents, and a ticket's builds.
  step()
  await store.createBuild({
    slug: 'h-wait',
    repo,
    ticket: { source: 'file', id: 'T-7' },
    created: created('work', 'main', 'h-node'),
  })
  await append('h-wait', waitRequested('w1'))
  await append('h-wait', waitEntered('w1', 'e1'))
  await append('h-wait', write('pr.conflicted', { baseSha: SHA('b') }))
  step()
  await store.createBuild({ slug: 'h-child', repo, ticket: { source: 'file', id: 'T-7' } })
  await append('h-child', parentMove('node.parent-requested', null, 'h-node'))
  await append('h-child', completed('abandoned'))
  await append('h-open', write('pr.closed', {}))
  await append('h-open', prOpened(8))
  // Landings: a node recorded at its merge, an unrecorded node, an aborted
  // merge and a merge whose PR later closed.
  await create('h-landed', 'node')
  await append('h-landed', write('pr.merged', { sha: SHA('d') }))
  await append(
    'h-landed',
    write('node.contribution-recorded', {
      landing: SHA('d'),
      head: SHA('e'),
      base: SHA('f'),
      identities: ['build:h-merged', `foreign:${SHA('1')}`],
    }),
  )
  await create('h-unrecorded', 'node')
  await append('h-unrecorded', write('pr.merged', { sha: SHA('e') }))
  await create('h-unmerged')
  await append('h-unmerged', write('pr.merged', { sha: SHA('2') }))
  await append('h-unmerged', aborted())
  await append('h-unmerged', write('pr.merged', { sha: SHA('3') }))
  await append('h-unmerged', write('pr.closed', {}))
  await create('h-quiet')
  await append('h-quiet', quiet())
  step()
  await store.createBuild({ slug: 'h-bare', repo })
  return { quietLast: ['h-janitor', 'h-quiet'] }
}

/**
 * The SQL adapters' older- and newer-writer check: `raw` inserts an event row
 * the way another binary would, bypassing the store. A newer writer's unknown
 * type wakes; an older writer's execution start on an optimization node is
 * recorded but not folded, and the next current append folds that gap.
 */
export async function checkRawWakeWriters(
  store: BuildStore,
  clock: { advance(ms: number): void },
  raw: (slug: string, seq: number, type: string, payload: unknown) => Promise<unknown>,
): Promise<void> {
  const repo = 'work/raw'
  await store.createBuild({ slug: 'raw', repo })
  const head = await store.getRepoWakeHead(repo)
  await raw('raw', 1, 'future.fixture.control', {})
  const feed = await store.listBuildsChangedSince(repo, head, { wake: true })
  expect(slugs(feed.builds)).toEqual(['raw'])
  expect(compareChangePositions(feed.position, head)).toBe(1)

  await store.createBuild({ slug: 'opt', repo, created: created('node') })
  await store.append(
    'opt',
    write('optimization.objective-accepted', {
      objective: objective(1),
      revision: 1,
      harnessPin: SHA('a'),
      specRev: 0,
    }),
  )
  const hours = async () => (await entry(store, repo, 'opt'))?.due?.optimizationHours
  await raw('opt', 3, 'execution.started', {
    provider: 'local',
    workspaceRef: '/ws',
    instance: 'n1',
  })
  expect(await hours()).toBeUndefined()
  clock.advance(60_000)
  await store.append('opt', wake())
  expect(await hours()).toBe(at(60))
}

export function describeWakeIndexContract(factory: BuildStoreFactory): void {
  describe('wake feed and head', () => {
    test('quiet events move the change feed only; wake events move the wake feed and head', async () => {
      await withClockedStore(factory, async (store) => {
        const repo = 'wake/repo'
        expect(await store.getRepoWakeHead(repo)).toBe('0')
        expect(await store.listBuildsChangedSince(repo, '0', { wake: true })).toEqual({
          position: '0',
          builds: [],
        })
        expect(await store.getRepo(repo)).toBeNull()

        // Creation wakes.
        await store.createBuild({ slug: 'wake-a', repo, created: created() })
        await store.createBuild({ slug: 'wake-b', repo })
        const afterCreate = await store.listBuildsChangedSince(repo, '0', { wake: true })
        expect(slugs(afterCreate.builds)).toEqual(['wake-a', 'wake-b'])
        expect(afterCreate.position).toBe(await store.getRepoWakeHead(repo))
        expect(afterCreate.builds.at(-1)!.position).toBe(afterCreate.position)

        // Quiet: in the change feed, not the wake feed; the head is unchanged.
        const head = await store.getRepoWakeHead(repo)
        const change = await store.getRepoChangePosition(repo)
        await store.append('wake-a', quiet())
        await store.append(
          'wake-a',
          write('observation.recorded', { id: 'o', kind: 'followup', summary: 's' }, KERNEL),
        )
        expect(
          (await store.listBuildsChangedSince(repo, change)).builds.map((b) => b.slug),
        ).toEqual(['wake-a'])
        expect(await store.listBuildsChangedSince(repo, head, { wake: true })).toEqual({
          position: head,
          builds: [],
        })
        expect(await store.getRepoWakeHead(repo)).toBe(head)

        // Wake: strictly after every earlier position, within the change head,
        // and the build's change position still equals the change head.
        const before = await store.getRepoChangePosition(repo)
        await store.append('wake-b', wake())
        const woken = await store.listBuildsChangedSince(repo, head, { wake: true })
        expect(woken.builds).toHaveLength(1)
        const position = woken.builds[0]!
        expect(position.slug).toBe('wake-b')
        expect(position.position).toBe(woken.position)
        expect(compareChangePositions(position.position, before)).toBe(1)
        const changeHead = await store.getRepoChangePosition(repo)
        expect(compareChangePositions(position.position, changeHead)).toBeLessThanOrEqual(0)
        expect((await store.listBuildsChangedSince(repo, before)).builds).toEqual([
          { slug: 'wake-b', position: changeHead },
        ])

        // Each build once, at its latest wake position, ascending.
        await store.append('wake-a', wake())
        await store.append('wake-b', wake())
        await store.append('wake-a', quiet())
        const twice = await store.listBuildsChangedSince(repo, head, { wake: true })
        expect(slugs(twice.builds)).toEqual(['wake-a', 'wake-b'])
        expect(twice.builds[1]!.position).toBe(twice.position)
        expect(compareChangePositions(twice.builds[0]!.position, twice.builds[1]!.position)).toBe(
          -1,
        )

        // Unknown repositories answer nothing and create no state.
        expect(await store.getRepoWakeHead('wake/other')).toBe('0')
        expect(await store.getRepo('wake/other')).toBeNull()
      })
    })

    test('repository wake types raise the head with an empty build feed; quiet ones do not', async () => {
      await withClockedStore(factory, async (store) => {
        const repo = 'wake/repo-events'
        await store.createBuild({ slug: 'wake-r', repo })
        await store.ensureRepo(repo)
        const head = await store.getRepoWakeHead(repo)
        await store.claimRepoLease(repo, 'run', 60_000)
        await store.beginRepoTick(repo, 'run')
        await store.finishRepoTick(repo, 'run', { outcome: 'failed', error: 'x' }, [
          { actor: DISPATCHER, type: 'dispatcher.tick-started', payload: { run: 'run' } },
          {
            actor: DISPATCHER,
            type: 'dispatcher.tick-failed',
            payload: { run: 'run', error: 'x' },
          },
        ])
        expect(await store.getRepoWakeHead(repo)).toBe(head)
        await store.appendRepo(repo, {
          actor: humanActor('operator'),
          type: 'dispatcher.intake-set',
          payload: { enabled: false },
        })
        const raised = await store.getRepoWakeHead(repo)
        expect(compareChangePositions(raised, head)).toBe(1)
        expect(
          compareChangePositions(raised, await store.getRepoChangePosition(repo)),
        ).toBeLessThanOrEqual(0)
        expect(await store.listBuildsChangedSince(repo, head, { wake: true })).toEqual({
          position: raised,
          builds: [],
        })
      })
    })

    test('rejects non-canonical positions and scoped handles reject', async () => {
      await withClockedStore(factory, async (store) => {
        for (const position of ['01', '-1', 'x', ''])
          await expect(
            store.listBuildsChangedSince('wake/repo', position, { wake: true }),
          ).rejects.toThrow(BuildFeedValidationError)
        await store.createBuild({ slug: 'scoped', repo: 'wake/repo' })
        const scoped = store.scopeBuild('scoped')
        await expect(scoped.getRepoWakeHead('wake/repo')).rejects.toThrow()
        await expect(scoped.listWorkBuilds('wake/repo')).rejects.toThrow()
      })
    })
  })

  describe('work-build index', () => {
    test('open builds are work builds; completed builds leave unless a duty holds them', async () => {
      await withClockedStore(factory, async (store) => {
        const repo = 'work/duties'
        expect(await store.listWorkBuilds(repo)).toEqual([])
        expect(await store.getRepo(repo)).toBeNull()
        for (const slug of ['plain', 'release', 'reclaim', 'reject', 'exec', 'audit'])
          await store.createBuild({ slug, repo, created: created() })
        const listed = await store.listWorkBuilds(repo)
        expect(slugs(listed)).toEqual(['audit', 'exec', 'plain', 'reclaim', 'reject', 'release'])
        expect(listed.every((build) => build.duties.join() === 'open')).toBe(true)
        expect(listed.every((build) => /^[1-9][0-9]*$/.test(build.wakePosition))).toBe(true)

        await store.append('plain', completed())
        expect(await entry(store, repo, 'plain')).toBeUndefined()

        // A merged build with an open workspace stays until it is released.
        await store.append('release', provisioned('release'))
        await store.append('release', write('pr.merged', { sha: SHA('c') }))
        await store.append('release', completed())
        expect((await entry(store, repo, 'release'))?.duties).toEqual(['workspace-release'])
        await store.append('release', write('workspace.released', {}))
        expect(await entry(store, repo, 'release')).toBeUndefined()

        // Two hosted attachments reclaimed out of order leave only after the second.
        const first = await store.append('reclaim', hosted())
        const second = await store.append('reclaim', hosted())
        await store.append('reclaim', completed())
        expect((await entry(store, repo, 'reclaim'))?.duties).toEqual(['attachment-reclaim'])
        await store.append('reclaim', write('pr-attachment.reclaimed', { hostedSeq: second.seq }))
        expect((await entry(store, repo, 'reclaim'))?.duties).toEqual(['attachment-reclaim'])
        await store.append('reclaim', write('pr-attachment.reclaimed', { hostedSeq: first.seq }))
        expect(await entry(store, repo, 'reclaim')).toBeUndefined()

        // A rejection re-pended after an earlier settle-and-reject cycle.
        await store.append('reject', settled('p1'))
        await store.append('reject', rejected('p1'))
        await store.append('reject', completed())
        expect(await entry(store, repo, 'reject')).toBeUndefined()
        await store.append('reject', settled('p1'))
        expect((await entry(store, repo, 'reject'))?.duties).toEqual(['attempt-rejection'])
        await store.append('reject', rejected('p1'))
        expect(await entry(store, repo, 'reject')).toBeUndefined()

        // An open execution holds the build until its own instance ends.
        await store.append('exec', started('i1'))
        await store.append('exec', completed())
        expect((await entry(store, repo, 'exec'))?.duties).toEqual(['execution'])
        await store.append('exec', ended('other'))
        expect((await entry(store, repo, 'exec'))?.duties).toEqual(['execution'])
        await store.append('exec', ended('i1'))
        expect(await entry(store, repo, 'exec')).toBeUndefined()

        // A kernel landing that requested an audit holds it until audited.
        const landed = (operation?: string) =>
          write(
            'integration.landed',
            {
              ...(operation !== undefined ? { operation } : {}),
              head: SHA('a'),
              landed: SHA('b'),
              provenance: 'kernel',
              verified: true,
              fenced: false,
            },
            KERNEL,
          )
        await store.append('audit', landed('op-1'))
        await store.append('audit', completed())
        expect((await entry(store, repo, 'audit'))?.duties).toEqual(['integration-audit'])
        await store.append(
          'audit',
          write(
            'integration.audited',
            { operation: 'op-1', verifiedTree: SHA('c'), landedTree: SHA('c'), identities: [] },
            KERNEL,
          ),
        )
        expect(await entry(store, repo, 'audit')).toBeUndefined()

        // An abort after completion re-opens membership like `listOpenBuilds`.
        await store.append('plain', aborted())
        expect((await entry(store, repo, 'plain'))?.duties).toEqual(['open'])
      })
    })

    test('janitor backoff is due at nextAttemptAt until recovery or the first abort', async () => {
      await withClockedStore(factory, async (store) => {
        const repo = 'work/janitor'
        await store.createBuild({ slug: 'jan', repo, created: created() })
        const failed = (nextAttemptAt: string) =>
          write('build.janitor-attempt-failed', {
            firstFailureAt: at(0),
            attempt: 1,
            message: 'boom',
            nextAttemptAt,
          })
        await store.append('jan', failed(at(10)))
        expect((await entry(store, repo, 'jan'))?.due).toEqual({ janitor: at(10) })
        expect((await entry(store, repo, 'jan'))?.dueAt).toBe(at(10))
        await store.append('jan', write('build.janitor-recovered', {}))
        expect((await entry(store, repo, 'jan'))?.due).toBeUndefined()
        await store.append('jan', failed(at(20)))
        // The first abort ends the episode.
        await store.append('jan', aborted())
        expect((await entry(store, repo, 'jan'))?.due).toBeUndefined()
        // A failure after it is not cleared by a second abort.
        await store.append('jan', failed(at(30)))
        await store.append('jan', aborted())
        expect((await entry(store, repo, 'jan'))?.due).toEqual({ janitor: at(30) })
      })
    })

    test('a node idle poll is due exactly when a checkpoint is required', async () => {
      await withClockedStore(factory, async (store, clock) => {
        const repo = 'work/node-poll'
        const due = async (by: string) =>
          slugs(await store.listWorkBuilds(repo, { dueBy: by })).includes('node')
        await store.createBuild({ slug: 'node', repo, created: created('node') })
        // No checkpoint: due from creation.
        expect((await entry(store, repo, 'node'))?.due?.nodePoll).toBe(T0)
        const compared = { parentSha: SHA('a'), headSha: SHA('b'), ahead: 1 }
        await store.append('node', write('node.compared', compared))
        // 600 s idle-after, 120 s poll: checked at 590 s, unchanged since 0.
        clock.set(new Date(Date.parse(T0) + 590_000).toISOString())
        await store.append('node', pollChecked(T0))
        const idle = new Date(Date.parse(T0) + 710_000).toISOString()
        expect((await entry(store, repo, 'node'))?.due?.nodePoll).toBe(idle)
        for (const seconds of [599, 709])
          expect(await due(new Date(Date.parse(T0) + seconds * 1000).toISOString())).toBe(false)
        expect(await due(idle)).toBe(true)

        // An identical observation, keys reordered, leaves it unchanged.
        clock.advance(5_000)
        await store.append(
          'node',
          write('node.compared', { ahead: 1, headSha: SHA('b'), parentSha: SHA('a') }),
        )
        expect((await entry(store, repo, 'node'))?.due?.nodePoll).toBe(idle)
        // Ignored activity leaves it unchanged.
        await store.append(
          'node',
          write('session.started', { session: 's', role: 'r', runner: 'x', phase: 'plan' }, KERNEL),
        )
        expect((await entry(store, repo, 'node'))?.due?.nodePoll).toBe(idle)
        // A changed observation is due when it arrives; reverting restores the idle poll.
        clock.advance(5_000)
        const changedAt = clock().toISOString()
        await store.append('node', write('node.compared', { ...compared, ahead: 2 }))
        expect((await entry(store, repo, 'node'))?.due?.nodePoll).toBe(changedAt)
        clock.advance(5_000)
        await store.append('node', write('node.compared', compared))
        expect((await entry(store, repo, 'node'))?.due?.nodePoll).toBe(idle)
        // A command-kind event, even a quiet one, is due at its time.
        clock.advance(5_000)
        const commandAt = clock().toISOString()
        await store.append('node', quiet())
        expect((await entry(store, repo, 'node'))?.due?.nodePoll).toBe(commandAt)

        // An idle checkpoint is due a poll interval later.
        clock.advance(60_000)
        const checkedAt = clock().toISOString()
        await store.append('node', pollChecked(T0))
        expect((await entry(store, repo, 'node'))?.due?.nodePoll).toBe(
          new Date(Date.parse(checkedAt) + 120_000).toISOString(),
        )
      })
    })

    test('the execution lease is due at its expiry while held', async () => {
      await withClockedStore(factory, async (store, clock) => {
        const repo = 'work/lease'
        await store.createBuild({ slug: 'leased', repo, created: created() })
        expect((await entry(store, repo, 'leased'))?.due).toBeUndefined()
        expect(await store.claimLease('leased', 'runner', 60_000)).toBe(true)
        expect((await entry(store, repo, 'leased'))?.due).toEqual({ lease: at(1) })
        clock.advance(30_000)
        expect(await store.heartbeat('leased', 'runner')).toBe(true)
        expect((await entry(store, repo, 'leased'))?.due).toEqual({
          lease: new Date(Date.parse(T0) + 90_000).toISOString(),
        })
        await store.releaseLease('leased', 'runner')
        expect((await entry(store, repo, 'leased'))?.due).toBeUndefined()
      })
    })

    test('optimization hours are due when active hours reach the budget', async () => {
      await withClockedStore(factory, async (store, clock) => {
        const repo = 'work/hours'
        const hours = async () => (await entry(store, repo, 'opt'))?.due?.optimizationHours
        await store.createBuild({ slug: 'opt', repo, created: created('node') })
        await store.append(
          'opt',
          write('optimization.objective-accepted', {
            objective: objective(1),
            revision: 1,
            harnessPin: SHA('a'),
            specRev: 0,
          }),
        )
        // Nothing runs: never due.
        clock.set(at(120))
        expect(await hours()).toBeUndefined()
        expect(slugs(await store.listWorkBuilds(repo, { dueBy: at(120) }))).toEqual(['opt'])
        await store.append('opt', started('n1'))
        expect(await hours()).toBe(at(180))
        clock.set(at(150))
        await store.append('opt', ended('n1'))
        expect(await hours()).toBeUndefined()
        clock.set(at(300))
        await store.append('opt', started('n2'))
        expect(await hours()).toBe(at(330))
        // An attempt span overlapping the node's own run counts once.
        clock.set(at(310))
        await store.append(
          'opt',
          write('optimization.activity-recorded', {
            facts: [
              { build: 'att', n: 1, instance: 'a1', kind: 'started', at: at(280) },
              { build: 'att', n: 2, instance: 'a1', kind: 'ended', at: at(305) },
            ],
            accounted: { att: 2 },
            watermark: at(305),
          }),
        )
        expect(await hours()).toBe(at(310))
        await store.append(
          'opt',
          write(
            'optimization.objective-revised',
            { changes: { maxHours: 2 }, revision: 2 },
            humanActor('ada'),
          ),
        )
        expect(await hours()).toBe(at(370))
        await store.append(
          'opt',
          write('optimization.stopped', { cause: 'operator', mode: 'abort' }, KERNEL),
        )
        expect(await hours()).toBeUndefined()
      })
    })

    test('dueBy answers exactly the due builds, ascending by due time then slug', async () => {
      await withClockedStore(factory, async (store) => {
        const repo = 'work/due'
        const failed = (nextAttemptAt: string) =>
          write('build.janitor-attempt-failed', {
            firstFailureAt: at(0),
            attempt: 1,
            message: 'boom',
            nextAttemptAt,
          })
        for (const [slug, minutes] of [
          ['d-late', 30],
          ['d-b', 10],
          ['d-a', 10],
          ['d-none', -1],
        ] as const) {
          await store.createBuild({ slug, repo, created: created() })
          if (minutes >= 0) await store.append(slug, failed(at(minutes)))
        }
        expect(slugs(await store.listWorkBuilds(repo, { dueBy: at(9) }))).toEqual([])
        expect(slugs(await store.listWorkBuilds(repo, { dueBy: at(10) }))).toEqual(['d-a', 'd-b'])
        expect(
          slugs(await store.listWorkBuilds(repo, { dueBy: '2026-07-15T13:00:00+01:00' })),
        ).toEqual([])
        expect(slugs(await store.listWorkBuilds(repo, { dueBy: at(60) }))).toEqual([
          'd-a',
          'd-b',
          'd-late',
        ])
        // A finished build is never due.
        await store.append('d-late', completed('abandoned'))
        expect(slugs(await store.listWorkBuilds(repo, { dueBy: at(60) }))).toEqual(['d-a', 'd-b'])
      })
    })

    test('forge mapping finds work builds by PR number, head SHA and target branch', async () => {
      await withClockedStore(factory, async (store) => {
        const repo = 'work/mapping'
        await store.createBuild({ slug: 'm-a', repo, created: created('work', 'main') })
        await store.createBuild({ slug: 'm-b', repo, created: created('work', 'main') })
        await store.createBuild({ slug: 'm-done', repo, created: created('work', 'main') })
        await store.append('m-done', completed())
        await store.append(
          'm-a',
          write('pr.opened', {
            pr: { number: 7, url: 'https://example.invalid/7', headSha: SHA('a') },
          }),
        )
        await store.append(
          'm-a',
          write(
            'publication.requested',
            {
              operation: 'implement',
              branch: 'ab/m-a',
              sha: SHA('d'),
              base: SHA('0'),
              round: 1,
              artifact: { kind: 'implement-notes', rev: 0 },
            },
            KERNEL,
          ),
        )
        await store.append(
          'm-b',
          write('target.moved', { branch: 'release', sha: SHA('e') }, KERNEL),
        )
        // A node's rewrite moves its head and an accepted reparent its
        // destination; a leaf's reconcile rewrite moves its head.
        await store.createBuild({ slug: 'm-node', repo, created: created('node', 'main') })
        await store.append('m-node', write('node.opened', { sha: SHA('f') }))
        await store.append(
          'm-node',
          write('node.rewritten', { id: 'tx', previous: SHA('f'), head: SHA('9') }, KERNEL),
        )
        await store.append(
          'm-node',
          write('node.parent-accepted', {
            id: 'pc',
            old: { target: null, branch: 'main' },
            next: { target: null, branch: 'release' },
            revision: 'r1',
          }),
        )
        await store.append(
          'm-b',
          write(
            'reconcile.completed',
            { headSha: SHA('8'), rewriteId: 'rw', artifact: { kind: 'reconcile-notes', rev: 0 } },
            KERNEL,
          ),
        )
        expect(slugs(await store.listWorkBuilds(repo, { headSha: SHA('9') }))).toEqual(['m-node'])
        expect(slugs(await store.listWorkBuilds(repo, { headSha: SHA('f') }))).toEqual([])
        expect(slugs(await store.listWorkBuilds(repo, { headSha: SHA('8') }))).toEqual(['m-b'])
        expect(slugs(await store.listWorkBuilds(repo, { prNumber: 7 }))).toEqual(['m-a'])
        expect(slugs(await store.listWorkBuilds(repo, { prNumber: 8 }))).toEqual([])
        expect(slugs(await store.listWorkBuilds(repo, { headSha: SHA('d') }))).toEqual(['m-a'])
        expect(slugs(await store.listWorkBuilds(repo, { headSha: SHA('a') }))).toEqual([])
        expect(slugs(await store.listWorkBuilds(repo, { targetBranch: 'main' }))).toEqual(['m-a'])
        expect(slugs(await store.listWorkBuilds(repo, { targetBranch: 'release' }))).toEqual([
          'm-b',
          'm-node',
        ])
        const a = await entry(store, repo, 'm-a')
        expect(a).toMatchObject({ prNumber: 7, headSha: SHA('d'), targetBranch: 'main' })
        expect(await store.listWorkBuilds('work/unknown', { targetBranch: 'main' })).toEqual([])
      })
    })

    test('webhook mapping finds work builds by own branch, ticket and published SHA', async () => {
      await withClockedStore(factory, async (store) => {
        const repo = 'work/webhook'
        const ticket = { source: 'github', id: '42' }
        const publication = (sha: string) =>
          write(
            'publication.requested',
            {
              operation: 'implement',
              branch: 'ab/w-a',
              sha,
              base: SHA('0'),
              round: 1,
              artifact: { kind: 'implement-notes', rev: 0 },
            },
            KERNEL,
          )
        const create = (slug: string, branch: string, kind: 'work' | 'node' = 'work') =>
          store.createBuild({ slug, repo, ticket, branch, created: created(kind) })
        await create('w-a', 'ab/w-a')
        await store.createBuild({
          slug: 'w-other',
          repo,
          ticket: { source: 'file', id: '42' },
          created: created(),
        })
        await create('w-done', 'ab/w-done')
        await store.append('w-done', publication(SHA('c')))
        await store.append('w-done', completed())
        // A pending duty keeps a completed build in every key.
        await create('w-held', 'ab/w-held')
        await store.append('w-held', started('i1'))
        await store.append('w-held', completed())
        await store.append('w-a', publication(SHA('a')))
        await store.append('w-a', publication(SHA('b').toUpperCase()))
        await create('w-node', 'ab/w-node', 'node')
        await store.append('w-node', write('node.opened', { sha: SHA('e') }))
        await store.append(
          'w-node',
          write('node.rewritten', { id: 'tx', previous: SHA('e'), head: SHA('9') }, KERNEL),
        )
        const look = async (query: Parameters<BuildStore['listWorkBuilds']>[1]) =>
          slugs(await store.listWorkBuilds(repo, query))
        expect(await look({ branch: 'ab/w-a' })).toEqual(['w-a'])
        expect(await look({ branch: 'ab/w-node' })).toEqual(['w-node'])
        expect(await look({ branch: 'ab/w-done' })).toEqual([])
        expect(await look({ branch: 'ab/w-held' })).toEqual(['w-held'])
        expect(await look({ ticket })).toEqual(['w-a', 'w-held', 'w-node'])
        expect(await look({ ticket: { source: 'file', id: '42' } })).toEqual(['w-other'])
        // Every publication stays findable, not just the latest head.
        expect(await look({ publishedSha: SHA('a') })).toEqual(['w-a'])
        expect(await look({ publishedSha: SHA('b') })).toEqual(['w-a'])
        expect(await look({ publishedSha: SHA('e') })).toEqual(['w-node'])
        expect(await look({ publishedSha: SHA('9') })).toEqual(['w-node'])
        expect(await look({ publishedSha: SHA('c') })).toEqual([])

        // Leaving the work set leaves every key; re-opening restores them.
        await store.append('w-a', completed())
        for (const query of [{ branch: 'ab/w-a' }, { publishedSha: SHA('a') }])
          expect(await look(query)).toEqual([])
        expect(await look({ ticket })).toEqual(['w-held', 'w-node'])
        await store.append('w-a', aborted())
        expect(await look({ branch: 'ab/w-a' })).toEqual(['w-a'])
        expect(await look({ publishedSha: SHA('a') })).toEqual(['w-a'])
        expect(await look({ ticket })).toEqual(['w-a', 'w-held', 'w-node'])
        expect(await store.listWorkBuilds('work/unknown', { publishedSha: SHA('a') })).toEqual([])
      })
    })

    test('rejects invalid queries', async () => {
      await withClockedStore(factory, async (store) => {
        for (const query of [
          { dueBy: 'yesterday' },
          { dueBy: '2026-07-15T12:00:00' },
          { prNumber: 0 },
          { prNumber: 1.5 },
          { headSha: '' },
          { targetBranch: '' },
          { prNumber: 1, headSha: 'a' },
          { branch: '' },
          { ticket: { source: 'github' } },
          { ticket: { source: '', id: '1' } },
          { publishedSha: 'not-a-sha' },
          { execution: false },
          { execution: true, node: true },
          { slotCandidates: '' },
          { slotCandidates: 'rules with spaces' },
        ])
          await expect(store.listWorkBuilds('work/repo', query as never)).rejects.toThrow(
            BuildFeedValidationError,
          )
        for (const query of [
          {},
          { childrenOf: '' },
          { childrenOf: 'n', ticketId: 't' },
          { x: 'y' },
        ])
          await expect(store.listRelatedBuilds('work/repo', query as never)).rejects.toThrow(
            BuildFeedValidationError,
          )
        for (const verdict of [
          { position: '01', rules: 'r1' },
          { position: '1', rules: '' },
        ])
          await expect(store.recordSlotIdle('work/repo', 'x', verdict)).rejects.toThrow(
            BuildFeedValidationError,
          )
      })
    })

    test('duty filters list open executions, ticket waits, open nodes and open root PRs', async () => {
      await withClockedStore(factory, async (store) => {
        const repo = 'work/filters'
        const flag = async (query: Record<string, true>) =>
          slugs(await store.listWorkBuilds(repo, query as never))
        for (const slug of ['f-exec', 'f-wait', 'f-pr', 'f-leaf'])
          await store.createBuild({ slug, repo, created: created() })
        await store.createBuild({ slug: 'f-node', repo, created: created('node') })
        await store.createBuild({
          slug: 'f-child',
          repo,
          created: created('work', 'main', 'f-node'),
        })
        expect(await flag({ execution: true })).toEqual([])
        expect(await flag({ ticketWait: true })).toEqual([])
        expect(await flag({ node: true })).toEqual(['f-node'])
        expect(await flag({ openPr: true })).toEqual([])

        // An open execution, even on a completed build, until its own end.
        await store.append('f-exec', started('i1'))
        await store.append('f-exec', completed())
        expect(await flag({ execution: true })).toEqual(['f-exec'])
        await store.append('f-exec', ended('other'))
        expect(await flag({ execution: true })).toEqual(['f-exec'])
        await store.append('f-exec', ended('i1'))
        expect(await flag({ execution: true })).toEqual([])

        // A requested wait until refused; an entered one until it ends.
        await store.append('f-wait', waitRequested('w1'))
        expect(await flag({ ticketWait: true })).toEqual(['f-wait'])
        await store.append(
          'f-wait',
          write('wait.refused', {
            id: 'w1',
            cause: 'unknown-ticket',
            tickets: ['T-2'],
            message: 'no such ticket',
          }),
        )
        expect(await flag({ ticketWait: true })).toEqual([])
        await store.append('f-wait', waitRequested('w2'))
        await store.append('f-wait', waitEntered('w2', 'e2'))
        expect(await flag({ ticketWait: true })).toEqual(['f-wait'])
        const waitEnded = (id: string) =>
          write('wait.ended', { id, cause: 'automatic', message: 'done' })
        await store.append('f-wait', waitEnded('other'))
        expect(await flag({ ticketWait: true })).toEqual(['f-wait'])
        await store.append('f-wait', waitEnded('w2'))
        expect(await flag({ ticketWait: true })).toEqual([])
        await store.append('f-wait', waitEntered('w3', 'e3'))
        await store.append(
          'f-wait',
          write(
            'escalation.answered',
            { id: 'e3', answer: 'go on', resolution: 'guidance' },
            humanActor('operator'),
          ),
        )
        expect(await flag({ ticketWait: true })).toEqual([])
        await store.append('f-wait', waitEntered('w4', 'e4'))
        expect(await flag({ ticketWait: true })).toEqual(['f-wait'])
        await store.append(
          'f-wait',
          write('escalation.raised', {
            id: 'e5',
            phase: 'implement',
            source: 'policy',
            policyCause: 'wait-unresolvable',
            question: 'T-2 was rejected',
          }),
        )
        expect(await flag({ ticketWait: true })).toEqual([])

        // Open root PRs: open or conflicted, never merged, closed or a child's.
        await store.append('f-pr', prOpened(1))
        await store.append('f-child', prOpened(2))
        await store.append('f-leaf', prOpened(3))
        expect(await flag({ openPr: true })).toEqual(['f-leaf', 'f-pr'])
        await store.append('f-pr', write('pr.conflicted', { baseSha: SHA('b') }))
        await store.append('f-leaf', write('pr.closed', {}))
        expect(await flag({ openPr: true })).toEqual(['f-pr'])
        await store.append('f-pr', write('pr.merged', { sha: SHA('c') }))
        expect(await flag({ openPr: true })).toEqual([])
        // A node reparented to the root with a live PR counts; completed, it leaves.
        await store.createBuild({ slug: 'f-sub', repo, created: created('node', 'main', 'f-node') })
        await store.append('f-sub', prOpened(4))
        expect(await flag({ openPr: true })).toEqual([])
        await store.append('f-sub', parentMove('node.parent-accepted', 'f-node', null))
        expect(await flag({ openPr: true })).toEqual(['f-sub'])
        expect(await flag({ node: true })).toEqual(['f-node', 'f-sub'])
        await store.append('f-sub', completed())
        expect(await flag({ openPr: true })).toEqual([])
        expect(await flag({ node: true })).toEqual(['f-node'])
        const nodeEntry = await entry(store, repo, 'f-node')
        expect(await store.listWorkBuilds(repo, { node: true })).toEqual(
          nodeEntry ? [nodeEntry] : [],
        )
        expect(await store.listWorkBuilds('work/unknown', { node: true })).toEqual([])
      })
    })

    test('slot candidates are open builds without an idle verdict under the rules', async () => {
      await withClockedStore(factory, async (store) => {
        const repo = 'work/slots'
        const candidates = (rules = 'r1') => store.listWorkBuilds(repo, { slotCandidates: rules })
        for (const slug of ['s-a', 's-b', 's-done'])
          await store.createBuild({ slug, repo, created: created() })
        await store.append('s-done', completed())
        const listed = await candidates()
        expect(slugs(listed)).toEqual(['s-a', 's-b'])
        const changed = await store.listBuildsChangedSince(repo, '0')
        const position = (slug: string) => changed.builds.find((b) => b.slug === slug)!.position
        expect(listed.map((build) => build.changePosition)).toEqual([
          position('s-a'),
          position('s-b'),
        ])

        // A verdict at the current position hides the build under its rules only,
        // and moves no position, wake head or update time.
        const head = await store.getRepoChangePosition(repo)
        const wakeHead = await store.getRepoWakeHead(repo)
        const updatedAt = (await store.getBuild('s-a'))!.updatedAt
        const verdict = { position: position('s-a'), rules: 'r1' }
        expect(await store.recordSlotIdle(repo, 's-a', verdict)).toBe(true)
        expect(slugs(await candidates())).toEqual(['s-b'])
        expect(slugs(await candidates('r2'))).toEqual(['s-a', 's-b'])
        expect(slugs(await candidates('r0'))).toEqual(['s-a', 's-b'])
        expect(await store.getRepoChangePosition(repo)).toBe(head)
        expect(await store.getRepoWakeHead(repo)).toBe(wakeHead)
        expect((await store.getBuild('s-a'))!.updatedAt).toBe(updatedAt)

        // Any write erases it, quiet ones included; a stale position records nothing.
        await store.append('s-a', quiet())
        const relisted = await candidates()
        expect(slugs(relisted)).toEqual(['s-a', 's-b'])
        expect(await store.recordSlotIdle(repo, 's-a', verdict)).toBe(false)
        expect(slugs(await candidates())).toEqual(['s-a', 's-b'])
        const current = relisted.find((build) => build.slug === 's-a')!.changePosition!
        expect(current).toBe(await store.getRepoChangePosition(repo))
        expect(await store.recordSlotIdle(repo, 's-a', { position: current, rules: 'r1' })).toBe(
          true,
        )
        expect(slugs(await candidates())).toEqual(['s-b'])

        // Completed, unknown or foreign builds record nothing and are never listed.
        const done = { position: position('s-done'), rules: 'r1' }
        expect(await store.recordSlotIdle(repo, 's-done', done)).toBe(false)
        expect(await store.recordSlotIdle(repo, 'missing', verdict)).toBe(false)
        expect(await store.recordSlotIdle('work/other', 's-b', verdict)).toBe(false)
        expect(await store.listWorkBuilds('work/other', { slotCandidates: 'r1' })).toEqual([])
        expect(await store.getRepo('work/other')).toBeNull()

        const scoped = store.scopeBuild('s-a')
        await expect(scoped.recordSlotIdle(repo, 's-a', verdict)).rejects.toThrow()
        await expect(scoped.listRelatedBuilds(repo, { childrenOf: 's-a' })).rejects.toThrow()
      })
    })

    test('related builds list a node children, settled ones included, and a ticket builds', async () => {
      await withClockedStore(factory, async (store) => {
        const repo = 'work/related'
        const children = async (node: string) =>
          slugs(await store.listRelatedBuilds(repo, { childrenOf: node }))
        await store.createBuild({ slug: 'r-node', repo, created: created('node') })
        await store.createBuild({ slug: 'r-other', repo, created: created('node') })
        await store.createBuild({
          slug: 'r-settled',
          repo,
          created: created('work', 'main', 'r-node'),
        })
        await store.append('r-settled', completed())
        await store.createBuild({
          slug: 'r-open',
          repo,
          created: created('work', 'main', 'r-node'),
        })
        // An optimization node's attempts are builds created targeting it.
        await store.createBuild({
          slug: 'r-attempt',
          repo,
          created: created('work', 'main', 'r-other'),
        })
        // Parent moves name both sides, requested or accepted.
        await store.createBuild({ slug: 'r-moved', repo, created: created('node') })
        await store.append('r-moved', parentMove('node.parent-requested', null, 'r-other'))
        await store.createBuild({
          slug: 'r-left',
          repo,
          created: created('node', 'main', 'r-node'),
        })
        await store.append('r-left', parentMove('node.parent-accepted', 'r-node', null))
        expect(await children('r-node')).toEqual(['r-left', 'r-open', 'r-settled'])
        expect(await children('r-other')).toEqual(['r-attempt', 'r-moved'])
        expect(await children('r-open')).toEqual([])
        expect(await store.listRelatedBuilds('work/unknown', { childrenOf: 'r-node' })).toEqual([])
        expect(await store.getRepo('work/unknown')).toBeNull()

        // Every generation of a ticket, by the id recorded at creation.
        const ticket = { source: 'file', id: 'T-9' }
        await store.createBuild({ slug: 'r-gen-1', repo, ticket })
        await store.append('r-gen-1', aborted())
        await store.createBuild({ slug: 'r-gen-2', repo, ticket })
        expect(await store.listRelatedBuilds(repo, { ticketId: 'T-9' })).toEqual([
          { slug: 'r-gen-1' },
          { slug: 'r-gen-2' },
        ])
        expect(await store.listRelatedBuilds(repo, { ticketId: 'T-404' })).toEqual([])
      })
    })
  })

  describe('repository readiness', () => {
    test('counts exactly readiness facts, preserves ever-node and isolates repositories', async () => {
      await withClockedStore(factory, async (store) => {
        const repo = 'readiness/repo'
        expect(await store.getRepoReadiness(repo)).toEqual({ head: '0', everNode: false })
        expect(await store.getRepo(repo)).toBeNull()
        await store.createBuild({ slug: 'ready-work', repo, created: created() })
        for (const event of [
          wake(),
          quiet(),
          write('pr.opened', {
            pr: { number: 1, url: 'https://example.com/1', headSha: SHA('a') },
          }),
        ])
          await store.append('ready-work', event)
        expect(await store.getRepoReadiness(repo)).toEqual({ head: '0', everNode: false })
        const facts = [
          write('node.writer-settled', { id: 'w', outcome: 'completed' }),
          write('node.opened', { sha: SHA('a') }),
          write('node.contribution-recorded', {
            landing: SHA('a'),
            head: SHA('b'),
            base: SHA('c'),
            identities: [],
          }),
          write('pr.closed', {}),
          write('pr.merged', { sha: SHA('a') }),
          completed(),
          aborted(),
          write('pr.closed', {}),
        ]
        for (const [i, event] of facts.entries()) {
          const before = await store.getRepoReadiness(repo)
          await store.append('ready-work', event)
          const after = await store.getRepoReadiness(repo)
          expect(compareChangePositions(after.head, before.head)).toBe(1)
          expect(BigInt(after.head) - BigInt(before.head)).toBe(1n)
          expect(after.head).toBe(String(i + 1))
        }
        await store.createBuild({ slug: 'ready-node', repo, created: created('node') })
        expect((await store.getRepoReadiness(repo)).everNode).toBe(true)
        await store.append('ready-node', completed())
        await store.append('ready-node', aborted())
        expect((await store.getRepoReadiness(repo)).everNode).toBe(true)
        await store.createBuild({
          slug: 'other-ready',
          repo: 'other/readiness',
          created: created(),
        })
        expect(await store.getRepoReadiness('other/readiness')).toEqual({
          head: '0',
          everNode: false,
        })
        const before = await store.getRepoReadiness(repo)
        await store.append('other-ready', completed())
        expect(await store.getRepoReadiness(repo)).toEqual(before)
        await expect(store.scopeBuild('ready-node').getRepoReadiness(repo)).rejects.toThrow()
      })
    })
  })

  describe('landing index', () => {
    const merged = (sha: string) => write('pr.merged', { sha })
    const closed = () => write('pr.closed', {})
    const contribution = (landing: string, identities: string[]) =>
      write('node.contribution-recorded', { landing, head: SHA('e'), base: SHA('f'), identities })

    test('answers confirmed landings by slug, merged SHA and transport, and unrecorded nodes', async () => {
      await withClockedStore(factory, async (store) => {
        const repo = 'land/query'
        const build = async (slug: string, kind: 'work' | 'node', ...events: EventWrite[]) => {
          await store.createBuild({ slug, repo, created: created(kind) })
          for (const event of events) await store.append(slug, event)
        }
        await build('l-leaf', 'work', merged(SHA('1')))
        // The latest terminal fact decides: an abort, then a completion.
        await build('l-reborn', 'work', merged(SHA('2')), aborted(), completed())
        await build('l-aborted', 'work', merged(SHA('3')), aborted())
        await build('l-closed', 'work', merged(SHA('3')), closed())
        await build('l-open', 'work')
        const foreign = `foreign:${SHA('9')}`
        await build(
          'l-node',
          'node',
          contribution(SHA('5'), ['build:l-other']),
          merged(SHA('4')),
          contribution(SHA('4'), ['build:l-leaf', foreign]),
        )
        await build('l-unrecorded', 'node', merged(SHA('6')))
        await build('l-stale', 'node', merged(SHA('7')), contribution(SHA('8'), []))
        await build('l-closed-node', 'node', merged(SHA('a')), closed(), aborted())

        const leaf = { slug: 'l-leaf', sha: SHA('1') }
        const node = { slug: 'l-node', sha: SHA('4'), contribution: ['build:l-leaf', foreign] }
        expect(
          await store.listLandings(repo, {
            slugs: ['l-open', 'l-leaf', 'l-closed', 'l-aborted', 'l-unrecorded', 'l-missing'],
          }),
        ).toEqual([leaf])
        expect(await store.listLandings(repo, { shas: [SHA('4'), SHA('2'), SHA('3')] })).toEqual([
          node,
          { slug: 'l-reborn', sha: SHA('2') },
        ])
        // A leaf transports itself; a node its recorded contribution.
        expect(await store.listLandings(repo, { transports: ['build:l-leaf'] })).toEqual([
          leaf,
          node,
        ])
        expect(
          (await reverseClosure(storeLandingSource(store, repo), ['build:l-leaf'])).sort((a, b) =>
            a.slug.localeCompare(b.slug),
          ),
        ).toEqual([leaf, node])
        expect(await store.listLandings(repo, { transports: [foreign, 'build:l-other'] })).toEqual([
          node,
        ])
        expect(
          await store.listLandings(repo, {
            slugs: ['l-node'],
            shas: [SHA('4'), SHA('1')],
            transports: ['build:l-leaf'],
          }),
        ).toEqual([leaf, node])
        expect(await store.listLandings(repo, { unrecordedNodes: true })).toEqual([
          { slug: 'l-closed-node', sha: SHA('a') },
          { slug: 'l-stale', sha: SHA('7') },
          { slug: 'l-unrecorded', sha: SHA('6') },
        ])

        // A re-merge moves the SHA key; recording the contribution leaves
        // the unrecorded set.
        await store.append('l-leaf', merged(SHA('b')))
        expect(await store.listLandings(repo, { shas: [SHA('1')] })).toEqual([])
        expect(await store.listLandings(repo, { shas: [SHA('b')] })).toEqual([
          { slug: 'l-leaf', sha: SHA('b') },
        ])
        await store.append('l-unrecorded', contribution(SHA('6'), []))
        expect(await store.listLandings(repo, { slugs: ['l-unrecorded'] })).toEqual([
          { slug: 'l-unrecorded', sha: SHA('6'), contribution: [] },
        ])
        expect(slugs(await store.listLandings(repo, { unrecordedNodes: true }))).toEqual([
          'l-closed-node',
          'l-stale',
        ])
      })
    })

    test('the landing revision moves exactly when a confirmed landing changes', async () => {
      await withClockedStore(factory, async (store) => {
        const repo = 'land/revision'
        let last = await store.getRepoLandingRevision(repo)
        expect(last).toBe('0')
        const step = async (moves: boolean) => {
          const next = await store.getRepoLandingRevision(repo)
          expect(compareChangePositions(next, last)).toBe(moves ? 1 : 0)
          last = next
        }
        await store.createBuild({ slug: 'v-leaf', repo, created: created() })
        await store.append('v-leaf', wake())
        await step(false)
        await store.append('v-leaf', merged(SHA('1')))
        await step(true)
        await store.append('v-leaf', wake())
        await step(false)
        await store.append('v-leaf', merged(SHA('2')))
        await step(true)
        await store.append('v-leaf', merged(SHA('2')))
        await step(false)
        await store.append('v-leaf', aborted())
        await step(true)
        await store.append('v-leaf', aborted())
        await step(false)
        await store.append('v-leaf', completed())
        await step(true)
        await store.append('v-leaf', closed())
        await step(true)
        await store.append('v-leaf', closed())
        await step(false)

        await store.createBuild({ slug: 'v-node', repo, created: created('node') })
        await store.append('v-node', merged(SHA('3')))
        await step(false)
        await store.append('v-node', contribution(SHA('4'), ['build:v-leaf']))
        await step(false)
        await store.append('v-node', contribution(SHA('3'), ['build:v-leaf']))
        await step(true)
        await store.append('v-node', contribution(SHA('3'), ['build:v-leaf']))
        await step(false)
        await store.append('v-node', contribution(SHA('3'), ['build:v-leaf', 'build:v-other']))
        await step(true)
        expect(slugs(await store.listLandings(repo, { transports: ['build:v-other'] }))).toEqual([
          'v-node',
        ])
        // Another repository's landings never move this one's revision.
        await store.createBuild({ slug: 'v-elsewhere', repo: 'land/other', created: created() })
        await store.append('v-elsewhere', merged(SHA('5')))
        await step(false)
        expect(await store.getRepoLandingRevision('land/other')).not.toBe('0')
      })
    })

    test('rejects invalid queries; an unknown repository answers empty; scoped handles reject', async () => {
      await withClockedStore(factory, async (store) => {
        expect(await store.listLandings('land/unknown', { slugs: ['x'] })).toEqual([])
        expect(await store.listLandings('land/unknown', { unrecordedNodes: true })).toEqual([])
        expect(await store.getRepoLandingRevision('land/unknown')).toBe('0')
        expect(await store.getRepo('land/unknown')).toBeNull()
        const invalid: unknown[] = [
          {},
          { slugs: [] },
          { slugs: [''] },
          { shas: [' '] },
          { transports: [1] },
          { slugs: 'x' },
          { slugs: ['x'], unrecordedNodes: true },
          { unrecordedNodes: false },
          { other: ['x'] },
          { shas: Array.from({ length: 1001 }, (_, i) => `sha-${i}`) },
        ]
        for (const query of invalid)
          await expect(
            store.listLandings('land/repo', query as { slugs: string[] }),
          ).rejects.toThrow(BuildFeedValidationError)
        await store.createBuild({ slug: 'land-scoped', repo: 'land/repo' })
        const scoped = store.scopeBuild('land-scoped')
        await expect(scoped.listLandings('land/repo', { slugs: ['x'] })).rejects.toThrow()
        await expect(scoped.getRepoLandingRevision('land/repo')).rejects.toThrow()
      })
    })
  })
}
