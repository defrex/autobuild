import { RemoteBuildStore } from '../store/remote/client'
import { autoMergeDeferralObservation } from '../kernel/auto-merge'
/**
 * `ab watch` tests. The pure layer (globs, cursor codec, durations, cadence,
 * record projection, human lines) is tested without IO; the shell is tested
 * over MemoryBuildStore with an injected opener, clock, and delay seam — no
 * live service, no real sleeps. Every end condition (timeout, count,
 * terminal, signal) is driven deterministically through those seams.
 */
import { describe, expect, jest, test } from 'bun:test'
import { DISPATCHER, KERNEL, agentActor, humanActor } from '../events/envelope'
import { validateRepositoryEventWrite } from '../events/repository'
import { manualClock, steppingClock } from '../testing/fixed'
import type { Exec } from '../ports/workspace/git-worktree'
import { MemoryBuildStore } from '../store/memory'
import { leafTransaction } from '../kernel/generators/leaf-restack-log'
import { InvalidAmbientContextError } from './env'
import { runCli } from './main'
import { PhaseSessionError, scopeLocalStoreToPhaseSession } from '../store/phase-session'
import type { BuildStore } from '../store/types'
import {
  abWatch,
  decodeCursor,
  encodeCursor,
  renderWatchLine,
  WATCH_USAGE,
  type AbWatchOpts,
} from './watch'

const REPO = '/main/repo'
const ESCALATION = {
  id: 'esc_1',
  phase: 'implement',
  round: 1,
  source: 'agent',
  question: 'Which auth store?',
} as const

const fakeExec: Exec = async (cmd) =>
  cmd[1] === 'remote'
    ? // No origin remote: identity falls back to the resolved checkout path.
      { stdout: '', stderr: "error: No such remote 'origin'\n", exitCode: 2 }
    : {
        stdout: `${REPO}/.git\n${REPO}/.git\n${REPO}\n`,
        stderr: '',
        exitCode: 0,
      }

function makeStore(): MemoryBuildStore {
  return new MemoryBuildStore({ clock: steppingClock() })
}

async function seedRunningBuild(store: MemoryBuildStore, slug: string): Promise<void> {
  await store.createBuild({ slug, repo: REPO })
  await store.append(slug, {
    actor: KERNEL,
    type: 'runner.attached',
    payload: { instance: 'i1', host: 'h1', resumedFromSeq: 0 },
  })
}

async function appendEscalation(store: MemoryBuildStore, slug: string): Promise<void> {
  await store.append(slug, {
    actor: agentActor('implement', 's_1'),
    type: 'escalation.raised',
    payload: { ...ESCALATION },
  })
}

async function appendGateDeferral(store: MemoryBuildStore, slug: string, pr: number) {
  const command = await store.append(slug, {
    actor: humanActor('operator'),
    type: 'build.auto-merge-requested',
    payload: {},
  })
  await store.append(
    slug,
    autoMergeDeferralObservation(
      { code: 'repository-auto-merge-disabled', detail: 'disabled' },
      pr,
      command.seq,
      `gate-${command.seq}`,
    ),
  )
}

interface Harness {
  out: string[]
  err: string[]
  clock: ReturnType<typeof manualClock>
  base: AbWatchOpts
  openCount: () => number
}

function harness(
  store: MemoryBuildStore,
  overrides: Partial<AbWatchOpts> & {
    openStore?: (ref: string) => BuildStore
    onTick?: () => Promise<void> | void
  } = {},
): Harness {
  const out: string[] = []
  const err: string[] = []
  const clock = manualClock()
  let opened = 0
  const opener =
    overrides.openStore ??
    (() => {
      opened += 1
      return store
    })
  const onTick = overrides.onTick
  const base: AbWatchOpts = {
    targetRepo: REPO,
    env: {},
    exec: fakeExec,
    stdout: (line) => out.push(line),
    stderr: (line) => err.push(line),
    openStore: (ref, token) => opener(ref, token),
    now: clock,
    // One tick per delay call; each advances the clock 1s so a --timeout of
    // `n` seconds ends the watch after exactly n ticks. `onTick` runs side
    // effects (mid-watch appends) at the same deterministic boundary.
    delay: async () => {
      if (onTick !== undefined) await onTick()
      clock.advance(1000)
    },
    json: true,
    ...overrides,
  }
  return { out, err, clock, base, openCount: () => opened }
}

const alreadyAborted = (): AbortSignal => AbortSignal.abort()

describe('watch glob compilation', () => {
  test('an invalid glob fails before the store is opened and nothing reaches stdout', async () => {
    const store = makeStore()
    const h = harness(store)
    await expect(abWatch({ ...h.base, events: ['bogus.*'] })).rejects.toThrow('bogus.*')
    expect(h.openCount()).toBe(0)
    expect(h.out).toEqual([])
  })

  test('any --event replaces the attention set rather than adding to it', async () => {
    const store = makeStore()
    await seedRunningBuild(store, 'b1')
    let calls = 0
    const h = harness(store, {
      onTick: async () => {
        calls += 1
        if (calls === 1) {
          await store.append('b1', {
            actor: agentActor('plan', 's_1'),
            type: 'plan.completed',
            payload: { round: 1, artifact: { kind: 'plan', rev: 0 } },
          })
        }
        if (calls === 2) await appendEscalation(store, 'b1')
      },
    })
    await abWatch({
      ...h.base,
      slugs: ['b1'],
      events: ['plan.*'],
      timeout: '1',
    })
    const types = h.out
      .slice(0, -1)
      .map((line) => (JSON.parse(line) as { event: { type: string } }).event.type)
    expect(types).toEqual(['plan.completed'])
  })
})

describe('watch attention-set defaults', () => {
  test('dispatcher no-progress escalation enters default attention with its diagnostic', async () => {
    const store = makeStore()
    await seedRunningBuild(store, 'b1')
    const question =
      '3 consecutive executions ended normally without build progress. Dispatcher expected run-check unit (attempt 1).'
    let appended = false
    const h = harness(store, {
      onTick: async () => {
        if (appended) return
        appended = true
        await store.append('b1', {
          actor: DISPATCHER,
          type: 'escalation.raised',
          payload: {
            id: 'empty',
            phase: 'setup',
            source: 'policy',
            policyCause: 'execution-no-progress',
            question,
          },
        })
      },
    })
    await abWatch({ ...h.base, slugs: ['b1'], timeout: '2' })
    const records = h.out.slice(0, -1).map((line) => JSON.parse(line))
    expect(records).toHaveLength(1)
    expect(records[0].event.payload.policyCause).toBe('execution-no-progress')
    expect(records[0].state).toMatchObject({
      status: 'blocked',
      openEscalations: [{ id: 'empty', question }],
    })
  })

  test('routine restack conflicts stay out of the default watch; --event follows them', async () => {
    const run = async (events?: string[]) => {
      const store = makeStore()
      await seedRunningBuild(store, 'b1')
      let calls = 0
      const h = harness(store, {
        onTick: async () => {
          calls += 1
          if (calls === 1) {
            await store.append('b1', {
              actor: KERNEL,
              type: 'restack.prepared',
              payload: leafTransaction,
            })
            await store.append('b1', {
              actor: KERNEL,
              type: 'restack.replayed',
              payload: { id: leafTransaction.id, conflicted: true },
            })
          }
          if (calls === 2) await appendEscalation(store, 'b1')
        },
      })
      await abWatch({ ...h.base, slugs: ['b1'], timeout: '3', ...(events ? { events } : {}) })
      return h.out
        .slice(0, -1)
        .map((line) => (JSON.parse(line) as { event: { type: string } }).event.type)
    }
    expect(await run()).toEqual(['escalation.raised'])
    expect(await run(['restack.replayed'])).toEqual(['restack.replayed'])
  })

  test('only attention events are emitted, in order, with the reduction after each', async () => {
    const store = makeStore()
    await seedRunningBuild(store, 'b1')
    let calls = 0
    const h = harness(store, {
      onTick: async () => {
        calls += 1
        if (calls === 1) await appendEscalation(store, 'b1')
        if (calls === 2) {
          await store.append('b1', {
            actor: agentActor('plan', 's_1'),
            type: 'plan.completed',
            payload: { round: 1, artifact: { kind: 'plan', rev: 0 } },
          })
        }
        if (calls === 3) {
          await store.append('b1', {
            actor: DISPATCHER,
            type: 'build.completed',
            payload: { outcome: 'merged' },
          })
        }
      },
    })
    await abWatch({ ...h.base, slugs: ['b1'], timeout: '3' })

    const records = h.out.slice(0, -1).map(
      (line) =>
        JSON.parse(line) as {
          build: string
          event: { type: string; seq: number; payload: Record<string, unknown> }
          state: Record<string, unknown>
          cursor: string
        },
    )
    expect(records.map((record) => record.event.type)).toEqual(['escalation.raised'])
    expect(records[0]).toMatchObject({
      build: 'b1',
      state: {
        status: 'blocked',
        phase: null,
        round: 0,
        openEscalations: [{ id: 'esc_1', question: 'Which auth store?' }],
        pr: null,
        prState: null,
        outcome: null,
      },
    })
    expect(
      decodeCursor(JSON.parse(h.out.at(-1)!).cursor, { store: `${REPO}/.autobuild`, repo: REPO })
        .streams.b1,
    ).toBe(4)
    // The envelope is complete and passed through unchanged.
    expect(records[0]!.event).toMatchObject({ seq: 2, payload: { ...ESCALATION } })
  })

  test('default and explicit repository watches emit repository attention', async () => {
    const seeded = makeStore()
    await seeded.createBuild({ slug: 'b1', repo: REPO })
    await seeded.ensureRepo(REPO)
    await seeded.appendRepo(REPO, {
      actor: DISPATCHER,
      type: 'dispatcher.config-rejected',
      payload: { run: 'r0', error: 'history' },
    })

    // Without --repository: nothing from the journal is ever emitted.
    const quiet = harness(seeded, {
      onTick: async () => {
        await seeded.appendRepo(REPO, {
          actor: DISPATCHER,
          type: 'dispatcher.config-rejected',
          payload: { run: 'r1', error: 'boom' },
        })
      },
    })
    await abWatch({ ...quiet.base, timeout: '1' })
    expect(quiet.out.slice(0, -1).map((line) => JSON.parse(line).event.type)).toEqual([
      'dispatcher.config-rejected',
    ])

    // With --repository: attention events from after the baseline are emitted.
    const loud = harness(seeded, {
      onTick: async () => {
        await seeded.appendRepo(REPO, {
          actor: DISPATCHER,
          type: 'dispatcher.config-rejected',
          payload: { run: 'r2', error: 'boom again' },
        })
      },
    })
    await abWatch({ ...loud.base, repository: true, timeout: '1' })
    const records = loud.out.slice(0, -1).map(
      (line) =>
        JSON.parse(line) as {
          build: string | null
          repo?: string
          event: { type: string }
          state: unknown
        },
    )
    // The pre-existing rejection stays history; the mid-watch rejection is
    // the one attention event.
    expect(records.map((record) => record.event.type)).toEqual(['dispatcher.config-rejected'])
    expect(records[0]).toMatchObject({ build: null, repo: REPO, state: null })
  })
})

describe('watch dynamic membership', () => {
  test('a build created mid-watch joins without a restart and replays no history', async () => {
    const store = makeStore()
    let calls = 0
    const h = harness(store, {
      onTick: async () => {
        calls += 1
        if (calls === 1) {
          await seedRunningBuild(store, 'late')
          await appendEscalation(store, 'late')
        }
        if (calls === 2) {
          await store.append('late', {
            actor: DISPATCHER,
            type: 'build.completed',
            payload: { outcome: 'merged' },
          })
        }
      },
    })
    await abWatch({ ...h.base, events: ['*'], timeout: '3' })

    const records = h.out.slice(0, -1).map(
      (line) =>
        JSON.parse(line) as {
          build: string
          event: { type: string; seq: number }
          cursor: string
        },
    )
    // The escalation appended before discovery is history; the watch joins at
    // the build's current position and emits only what lands after.
    expect(records.map((record) => record.event.type)).toEqual(['build.completed'])
    expect(records[0]).toMatchObject({ build: 'late', event: { seq: 3 } })
    expect(
      decodeCursor(records[0]!.cursor, { store: `${REPO}/.autobuild`, repo: REPO }).streams,
    ).toEqual({ late: 3, '#repo': 0 })
  })

  test('a record whose repoOrigin is an ssh-spelled variant of the origin still joins', async () => {
    // The watch's identity is the https origin; the legacy record's stored
    // origin is scp-like ssh from an older writer vintage. Re-normalizing the
    // recorded side keeps writer vintage from deciding membership.
    const exec: Exec = async (cmd) =>
      cmd[1] === 'remote'
        ? { stdout: 'https://github.com/acme/app.git\n', stderr: '', exitCode: 0 }
        : { stdout: `${REPO}/.git\n${REPO}/.git\n${REPO}\n`, stderr: '', exitCode: 0 }
    const store = makeStore()
    await store.createBuild({
      slug: 'legacy',
      repo: '/old/checkouts/app',
      repoOrigin: 'git@github.com:acme/app.git',
    })
    await store.append('legacy', {
      actor: KERNEL,
      type: 'runner.attached',
      payload: { instance: 'i1', host: 'h1', resumedFromSeq: 0 },
    })
    let calls = 0
    const h = harness(store, {
      exec,
      onTick: async () => {
        calls += 1
        if (calls === 1) await appendEscalation(store, 'legacy')
      },
    })
    await abWatch({ ...h.base, timeout: '2' })
    const records = h.out.slice(0, -1).map((line) => JSON.parse(line) as { build: string })
    expect(records.map((record) => record.build)).toEqual(['legacy'])
  })

  test('a record with a foreign repoOrigin does not join the watch', async () => {
    const store = makeStore()
    await store.createBuild({ slug: 'legacy', repo: '/old/checkouts/app', repoOrigin: REPO })
    await store.createBuild({
      slug: 'foreign',
      repo: '/old/checkouts/app',
      repoOrigin: '/other/repo',
    })
    for (const slug of ['legacy', 'foreign']) {
      await store.append(slug, {
        actor: KERNEL,
        type: 'runner.attached',
        payload: { instance: 'i1', host: 'h1', resumedFromSeq: 0 },
      })
    }
    let calls = 0
    const h = harness(store, {
      onTick: async () => {
        calls += 1
        if (calls === 1) {
          await appendEscalation(store, 'legacy')
          await appendEscalation(store, 'foreign')
        }
      },
    })
    await abWatch({ ...h.base, timeout: '2' })
    const records = h.out.slice(0, -1).map((line) => JSON.parse(line) as { build: string })
    // Only the matching record's event is delivered; the foreign-origin
    // record is invisible to membership discovery.
    expect(records.map((record) => record.build)).toEqual(['legacy'])
  })

  test('a path-mismatched record with no repoOrigin does not join the watch', async () => {
    const store = makeStore()
    // The plain first-arm mismatch: neither identity arm applies — the first
    // arm sees a different checkout path and the fallback arm has no
    // `repoOrigin` to forgive it — so the record is invisible to discovery.
    await seedRunningBuild(store, 'own')
    await store.createBuild({ slug: 'elsewhere', repo: '/other/path' })
    await store.append('elsewhere', {
      actor: KERNEL,
      type: 'runner.attached',
      payload: { instance: 'i1', host: 'h1', resumedFromSeq: 0 },
    })
    let calls = 0
    const h = harness(store, {
      onTick: async () => {
        calls += 1
        if (calls === 1) {
          await appendEscalation(store, 'own')
          await appendEscalation(store, 'elsewhere')
        }
      },
    })
    await abWatch({ ...h.base, timeout: '2' })
    const records = h.out.slice(0, -1).map((line) => JSON.parse(line) as { build: string })
    expect(records.map((record) => record.build)).toEqual(['own'])
  })

  test('with no slugs, an empty active set does not end the watch', async () => {
    const store = makeStore()
    const h = harness(store)
    await abWatch({ ...h.base, timeout: '2' })
    // The watch survived two full discovery ticks before the timeout ended it.
    expect(h.out).toEqual([expect.stringMatching(/^\{"cursor":/)])
    expect(h.err).toEqual([])
  })
})

describe('watch cursor resume', () => {
  test('a cursor delivers each matching event exactly once, including the backlog', async () => {
    const store = makeStore()
    await seedRunningBuild(store, 'b1')

    // Run 1: one matching event, then the count ends the watch.
    let calls = 0
    const first = harness(store, {
      onTick: async () => {
        calls += 1
        if (calls === 1) await appendEscalation(store, 'b1')
      },
    })
    await abWatch({
      ...first.base,
      events: ['escalation.raised', 'phase.failed', 'build.completed'],
      slugs: ['b1'],
      count: 1,
    })
    const records1 = first.out
      .slice(0, -1)
      .map((line) => JSON.parse(line) as { event: { seq: number } })
    expect(records1.map((record) => record.event.seq)).toEqual([2])
    const cursor1 = (JSON.parse(first.out.at(-1)!) as { cursor: string }).cursor

    // Events land while no watch is running — a matching one and a
    // non-matching one.
    await store.append('b1', {
      actor: KERNEL,
      type: 'phase.failed',
      payload: { phase: 'implement', round: 1, attempt: 1, error: 'boom', willRetry: false },
    })
    await store.append('b1', {
      actor: agentActor('plan', 's_1'),
      type: 'plan.completed',
      payload: { round: 1, artifact: { kind: 'plan', rev: 0 } },
    })

    // Run 2: the backlog is delivered exactly once, in seq order.
    const second = harness(store, { signal: alreadyAborted() })
    await abWatch({
      ...second.base,
      events: ['escalation.raised', 'phase.failed', 'build.completed'],
      slugs: ['b1'],
      since: cursor1,
    })
    const records2 = second.out
      .slice(0, -1)
      .map((line) => JSON.parse(line) as { event: { type: string; seq: number } })
    expect(records2.map((record) => record.event.type)).toEqual(['phase.failed'])
    expect(records2.map((record) => record.event.seq)).toEqual([3])

    // Run 3: the cursor from run 2's final position now delivers nothing new.
    const cursor2 = (JSON.parse(second.out.at(-1)!) as { cursor: string }).cursor
    const third = harness(store, { signal: alreadyAborted() })
    await abWatch({
      ...third.base,
      events: ['escalation.raised', 'phase.failed', 'build.completed'],
      slugs: ['b1'],
      since: cursor2,
    })
    expect(third.out.slice(0, -1)).toEqual([])
  })

  test('a resumed backlog record carries the reduction after ITS event, not the final state', async () => {
    const store = makeStore()
    await seedRunningBuild(store, 'b1')

    // A gap holding several matching backlog events: the first record's state
    // must not be the reduction of the events that landed after it.
    await appendEscalation(store, 'b1') // seq 2 — attention
    await store.append('b1', {
      actor: humanActor('op'),
      type: 'escalation.answered',
      payload: { id: 'esc_1', answer: 'use sqlite', resolution: 'guidance' },
    }) // seq 3 — outside the attention set
    await store.append('b1', {
      actor: DISPATCHER,
      type: 'build.completed',
      payload: { outcome: 'merged' },
    }) // seq 4 — attention

    const cursor = encodeCursor({
      v: 1,
      store: `${REPO}/.autobuild`,
      repo: REPO,
      streams: { b1: 1 },
    })
    const h = harness(store, { signal: alreadyAborted() })
    await abWatch({
      ...h.base,
      events: ['escalation.raised', 'phase.failed', 'build.completed'],
      slugs: ['b1'],
      since: cursor,
    })
    const records = h.out.slice(0, -1).map(
      (line) =>
        JSON.parse(line) as {
          event: { type: string; seq: number }
          state: {
            status: string
            openEscalations: { id: string; question: string }[]
            outcome: string | null
          }
        },
    )

    expect(records.map((record) => record.event.seq)).toEqual([2, 4])
    // The escalation.raised record is the state as of seq 2 — blocked, with
    // the escalation still open and no outcome — not the state leaked from
    // the answered escalation and the completion that followed it.
    expect(records[0]!.state).toEqual(
      expect.objectContaining({
        status: 'blocked',
        openEscalations: [{ id: 'esc_1', question: ESCALATION.question }],
        outcome: null,
      }),
    )
    // The build.completed record is the reduction after it.
    expect(records[1]!.state).toEqual(
      expect.objectContaining({ status: 'done', openEscalations: [], outcome: 'merged' }),
    )
  })

  test('a count-tripped cursor never skips events read in the same tick', async () => {
    const store = makeStore()
    await seedRunningBuild(store, 'b1')
    let calls = 0
    const h = harness(store, {
      onTick: async () => {
        calls += 1
        if (calls === 1) {
          await appendEscalation(store, 'b1')
          await store.append('b1', {
            actor: KERNEL,
            type: 'phase.failed',
            payload: { phase: 'implement', attempt: 1, error: 'boom', willRetry: false },
          })
        }
      },
    })
    await abWatch({ ...h.base, events: ['*'], slugs: ['b1'], count: 1 })
    const cursor = (JSON.parse(h.out.at(-1)!) as { cursor: string }).cursor
    expect(decodeCursor(cursor, { store: `${REPO}/.autobuild`, repo: REPO }).streams).toEqual({
      b1: 2,
    })

    // The phase.failed read in the same tick is redelivered, not skipped.
    const resume = harness(store, { signal: alreadyAborted() })
    await abWatch({ ...resume.base, events: ['*'], slugs: ['b1'], since: cursor })
    const records = resume.out
      .slice(0, -1)
      .map((line) => JSON.parse(line) as { event: { type: string; seq: number } })
    expect(records.map((record) => record.event)).toEqual([
      expect.objectContaining({ type: 'phase.failed', seq: 3 }),
    ])
  })

  test('a cursor from a different store or repository is rejected before any read', async () => {
    const store = makeStore()
    await seedRunningBuild(store, 'b1')

    const foreignStore = encodeCursor({
      v: 1,
      store: 'https://other.example.com/store',
      repo: REPO,
      streams: { b1: 1 },
    })
    const foreignRepo = encodeCursor({
      v: 1,
      store: `${REPO}/.autobuild`,
      repo: '/other/repo',
      streams: { b1: 1 },
    })
    for (const [cursor, detail] of [
      [foreignStore, 'store "https://other.example.com/store"'],
      [foreignRepo, 'repository "/other/repo"'],
    ] as const) {
      const h = harness(store)
      await expect(abWatch({ ...h.base, slugs: ['b1'], since: cursor })).rejects.toThrow(detail)
      // Rejected before any event read: nothing reached stdout.
      expect(h.out).toEqual([])
    }
  })

  test('a --repository baseline cursor records the journal position, so a resume replays no history', async () => {
    const store = makeStore()
    await store.ensureRepo(REPO)
    // Pre-existing journal history the watch must never replay.
    await store.appendRepo(REPO, {
      actor: DISPATCHER,
      type: 'dispatcher.config-rejected',
      payload: { run: 'r0', error: 'history' },
    })

    // Run 1: a fresh --repository watch emits nothing, and its final cursor
    // carries the journal baseline (seq 1), not 0.
    const first = harness(store)
    await abWatch({ ...first.base, events: ['*'], repository: true, timeout: '1' })
    expect(first.out.slice(0, -1)).toEqual([])
    const cursor = (JSON.parse(first.out.at(-1)!) as { cursor: string }).cursor
    expect(decodeCursor(cursor, { store: `${REPO}/.autobuild`, repo: REPO }).streams).toEqual({
      '#repo': 1,
    })

    // Run 2: resuming from that cursor delivers no pre-watch history.
    const second = harness(store)
    await abWatch({ ...second.base, events: ['*'], repository: true, since: cursor, timeout: '1' })
    expect(second.out.slice(0, -1)).toEqual([])

    // Run 3: a journal event appended after the baseline is delivered exactly once.
    await store.appendRepo(REPO, {
      actor: DISPATCHER,
      type: 'dispatcher.tick-failed',
      payload: { run: 'r1', error: 'boom' },
    })
    const third = harness(store)
    await abWatch({ ...third.base, events: ['*'], repository: true, since: cursor, timeout: '1' })
    const records = third.out
      .slice(0, -1)
      .map((line) => JSON.parse(line) as { event: { type: string; seq: number } })
    expect(records.map((record) => record.event)).toEqual([
      expect.objectContaining({ type: 'dispatcher.tick-failed', seq: 2 }),
    ])
  })
})

describe('watch exit conditions', () => {
  test('a named build reaching terminal status ends the watch', async () => {
    const store = makeStore()
    await seedRunningBuild(store, 'b1')
    let calls = 0
    const h = harness(store, {
      onTick: async () => {
        calls += 1
        if (calls === 1) {
          await store.append('b1', {
            actor: DISPATCHER,
            type: 'build.completed',
            payload: { outcome: 'merged' },
          })
        }
      },
    })
    await abWatch({ ...h.base, slugs: ['b1'], timeout: '0' })
    const types = h.out
      .slice(0, -1)
      .map((line) => (JSON.parse(line) as { event: { type: string } }).event.type)
    expect(types).toEqual([])
    // Only one tick was needed: the terminal rule ended the watch before any
    // further sleep.
    expect(calls).toBe(1)
  })

  test('an already-terminal named set exits after emitting the --since backlog', async () => {
    const store = makeStore()
    await seedRunningBuild(store, 'b1')
    await store.append('b1', {
      actor: DISPATCHER,
      type: 'build.completed',
      payload: { outcome: 'merged' },
    })
    const cursor = encodeCursor({
      v: 1,
      store: `${REPO}/.autobuild`,
      repo: REPO,
      streams: { b1: 1 },
    })
    let delayCalls = 0
    const h = harness(store, {
      onTick: async () => {
        delayCalls += 1
      },
    })
    await abWatch({ ...h.base, events: ['*'], slugs: ['b1'], since: cursor })
    const types = h.out
      .slice(0, -1)
      .map((line) => (JSON.parse(line) as { event: { type: string } }).event.type)
    expect(types).toEqual(['build.completed'])
    expect(delayCalls).toBe(0)
  })
})

describe('watch record emission', () => {
  test('each record is flushed as its own stdout call; the last line is the bare cursor', async () => {
    const store = makeStore()
    await seedRunningBuild(store, 'b1')
    let calls = 0
    const h = harness(store, {
      onTick: async () => {
        calls += 1
        if (calls === 1) await appendEscalation(store, 'b1')
        if (calls === 2) {
          await store.append('b1', {
            actor: KERNEL,
            type: 'phase.failed',
            payload: { phase: 'implement', attempt: 1, error: 'boom', willRetry: false },
          })
        }
      },
    })
    await abWatch({ ...h.base, events: ['*'], slugs: ['b1'], timeout: '2' })
    expect(h.out).toHaveLength(3)
    for (const line of h.out.slice(0, -1)) {
      const record = JSON.parse(line) as Record<string, unknown>
      expect(Object.keys(record)).toEqual(['id', 'build', 'event', 'state', 'cursor'])
    }
    // The last line is a resumable cursor at the stream's position.
    const last = JSON.parse(h.out.at(-1)!) as Record<string, unknown>
    expect(Object.keys(last)).toEqual(['cursor'])
    expect(
      decodeCursor(last.cursor as string, { store: `${REPO}/.autobuild`, repo: REPO }).streams,
    ).toEqual({ b1: 3 })
  })

  test('the human form is one ANSI-free line per record and no cursor line', async () => {
    const store = makeStore()
    await seedRunningBuild(store, 'b1')
    let calls = 0
    const h = harness(store, {
      json: false,
      onTick: async () => {
        calls += 1
        if (calls === 1) await appendEscalation(store, 'b1')
      },
    })
    await abWatch({ ...h.base, slugs: ['b1'], timeout: '1' })
    expect(h.out).toHaveLength(1)
    const [line] = h.out
    expect(line).not.toMatch(/\x1b[\d;]*/)
    expect(line).toContain('b1')
    expect(line).toContain('escalation.raised')
    expect(line).toContain('esc_1: Which auth store?')
  })
})

describe('watch ambient scope', () => {
  const ambientEnv = {
    AB_STORE: '/tmp/some-store',
    AB_BUILD: 'b1',
    AB_PHASE: 'implement@1',
    AB_SESSION: 's_1',
  }

  async function realScopeError(action: (scoped: BuildStore) => Promise<unknown>): Promise<string> {
    const scoped = scopeLocalStoreToPhaseSession(new MemoryBuildStore(), {
      kind: 'build',
      id: 'b1',
      session: 's_1',
    })
    try {
      await action(scoped)
    } catch (error) {
      return (error as Error).message
    }
    return ''
  }

  test('the no-slug form is denied exactly as the store handle denies listBuilds', async () => {
    const store = makeStore()
    const h = harness(store)
    const error = await abWatch({ ...h.base, env: ambientEnv }).catch(
      (caught: unknown) => caught as Error,
    )
    expect(error).toBeInstanceOf(PhaseSessionError)
    expect(error!.message).toBe(await realScopeError((scoped) => scoped.listBuilds()))
    expect(h.openCount()).toBe(0)
  })

  test('a foreign slug is denied exactly as the handle denies getEvents on it', async () => {
    const store = makeStore()
    const h = harness(store)
    const error = await abWatch({ ...h.base, env: ambientEnv, slugs: ['other'] }).catch(
      (caught: unknown) => caught as Error,
    )
    expect(error).toBeInstanceOf(PhaseSessionError)
    expect(error!.message).toBe(await realScopeError((scoped) => scoped.getEvents('other')))
    expect(h.openCount()).toBe(0)
  })

  test('--repository is denied exactly as the no-slug form', async () => {
    const store = makeStore()
    const h = harness(store)
    const error = await abWatch({
      ...h.base,
      env: ambientEnv,
      slugs: ['b1'],
      repository: true,
    }).catch((caught: unknown) => caught as Error)
    expect(error).toBeInstanceOf(PhaseSessionError)
    expect(error!.message).toBe(await realScopeError((scoped) => scoped.listBuilds()))
    expect(h.openCount()).toBe(0)
  })

  test('the ambient build itself may be watched through the scoped handle', async () => {
    const store = makeStore()
    await seedRunningBuild(store, 'b1')
    let calls = 0
    const h = harness(store, {
      env: ambientEnv,
      onTick: async () => {
        calls += 1
        if (calls === 1) await appendEscalation(store, 'b1')
      },
    })
    await abWatch({ ...h.base, slugs: ['b1'], count: 1 })
    const types = h.out
      .slice(0, -1)
      .map((line) => (JSON.parse(line) as { event: { type: string } }).event.type)
    expect(types).toEqual(['escalation.raised'])
  })

  test('malformed or partial ambient identity fails closed before the store is opened', async () => {
    const store = makeStore()
    for (const env of [
      { AB_BUILD: 'b1' },
      { AB_PHASE: 'implement@1' },
      { AB_BUILD: 'b1', AB_PHASE: 'implement@1' },
    ]) {
      const h = harness(store)
      await expect(abWatch({ ...h.base, env, slugs: ['b1'] })).rejects.toBeInstanceOf(
        InvalidAmbientContextError,
      )
      expect(h.openCount()).toBe(0)
    }
  })
})

// ── Discovery's digest-bounded terminal filter (AUT-545) ────────────────────

describe('watch discovery bounds terminal-build reads with the AUT-487 digest (AUT-545)', () => {
  /** A counting proxy over getEvents (immediate reads) and the digest batch
   * read — the watch mirror of the wait's, per the established parity. */
  function countingStore(store: MemoryBuildStore): {
    store: BuildStore
    eventsBySlug: () => Map<string, number>
    digestReads: () => number
  } {
    const eventsBySlug = new Map<string, number>()
    let digests = 0
    const fake: BuildStore = new Proxy(store, {
      get(target, prop) {
        if (prop === 'getBuildEventPage') return undefined // Exercise the local array-reader seam.
        if (prop === 'getReducerValue') {
          return async (...args: Parameters<BuildStore['getReducerValue']>) => {
            if (args[0].kind === 'build' && args[1].reducer === 'buildStreamSeed') {
              const slug = args[0].slug
              eventsBySlug.set(slug, (eventsBySlug.get(slug) ?? 0) + 1)
            }
            return target.getReducerValue(...args)
          }
        }
        if (prop === 'getEvents') {
          return async (slug: string, sinceSeq?: number) => {
            expect(sinceSeq).toBeDefined()
            return target.getEvents(slug, sinceSeq)
          }
        }
        if (prop === 'getRepoBuildDigests') {
          return async (repo: string) => {
            digests += 1
            return (target as MemoryBuildStore).getRepoBuildDigests(repo)
          }
        }
        const value = Reflect.get(target, prop, target) as unknown
        return typeof value === 'function' ? (value as () => unknown).bind(target) : value
      },
    })
    return { store: fake, eventsBySlug: () => eventsBySlug, digestReads: () => digests }
  }

  /** Seed one terminal build over a digest-contract lifecycle shape. */
  async function seedTerminalBuild(
    store: MemoryBuildStore,
    slug: string,
    shape: ('merged' | 'aborted')[],
  ): Promise<void> {
    await store.createBuild({ slug, repo: REPO })
    await store.append(slug, {
      actor: KERNEL,
      type: 'runner.attached',
      payload: { instance: 'i1', host: 'h1', resumedFromSeq: 0 },
    })
    for (const outcome of shape) {
      await store.append(slug, {
        actor: outcome === 'aborted' ? KERNEL : DISPATCHER,
        type: outcome === 'aborted' ? 'build.aborted' : 'build.completed',
        payload: outcome === 'aborted' ? {} : { outcome },
      })
    }
  }

  test('terminal builds are filtered by the digest and never re-read across ticks', async () => {
    const store = makeStore()
    // Twenty terminal builds over the digest contract's lifecycle shapes,
    // plus one live build whose escalation the watch delivers.
    const terminalShapes: ('merged' | 'aborted')[][] = [
      ['merged'],
      ['aborted'],
      ['merged', 'aborted'],
      ['aborted', 'merged'],
    ]
    let n = 0
    for (const shape of terminalShapes) {
      for (let copy = 0; copy < 5; copy += 1) {
        await seedTerminalBuild(store, `t${n}`, shape)
        n += 1
      }
    }
    await seedRunningBuild(store, 'live')
    const counted = countingStore(store)
    let ticks = 0
    const h = harness(store, {
      openStore: () => counted.store,
      onTick: async () => {
        ticks += 1
        if (ticks === 1) await appendEscalation(store, 'live')
      },
    })
    await abWatch({ ...h.base, timeout: '4' })
    // One digest batch read per discovery pass — the initial scan plus every
    // tick — never one full-log read per candidate build.
    expect(counted.digestReads()).toBeGreaterThanOrEqual(1)
    const reads = counted.eventsBySlug()
    for (let i = 0; i < 20; i += 1) expect(reads.get(`t${i}`) ?? 0).toBe(0)
    // The live build was read once (registration in the initial scan), and
    // its escalation was delivered through the ordinary delta polls.
    expect(reads.get('live')).toBe(1)
    const records = h.out
      .slice(0, -1)
      .map((line) => JSON.parse(line) as { build: string; event: { type: string } })
    expect(records.map((record) => record.build)).toEqual(['live'])
    expect(records[0]!.event.type).toBe('escalation.raised')
    expect(h.err).toEqual([])
  })

  test('a legacy repoOrigin record absent from the digest map still joins', async () => {
    const store = makeStore()
    // The digest map keys on `record.repo`; this record is in `mine` only via
    // the normalized `repoOrigin` fallback arm, so discovery falls back to
    // the reduceBuild re-check — and must still register the nonterminal
    // record. A terminal variant must still be skipped.
    await store.createBuild({ slug: 'legacy', repo: '/old/checkouts/app', repoOrigin: REPO })
    await store.append('legacy', {
      actor: KERNEL,
      type: 'runner.attached',
      payload: { instance: 'i1', host: 'h1', resumedFromSeq: 0 },
    })
    const counted = countingStore(store)
    let ticks = 0
    const h = harness(store, {
      openStore: () => counted.store,
      onTick: async () => {
        ticks += 1
        if (ticks === 1) await appendEscalation(store, 'legacy')
      },
    })
    await abWatch({ ...h.base, timeout: '2' })
    expect(counted.eventsBySlug().get('legacy')).toBe(1)
    const records = h.out
      .slice(0, -1)
      .map((line) => JSON.parse(line) as { build: string; event: { type: string } })
    expect(records.map((record) => record.build)).toEqual(['legacy'])

    const store2 = makeStore()
    await store2.createBuild({ slug: 'legacy-done', repo: '/old/checkouts/app', repoOrigin: REPO })
    await store2.append('legacy-done', {
      actor: DISPATCHER,
      type: 'build.completed',
      payload: { outcome: 'merged' },
    })
    const counted2 = countingStore(store2)
    const h2 = harness(store2, { openStore: () => counted2.store })
    await abWatch({ ...h2.base, timeout: '2' })
    // The fallback reads a record the digest map cannot answer (the digest
    // keys on `record.repo`) once, sees the terminal reduction, and retires
    // it — never registered, never delivered, and not re-read on any later
    // discovery pass, so an idle pass reads no event rows.
    expect(counted2.eventsBySlug().get('legacy-done')).toBe(1)
    expect(h2.out.slice(0, -1)).toEqual([])
  })

  test('a named slug still tracks through trackBuild (persisted seed)', async () => {
    // Named slugs bypass the discovery filter by design; the digest does not
    // retire a NAMED build's full log (registration + --since replay need it).
    const store = makeStore()
    await seedRunningBuild(store, 'named')
    const counted = countingStore(store)
    let ticks = 0
    const h = harness(store, {
      openStore: () => counted.store,
      onTick: async () => {
        ticks += 1
        if (ticks === 1) await appendEscalation(store, 'named')
      },
    })
    await abWatch({ ...h.base, slugs: ['named'], timeout: '2' })
    expect(counted.eventsBySlug().get('named')).toBe(1)
    // Named watches never enter discovery: no digest read at all.
    expect(counted.digestReads()).toBe(0)
    const records = h.out
      .slice(0, -1)
      .map((line) => JSON.parse(line) as { event: { type: string } })
    expect(records.map((record) => record.event.type)).toEqual(['escalation.raised'])
  })
})

describe('watch read-failure resilience', () => {
  test('a mid-watch discovery failure is reported once, retried, and loses no event', async () => {
    const store = makeStore()
    await seedRunningBuild(store, 'b1')
    // Call 1 is the initial scan; fail the first tick's discovery.
    let listCalls = 0
    const flaky: BuildStore = new Proxy(store, {
      get(target, prop) {
        if (prop === 'getBuildEventPage') return undefined // Exercise the local array-reader seam.
        if (prop === 'listBuilds') {
          return async () => {
            listCalls += 1
            if (listCalls === 2) throw new Error('list failed')
            return (target as MemoryBuildStore).listBuilds()
          }
        }
        const value = Reflect.get(target, prop, target) as unknown
        return typeof value === 'function' ? (value as () => unknown).bind(target) : value
      },
    })
    let ticks = 0
    const h = harness(store, {
      openStore: () => flaky,
      onTick: async () => {
        ticks += 1
        if (ticks === 2) await appendEscalation(store, 'b1')
      },
    })
    await abWatch({ ...h.base, timeout: '2' })

    // Reported exactly once — the swallowing regression reported nothing.
    expect(h.err).toEqual([expect.stringContaining('ab watch: a store read failed (list failed)')])
    // The next tick's discovery succeeded, and the matching event arrived.
    const records = h.out
      .slice(0, -1)
      .map((line) => JSON.parse(line) as { event: { type: string; seq: number } })
    expect(records.map((record) => record.event)).toEqual([
      expect.objectContaining({ type: 'escalation.raised', seq: 2 }),
    ])
  })

  test('a failed read is reported once, retried, and loses no event', async () => {
    const store = makeStore()
    await seedRunningBuild(store, 'b1')
    let failNext = true
    const flaky: BuildStore = new Proxy(store, {
      get(target, prop) {
        if (prop === 'getBuildEventPage') return undefined // Exercise the local array-reader seam.
        if (prop === 'getEvents') {
          return async (slug: string, sinceSeq?: number) => {
            if (failNext && (sinceSeq ?? 0) > 0) {
              failNext = false
              throw new Error('store read failed')
            }
            return (target as MemoryBuildStore).getEvents(slug, sinceSeq)
          }
        }
        const value = Reflect.get(target, prop, target) as unknown
        return typeof value === 'function' ? (value as () => unknown).bind(target) : value
      },
    })
    let calls = 0
    const h = harness(store, {
      openStore: () => flaky,
      onTick: async () => {
        calls += 1
        if (calls === 1) await appendEscalation(store, 'b1')
      },
    })
    await abWatch({ ...h.base, slugs: ['b1'], timeout: '2' })

    expect(h.err).toEqual([
      expect.stringContaining('ab watch: a store read failed (store read failed)'),
    ])
    const records = h.out
      .slice(0, -1)
      .map((line) => JSON.parse(line) as { event: { type: string; seq: number } })
    // Delivered exactly once, on the retry — neither skipped nor duplicated.
    expect(records.map((record) => record.event)).toEqual([
      expect.objectContaining({ type: 'escalation.raised', seq: 2 }),
    ])
  })
})

describe('watch wiring and parsing', () => {
  test('usage errors name the usage line and emit nothing on stdout', async () => {
    const out: string[] = []
    const err: string[] = []
    const deps = {
      workspacePath: '/no/watch/dependencies',
      stdout: (line: string) => out.push(line),
      stderr: (line: string) => err.push(line),
    }
    expect(await runCli(['watch', '--count', '0'], deps)).toBe(1)
    expect(err[0]).toContain('--count requires a positive integer')
    expect(err[0]).toContain(WATCH_USAGE)
    expect(await runCli(['watch', '--bogus'], deps)).toBe(1)
    expect(err[1]).toContain('unknown flag --bogus')
    expect(err[1]).toContain(WATCH_USAGE)
    expect(out).toEqual([])
  })

  test('a store that cannot be opened at start exits nonzero before any record', async () => {
    const store = makeStore()
    const h = harness(store, {
      openStore: () => {
        throw new Error('no such store')
      },
    })
    await expect(abWatch({ ...h.base, slugs: ['b1'] })).rejects.toThrow('no such store')
    expect(h.out).toEqual([])
  })
})

describe('watch remote bounded-wait cadence (AUT-334)', () => {
  const REMOTE_REF = 'https://stores.example.com/ab'

  /** A held-read proxy: opts-bearing getEvents calls are the long-poll
   * requests; the behavior per call is scripted by `held`, which receives the
   * read's opts (including the cancellation signal). */
  function longPollStore(
    store: MemoryBuildStore,
    held: (
      slug: string,
      call: number,
      opts?: { waitSeconds?: number; signal?: AbortSignal },
    ) => Promise<void> | void,
  ): { store: BuildStore; heldCalls: () => number } {
    const perSlug = new Map<string, number>()
    let total = 0
    const fake: BuildStore = new Proxy(store, {
      get(target, prop) {
        if (prop === 'getBuildEventPage') return undefined // Exercise the local array-reader seam.
        if (prop === 'getEvents') {
          return async (
            slug: string,
            sinceSeq?: number,
            opts?: { waitSeconds?: number; signal?: AbortSignal },
          ) => {
            if (opts?.waitSeconds === undefined) {
              return (target as MemoryBuildStore).getEvents(slug, sinceSeq)
            }
            const call = (perSlug.get(slug) ?? 0) + 1
            perSlug.set(slug, call)
            total += 1
            await held(slug, call, opts)
            return (target as MemoryBuildStore).getEvents(slug, sinceSeq)
          }
        }
        const value = Reflect.get(target, prop, target) as unknown
        return typeof value === 'function' ? (value as () => unknown).bind(target) : value
      },
    })
    return { store: fake, heldCalls: () => total }
  }

  test('an appended event is delivered without waiting the interval, via a held read', async () => {
    const store = makeStore()
    await seedRunningBuild(store, 'b1')
    const { store: fake } = longPollStore(store, (_slug, call) => {
      if (call === 1) return appendEscalation(store, 'b1')
    })
    const h = harness(store, { openStore: () => fake })
    await abWatch({ ...h.base, storeRef: REMOTE_REF, slugs: ['b1'], timeout: '1' })
    const records = h.out
      .slice(0, -1)
      .map((line) => JSON.parse(line) as { event: { type: string; seq: number } })
    // The event landed during the first held request and was delivered at
    // once — no interval tick had to pass first.
    expect(records.map((record) => record.event)).toEqual([
      expect.objectContaining({ type: 'escalation.raised', seq: 2 }),
    ])
  })

  test('request starts stay spaced at least --interval apart on a quiet stream', async () => {
    const store = makeStore()
    await seedRunningBuild(store, 'b1')
    const starts: number[] = []
    const { store: fake } = longPollStore(store, () => {
      starts.push(h.clock().getTime())
    })
    const h = harness(store, { openStore: () => fake })
    await abWatch({
      ...h.base,
      storeRef: REMOTE_REF,
      slugs: ['b1'],
      timeout: '3',
    })
    // One held request per wait window: three cycles inside the 3 s budget,
    // each start at least one interval after the previous.
    expect(starts.length).toBeGreaterThanOrEqual(3)
    for (let i = 1; i < starts.length; i++) {
      expect(starts[i]! - starts[i - 1]!).toBeGreaterThanOrEqual(1000)
    }
    expect(h.err).toEqual([])
  })

  test('one held request per stream is in flight concurrently', async () => {
    const store = makeStore()
    await seedRunningBuild(store, 'b1')
    await seedRunningBuild(store, 'b2')
    let entered = 0
    let release!: () => void
    const barrier = new Promise<void>((resolve) => {
      release = resolve
    })
    const seen = new Set<string>()
    const { store: fake } = longPollStore(store, (slug) => {
      if (!seen.has(slug)) {
        seen.add(slug)
        entered += 1
        if (entered === 2) release()
        return barrier
      }
    })
    const h = harness(store, { openStore: () => fake })
    // Concurrent tasks: both streams' first held requests are issued before
    // either resolves — a serialized per-stream tick would deadlock here.
    await abWatch({ ...h.base, storeRef: REMOTE_REF, slugs: ['b1', 'b2'], timeout: '1' })
    expect(seen).toEqual(new Set(['b1', 'b2']))
    expect(h.err).toEqual([])
  })

  test('a mid-watch read failure is reported once and retried without losing events', async () => {
    const store = makeStore()
    await seedRunningBuild(store, 'b1')
    const { store: fake } = longPollStore(store, (_slug, call) => {
      if (call === 1) throw new Error('held read failed')
      if (call === 2) return appendEscalation(store, 'b1')
    })
    const h = harness(store, { openStore: () => fake })
    await abWatch({ ...h.base, storeRef: REMOTE_REF, slugs: ['b1'], timeout: '2' })
    expect(h.err).toEqual([
      expect.stringContaining('ab watch: a store read failed (held read failed)'),
    ])
    const records = h.out
      .slice(0, -1)
      .map((line) => JSON.parse(line) as { event: { type: string; seq: number } })
    expect(records.map((record) => record.event)).toEqual([
      expect.objectContaining({ type: 'escalation.raised', seq: 2 }),
    ])
  })

  test('a persistent failure on one stream is reported once even as other streams succeed', async () => {
    const store = makeStore()
    await seedRunningBuild(store, 'b1')
    await seedRunningBuild(store, 'b2')
    // Stream b1 fails on every held read; b2 succeeds each cycle. The
    // failure report is tracked per stream: b2's successes must not re-arm
    // b1's streak, or b1's failure would be re-reported every cycle.
    const { store: fake } = longPollStore(store, (slug) => {
      if (slug === 'b1') throw new Error('b1 held read failed')
      return appendEscalation(store, 'b2')
    })
    const h = harness(store, { openStore: () => fake })
    await abWatch({ ...h.base, storeRef: REMOTE_REF, slugs: ['b1', 'b2'], timeout: '2' })
    expect(h.err).toEqual([
      expect.stringContaining('ab watch: a store read failed (b1 held read failed)'),
    ])
  })

  test('an already-terminal named set ends before any held request', async () => {
    const store = makeStore()
    await seedRunningBuild(store, 'b1')
    await store.append('b1', {
      actor: DISPATCHER,
      type: 'build.completed',
      payload: { outcome: 'merged' },
    })
    const { store: fake, heldCalls } = longPollStore(store, () => {})
    const h = harness(store, { openStore: () => fake })
    await abWatch({ ...h.base, storeRef: REMOTE_REF, slugs: ['b1'], timeout: '5' })
    expect(heldCalls()).toBe(0)
  })

  /** A held read that never resolves on its own — it ends only when the
   * watch cancels it via its signal. A watch that fails to cancel would hang
   * until the test times out. */
  const heldUntilCancelled = async (
    _slug: string,
    _call: number,
    opts?: { waitSeconds?: number; signal?: AbortSignal },
  ): Promise<void> => {
    const signal = opts?.signal
    await new Promise<never>((_, reject) => {
      const abort = (): void => reject(new Error('held read cancelled'))
      if (signal?.aborted === true) {
        abort()
        return
      }
      signal?.addEventListener('abort', abort, { once: true })
    })
  }

  test('an abort during a held read ends the watch promptly', async () => {
    const store = makeStore()
    await seedRunningBuild(store, 'b1')
    const external = new AbortController()
    const { store: fake } = longPollStore(store, async (slug, call, opts) => {
      if (slug === 'b1' && call === 1) {
        // Abort from inside the hold: the watch must cancel the read (via
        // its signal) and exit instead of waiting out the hold.
        external.abort()
        await heldUntilCancelled(slug, call, opts)
      }
    })
    const h = harness(store, { openStore: () => fake })
    // A 30 s fake budget: without cancellation the never-resolving hold
    // would hang the watch past the test timeout.
    await abWatch({
      ...h.base,
      storeRef: REMOTE_REF,
      slugs: ['b1'],
      timeout: '30',
      signal: external.signal,
    })
    // The cancelled read is the watch stopping, not a store failure.
    expect(h.err).toEqual([])
  })

  test("a tripped --count cancels the other streams' held reads", async () => {
    const store = makeStore()
    await seedRunningBuild(store, 'b1')
    await seedRunningBuild(store, 'b2')
    const { store: fake } = longPollStore(store, async (slug, call, opts) => {
      if (slug === 'b1') {
        // b1's first read never resolves on its own; only the watch's
        // cancellation (the count trip on b2) can end it.
        if (call === 1) await heldUntilCancelled(slug, call, opts)
        return
      }
      if (call === 1) return appendEscalation(store, 'b2')
    })
    const h = harness(store, { openStore: () => fake })
    await abWatch({
      ...h.base,
      storeRef: REMOTE_REF,
      slugs: ['b1', 'b2'],
      timeout: '30',
      count: 1,
    })
    const records = h.out
      .slice(0, -1)
      .map((line) => JSON.parse(line) as { event: { type: string; seq: number } })
    expect(records).toHaveLength(1)
    expect(records[0]!.event).toEqual(expect.objectContaining({ type: 'escalation.raised' }))
    expect(h.err).toEqual([])
  })

  test('a terminal endCheck stops a sibling stream mid-batch, not after it', async () => {
    const store = makeStore()
    await seedRunningBuild(store, 'b1')
    await seedRunningBuild(store, 'b2')
    // b2 joins as a cursor stream positioned at its current end: tracked and
    // held-read but not named, so namedAllTerminal() ignores it. A batch
    // landing on it in the same tick as b1's terminal event is the case the
    // shared runner must not change: the endCheck's stop must trip the
    // command's `stop` flag, so the sibling's already-settled batch is
    // suppressed after its first event instead of drained (f_42263f38).
    const since = encodeCursor({ v: 1, store: REMOTE_REF, repo: REPO, streams: { b2: 1 } })
    const { store: fake } = longPollStore(store, async (slug, call) => {
      if (slug === 'b1' && call === 1) {
        // b1 turns terminal inside its own held read; its endCheck then
        // stops the runner.
        await store.append('b1', {
          actor: DISPATCHER,
          type: 'build.completed',
          payload: { outcome: 'merged' },
        })
        return
      }
      if (slug === 'b2' && call === 1) {
        // b2's read resolves only after every microtask of b1's chain has
        // run — one macrotask turn — so the terminal endCheck's stop is in
        // place before this batch is processed, modelling a response that
        // was already settled when the stop fired.
        await new Promise<void>((resolve) => {
          setTimeout(resolve, 0)
        })
        await appendEscalation(store, 'b2')
        await appendEscalation(store, 'b2')
      }
    })
    const h = harness(store, { openStore: () => fake })
    await abWatch({
      ...h.base,
      events: ['*'],
      storeRef: REMOTE_REF,
      slugs: ['b1'],
      since,
      timeout: '30',
    })
    const types = h.out
      .slice(0, -1)
      .map((line) => (JSON.parse(line) as { event: { type: string } }).event.type)
    // b1's terminal record, then b2's batch cut off after its first event:
    // the second escalation stays undelivered (the final cursor records the
    // position for the next run instead).
    expect(types).toEqual(['build.completed'])
    expect(h.err).toEqual([])
  })

  test("an elapsed --timeout caps the held read's wait instead of waiting out the hold", async () => {
    const store = makeStore()
    await seedRunningBuild(store, 'b1')
    const waits: number[] = []
    const { store: fake } = longPollStore(store, (_slug, _call, opts) => {
      waits.push(opts?.waitSeconds ?? -1)
      // Honor the bound only when it is at or under 1 s: with the cap, the
      // 1 s --timeout makes the very first read resolve; without it the
      // first read would carry the full 25 s window and hang the watch.
      if ((opts?.waitSeconds ?? 0) <= 1) return
      return new Promise<void>(() => {})
    })
    const h = harness(store, { openStore: () => fake })
    await abWatch({ ...h.base, storeRef: REMOTE_REF, slugs: ['b1'], timeout: '1' })
    expect(waits[0]).toBe(1)
    expect(h.err).toEqual([])
  })

  test('a --timeout above the remote window leaves the window at the remote default', async () => {
    const store = makeStore()
    await seedRunningBuild(store, 'b1')
    const waits: number[] = []
    const { store: fake } = longPollStore(store, (_slug, _call, opts) => {
      waits.push(opts?.waitSeconds ?? -1)
    })
    const h = harness(store, { openStore: () => fake })
    await abWatch({ ...h.base, storeRef: REMOTE_REF, slugs: ['b1'], timeout: '27' })
    expect(waits[0]).toBe(25)
    for (const wait of waits) expect(wait).toBeLessThanOrEqual(25)
  })

  test('a mid-discovery failure still launches the stream registered before the throw', async () => {
    const store = makeStore()
    await seedRunningBuild(store, 'b1')
    // An immediate (non-held) read of b3 always fails: once a discovery pass
    // reaches it, the step throws — after b2 was registered in the same pass.
    const breaking = new Proxy(store, {
      get(target, prop) {
        if (prop === 'getBuildEventPage') return undefined // Exercise the local array-reader seam.
        if (prop === 'getEvents') {
          return async (
            slug: string,
            sinceSeq?: number,
            opts?: { waitSeconds?: number; signal?: AbortSignal },
          ) => {
            if (slug === 'b3' && opts?.waitSeconds === undefined) {
              throw new Error('b3 read failed')
            }
            return (target as MemoryBuildStore).getEvents(slug, sinceSeq)
          }
        }
        const value = Reflect.get(target, prop, target) as unknown
        return typeof value === 'function' ? (value as () => unknown).bind(target) : value
      },
    })
    const { store: fake } = longPollStore(breaking, (slug, call) => {
      if (slug === 'b2' && call === 1) return appendEscalation(store, 'b2')
    })
    let ticks = 0
    const h = harness(store, {
      openStore: () => fake,
      onTick: async () => {
        ticks += 1
        if (ticks === 1) {
          await seedRunningBuild(store, 'b2')
          await seedRunningBuild(store, 'b3')
        }
      },
    })
    await abWatch({ ...h.base, storeRef: REMOTE_REF, timeout: '15' })
    // b2 was registered before the throw and its held read still ran: its
    // escalation is delivered even though discovery itself failed.
    const records = h.out
      .slice(0, -1)
      .map((line) => JSON.parse(line) as { build: string; event: { type: string } })
    expect(records.map((record) => [record.build, record.event.type])).toContainEqual([
      'b2',
      'escalation.raised',
    ])
    // The discovery failure is reported once, on the discovery task's own streak.
    expect(h.err).toEqual([
      expect.stringContaining('ab watch: a store read failed (b3 read failed)'),
    ])
  })
})

// --- AUT-534: the watch's repository baseline becomes a bounded read ---

function noopTickCounters() {
  return {
    merged: 0,
    closed: 0,
    conflicted: 0,
    abandoned: 0,
    discarded: 0,
    janitorFailed: 0,
    recovered: 0,
    dispatchFailed: 0,
    resumed: 0,
    swept: 0,
    dispatched: 0,
    authored: 0,
    bounced: 0,
    claimRaces: 0,
    invalidTickets: 0,
    dependencyBlocked: 0,
    harvestStarted: 0,
    harvestResumed: 0,
    harvestCompleted: 0,
    harvestEscalated: 0,
    harvestFailed: 0,
  }
}

/** A long no-op journal: `count` completed dispatcher invocations, three
 * run-scoped facts each — the shape the bounded read exists for. */
async function seedNoopInvocations(store: MemoryBuildStore, count: number): Promise<number> {
  await store.ensureRepo(REPO)
  for (let index = 0; index < count; index += 1) {
    const run = `r_${index}`
    await store.appendRepo(REPO, {
      actor: DISPATCHER,
      type: 'dispatcher.run-started',
      payload: {
        run,
        pid: index + 1,
        effectiveConfig: { kind: 'effective-config', rev: 0 },
        roleWarnings: [],
      },
    })
    await store.appendRepo(REPO, {
      actor: DISPATCHER,
      type: 'dispatcher.tick-completed',
      payload: {
        run,
        queued: 0,
        counters: noopTickCounters(),
        janitorDiagnostics: [],
        ticketDiagnostics: [],
        creationDiagnostics: [],
        dependencyDiagnostics: [],
      },
    })
    await store.appendRepo(REPO, {
      actor: DISPATCHER,
      type: 'dispatcher.run-stopped',
      payload: { run, outcome: 'normal' },
    })
  }
  return count * 3
}

/** Counting proxy over a real `MemoryBuildStore`: records every repository
 * journal read in issue order. */
function repoReadProbe(backing: MemoryBuildStore) {
  const calls: Array<{ method: 'getRepoEvents' | 'getRepoStateEvents'; sinceSeq?: number }> = []
  const store = new Proxy(backing, {
    get(target, property) {
      if (property === 'getRepoStateEvents') {
        return async (repo: string) => {
          calls.push({ method: 'getRepoStateEvents' })
          return target.getRepoStateEvents(repo)
        }
      }
      if (property === 'getRepoEvents') {
        return async (repo: string, sinceSeq = 0) => {
          calls.push({ method: 'getRepoEvents', sinceSeq })
          return target.getRepoEvents(repo, sinceSeq)
        }
      }
      const value = Reflect.get(target, property, target) as unknown
      return typeof value === 'function' ? value.bind(target) : value
    },
  }) as BuildStore
  return { store, calls }
}

test('attention bootstrap uses persisted state, then incremental journal reads', async () => {
  const backing = makeStore()
  const journalEnd = await seedNoopInvocations(backing, 20)
  expect(journalEnd).toBe(60)
  const probe = repoReadProbe(backing)
  const h = harness(backing, { openStore: () => probe.store })
  await abWatch({ ...h.base, repository: true, timeout: '1' })

  // Nothing is emitted: the whole journal is pre-watch history.
  expect(h.out.slice(0, -1)).toEqual([])

  // Exactly one bounded baseline read; the end-recovery read is skipped
  // because the subset contains a `dispatcher.run-started`, and every
  // subsequent journal read is a delta poll at or past the journal end.
  expect(probe.calls[0]).toEqual({ method: 'getRepoEvents', sinceSeq: journalEnd })
  expect(probe.calls.filter((call) => call.method === 'getRepoStateEvents')).toHaveLength(0)
  const journalReads = probe.calls.filter((call) => call.method === 'getRepoEvents')
  expect(journalReads.length).toBeGreaterThan(0)
  expect(journalReads.slice(1).every((call) => (call.sinceSeq ?? 0) >= journalEnd)).toBe(true)

  // The recorded cursor equals the journal end — the full read's answer.
  const cursor = (JSON.parse(h.out.at(-1)!) as { cursor: string }).cursor
  expect(decodeCursor(cursor, { store: `${REPO}/.autobuild`, repo: REPO }).streams).toEqual({
    '#repo': journalEnd,
  })
})

test('events appended after a bounded baseline are delivered exactly once (AUT-534)', async () => {
  const store = makeStore()
  await seedNoopInvocations(store, 20)
  let appended = false
  const h = harness(store, {
    onTick: async () => {
      if (appended) return
      appended = true
      await store.appendRepo(REPO, {
        actor: DISPATCHER,
        type: 'dispatcher.tick-failed',
        payload: { run: 'r_live', error: 'boom' },
      })
    },
  })
  await abWatch({ ...h.base, events: ['*'], repository: true, timeout: '2' })
  const records = h.out
    .slice(0, -1)
    .map((line) => JSON.parse(line) as { event: { type: string; seq: number } })
  expect(records.map((record) => record.event)).toEqual([
    expect.objectContaining({ type: 'dispatcher.tick-failed', seq: 61 }),
  ])
  const cursor = (JSON.parse(h.out.at(-1)!) as { cursor: string }).cursor
  expect(decodeCursor(cursor, { store: `${REPO}/.autobuild`, repo: REPO }).streams).toEqual({
    '#repo': 61,
  })
})

test('an anchor-less journal recovers the true end and baselines silently (AUT-534)', async () => {
  const backing = makeStore()
  await backing.ensureRepo(REPO)
  // Run-scoped fact with no `dispatcher.run-started` anywhere: the bounded
  // subset answers empty, so the baseline must recover the end with one
  // delta read — and must not emit the recovered fact.
  await backing.appendRepo(REPO, {
    actor: humanActor('operator'),
    type: 'dispatcher.operator-reported',
    payload: { run: 'r0', level: 'info', message: 'notice before any run' },
  })
  const probe = repoReadProbe(backing)
  const h = harness(backing, { openStore: () => probe.store })
  await abWatch({ ...h.base, events: ['*'], repository: true, timeout: '1' })
  expect(h.out.slice(0, -1)).toEqual([])

  // The recovery read fired: bounded read first, then the delta read from the
  // subset's (empty) end — the true journal end here — and every later read
  // polls from the recovered cursor.
  expect(probe.calls[0]).toEqual({ method: 'getRepoEvents', sinceSeq: 1 })
  expect(probe.calls.some((call) => call.method === 'getRepoStateEvents')).toBe(false)
  expect(
    probe.calls.slice(3).every((call) => call.method !== 'getRepoEvents' || call.sinceSeq === 1),
  ).toBe(true)
  const cursor = (JSON.parse(h.out.at(-1)!) as { cursor: string }).cursor
  expect(decodeCursor(cursor, { store: `${REPO}/.autobuild`, repo: REPO }).streams).toEqual({
    '#repo': 1,
  })
})

for (const json of [true, false]) {
  test(`explicit watch delivers source lifecycle without active builds (json=${json})`, async () => {
    const store = makeStore()
    let tick = 0
    const h = harness(store, {
      onTick: async () => {
        tick += 1
        await store.ensureRepo(REPO)
        if (tick === 1)
          await store.appendRepo(REPO, {
            actor: DISPATCHER,
            type: 'dispatcher.ticket-source-degraded',
            payload: {
              source: 'fake',
              cause: 'rate-limited',
              operation: 'ready-scan',
              message: 'quota exhausted',
              resetAt: '2026-10-14T12:00:00.000Z',
            },
          })
        if (tick === 2)
          await store.appendRepo(REPO, {
            actor: DISPATCHER,
            type: 'dispatcher.ticket-source-recovered',
            payload: { source: 'fake', cause: 'rate-limited', operation: 'ready-scan' },
          })
      },
    })
    await abWatch({
      ...h.base,
      events: ['dispatcher.ticket-source-*'],
      json,
      count: 2,
      timeout: '5',
    })
    if (json) {
      const records = h.out.slice(0, -1).map((line) => JSON.parse(line))
      expect(records.map((record) => record.event.type)).toEqual([
        'dispatcher.ticket-source-degraded',
        'dispatcher.ticket-source-recovered',
      ])
      expect(records.every((record) => record.build === null && record.state === null)).toBe(true)
      const final = JSON.parse(h.out.at(-1)!).cursor
      expect(
        decodeCursor(final, { store: `${REPO}/.autobuild`, repo: REPO }).streams['#repo'],
      ).toBe(2)
    } else {
      expect(h.out).toHaveLength(2)
      expect(h.out.every((line) => line.includes('fake') && line.includes('rate-limited'))).toBe(
        true,
      )
      expect(h.out[0]).toContain('2026-10-14T12:00:00.000Z')
    }
  })
}

for (const json of [true, false]) {
  test(`expired dispatcher is a read-only observation and cursor suppresses replay (json=${json})`, async () => {
    const clock = manualClock()
    const store = new MemoryBuildStore({ clock })
    await store.ensureRepo(REPO)
    await store.appendRepo(REPO, {
      actor: DISPATCHER,
      type: 'dispatcher.run-started',
      payload: {
        run: 'lost-run',
        pid: 42,
        host: 'host',
        effectiveConfig: { kind: 'config', rev: 0 },
        roleWarnings: [],
      },
    })
    await store.claimRepoLease(REPO, 'lost-run', 1000)
    const before = await store.getRepoEvents(REPO)
    const h = harness(store, {
      json,
      now: clock,
      delay: async () => {
        clock.advance(1000)
      },
    })
    await abWatch({ ...h.base, repository: true, count: 1, timeout: '3' })
    expect(h.err).toEqual([])
    if (json) {
      const record = JSON.parse(h.out[0]!)
      expect(record.observation.type).toBe('dispatcher.lost')
      expect(record.observation.run).toBe('lost-run')
      expect(record.event).toBeUndefined()
      const resumed = harness(store, {
        now: clock,
        delay: async () => {
          clock.advance(1000)
        },
      })
      await abWatch({ ...resumed.base, repository: true, since: record.cursor, timeout: '1' })
      expect(resumed.out).toHaveLength(1)
    } else expect(h.out[0]).toContain('dispatcher.lost lost-run')
    expect(await store.getRepoEvents(REPO)).toEqual(before)
  })
}

/** A remote store's held reads end on the server's clock. The memory adapter
 * holds on wall time instead, so remote cases wrap it: each held read polls the
 * adapter without a hold and ends when events arrive, the signal aborts, or
 * the watch's manual clock passes the requested bound (wall time stays the
 * backstop). The watch still issues every held read it would remotely. */
function manualClockHolds(
  store: MemoryBuildStore,
  clock: ReturnType<typeof manualClock>,
): MemoryBuildStore {
  const held = new Set<PropertyKey>(['getBuildEventPage', 'getRepoEvents', 'getEvents'])
  return new Proxy(store, {
    get(target, key) {
      const value = Reflect.get(target, key, target)
      if (typeof value !== 'function') return value
      if (!held.has(key)) return value.bind(target)
      return async (
        subject: string,
        since?: number,
        opts?: { waitSeconds?: number; signal?: AbortSignal },
      ) => {
        const read = () => value.call(target, subject, since, { ...opts, waitSeconds: 0 })
        const empty = (result: unknown[] | { events: unknown[] }) =>
          (Array.isArray(result) ? result : result.events).length === 0
        const holdMs = (opts?.waitSeconds ?? 0) * 1000
        const until = clock().getTime() + holdMs
        const backstop = Date.now() + holdMs
        let result = await read()
        while (
          empty(result) &&
          !opts?.signal?.aborted &&
          clock().getTime() < until &&
          Date.now() < backstop
        ) {
          await Bun.sleep(1)
          result = await read()
        }
        return result
      }
    },
  })
}

// Use the negotiated journal, including an unfinished drain: completion and
// predecessor process exit are deliberately absent.
// Only the takeover and released expectations depend on the watch's reads;
// mode classification itself is unit-tested in kernel/dispatch-upgrade.test.ts.
// Remote and named only choose the liveness call site, so those two modes run
// in every combination and the rest at one.
const HANDOFF_CASES = [
  ...(['takeover', 'released'] as const).flatMap((mode) =>
    [false, true].flatMap((remote) => [false, true].map((named) => ({ mode, remote, named }))),
  ),
  ...(['requested', 'wrong-successor', 'wrong-correlation', 'legacy'] as const).map((mode) => ({
    mode,
    remote: false,
    named: false,
  })),
]
for (const { mode, remote, named } of HANDOFF_CASES) {
  test(`handoff loss classification ${mode} remote=${remote} named=${named}`, async () => {
    const clock = manualClock()
    const store = new MemoryBuildStore({ clock })
    const watched = remote ? manualClockHolds(store, clock) : store
    await store.ensureRepo(REPO)
    if (named) await seedRunningBuild(store, 'live')
    await store.claimRepoLease(REPO, 'old', 1000)
    const runtime = {
      version: '1.0.0',
      commit: 'unknown',
      source: { kind: 'package', location: '/old' },
    }
    const handoff = {
      correlation: 'upgrade',
      run: 'old',
      lineage: 'launcher',
      from: runtime,
      to: { ...runtime, version: '2.0.0' },
      root: '/cache/new',
      cacheId: 'new',
      target: { mode: 'installed', key: 'new', source: '/install' },
    }
    const append = async (type: string, payload: unknown) => {
      await store.appendRepo(
        REPO,
        validateRepositoryEventWrite({ actor: DISPATCHER, type, payload }),
      )
    }
    let upgradeReads = 0
    const getReducerValue = store.getReducerValue.bind(store)
    store.getReducerValue = async (scope, request) => {
      if (request.reducer === 'dispatchUpgrade' && ++upgradeReads === 1) {
        throw new Error('upgrade projection temporarily unavailable')
      }
      return getReducerValue(scope, request)
    }
    let switched = false
    const h = harness(watched, {
      now: clock,
      delay: async () => {
        clock.advance(1000)
        if (switched) return
        switched = true
        if (mode === 'legacy') {
          await append('dispatcher.handoff-started', handoff)
          await append('dispatcher.handoff-completed', { ...handoff, successor: 'new' })
        } else {
          await append('dispatcher.target-prepared', handoff)
          await append('dispatcher.yield-requested', {
            ...handoff,
            successor: 'new',
            mode: 'drain',
            evidence: 'same schema',
          })
          if (mode !== 'requested') {
            await append('dispatcher.handoff-started', {
              ...handoff,
              successor: 'new',
              mode: 'drain',
              startedAt: clock().toISOString(),
              deadline: new Date(clock().getTime() + 900000).toISOString(),
              builds: [{ slug: 'live', instance: 'execution' }],
            })
            await append('dispatcher.terminal-released', handoff)
            if (mode !== 'released')
              await append('dispatcher.takeover', {
                ...handoff,
                successor: mode === 'wrong-successor' ? 'stranger' : 'new',
                correlation: mode === 'wrong-correlation' ? 'foreign' : handoff.correlation,
              })
          }
        }
        await store.claimRepoLease(REPO, 'new', mode === 'takeover' && !named ? 100000 : 1000)
      },
    })
    await abWatch({
      ...h.base,
      storeRef: remote ? 'https://store.example.test' : undefined,
      repository: named,
      slugs: named ? ['live'] : [],
      events: ['dispatcher.lost'],
      timeout: '4',
    })
    expect(h.err.join(' ')).toContain('upgrade projection temporarily unavailable')
    expect(upgradeReads).toBeGreaterThan(1)
    const records = h.out.map((line) => JSON.parse(line))
    expect(records.filter((r) => r.observation).map((r) => r.observation.run)).toEqual(
      mode === 'takeover' ? (named ? ['new'] : []) : ['old', 'new'],
    )
    await append('dispatcher.ticket-source-degraded', {
      source: 'fake',
      cause: 'rate-limited',
      operation: 'ready-scan',
      message: 'limited',
      resetAt: clock().toISOString(),
    })
    const before = await store.getRepoEvents(REPO)
    const resumed = harness(watched, {
      now: clock,
      delay: async () => {
        clock.advance(1000)
      },
    })
    await abWatch({
      ...resumed.base,
      storeRef: remote ? 'https://store.example.test' : undefined,
      repository: named,
      slugs: named ? ['live'] : [],
      events: ['*'],
      since: records.filter((r) => r.observation).at(-1)?.cursor ?? records.at(-1).cursor,
      timeout: '1',
    })
    expect(resumed.out.map((line) => JSON.parse(line)).filter((r) => r.observation)).toEqual([])
    expect(
      resumed.out
        .map((line) => JSON.parse(line))
        .filter((r) => r.event)
        .map((r) => r.event.type),
    ).toEqual(['dispatcher.ticket-source-degraded'])
    expect(await store.getRepoEvents(REPO)).toEqual(before)
  }, 15000)
}

test('a repository with no lease reports no loss', async () => {
  const store = makeStore()
  await store.ensureRepo(REPO)
  const h = harness(store)
  await abWatch({ ...h.base, repository: true, events: ['dispatcher.lost'], timeout: '2' })
  expect(h.out).toHaveLength(1)
})

for (const named of [false, true]) {
  test(`remote periodic discovery observes quiet expiry (named=${named})`, async () => {
    const clock = manualClock()
    const store = new MemoryBuildStore({ clock })
    await store.ensureRepo(REPO)
    if (named) await seedRunningBuild(store, 'live')
    await store.claimRepoLease(REPO, 'quiet-owner', 1000)
    const h = harness(store, {
      now: clock,
      delay: async () => {
        clock.advance(1000)
        await Promise.resolve()
      },
    })
    await abWatch({
      ...h.base,
      storeRef: 'https://store.example.test',
      repository: true,
      slugs: named ? ['live'] : [],
      events: ['dispatcher.lost'],
      count: 1,
      timeout: '10',
    })
    const records = h.out.map((line) => JSON.parse(line))
    expect(records.filter((r) => r.observation)).toHaveLength(1)
    expect(records[0].observation.run).toBe('quiet-owner')
    expect(h.err).toEqual([])
  })
}

test('a clean stop suppresses expired ownership while replacement loss names the new run', async () => {
  const clock = manualClock()
  const store = new MemoryBuildStore({ clock })
  await store.ensureRepo(REPO)
  await store.claimRepoLease(REPO, 'clean', 1000)
  await store.appendRepo(REPO, {
    actor: DISPATCHER,
    type: 'dispatcher.run-stopped',
    payload: { run: 'clean', outcome: 'normal', signal: 'SIGHUP' },
  })
  let replaced = false
  const h = harness(store, {
    now: clock,
    delay: async () => {
      clock.advance(1000)
      if (!replaced) {
        replaced = true
        await store.claimRepoLease(REPO, 'replacement', 1000)
      }
    },
  })
  await abWatch({ ...h.base, repository: true, timeout: '3' })
  const observations = h.out.map((line) => JSON.parse(line)).filter((r) => r.observation)
  expect(observations.map((r) => r.observation.run)).toEqual(['replacement'])
})

for (const remote of [false, true]) {
  test(`persistent source matures on a quiet stream and cursor resumes once (remote=${remote})`, async () => {
    const clock = manualClock()
    const store = new MemoryBuildStore({ clock })
    await store.ensureRepo(REPO)
    await store.appendRepo(REPO, {
      actor: DISPATCHER,
      type: 'dispatcher.ticket-source-degraded',
      payload: {
        source: 'linear',
        operation: 'ready-scan',
        cause: 'ready-scan-failed',
        message: 'offline',
      },
    })
    // A later run anchor must not hide the episode's true start.
    await store.appendRepo(REPO, {
      actor: DISPATCHER,
      type: 'dispatcher.run-started',
      payload: {
        run: 'new',
        pid: 1,
        effectiveConfig: { kind: 'effective-config', rev: 0 },
        roleWarnings: [],
      },
    })
    const storeRef = remote ? 'https://stores.example.com/ab' : `${REPO}/.autobuild`
    let heldReads = 0
    const quietRemote = new Proxy(store, {
      get(target, property) {
        if (property === 'getRepoEvents')
          return async (
            repo: string,
            since?: number,
            opts?: { waitSeconds?: number; signal?: AbortSignal },
          ) => {
            if (opts?.waitSeconds) {
              heldReads += 1
              // A genuinely quiet long-poll never returns until cancelled.
              return await new Promise<import('../events/repository').RepositoryEvent[]>(
                (resolve) => {
                  if (opts.signal?.aborted) resolve([])
                  else opts.signal?.addEventListener('abort', () => resolve([]), { once: true })
                },
              )
            }
            return target.getRepoEvents(repo, since)
          }
        const value = Reflect.get(target, property, target)
        return typeof value === 'function' ? value.bind(target) : value
      },
    })
    const h = harness(store, {
      now: clock,
      openStore: () => (remote ? quietRemote : store),
      delay: async () => {
        clock.advance(900_000)
      },
    })
    await abWatch({ ...h.base, storeRef, count: 1, timeout: '1000' })
    if (remote) expect(heldReads).toBeGreaterThan(0)
    const record = JSON.parse(h.out[0]!)
    expect(record).toMatchObject({
      build: null,
      state: null,
      repo: REPO,
      observation: { type: 'dispatcher.ticket-source-persistent', episodeSeq: 1, source: 'linear' },
    })
    expect(record.event).toBeUndefined()
    const decoded = decodeCursor(record.cursor, { store: storeRef, repo: REPO })
    expect(decoded.deliveredAttention).toContain('source:1')
    // A raw memory store holds on wall time; end remote holds on the manual clock.
    const resume = harness(remote ? manualClockHolds(store, clock) : store, {
      now: clock,
      delay: async () => {
        clock.advance(900_000)
      },
    })
    await abWatch({ ...resume.base, storeRef, since: record.cursor, timeout: '2' })
    expect(resume.out).toHaveLength(1)
    expect(
      decodeCursor(JSON.parse(resume.out[0]!).cursor, { store: storeRef, repo: REPO }).streams,
    ).toEqual(decoded.streams)
  })
}

test('old cursor reconstructs overdue episodes, but recovery in backlog suppresses a stale timer', async () => {
  const clock = manualClock()
  const store = new MemoryBuildStore({ clock })
  await store.ensureRepo(REPO)
  await store.appendRepo(REPO, {
    actor: DISPATCHER,
    type: 'dispatcher.tick-failed',
    payload: { run: 'r', error: 'broken' },
  })
  const since = encodeCursor({
    v: 1,
    store: `${REPO}/.autobuild`,
    repo: REPO,
    streams: { '#repo': 1 },
  })
  clock.advance(300_000)
  const h = harness(store, {
    now: clock,
    delay: async () => {
      clock.advance(1000)
    },
  })
  await abWatch({ ...h.base, since, count: 1, timeout: '1' })
  expect(JSON.parse(h.out[0]!).observation.type).toBe('dispatcher.tick-failure-persistent')
  await store.appendRepo(REPO, {
    actor: DISPATCHER,
    type: 'dispatcher.run-stopped',
    payload: { run: 'r', outcome: 'normal' },
  })
  const recovered = harness(store, {
    now: clock,
    delay: async () => {
      clock.advance(1000)
    },
  })
  await abWatch({ ...recovered.base, since, timeout: '1' })
  expect(recovered.out).toHaveLength(1)
})

test('merge decisions dedupe per PR across consent changes and new cursor resumes', async () => {
  const store = makeStore()
  await seedRunningBuild(store, 'b1')
  const finalize = async () => {
    await store.append('b1', {
      actor: KERNEL,
      type: 'finalize.completed',
      payload: { pr: { number: 7, url: 'https://example.com/pr/7', headSha: 'abc' } },
    })
    await store.append('b1', {
      actor: KERNEL,
      type: 'landing.decided',
      payload: {
        candidate: { head: 'abc', parent: 'base', cycle: '1' },
        from: 'leaf',
        into: { kind: 'root' },
        labels: [],
        mode: 'consent',
        rule: { default: true },
      },
    })
    await appendGateDeferral(store, 'b1', 7)
  }
  let ticks = 0
  const h = harness(store, {
    onTick: async () => {
      if (++ticks === 1) await finalize()
    },
  })
  await abWatch({ ...h.base, slugs: ['b1'], count: 1, timeout: '2' })
  const first = JSON.parse(h.out[0]!)
  expect(first).toMatchObject({
    build: 'b1',
    state: { prState: 'open' },
    observation: { type: 'build.merge-decision', pr: { number: 7 } },
  })
  await store.append('b1', {
    actor: humanActor('op'),
    type: 'build.auto-merge-requested',
    payload: {},
  })
  await store.append('b1', {
    actor: humanActor('op'),
    type: 'build.auto-merge-cancelled',
    payload: {},
  })
  await finalize()
  const resume = harness(store)
  await abWatch({ ...resume.base, slugs: ['b1'], since: first.cursor, timeout: '1' })
  expect(resume.out).toHaveLength(1)
  // An old cursor after the gate receipt infers the already consumed gate attention.
  const old = encodeCursor({
    v: 1,
    store: `${REPO}/.autobuild`,
    repo: REPO,
    streams: decodeCursor(first.cursor, { store: `${REPO}/.autobuild`, repo: REPO }).streams,
  })
  const upgrade = harness(store)
  await abWatch({ ...upgrade.base, slugs: ['b1'], since: old, timeout: '1' })
  expect(upgrade.out).toHaveLength(1)
})

test('count stops between simultaneous timer observations without advancing the stream', async () => {
  const clock = manualClock()
  const store = new MemoryBuildStore({ clock })
  await store.ensureRepo(REPO)
  for (const source of ['a', 'b'])
    await store.appendRepo(REPO, {
      actor: DISPATCHER,
      type: 'dispatcher.ticket-source-degraded',
      payload: { source, operation: 'ready-scan', cause: 'ready-scan-failed', message: 'offline' },
    })
  clock.advance(900_000)
  const run = async (since?: string) => {
    const h = harness(store, {
      now: clock,
      delay: async () => {
        clock.advance(1000)
      },
    })
    await abWatch({ ...h.base, count: 1, timeout: '1', ...(since ? { since } : {}) })
    return h.out.map((line) => JSON.parse(line))
  }
  const first = await run()
  const second = await run(first[0].cursor)
  expect(first[0].observation.source).toBe('a')
  expect(second[0].observation.source).toBe('b')
  const expected = { store: `${REPO}/.autobuild`, repo: REPO }
  expect(decodeCursor(first[0].cursor, expected).streams).toEqual(
    decodeCursor(second[0].cursor, expected).streams,
  )
  expect(await run(second[0].cursor)).toHaveLength(1)
})

test('a failed repository catch-up cannot report an obsolete persistence condition', async () => {
  const clock = manualClock()
  const store = new MemoryBuildStore({ clock })
  await store.ensureRepo(REPO)
  await store.appendRepo(REPO, {
    actor: DISPATCHER,
    type: 'dispatcher.tick-failed',
    payload: { run: 'r', error: 'offline' },
  })
  let fail = false
  const proxy = new Proxy(store, {
    get(target, property) {
      if (property === 'getRepoEvents')
        return async (repo: string, since?: number) => {
          if (fail) throw new Error('unavailable')
          return target.getRepoEvents(repo, since)
        }
      const value = Reflect.get(target, property, target)
      return typeof value === 'function' ? value.bind(target) : value
    },
  })
  let ticks = 0
  const h = harness(store, {
    openStore: () => proxy,
    now: clock,
    delay: async () => {
      clock.advance(300_000)
      if (++ticks === 1) {
        await store.appendRepo(REPO, {
          actor: DISPATCHER,
          type: 'dispatcher.run-stopped',
          payload: { run: 'r', outcome: 'normal' },
        })
        fail = true
      } else fail = false
    },
  })
  await abWatch({ ...h.base, timeout: '601' })
  expect(h.out).toHaveLength(1)
  expect(h.err[0]).toContain('unavailable')
})

test(`rate-limit attention matures after a failed first post-reset retry`, async () => {
  const clock = manualClock()
  const store = new MemoryBuildStore({ clock })
  await store.ensureRepo(REPO)
  await store.appendRepo(REPO, {
    actor: DISPATCHER,
    type: 'dispatcher.tick-started',
    payload: { run: 'r' },
  })
  await store.appendRepo(REPO, {
    actor: DISPATCHER,
    type: 'dispatcher.ticket-source-degraded',
    payload: {
      source: 'linear',
      cause: 'rate-limited',
      operation: 'ready-scan',
      message: 'quota',
      resetAt: new Date(clock().getTime() + 2000).toISOString(),
    },
  })
  await store.appendRepo(REPO, {
    actor: DISPATCHER,
    type: 'dispatcher.tick-failed',
    payload: { run: 'r', error: 'quota' },
  })
  let seconds = 0
  const h = harness(store, {
    now: clock,
    delay: async () => {
      clock.advance(1000)
      seconds += 1
      if (seconds === 10)
        await store.appendRepo(REPO, {
          actor: DISPATCHER,
          type: 'dispatcher.tick-started',
          payload: { run: 'r' },
        })
      if (seconds === 11)
        await store.appendRepo(REPO, {
          actor: DISPATCHER,
          type: 'dispatcher.tick-failed',
          payload: { run: 'r', error: 'still offline' },
        })
    },
  })
  await abWatch({ ...h.base, repository: true, timeout: '13' })
  const records = h.out.slice(0, -1).map((line) => JSON.parse(line))
  expect(records).toHaveLength(1)
  expect(records[0].observation.type).toBe('dispatcher.ticket-source-persistent')
  expect(records[0].observation.observedAt).toBe(new Date(clock().getTime() - 2000).toISOString())
})

test('fresh watch baselines every historically eligible PR even when armed before registration', async () => {
  for (const named of [true, false]) {
    const store = makeStore()
    await seedRunningBuild(store, 'baseline')
    for (const pr of [9, 7]) {
      await store.append('baseline', {
        actor: KERNEL,
        type: 'finalize.completed',
        payload: { pr: { number: pr, url: `https://example.test/${pr}`, headSha: 'abc' } },
      })
      await store.append('baseline', {
        actor: KERNEL,
        type: 'landing.decided',
        payload: {
          candidate: { head: 'abc', parent: 'base', cycle: '1' },
          from: 'leaf',
          into: { kind: 'root' },
          labels: [],
          mode: 'consent',
          rule: { default: true },
        },
      })
      await appendGateDeferral(store, 'baseline', pr)
    }
    await store.append('baseline', {
      actor: humanActor('human'),
      type: 'build.auto-merge-requested',
      payload: {},
    })
    let tick = 0
    const h = harness(store, {
      onTick: async () => {
        if (++tick === 1)
          await store.append('baseline', {
            actor: humanActor('human'),
            type: 'build.auto-merge-cancelled',
            payload: {},
          })
        if (tick === 2) {
          await store.append('baseline', {
            actor: KERNEL,
            type: 'finalize.completed',
            payload: { pr: { number: 11, url: 'https://example.test/11', headSha: 'abc' } },
          })
          await appendGateDeferral(store, 'baseline', 11)
        }
      },
    })
    await abWatch({ ...h.base, ...(named ? { slugs: ['baseline'] } : {}), timeout: '3' })
    const observations = h.out.slice(0, -1).map((line) => JSON.parse(line))
    expect(observations).toHaveLength(1)
    expect(observations[0].observation.pr.number).toBe(11)
    const cursor = decodeCursor(JSON.parse(h.out.at(-1)!).cursor, {
      store: `${REPO}/.autobuild`,
      repo: REPO,
    })
    expect(cursor.deliveredAttention).toEqual(
      [9, 7, 11].map((pr) => JSON.stringify(['baseline', pr])),
    )
  }
})

test('repository discovery retains collecting integrations through later lifecycle events', async () => {
  const store = makeStore()
  await store.createBuild({
    slug: 'node',
    repo: REPO,
    created: {
      actor: DISPATCHER,
      type: 'build.created',
      payload: {
        ticket: { source: 'fake', id: 'N' },
        repo: REPO,
        baseBranch: 'main',
        kind: 'node',
      },
    },
  })
  await store.append('node', {
    actor: DISPATCHER,
    type: 'node.opened',
    payload: { sha: 'opening' },
  })
  let tick = 0
  const h = harness(store, {
    onTick: async () => {
      tick += 1
      if (tick === 1)
        await store.append('node', {
          actor: DISPATCHER,
          type: 'pr.opened',
          payload: { pr: { number: 1, url: 'https://example/pr/1', headSha: 'child' } },
        })
      if (tick === 2)
        await store.append('node', {
          actor: DISPATCHER,
          type: 'build.completed',
          payload: { outcome: 'merged' },
        })
    },
  })
  await abWatch({ ...h.base, count: 2, timeout: '5s', events: ['pr.opened', 'build.completed'] })
  expect(h.out.join('\n')).toContain('build.completed')
  expect(h.out.join('\n')).toContain('pr.opened')
})

test('forge failures reach the default watch with full remediation', async () => {
  const store = makeStore()
  await store.ensureRepo(REPO)
  const fixture_ = harness(store, {
    onTick: async () => {
      await store.appendRepo(REPO, {
        actor: DISPATCHER,
        type: 'dispatcher.forge-readiness-failed',
        payload: {
          run: 'r1',
          forge: 'github',
          rootBranch: 'main',
          check: 'squash',
          detail: 'Squash disabled',
          remediation: 'Enable squash merging',
        },
      })
    },
  })
  await abWatch({ ...fixture_.base, timeout: '1' })
  const records = fixture_.out.slice(0, -1).map((line) => JSON.parse(line))
  expect(records).toHaveLength(1)
  expect(records[0].event.payload.remediation).toBe('Enable squash merging')
  expect(renderWatchLine(records[0].event, null)).toContain('Enable squash merging')
})

test.each([true, false])(
  'consent readiness is observed on discovery and cursor reentry (named=%s)',
  async (named) => {
    const store = makeStore()
    await store.createBuild({ slug: 'ready', repo: REPO, branch: 'preview/ready' })
    await store.append('ready', {
      actor: KERNEL,
      type: 'runner.attached',
      payload: { instance: 'runner', host: 'host' },
    })
    await store.append('ready', {
      actor: KERNEL,
      type: 'workspace.provisioned',
      payload: {
        provider: 'local',
        ref: 'local',
        branch: 'preview/ready',
        base: { source: 'local', sha: 'base', remoteError: 'offline' },
      },
    })
    await store.append('ready', {
      actor: KERNEL,
      type: 'finalize.completed',
      payload: { pr: { number: 1, url: 'https://forge/1', headSha: 'head' } },
    })
    await store.append('ready', {
      actor: DISPATCHER,
      type: 'landing.decided',
      payload: {
        from: 'leaf',
        into: { kind: 'root' },
        labels: [],
        mode: 'consent',
        rule: { default: true },
        candidate: { head: 'head', parent: 'base', cycle: '3' },
      },
    })
    const first = harness(store, { ...(named ? { slugs: ['ready'] } : {}), timeout: '1s' })
    await abWatch(first.base)
    expect(first.out.slice(0, -1)).toHaveLength(1)
    const record = JSON.parse(first.out[0]!)
    expect(record.observation).toMatchObject({
      type: 'build.consent-ready',
      branch: 'preview/ready',
      position: 4,
    })
    const resumed = harness(store, { slugs: ['ready'], since: record.cursor, timeout: '1s' })
    await abWatch(resumed.base)
    expect(
      resumed.out.map((line) => JSON.parse(line)).filter((record) => record.observation),
    ).toEqual([])
    await store.append('ready', {
      actor: humanActor('operator'),
      type: 'build.land-requested',
      payload: { decisionSeq: 4 },
    })
    await store.append('ready', {
      actor: humanActor('operator'),
      type: 'build.hold-requested',
      payload: {},
    })
    const held = harness(store, { slugs: ['ready'], since: record.cursor, count: 1 })
    await abWatch(held.base)
    expect(JSON.parse(held.out[0]!).observation).toMatchObject({
      type: 'build.consent-ready',
      reason: 'held',
      position: 6,
    })
    const eventsOnly = harness(store, { slugs: ['ready'], events: ['landing.*'], timeout: '1s' })
    await abWatch(eventsOnly.base)
    expect(
      eventsOnly.out.map((line) => JSON.parse(line)).filter((record) => record.observation),
    ).toEqual([])
  },
)

test.each(['consent', 'held', 'stale', 'auto'] as const)(
  'default watch uses one readiness signal for later %s merges',
  async (mode) => {
    const store = makeStore()
    await seedRunningBuild(store, 'later')
    await store.append('later', {
      actor: KERNEL,
      type: 'workspace.provisioned',
      payload: {
        provider: 'local',
        ref: 'workspace',
        branch: 'preview/later',
        base: { source: 'local', sha: 'base', remoteError: 'offline' },
      },
    })
    let tick = 0
    let finalized = 0
    const h = harness(store, {
      timeout: '3s',
      onTick: async () => {
        tick++
        if (tick === 1) {
          finalized = (
            await store.append('later', {
              actor: KERNEL,
              type: 'finalize.completed',
              payload: { pr: { number: 1, url: 'https://forge/1', headSha: 'head' } },
            })
          ).seq
          if (mode === 'held')
            await store.append('later', {
              actor: humanActor('operator'),
              type: 'build.hold-requested',
              payload: {},
            })
        }
        if (tick === 2)
          await store.append('later', {
            actor: DISPATCHER,
            type: 'landing.decided',
            payload: {
              candidate: {
                head: mode === 'stale' ? 'old-head' : 'head',
                parent: 'base',
                cycle: String(finalized),
              },
              from: 'leaf',
              into: { kind: 'root' },
              mode: mode === 'auto' ? 'auto' : 'consent',
              rule: { default: true },
              labels: [],
            },
          })
        if (tick === 3)
          await store.append('later', {
            actor: KERNEL,
            type: 'observation.recorded',
            payload: { id: 'unrelated', kind: 'followup', summary: 'unrelated' },
          })
      },
    })
    await abWatch(h.base)
    const observations = h.out.slice(0, -1).map((line) => JSON.parse(line).observation)
    if (mode === 'stale' || mode === 'auto') expect(observations).toEqual([])
    else {
      expect(observations).toHaveLength(1)
      expect(observations[0]).toMatchObject({
        type: 'build.consent-ready',
        reason: mode === 'held' ? 'held' : 'consent required',
      })
    }
  },
)

test('read deferral attention wakes the default watch once, keeps its real event, and resumes by cursor', async () => {
  const store = makeStore()
  await seedRunningBuild(store, 'b1')
  let appended = false
  const h = harness(store, {
    onTick: async () => {
      if (appended) return
      appended = true
      await store.append('b1', {
        actor: KERNEL,
        type: 'phase.deferral-escalated',
        payload: {
          id: 'esc_read',
          session: 's_read',
          phase: 'plan',
          round: 1,
          evidenceSeq: 2,
          refs: ['own-build-read:2'],
          question: 'Repair CLI/store access\nthen retry',
        },
      })
    },
  })
  await abWatch({ ...h.base, slugs: ['b1'], timeout: '2' })
  const records = h.out.map((line) => JSON.parse(line)).filter((record) => record.event)
  expect(records).toHaveLength(1)
  expect(records[0]).toMatchObject({
    event: { type: 'phase.deferral-escalated', seq: 2, payload: { id: 'esc_read' } },
    state: { status: 'blocked' },
  })
  const text = harness(store, {
    json: false,
    onTick: async () => {
      await store.append('b1', {
        actor: KERNEL,
        type: 'phase.deferral-escalated',
        payload: {
          id: 'esc_read',
          session: 's_text',
          phase: 'plan',
          round: 1,
          evidenceSeq: 3,
          refs: ['own-build-read:3'],
          question: 'Repair CLI/store access then retry',
        },
      })
    },
  })
  await abWatch({ ...text.base, slugs: ['b1'], timeout: '2' })
  expect(text.out.join('\n')).toContain('esc_read: Repair CLI/store access')
  const tail = harness(store)
  await abWatch({ ...tail.base, slugs: ['b1'], timeout: '1' })
  const cursor = JSON.parse(tail.out.at(-1)!).cursor
  const resumed = harness(store)
  await abWatch({ ...resumed.base, slugs: ['b1'], since: cursor, timeout: '1' })
  expect(resumed.out.map((line) => JSON.parse(line)).filter((record) => record.event)).toHaveLength(
    0,
  )
  const explicit = harness(store)
  await abWatch({ ...explicit.base, slugs: ['b1'], events: ['escalation.raised'], timeout: '1' })
  expect(
    explicit.out.map((line) => JSON.parse(line)).filter((record) => record.event),
  ).toHaveLength(0)
})

test('failed node cycles use default attention, baseline history and resume without duplicates', async () => {
  const store = makeStore()
  await seedRunningBuild(store, 'node')
  const payload = {
    id: 'cycle-1',
    head: 'a'.repeat(40),
    parent: 'b'.repeat(40),
    steps: ['unit', 'docs'],
    guidance: 'file a repair child targeting this node: node',
  }
  let sent = false
  const h = harness(store, {
    onTick: async () => {
      if (sent) return
      sent = true
      await store.append('node', {
        actor: KERNEL,
        type: 'integration.verification-failed',
        payload,
      })
    },
  })
  await abWatch({ ...h.base, slugs: ['node'], count: 1, timeout: '3' })
  const records = h.out.map((line) => JSON.parse(line)).filter((record) => record.event)
  expect(records).toHaveLength(1)
  expect(records[0].event.payload).toEqual(payload)
  const cursor = records[0].cursor
  const resumed = harness(store)
  await abWatch({ ...resumed.base, slugs: ['node'], since: cursor, timeout: '1' })
  expect(resumed.out.map((line) => JSON.parse(line)).filter((record) => record.event)).toEqual([])
  const baseline = harness(store)
  await abWatch({ ...baseline.base, slugs: ['node'], timeout: '1' })
  expect(baseline.out.map((line) => JSON.parse(line)).filter((record) => record.event)).toEqual([])
  await store.append('node', {
    actor: KERNEL,
    type: 'integration.verification-failed',
    payload: { ...payload, id: 'cycle-2', head: 'c'.repeat(40) },
  })
  const next = harness(store)
  await abWatch({ ...next.base, slugs: ['node'], since: cursor, count: 1, timeout: '1' })
  expect(
    next.out.map((line) => JSON.parse(line)).find((record) => record.event)?.event.payload.id,
  ).toBe('cycle-2')
})

test('runtime rollback is default repository attention and cursor replay delivers it once', async () => {
  const store = makeStore()
  await store.ensureRepo(REPO)
  const first = harness(store)
  await abWatch({ ...first.base, timeout: '1' })
  const cursor = JSON.parse(first.out.at(-1)!).cursor
  const runtime = {
    version: '1.0.0',
    commit: 'unknown',
    source: { kind: 'package' as const, location: '/cache/old' },
  }
  await store.appendRepo(REPO, {
    actor: DISPATCHER,
    type: 'dispatcher.runtime-rolled-back',
    payload: {
      correlation: 'rollback',
      run: 'restored',
      lineage: 'launcher',
      predecessor: 'old',
      successor: 'new',
      handoff: 'handoff',
      takeoverAt: '2026-01-01T00:00:00.000Z',
      failures: 3,
      failed: { ...runtime, version: '2.0.0' },
      restored: runtime,
      failedRoot: '/cache/new',
      restoredRoot: '/cache/old',
      target: { mode: 'installed', key: 'two', source: '/install', version: '2.0.0' },
      reason: 'three failed exits',
    },
  })
  const second = harness(store)
  await abWatch({ ...second.base, since: cursor, timeout: '1' })
  const records = second.out.slice(0, -1).map((line) => JSON.parse(line))
  expect(records).toHaveLength(1)
  expect(records[0].event.type).toBe('dispatcher.runtime-rolled-back')
  expect(renderWatchLine(records[0].event, null)).toContain('2.0.0 → 1.0.0')
  const third = harness(store)
  await abWatch({ ...third.base, since: JSON.parse(second.out.at(-1)!).cursor, timeout: '1' })
  expect(third.out.slice(0, -1)).toEqual([])
})

test('abandoned ticket preparation is default repository attention, once per resolution', async () => {
  const store = makeStore()
  await store.ensureRepo(REPO)
  const resolved = (attempt: string, outcome: string, extra: Record<string, unknown> = {}) =>
    store.appendRepo(REPO, {
      actor: DISPATCHER,
      type: 'ticket-preparation.resolved',
      payload: { attempt, ticket: { source: 'fake', id: `T-${attempt}` }, outcome, ...extra },
    } as never)
  await resolved('old', 'abandoned', { reason: 'Ticket no longer exists', claimed: true })
  const first = harness(store)
  await abWatch({ ...first.base, timeout: '1' })
  expect(first.out.slice(0, -1)).toEqual([])
  const cursor = JSON.parse(first.out.at(-1)!).cursor
  await resolved('a1', 'abandoned', {
    reason: 'Claim outcome uncertain: ticket state unavailable',
    claimed: false,
  })
  await resolved('a2', 'abandoned', { reason: 'Conflicting slug ownership' })
  await resolved('a3', 'handed-back')
  const second = harness(store)
  await abWatch({ ...second.base, since: cursor, timeout: '1' })
  const records = second.out.slice(0, -1).map((line) => JSON.parse(line))
  expect(records.map((record) => record.event.payload.attempt)).toEqual(['a1', 'a2'])
  expect(records[0].event.payload.claimed).toBe(false)
  const unconfirmed = renderWatchLine(records[0].event, null)
  expect(unconfirmed).toContain('ticket T-a1 (fake): preparation a1 abandoned')
  expect(unconfirmed).toContain('claim unconfirmed (provider outcome unknown')
  expect(unconfirmed).toContain('ticket state unavailable')
  const unrecorded = renderWatchLine(records[1].event, null)
  expect(unrecorded).toContain('ticket T-a2 (fake): preparation a2 abandoned')
  expect(unrecorded).toContain('claim certainty not recorded')
  expect(unrecorded).toContain('Conflicting slug ownership')
  const third = harness(store)
  await abWatch({ ...third.base, since: JSON.parse(second.out.at(-1)!).cursor, timeout: '1' })
  expect(third.out.slice(0, -1)).toEqual([])
})

describe('advisory operator watches', () => {
  test('rejects named and ambient operator watches before opening the store', async () => {
    for (const overrides of [
      { slugs: ['build'] },
      { slugs: ['build'], repository: true },
      ...['AB_BUILD', 'AB_SESSION', 'AB_PHASE', 'AB_HARVEST', 'AB_REPO'].map((key) => ({
        env: { [key]: 'scope' },
      })),
    ]) {
      const h = harness(makeStore(), { operator: true, ...overrides })
      await expect(abWatch(h.base)).rejects.toThrow()
      expect(h.openCount()).toBe(0)
    }
  })

  test('exit heartbeat anchors the full re-arm grace and preserves identity through expiry', async () => {
    const clock = manualClock()
    const store = new MemoryBuildStore({ clock })
    const h = harness(store, {
      operator: true,
      timeout: '29s',
      now: clock,
      operatorIdentity: { host: 'host-a', pid: 10, newId: () => 'one' },
      delay: async () => {
        clock.advance(29_000)
      },
    })
    await abWatch(h.base)
    const first = (await store.listOperatorPresence(REPO))[0]!
    expect(first.heartbeatAt).toBe(clock().toISOString())
    const cursor = JSON.parse(h.out.at(-1)!).cursor as string
    expect(decodeCursor(cursor, { store: decodeCursorStore(cursor), repo: REPO }).operator).toEqual(
      { id: 'one', startedAt: first.startedAt },
    )
    clock.advance(299_999)
    expect(await store.listOperatorPresence(REPO)).toHaveLength(1)
    clock.advance(1)
    expect(await store.listOperatorPresence(REPO)).toEqual([])
    const resumed = harness(store, {
      operator: true,
      since: cursor,
      now: clock,
      timeout: '1',
      delay: async () => {
        clock.advance(1000)
      },
      operatorIdentity: {
        host: 'host-b',
        pid: 20,
        newId: () => {
          throw new Error('must reuse ID')
        },
      },
    })
    await abWatch(resumed.base)
    expect(await store.listOperatorPresence(REPO)).toEqual([
      { ...first, host: 'host-b', pid: 20, heartbeatAt: clock().toISOString() },
    ])
    clock.advance(300_000)
    expect(await store.listOperatorPresence(REPO)).toEqual([])
  })

  test('legacy cursors create identities only when flagged; unflagged resumes write nothing', async () => {
    const clock = manualClock()
    const store = new MemoryBuildStore({ clock })
    const h = harness(store, { operator: true, signal: alreadyAborted(), now: clock })
    await abWatch(h.base)
    const cursor = JSON.parse(h.out.at(-1)!).cursor as string
    const original = await store.listOperatorPresence(REPO)
    clock.advance(1_000)
    const unflagged = harness(store, { since: cursor, signal: alreadyAborted(), now: clock })
    store.upsertOperatorPresence = async () => {
      throw new Error('unflagged write')
    }
    await abWatch(unflagged.base)
    expect(await store.listOperatorPresence(REPO)).toEqual(original)
    expect(await store.getRepo(REPO)).toBeNull()
  })

  test('foreign and malformed cursor rejection precedes registration', async () => {
    const store = makeStore()
    let writes = 0
    store.upsertOperatorPresence = async () => {
      writes++
      throw new Error('unexpected write')
    }
    for (const since of [
      'bad',
      encodeCursor({ v: 1, store: 'foreign', repo: REPO, streams: {} }),
    ]) {
      await expect(abWatch(harness(store, { operator: true, since }).base)).rejects.toThrow(
        '--since',
      )
    }
    expect(writes).toBe(0)
  })

  test('heartbeats continue during held initialization, retry failures once per streak, and join on exit', async () => {
    const clock = manualClock()
    const store = new MemoryBuildStore({ clock })
    let releaseRead!: () => void
    const held = new Promise<void>((resolve) => {
      releaseRead = resolve
    })
    store.listBuildsForRepo = async () => {
      await held
      return []
    }
    // Discovery's listing is what holds the watch's initialization.
    store.listBuilds = async () => {
      await held
      return []
    }
    let releaseBeat!: () => void
    let delayEntered!: () => void
    let entered = new Promise<void>((resolve) => {
      delayEntered = resolve
    })
    const heartbeatDelay: NonNullable<AbWatchOpts['heartbeatDelay']> = async (_ms, signal) => {
      delayEntered()
      await new Promise<void>((resolve) => {
        releaseBeat = resolve
        if (signal?.aborted) resolve()
        else signal?.addEventListener('abort', () => resolve(), { once: true })
      })
    }
    let writes = 0
    const upsert = store.upsertOperatorPresence.bind(store)
    store.upsertOperatorPresence = async (...args) => {
      writes++
      if (writes === 2 || writes === 3) throw new Error('offline')
      return upsert(...args)
    }
    const h = harness(store, {
      operator: true,
      now: clock,
      interval: '1h',
      timeout: '1s',
      heartbeatDelay,
      delay: async () => {
        clock.advance(1_000)
      },
    })
    const running = abWatch(h.base)
    await entered
    for (let i = 0; i < 3; i++) {
      entered = new Promise<void>((resolve) => {
        delayEntered = resolve
      })
      clock.advance(30_000)
      releaseBeat()
      await entered
    }
    expect(writes).toBe(4)
    expect(h.err.filter((line) => line.includes('operator heartbeat failed'))).toHaveLength(1)
    expect((await store.listOperatorPresence(REPO))[0]!.heartbeatAt).toBe(clock().toISOString())
    releaseRead()
    await running
    expect(writes).toBe(5)
  })

  test('failed initial registration never attempts a final renewal', async () => {
    const store = makeStore()
    let writes = 0
    store.upsertOperatorPresence = async () => {
      writes++
      throw new Error('initial presence unavailable')
    }
    await expect(abWatch(harness(store, { operator: true }).base)).rejects.toThrow(
      'initial presence unavailable',
    )
    expect(writes).toBe(1)
  })

  test.each(['count', 'error'] as const)(
    'final renewal on %s preserves the primary outcome when cleanup fails',
    async (mode) => {
      const store = makeStore()
      await seedRunningBuild(store, 'presence')
      const h = harness(store, {
        operator: true,
        ...(mode === 'count' ? { count: 1 } : {}),
        onTick: async () => {
          if (mode === 'error') throw new Error('primary error')
          await appendEscalation(store, 'presence')
        },
      })
      let writes = 0
      const upsert = store.upsertOperatorPresence.bind(store)
      store.upsertOperatorPresence = async (...args) => {
        if (++writes > 1) throw new Error('cleanup failure')
        return upsert(...args)
      }
      if (mode === 'error') await expect(abWatch(h.base)).rejects.toThrow('primary error')
      else await abWatch(h.base)
      expect(writes).toBe(2)
      expect(h.err.some((line) => line.includes('final operator heartbeat failed'))).toBe(true)
      if (mode === 'count') {
        for (const line of h.out) {
          const record = JSON.parse(line)
          expect(
            decodeCursor(record.cursor, { store: decodeCursorStore(record.cursor), repo: REPO })
              .operator?.id,
          ).toBeTruthy()
        }
      }
    },
  )
})

function decodeCursorStore(cursor: string): string {
  return JSON.parse(Buffer.from(cursor.slice(3), 'base64url').toString()).store as string
}

test('operator flag routes through the CLI and scope failures use stderr exit 1', async () => {
  const store = makeStore()
  const out: string[] = []
  const err: string[] = []
  let opens = 0
  const deps = {
    workspacePath: REPO,
    processEnv: {},
    exec: fakeExec,
    signal: alreadyAborted(),
    stdout: (line: string) => out.push(line),
    stderr: (line: string) => err.push(line),
    openStore: () => {
      opens++
      return store
    },
  }
  expect(await runCli(['watch', '--operator', '--json'], deps)).toBe(0)
  expect(await store.listOperatorPresence(REPO)).toHaveLength(0)
  for (const args of [
    ['watch', 'named', '--operator'],
    ['watch', 'named', '--repository', '--operator'],
  ]) {
    expect(await runCli(args, deps)).toBe(1)
  }
  expect(opens).toBe(1)
  expect(err).toHaveLength(2)
  expect(err.every((line) => line.includes('--operator requires a repository-wide watch'))).toBe(
    true,
  )
})

test('operator heartbeat runs while remote event reads are held with a large interval', async () => {
  const clock = manualClock()
  const store = new MemoryBuildStore({ clock })
  await seedRunningBuild(store, 'held')
  let heldRead!: () => void
  const readStarted = new Promise<void>((resolve) => {
    heldRead = resolve
  })
  const getEvents = store.getBuildEventPage.bind(store)
  store.getBuildEventPage = async (slug, since, opts) => {
    if (!opts?.waitSeconds) return getEvents(slug, since, opts)
    heldRead()
    await new Promise<void>((resolve) => {
      if (opts.signal?.aborted) resolve()
      else opts.signal?.addEventListener('abort', () => resolve(), { once: true })
    })
    return { events: [], cursor: since ?? 0, hasMore: false }
  }
  let tick!: () => void
  let ready!: () => void
  let armed = new Promise<void>((resolve) => {
    ready = resolve
  })
  const signal = new AbortController()
  const h = harness(store, {
    operator: true,
    storeRef: 'https://remote.test',
    now: clock,
    interval: '1h',
    timeout: '1h',
    signal: signal.signal,
    heartbeatDelay: async (_ms, abort) => {
      ready()
      await new Promise<void>((resolve) => {
        tick = resolve
        if (abort?.aborted) resolve()
        else abort?.addEventListener('abort', () => resolve(), { once: true })
      })
    },
    delay: async (_ms, abort) => {
      await new Promise<void>((resolve) => {
        if (abort?.aborted) resolve()
        else abort?.addEventListener('abort', () => resolve(), { once: true })
      })
    },
  })
  const running = abWatch(h.base)
  await readStarted
  await armed
  armed = new Promise<void>((resolve) => {
    ready = resolve
  })
  clock.advance(30_000)
  tick()
  await armed
  expect((await store.listOperatorPresence(REPO))[0]!.heartbeatAt).toBe(clock().toISOString())
  signal.abort()
  await running
  expect(h.err).toEqual([])
})

test('termination withdraws once and a cursor re-arm registers the same identity', async () => {
  const store = makeStore()
  const controller = new AbortController()
  const h = harness(store, {
    operator: true,
    signal: controller.signal,
    onTick: () => {
      controller.abort('SIGINT')
      controller.abort('SIGINT')
    },
  })
  let removals = 0
  const remove = store.removeOperatorPresence.bind(store)
  store.removeOperatorPresence = async (...args) => {
    removals++
    await remove(...args)
  }
  await abWatch(h.base)
  expect(await store.listOperatorPresence(REPO)).toEqual([])
  expect(removals).toBe(1)
  const cursor = JSON.parse(h.out.at(-1)!).cursor
  const identity = decodeCursor(cursor, { store: decodeCursorStore(cursor), repo: REPO }).operator!
  const resumed = harness(store, { operator: true, since: cursor, timeout: '1' })
  await abWatch(resumed.base)
  expect(await store.listOperatorPresence(REPO)).toEqual([expect.objectContaining(identity)])
  expect(h.err).toEqual([])
})

test('termination diagnoses a failed withdrawal once without failing the watch', async () => {
  const store = makeStore()
  const controller = new AbortController()
  store.removeOperatorPresence = async () => {
    throw new Error('offline')
  }
  const h = harness(store, {
    operator: true,
    signal: controller.signal,
    onTick: () => controller.abort('SIGTERM'),
  })
  await abWatch(h.base)
  expect(h.err).toHaveLength(1)
  expect(h.err[0]).toContain('operator withdrawal failed')
  expect(await store.listOperatorPresence(REPO)).toHaveLength(1)
})

test('shutdown budget includes held reads, heartbeat cancellation, removal and closure', async () => {
  const store = makeStore()
  const controller = new AbortController()
  let registered!: () => void
  const ready = new Promise<void>((resolve) => {
    registered = resolve
  })
  const upsert = store.upsertOperatorPresence.bind(store)
  store.upsertOperatorPresence = async (...args) => {
    const row = await upsert(...args)
    registered()
    return row
  }
  store.listBuilds = async () => new Promise(() => {})
  store.close = async () => new Promise(() => {})
  let removals = 0
  store.removeOperatorPresence = async () => {
    removals++
    return new Promise(() => {})
  }
  const h = harness(store, { operator: true, signal: controller.signal })
  let settled = false
  const pending = abWatch(h.base).finally(() => {
    settled = true
  })
  await ready
  // Fake timers drive the shutdown deadline: every store call above hangs, so
  // only the deadline can end the watch.
  jest.useFakeTimers()
  try {
    controller.abort('SIGTERM')
    jest.advanceTimersByTime(1_999)
    for (let turn = 0; turn < 50; turn += 1) await Promise.resolve()
    expect(settled).toBe(false)
    jest.advanceTimersByTime(1)
    await pending
  } finally {
    jest.useRealTimers()
  }
  expect(removals).toBe(1)
  expect(h.err.filter((line) => line.includes('operator withdrawal failed'))).toHaveLength(1)
})

test('termination cancels and drains a heartbeat before removal so it cannot recreate presence', async () => {
  const store = makeStore()
  const controller = new AbortController()
  const upsert = store.upsertOperatorPresence.bind(store)
  const order: string[] = []
  let writes = 0
  store.upsertOperatorPresence = async (repo, identity, signal) => {
    if (++writes === 1) return upsert(repo, identity)
    order.push('heartbeat started')
    await new Promise<void>((resolve) =>
      signal!.addEventListener(
        'abort',
        () => {
          order.push('cancelled')
          resolve()
        },
        { once: true },
      ),
    )
    const row = await upsert(repo, identity)
    order.push('heartbeat drained')
    return row
  }
  const remove = store.removeOperatorPresence.bind(store)
  store.removeOperatorPresence = async (...args) => {
    order.push('removed')
    await remove(...args)
  }
  const h = harness(store, {
    operator: true,
    signal: controller.signal,
    heartbeatDelay: async () => {},
    onTick: () => controller.abort('SIGTERM'),
  })
  await abWatch(h.base)
  expect(order).toEqual(['heartbeat started', 'cancelled', 'heartbeat drained', 'removed'])
  expect(await store.listOperatorPresence(REPO)).toEqual([])
  expect(writes).toBe(2)
})

test('watch termination silently tolerates an unsupported withdrawal route', async () => {
  // One client branch covers 404 and 405; `store/remote/client` tests both.
  const status = 404
  const store = makeStore()
  const remote = new RemoteBuildStore({
    url: 'http://old-service',
    fetchFn: (async (_url: RequestInfo | URL, _init?: RequestInit) =>
      new Response('', { status })) as typeof fetch,
  })
  store.removeOperatorPresence = remote.removeOperatorPresence.bind(remote)
  const controller = new AbortController()
  const h = harness(store, {
    operator: true,
    signal: controller.signal,
    onTick: () => controller.abort('SIGTERM'),
  })
  await abWatch(h.base)
  expect(h.err).toEqual([])
  expect(await store.listOperatorPresence(REPO)).toHaveLength(1)
})

test.each(['initial', 'final'] as const)(
  'termination cancels a pending %s renewal before withdrawal',
  async (stage) => {
    const store = makeStore()
    const controller = new AbortController()
    const upsert = store.upsertOperatorPresence.bind(store)
    let writes = 0
    let started!: () => void
    const ready = new Promise<void>((resolve) => {
      started = resolve
    })
    store.upsertOperatorPresence = async (repo, identity, signal) => {
      const row = await upsert(repo, identity)
      if (++writes === (stage === 'initial' ? 1 : 2)) {
        started()
        await new Promise<void>((_resolve, reject) =>
          signal!.addEventListener('abort', () => reject(new Error('cancelled renewal')), {
            once: true,
          }),
        )
      }
      return row
    }
    const h = harness(store, { operator: true, signal: controller.signal, timeout: '1' })
    const pending = abWatch(h.base)
    await ready
    const start = Date.now()
    controller.abort('SIGTERM')
    await pending
    expect(Date.now() - start).toBeLessThan(500)
    expect(await store.listOperatorPresence(REPO)).toEqual([])
    expect(h.err).toEqual([])
  },
)

test('a termination before resumed watch initialization withdraws the cursor registration', async () => {
  const store = makeStore()
  const first = harness(store, { operator: true, timeout: '1' })
  await abWatch(first.base)
  expect(await store.listOperatorPresence(REPO)).toHaveLength(1)
  const since = JSON.parse(first.out.at(-1)!).cursor
  const resumed = harness(store, { operator: true, since, signal: alreadyAborted() })
  await abWatch(resumed.base)
  expect(await store.listOperatorPresence(REPO)).toEqual([])
  expect(resumed.err).toEqual([])
})

test('startup reduced-read incompatibility remains legible without history reconstruction', async () => {
  const { ReducerValueIncompatibilityError } = await import('../store/remote/compatibility')
  const store = makeStore()
  await seedRunningBuild(store, 'b1')
  const error = new ReducerValueIncompatibilityError(
    'buildReadFacts',
    { kind: 'build', slug: 'b1' },
    1,
    2,
    'reducer version mismatch',
  )
  let reduced = 0,
    history = 0
  const incompatible = new Proxy(store, {
    get(target, key) {
      if (key === 'getReducerValue')
        return async () => {
          reduced++
          throw error
        }
      if (key === 'getEvents' || key === 'getRepoEvents')
        return async () => {
          history++
          return []
        }
      const value = Reflect.get(target, key, target)
      return typeof value === 'function' ? value.bind(target) : value
    },
  })
  const h = harness(store, { openStore: () => incompatible })
  await expect(abWatch({ ...h.base, timeout: '1' })).rejects.toThrow(error.message)
  expect(reduced).toBe(1)
  expect(history).toBe(0)
})

for (const remote of [false, true])
  for (const scope of ['build', 'repo'] as const)
    test(`mid-run reduced-read incompatibility ends the command without retrying (remote=${remote}, ${scope})`, async () => {
      const { ReducerValueIncompatibilityError } = await import('../store/remote/compatibility')
      const clock = manualClock()
      const store = new MemoryBuildStore({ clock })
      const started = clock().getTime()
      await store.ensureRepo(REPO)
      await seedRunningBuild(store, 'b1')
      const error = new ReducerValueIncompatibilityError(
        scope === 'build' ? 'buildReadFacts' : 'repositoryReadFacts',
        scope === 'build' ? { kind: 'build', slug: 'b1' } : { kind: 'repo', repo: REPO },
        1,
        2,
        'invalid finished value at $.sandboxes[0].state',
      )
      let failing = false
      let afterFailure = 0
      let historyAfterFailure = 0
      const watched = remote ? manualClockHolds(store, clock) : store
      const incompatible = new Proxy(watched, {
        get(target, key) {
          const value = Reflect.get(target, key, target)
          if (key === 'getReducerValue')
            return async (subject: { kind: string }, request: unknown) => {
              if (failing && subject.kind === scope) {
                afterFailure++
                throw error
              }
              if (afterFailure) afterFailure++
              return value.call(target, subject, request)
            }
          if (key === 'getEvents' || key === 'getRepoEvents')
            return async (...args: unknown[]) => {
              if (afterFailure) historyAfterFailure++
              return value.apply(target, args)
            }
          return typeof value === 'function' ? value.bind(target) : value
        },
      })
      const h = harness(store, {
        openStore: () => incompatible,
        now: clock,
        delay: async () => {
          clock.advance(1000)
          if (failing) return
          failing = true
          // New facts after startup: a discovered build seeds its stream and
          // the repository tail moves, so the next pass issues reduced reads.
          await seedRunningBuild(store, 'b2')
          await store.appendRepo(REPO, {
            actor: DISPATCHER,
            type: 'dispatcher.run-started',
            payload: {
              run: 'A',
              pid: 42,
              host: 'host',
              roleWarnings: [],
              effectiveConfig: { kind: 'config', rev: 0 },
            },
          })
          await store.claimRepoLease(REPO, 'A', 3000)
        },
      })
      const run = abWatch({
        ...h.base,
        ...(scope === 'repo' ? { operator: true } : {}),
        storeRef: remote ? 'https://store.example.test' : undefined,
        timeout: '600',
      })
      await expect(run).rejects.toThrow(error.message)
      if (process.env.DBG) console.error(h.out, h.err)
      expect(failing).toBe(true)
      expect(afterFailure).toBe(1)
      expect(historyAfterFailure).toBe(0)
      expect(h.err.filter((line) => /read failed|retry/.test(line))).toEqual([])
      // Seconds of the watch's clock, not the ten minutes a retry loop would run.
      expect(clock().getTime() - started).toBeLessThan(10_000)
    })

for (const remote of [false, true]) {
  test(`short hosted runs retire hidden stopped owners (remote=${remote})`, async () => {
    const clock = manualClock()
    const store = new MemoryBuildStore({ clock })
    await store.ensureRepo(REPO)
    const start = async (run: string) => {
      await store.appendRepo(REPO, {
        actor: DISPATCHER,
        type: 'dispatcher.run-started',
        payload: {
          run,
          pid: 42,
          host: 'host',
          roleWarnings: [],
          effectiveConfig: { kind: 'config', rev: 0 },
        },
      })
      await store.claimRepoLease(REPO, run, 3000)
      await store.appendRepo(REPO, {
        actor: DISPATCHER,
        type: 'dispatcher.tick-completed',
        payload: {
          run,
          queued: 0,
          counters: noopTickCounters(),
          janitorDiagnostics: [],
          ticketDiagnostics: [],
          creationDiagnostics: [],
          dependencyDiagnostics: [],
        },
      })
    }
    const finish = async (run: string) => {
      await store.appendRepo(REPO, {
        actor: DISPATCHER,
        type: 'dispatcher.run-stopped',
        payload: { run, outcome: 'normal' },
      })
      await store.releaseRepoLease(REPO, run)
    }
    await start('A')
    let tick = 0
    const h = harness(remote ? manualClockHolds(store, clock) : store, {
      now: clock,
      delay: async () => {
        clock.advance(1000)
        if (++tick === 1) {
          await finish('A')
          await start('B')
        }
        if (tick === 2) {
          await finish('B')
          await start('C')
        }
      },
    })
    await abWatch({
      ...h.base,
      repository: true,
      storeRef: remote ? 'https://store.example.test' : undefined,
      timeout: '8',
    })
    expect(h.err).toEqual([])
    const losses = h.out
      .map((line) => JSON.parse(line))
      .filter((r) => r.observation?.type === 'dispatcher.lost')
    expect(losses.map((r) => r.observation.run)).toEqual(['C'])
    expect(losses[0].observation.pid).toBe(42)
    const resumed = harness(remote ? manualClockHolds(store, clock) : store, {
      now: clock,
      delay: async () => {
        clock.advance(1000)
      },
    })
    await abWatch({
      ...resumed.base,
      repository: true,
      storeRef: remote ? 'https://store.example.test' : undefined,
      since: losses[0].cursor,
      timeout: '2',
    })
    expect(
      resumed.out
        .map((line) => JSON.parse(line))
        .filter((r) => r.observation?.type === 'dispatcher.lost'),
    ).toEqual([])
  })
}

test('retained expired lease with abnormal stop never reports loss', async () => {
  const clock = manualClock()
  const store = new MemoryBuildStore({ clock })
  await store.ensureRepo(REPO)
  await store.claimRepoLease(REPO, 'stopped', 1000)
  let tick = 0
  const h = harness(store, {
    now: clock,
    delay: async () => {
      clock.advance(1000)
      if (++tick === 1)
        await store.appendRepo(REPO, {
          actor: DISPATCHER,
          type: 'dispatcher.run-stopped',
          payload: { run: 'stopped', outcome: 'abnormal' },
        })
    },
  })
  await abWatch({ ...h.base, repository: true, timeout: '4' })
  const records = h.out.map((line) => JSON.parse(line))
  expect(records.filter((r) => r.observation?.type === 'dispatcher.lost')).toEqual([])
  expect(records.filter((r) => r.event?.type === 'dispatcher.run-stopped')).toHaveLength(1)
})

test("a fresh watch reports a node's current upstream rewrite with branch and both immutable SHAs", async () => {
  const store = makeStore()
  await seedRunningBuild(store, 'b1')
  await store.append('b1', {
    actor: DISPATCHER,
    type: 'build.created',
    payload: { ticket: { source: 'file', id: 'N' }, repo: REPO, baseBranch: 'main', kind: 'node' },
  })
  await store.append('b1', {
    actor: DISPATCHER,
    type: 'target.rewritten',
    payload: {
      branch: 'main',
      previousSha: 'a'.repeat(40),
      sha: 'b'.repeat(40),
    },
  })
  const h = harness(store)
  await abWatch({ ...h.base, slugs: ['b1'], count: 1, timeout: '1' })
  expect(h.out).toHaveLength(2)
  const record = JSON.parse(h.out[0]!)
  expect(record.event.type).toBe('target.rewritten')
  expect(record.event.payload).toEqual({
    branch: 'main',
    previousSha: 'a'.repeat(40),
    sha: 'b'.repeat(40),
  })
})

test('default rewrite attention is once per episode for a node and never for a leaf', async () => {
  const [A, B, C, D] = ['a', 'b', 'c', 'd'].map((c) => c.repeat(40)) as [
    string,
    string,
    string,
    string,
  ]
  const rewrites = [
    [A, B],
    [A, C],
    [A, D],
    [B, C],
  ] as const
  const run = async (events?: readonly string[]) => {
    const store = makeStore()
    for (const slug of ['node', 'leaf']) {
      await seedRunningBuild(store, slug)
      await store.append(slug, {
        actor: DISPATCHER,
        type: 'build.created',
        payload: {
          ticket: { source: 'file', id: slug },
          repo: REPO,
          baseBranch: 'main',
          ...(slug === 'node' ? { kind: 'node' as const } : {}),
        },
      })
    }
    let tick = 0
    const h = harness(store, {
      onTick: async () => {
        const next = rewrites[tick++]
        if (next === undefined) return
        for (const slug of ['node', 'leaf'])
          await store.append(slug, {
            actor: DISPATCHER,
            type: 'target.rewritten',
            payload: { branch: 'main', previousSha: next[0], sha: next[1] },
          })
      },
    })
    await abWatch({
      ...h.base,
      slugs: ['node', 'leaf'],
      timeout: '6',
      ...(events ? { events } : {}),
    })
    return h.out
      .map((line) => JSON.parse(line))
      .filter((record) => record.event?.type === 'target.rewritten')
      .map((record) => [record.build, record.event.payload.previousSha, record.event.payload.sha])
  }
  expect(await run()).toEqual([
    ['node', A, B],
    ['node', B, C],
  ])
  expect(await run(['target.rewritten'])).toHaveLength(8)
})

test('expired hosted watch resume is terminal and never replays the prefix', async () => {
  const store = new MemoryBuildStore()
  await seedRunningBuild(store, 'expired')
  for (let i = 0; i < 1001; i++)
    await store.append('expired', { actor: KERNEL, type: 'build.paused', payload: {} })
  const h = harness(store, {
    slugs: ['expired'],
    since: encodeCursor({ v: 1, repo: REPO, store: `${REPO}/.autobuild`, streams: { expired: 0 } }),
  })
  await expect(abWatch(h.base)).rejects.toThrow('Re-arm without --since')
  expect(h.out).toEqual([])
  expect((Reflect.get(store, 'snapshots') as Map<string, unknown>).size).toBe(0)
})

describe('watch announced builds and resumed merge decisions (AUT-1221)', () => {
  const EXPECTED = { store: `${REPO}/.autobuild`, repo: REPO }
  const ticketOf = (attempt: string) => ({ source: 'file', id: `T-${attempt}` })

  async function selectCreation(store: MemoryBuildStore, attempt: string, slug: string) {
    await store.ensureRepo(REPO)
    await store.appendRepo(REPO, {
      actor: DISPATCHER,
      type: 'ticket-preparation.intended',
      payload: { attempt, ticket: ticketOf(attempt), readyState: 'ready', claimedState: 'claimed' },
    })
    await store.appendRepo(REPO, {
      actor: DISPATCHER,
      type: 'ticket-preparation.creation-selected',
      payload: { attempt, ticket: ticketOf(attempt), slug },
    })
  }

  async function resolveOwned(store: MemoryBuildStore, attempt: string) {
    await store.appendRepo(REPO, {
      actor: DISPATCHER,
      type: 'ticket-preparation.resolved',
      payload: { attempt, ticket: ticketOf(attempt), outcome: 'owned' },
    })
  }

  /** Create a build the way ticket preparation does: announced in the journal,
   * with `between` landing on the build before its resolution. */
  async function announceBuild(
    store: MemoryBuildStore,
    slug: string,
    attempt: string,
    between?: () => Promise<void>,
  ) {
    await selectCreation(store, attempt, slug)
    await seedRunningBuild(store, slug)
    await between?.()
    await resolveOwned(store, attempt)
  }

  const records = (out: string[]) =>
    out
      .map((line) => JSON.parse(line) as { id?: string; cursor: string; build?: string })
      .filter((record) => record.id !== undefined)
  const finalCursor = (out: string[]) => (JSON.parse(out.at(-1)!) as { cursor: string }).cursor

  test('a build announced mid-watch joins from its first event', async () => {
    const store = makeStore()
    await store.ensureRepo(REPO)
    let calls = 0
    const h = harness(store, {
      onTick: async () => {
        if (++calls === 1)
          await announceBuild(store, 'late', 'a1', () => appendEscalation(store, 'late'))
      },
    })
    await abWatch({ ...h.base, timeout: '3' })
    expect(records(h.out).map((record) => record.id)).toEqual(['build:late:2'])
  })

  test('remote: a discovery failure during an announced replay never polls the build twice', async () => {
    const store = makeStore()
    await store.ensureRepo(REPO)
    let announced = false
    let discoveryFailed = false
    let markReplay!: () => void
    const replayStarted = new Promise<void>((resolve) => (markReplay = resolve))
    let releaseReplay!: () => void
    const replayGate = new Promise<void>((resolve) => (releaseReplay = resolve))
    let listings = 0
    const remote = new Proxy(store, {
      get(target, prop) {
        if (prop === 'getBuildEventPage') return undefined // Exercise the local array-reader seam.
        // The repository stream's first held read observes the announcement.
        if (prop === 'getRepoEvents')
          return async (repo: string, sinceSeq?: number, opts?: { waitSeconds?: number }) => {
            if (opts?.waitSeconds !== undefined && !announced) {
              announced = true
              await announceBuild(target, 'late', 'a1', () => appendEscalation(target, 'late'))
            }
            return target.getRepoEvents(repo, sinceSeq)
          }
        // The announcement's replay read is held until discovery has failed.
        if (prop === 'getEvents')
          return async (slug: string, sinceSeq?: number, opts?: { waitSeconds?: number }) => {
            if (slug === 'late' && opts?.waitSeconds === undefined && !discoveryFailed) {
              markReplay()
              await replayGate
            }
            return target.getEvents(slug, sinceSeq)
          }
        // The periodic discovery pass fails while the replay is in flight;
        // its unconditional launchPending then sees the registered stream.
        if (prop === 'listBuilds')
          return async () => {
            if (++listings === 2) {
              await replayStarted
              discoveryFailed = true
              throw new Error('listing outage')
            }
            return target.listBuilds()
          }
        const value = Reflect.get(target, prop, target) as unknown
        return typeof value === 'function' ? (value as () => unknown).bind(target) : value
      },
    })
    const h = harness(store, {
      openStore: () => remote,
      // The discovery gap sleep follows launchPending: release the replay then.
      onTick: () => {
        if (discoveryFailed) releaseReplay()
      },
    })
    await abWatch({ ...h.base, storeRef: 'https://stores.example.com/ab', timeout: '4' })
    expect(discoveryFailed).toBe(true)
    expect(records(h.out).map((record) => record.id)).toEqual(['build:late:2'])
    expect(h.err.join('\n')).toContain('listing outage')
  })

  test('a failed journal drain defers discovery; the announced build is delivered once', async () => {
    const store = makeStore()
    await store.ensureRepo(REPO)
    const read = store.getRepoEvents.bind(store)
    let fail = false
    store.getRepoEvents = async (...args: Parameters<typeof store.getRepoEvents>) => {
      if (fail) {
        fail = false
        throw new Error('transient journal outage')
      }
      return read(...args)
    }
    let calls = 0
    const h = harness(store, {
      onTick: async () => {
        if (++calls !== 1) return
        await announceBuild(store, 'late', 'a1', () => appendEscalation(store, 'late'))
        fail = true
      },
    })
    await abWatch({ ...h.base, timeout: '4' })
    // The failed pass baselined nothing; the next one announced the build
    // from its first event.
    expect(records(h.out).map((record) => record.id)).toEqual(['build:late:2'])
    expect(h.err.join('\n')).toContain('transient journal outage')
  })

  test('a failed journal drain at startup is reported, not fatal; discovery retries', async () => {
    const store = makeStore()
    await store.ensureRepo(REPO)
    await seedRunningBuild(store, 'old')
    const read = store.getRepoEvents.bind(store)
    let failures = 0
    store.getRepoEvents = async (...args: Parameters<typeof store.getRepoEvents>) => {
      if (failures < 1) {
        failures += 1
        throw new Error('transient journal outage')
      }
      return read(...args)
    }
    let calls = 0
    const h = harness(store, {
      onTick: async () => {
        if (++calls === 2) await appendEscalation(store, 'old')
      },
    })
    await abWatch({ ...h.base, timeout: '3' })
    expect(h.err.join('\n')).toContain('transient journal outage')
    // The pre-existing build joined on the first draining pass, baselined.
    expect(records(h.out).map((record) => record.id)).toEqual(['build:old:2'])
  })

  test('discovery defers a listed build still in preparation; it is delivered once', async () => {
    const store = makeStore()
    await store.ensureRepo(REPO)
    let calls = 0
    const h = harness(store, {
      onTick: async () => {
        calls += 1
        if (calls === 1) {
          await selectCreation(store, 'a1', 'late')
          await seedRunningBuild(store, 'late')
          await appendEscalation(store, 'late')
        }
        if (calls === 3) await resolveOwned(store, 'a1')
      },
    })
    await abWatch({ ...h.base, timeout: '5' })
    expect(records(h.out).map((record) => record.id)).toEqual(['build:late:2'])
  })

  test('a build created after a cursor while no watch ran is delivered on resume', async () => {
    const store = makeStore()
    await store.ensureRepo(REPO)
    await seedRunningBuild(store, 'old')
    await appendEscalation(store, 'old')
    const first = harness(store, { signal: alreadyAborted() })
    await abWatch(first.base)
    expect(records(first.out)).toEqual([])
    const cursor = finalCursor(first.out)

    await announceBuild(store, 'late', 'a1', () => appendEscalation(store, 'late'))
    await store.append('late', { actor: KERNEL, type: 'build.aborted', payload: {} })

    const resumed = harness(store, { signal: alreadyAborted() })
    await abWatch({ ...resumed.base, since: cursor })
    // The pre-existing build's history stays baselined; the new build's
    // escalation is delivered although the build is terminal by now.
    expect(records(resumed.out).map((record) => record.id)).toEqual(['build:late:2'])

    const again = harness(store, { signal: alreadyAborted() })
    await abWatch({ ...again.base, since: finalCursor(resumed.out) })
    expect(records(again.out)).toEqual([])
  })

  test('a selection before the cursor resolves after it through the carried preparations', async () => {
    const store = makeStore()
    await selectCreation(store, 'a1', 'late')
    await seedRunningBuild(store, 'late')
    const first = harness(store, { signal: alreadyAborted() })
    await abWatch(first.base)
    const cursor = finalCursor(first.out)
    const payload = decodeCursor(cursor, EXPECTED)
    expect(payload.preparing).toEqual({ a1: { slug: 'late' } })
    expect(payload.streams).not.toHaveProperty('late')

    await appendEscalation(store, 'late')
    await resolveOwned(store, 'a1')
    const resumed = harness(store, { signal: alreadyAborted() })
    await abWatch({ ...resumed.base, since: cursor })
    expect(records(resumed.out).map((record) => record.id)).toEqual(['build:late:2'])

    // A cursor from a release that carried no preparations cannot resolve the
    // announcement; discovery baselines the build as before.
    const { preparing: _preparing, ...legacy } = payload
    const old = harness(store, { signal: alreadyAborted() })
    await abWatch({ ...old.base, since: encodeCursor(legacy) })
    expect(records(old.out)).toEqual([])
    expect(decodeCursor(finalCursor(old.out), EXPECTED).streams.late).toBe(2)
  })

  test('a named watch never joins announced builds', async () => {
    const store = makeStore()
    await seedRunningBuild(store, 'b1')
    let calls = 0
    const h = harness(store, {
      onTick: async () => {
        if (++calls === 1)
          await announceBuild(store, 'late', 'a1', () => appendEscalation(store, 'late'))
      },
    })
    await abWatch({ ...h.base, slugs: ['b1'], repository: true, timeout: '3' })
    expect(records(h.out).filter((record) => record.build === 'late')).toEqual([])
  })

  test('an --event filter advances an announced build without records', async () => {
    const store = makeStore()
    await store.ensureRepo(REPO)
    let calls = 0
    const h = harness(store, {
      onTick: async () => {
        if (++calls === 1)
          await announceBuild(store, 'late', 'a1', () => appendEscalation(store, 'late'))
      },
    })
    await abWatch({ ...h.base, events: ['phase.failed'], timeout: '3' })
    expect(records(h.out)).toEqual([])
    expect(decodeCursor(finalCursor(h.out), EXPECTED).streams.late).toBe(2)
  })

  test('an announced build outside the retained window fails the resume, never replaying', async () => {
    const store = makeStore()
    await store.ensureRepo(REPO)
    const first = harness(store, { signal: alreadyAborted() })
    await abWatch(first.base)
    await announceBuild(store, 'late', 'a1', async () => {
      for (let i = 0; i < 1001; i++)
        await store.append('late', { actor: KERNEL, type: 'build.paused', payload: {} })
    })
    const resumed = harness(store, { signal: alreadyAborted() })
    await expect(abWatch({ ...resumed.base, since: finalCursor(first.out) })).rejects.toThrow(
      'Re-arm without --since',
    )
    expect(resumed.out).toEqual([])
  })

  /** b1 opens PR 7; its gate deferral (seq 4) makes a merge decision due and a
   * janitor failure (seq 5) follows. */
  async function appendMergeDecision(store: MemoryBuildStore) {
    await store.append('b1', {
      actor: KERNEL,
      type: 'finalize.completed',
      payload: { pr: { number: 7, url: 'https://example.com/pr/7', headSha: 'abc' } },
    })
    await appendGateDeferral(store, 'b1', 7)
    await store.append('b1', {
      actor: DISPATCHER,
      type: 'build.janitor-failing',
      payload: { message: 'cleanup failed' },
    })
  }

  test('a cursor stopped between an event and its merge decision delivers it once on resume', async () => {
    const store = makeStore()
    await seedRunningBuild(store, 'b1')
    await appendMergeDecision(store)
    // The position a stop leaves when it lands on the deferral's seq before
    // the observation it makes due: the identity is not yet delivered.
    const cursor = encodeCursor({
      ...EXPECTED,
      v: 1,
      streams: { b1: 4 },
      deliveredAttention: [],
    })
    const first = harness(store)
    await abWatch({ ...first.base, slugs: ['b1'], since: cursor, count: 1 })
    const [observation] = records(first.out) as { observation?: { type: string }; cursor: string }[]
    expect(observation?.observation?.type).toBe('build.merge-decision')
    // The backlog after the position is still outstanding.
    expect(decodeCursor(observation!.cursor, EXPECTED).streams.b1).toBe(4)

    const second = harness(store)
    await abWatch({ ...second.base, slugs: ['b1'], since: observation!.cursor, count: 1 })
    expect(records(second.out).map((record) => record.id)).toEqual(['build:b1:5'])

    const third = harness(store, { signal: alreadyAborted() })
    await abWatch({ ...third.base, slugs: ['b1'], since: finalCursor(second.out) })
    expect(records(third.out)).toEqual([])
  })

  test('uninterrupted and --count 1 partitioned watches deliver the same records', async () => {
    const script = async (store: MemoryBuildStore, tick: number) => {
      if (tick === 1)
        await announceBuild(store, 'late', 'a1', () => appendEscalation(store, 'late'))
      if (tick === 2) {
        await appendEscalation(store, 'b0')
        await appendMergeDecision(store)
      }
    }
    const prepare = async () => {
      const store = makeStore()
      await store.ensureRepo(REPO)
      await seedRunningBuild(store, 'b0')
      await seedRunningBuild(store, 'b1')
      return store
    }

    const whole = await prepare()
    let wholeTicks = 0
    const uninterrupted = harness(whole, { onTick: () => script(whole, ++wholeTicks) })
    await abWatch({ ...uninterrupted.base, timeout: '4' })
    const expected = records(uninterrupted.out).map((record) => record.id!)
    expect(expected).toContain('build:late:2')
    expect(expected).toContain('build:b0:2')
    expect(expected.some((id) => id.startsWith('build.merge-decision:'))).toBe(true)

    const parts = await prepare()
    const start = harness(parts, { signal: alreadyAborted() })
    await abWatch(start.base)
    let cursor = finalCursor(start.out)
    // The same appends land between partitioned runs, in the same order.
    await script(parts, 1)
    await script(parts, 2)
    const delivered: string[] = []
    for (let run = 0; run < 10; run++) {
      const part = harness(parts, { signal: alreadyAborted() })
      await abWatch({ ...part.base, since: cursor, count: 1 })
      const got = records(part.out)
      if (got.length === 0) break
      delivered.push(...got.map((record) => record.id!))
      cursor = got.at(-1)!.cursor
    }
    // Each stream's records arrive in order; streams interleave by read order.
    expect(delivered.toSorted()).toEqual(expected.toSorted())
    for (const prefix of ['build:late:', 'build:b0:', 'build:b1:'])
      expect(delivered.filter((id) => id.startsWith(prefix))).toEqual(
        expected.filter((id) => id.startsWith(prefix)),
      )
  })
})

describe('watch retires settled builds', () => {
  const LOCAL_REF = `${REPO}/.autobuild`
  const REMOTE_REF = 'https://store.example.test'

  /** Per-slug build reads: event reads (held or not) and reduced values. */
  function countReads(store: MemoryBuildStore) {
    const pages = new Map<string, number>()
    const held = new Map<string, number>()
    const reduced = new Map<string, number>()
    const bump = (map: Map<string, number>, slug: string) => map.set(slug, (map.get(slug) ?? 0) + 1)
    const proxy = new Proxy(store, {
      get(target, key) {
        const value = Reflect.get(target, key, target)
        if (typeof value !== 'function') return value
        if (key === 'getBuildEventPage' || key === 'getEvents')
          return (slug: string, since?: number, opts?: { waitSeconds?: number }) => {
            bump(pages, slug)
            if ((opts?.waitSeconds ?? 0) > 0) bump(held, slug)
            return value.call(target, slug, since, opts)
          }
        if (key === 'getReducerValue')
          return (scope: { kind: string; slug?: string }, request: unknown) => {
            if (scope.kind === 'build') bump(reduced, scope.slug!)
            return value.call(target, scope, request)
          }
        return value.bind(target)
      },
    })
    const reset = () => {
      pages.clear()
      held.clear()
      reduced.clear()
    }
    return { proxy, pages, held, reduced, reset }
  }

  const complete = (store: MemoryBuildStore, slug: string) =>
    store.append(slug, {
      actor: DISPATCHER,
      type: 'build.completed',
      payload: { outcome: 'merged' },
    })

  const ids = (out: string[]) =>
    out
      .map((line) => JSON.parse(line) as { id?: string })
      .filter((record) => record.id !== undefined)
      .map((record) => record.id!)

  const lastCursor = (out: string[], storeRef: string) =>
    decodeCursor((JSON.parse(out.at(-1)!) as { cursor: string }).cursor, {
      store: storeRef,
      repo: REPO,
    })

  test('a build that settles mid-watch is delivered, then never read again or carried', async () => {
    const store = makeStore()
    await seedRunningBuild(store, 'done-soon')
    await seedRunningBuild(store, 'live')
    const reads = countReads(store)
    let tick = 0
    const h = harness(store, {
      openStore: () => reads.proxy,
      onTick: async () => {
        tick++
        if (tick === 2) await complete(store, 'done-soon')
        // After the completion pass and the retirement check.
        if (tick === 4) reads.reset()
      },
    })
    await abWatch({ ...h.base, events: ['build.completed'], timeout: '8' })
    expect(ids(h.out)).toEqual(['build:done-soon:2'])
    const streams = lastCursor(h.out, LOCAL_REF).streams
    expect(Object.keys(streams).toSorted()).toEqual(['#repo', 'live'])
    expect(reads.pages.get('done-soon')).toBeUndefined()
    expect(reads.reduced.get('done-soon')).toBeUndefined()
    // The live build is followed by event reads alone — no seed read per poll.
    expect(reads.pages.get('live')).toBeGreaterThan(0)
    expect(reads.reduced.get('live')).toBeUndefined()
  })

  for (const remote of [false, true]) {
    test(`a re-armed cursor delivers settled builds' backlog once, then retires them (remote=${remote})`, async () => {
      const clock = manualClock()
      const store = new MemoryBuildStore({ clock })
      const storeRef = remote ? REMOTE_REF : LOCAL_REF
      for (const slug of ['a', 'b', 'live']) await seedRunningBuild(store, slug)
      const first = harness(store, { now: clock, signal: alreadyAborted() })
      await abWatch({ ...first.base, storeRef, events: ['build.completed'] })
      const cursor = (JSON.parse(first.out.at(-1)!) as { cursor: string }).cursor
      expect(Object.keys(decodeCursor(cursor, { store: storeRef, repo: REPO }).streams)).toContain(
        'a',
      )
      await complete(store, 'a')
      await complete(store, 'b')

      const reads = countReads(remote ? manualClockHolds(store, clock) : store)
      const h = harness(store, {
        now: clock,
        openStore: () => reads.proxy,
        delay: async () => {
          clock.advance(1000)
        },
      })
      await abWatch({
        ...h.base,
        storeRef,
        since: cursor,
        events: ['build.completed'],
        timeout: '6',
      })
      expect(ids(h.out).toSorted()).toEqual(['build:a:2', 'build:b:2'])
      expect(Object.keys(lastCursor(h.out, storeRef).streams).toSorted()).toEqual(['#repo', 'live'])
      for (const slug of ['a', 'b']) {
        // One attach-time backlog read; never a held read.
        expect(reads.pages.get(slug)).toBe(1)
        expect(reads.held.get(slug)).toBeUndefined()
      }
      if (remote) expect(reads.held.get('live')).toBeGreaterThan(0)

      // The next re-arm never tracks them again.
      const again = harness(store, { now: clock, openStore: () => reads.proxy })
      reads.reset()
      await abWatch({
        ...again.base,
        storeRef,
        since: (JSON.parse(h.out.at(-1)!) as { cursor: string }).cursor,
        signal: alreadyAborted(),
      })
      expect(reads.pages.get('a')).toBeUndefined()
      expect(reads.reduced.get('a')).toBeUndefined()
    })
  }

  test('an aborted build stays, unread while idle, until its cleanup settles it', async () => {
    const store = makeStore()
    await seedRunningBuild(store, 'stopped')
    const reads = countReads(store)
    let tick = 0
    let idleReduced: number | undefined
    const h = harness(store, {
      openStore: () => reads.proxy,
      onTick: async () => {
        tick++
        if (tick === 2) reads.reset()
        if (tick === 4) {
          idleReduced = reads.reduced.get('stopped') ?? 0
          await store.append('stopped', {
            actor: DISPATCHER,
            type: 'build.completed',
            payload: { outcome: 'abandoned' },
          })
        }
      },
    })
    const first = harness(store, { signal: alreadyAborted() })
    await abWatch(first.base)
    const cursor = (JSON.parse(first.out.at(-1)!) as { cursor: string }).cursor
    expect(Object.keys(decodeCursor(cursor, { store: LOCAL_REF, repo: REPO }).streams)).toContain(
      'stopped',
    )
    await store.append('stopped', { actor: KERNEL, type: 'build.aborted', payload: {} })
    await abWatch({ ...h.base, since: cursor, events: ['build.completed'], timeout: '7' })
    expect(idleReduced).toBe(0)
    expect(ids(h.out)).toEqual(['build:stopped:3'])
    expect(Object.keys(lastCursor(h.out, LOCAL_REF).streams)).toEqual(['#repo'])
  })

  test('a digest ahead of the stream defers retirement until the rest is delivered', async () => {
    const store = makeStore()
    await seedRunningBuild(store, 'late-fact')
    const first = harness(store, { signal: alreadyAborted() })
    await abWatch(first.base)
    const cursor = (JSON.parse(first.out.at(-1)!) as { cursor: string }).cursor
    await complete(store, 'late-fact')
    let raced = false
    const racing = new Proxy(store, {
      get(target, key) {
        const value = Reflect.get(target, key, target)
        if (key !== 'getReducerValue')
          return typeof value === 'function' ? value.bind(target) : value
        return async (scope: { kind: string }, request: { reducer: string }) => {
          // A fact lands between the stream's read and its retirement check.
          if (!raced && scope.kind === 'build' && request.reducer === 'buildDigest') {
            raced = true
            await target.append('late-fact', {
              actor: humanActor('op'),
              type: 'build.auto-merge-cancelled',
              payload: {},
            })
          }
          return value.call(target, scope, request)
        }
      },
    })
    const h = harness(store, { openStore: () => racing })
    await abWatch({
      ...h.base,
      since: cursor,
      events: ['build.completed', 'build.auto-merge-cancelled'],
      timeout: '3',
    })
    expect(raced).toBe(true)
    expect(ids(h.out)).toEqual(['build:late-fact:2', 'build:late-fact:3'])
    expect(Object.keys(lastCursor(h.out, LOCAL_REF).streams)).toEqual(['#repo'])
  })

  test('a named terminal build is never retired', async () => {
    const store = makeStore()
    await seedRunningBuild(store, 'named')
    await complete(store, 'named')
    const h = harness(store)
    await abWatch({ ...h.base, slugs: ['named'], timeout: '3' })
    expect(Object.keys(lastCursor(h.out, LOCAL_REF).streams)).toEqual(['named'])
  })
})
