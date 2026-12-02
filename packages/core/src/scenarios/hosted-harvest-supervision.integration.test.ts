// AUT-1017: a hosted harvest guest outlives the cron invocation that launched
// it. Later invocations must leave its open session alone while the provider
// reports the execution running, and judge runner loss exactly once after
// settlement proves the execution gone.

import { expect, test } from 'bun:test'
import { readFile, writeFile } from 'node:fs/promises'
import { join } from 'node:path'
import { abDispatch, type TimerScheduler } from '../cli/dispatch'
import { readDispatcherLiveness } from '../cli/dispatcher-liveness'
import { resolveHarvestCliEnv } from '../cli/env'
import { runCli } from '../cli/main'
import { DISPATCHER, agentActor } from '../events/envelope'
import type { RepositoryEvent } from '../events/repository'
import { randomUuids } from '../ids'
import { reduceHarvest } from '../kernel/harvest'
import type { WorkspaceHandle } from '../ports/types'
import { defaultTurnResult, ScriptedAgentRunner } from '../ports/runner/fake'
import type { ExecutionObservation } from '../ports/workspace/build-execution'
import { spawnExec } from '../ports/workspace/git-worktree'
import type {
  BuildExecutionHandle,
  HarvestExecution,
  HarvestExecutionStart,
} from '../ports/workspace/harvest-execution'
import { HarvestRunner } from '../processes/harvest-runner'
import { createInvocationBudget } from '../processes/invocation-budget'
import type { BuildStore } from '../store/types'
import { CONFIG_TOML, makeHarness } from './harness'

const LOSS = 'harvest agent interrupted by runner loss'

function deferred<T = void>(): { promise: Promise<T>; resolve: (value: T) => void } {
  let resolve!: (value: T) => void
  const promise = new Promise<T>((done) => {
    resolve = done
  })
  return { promise, resolve }
}

const until = async (check: () => Promise<boolean>, what: string): Promise<void> => {
  for (let i = 0; i < 1_000; i += 1) {
    if (await check()) return
    await new Promise((resolve) => setTimeout(resolve, 5))
  }
  throw new Error(`timed out waiting for ${what}`)
}

/** A hosted-style fixture: the harness wiring plus a provider
 * `harvestExecution` whose first start runs a real in-process HarvestRunner
 * guest that keeps working after its launching invocation detaches. With
 * `lateStart`, `start` instead waits on that promise (rejecting with it) and
 * returns a guest-less handle. The dispatcher's store is wrapped to record
 * its lease calls and repository appends, and to gate the hosted pre-launch
 * pressure read on `prelaunchGate`. */
async function hostedFixture(
  guestOpts: { heartbeatMs: number; leaseTtlMs: number } = {
    heartbeatMs: 3_600_000,
    leaseTtlMs: 3_600_000,
  },
  fixtureOpts: { lateStart?: Promise<void>; prelaunchGate?: Promise<void> } = {},
) {
  const h = await makeHarness({
    handlers: {},
    tickets: [],
    configToml: CONFIG_TOML.replace('stallRounds = 3', 'stallRounds = 3\nharvestThreshold = 1'),
  })
  const synthesizeGate = deferred()
  const harvestAgents = new ScriptedAgentRunner({
    script: async (ctx) => {
      const harvestEnv = resolveHarvestCliEnv(ctx.opts.env)
      const run = async (argv: string[]): Promise<void> => {
        const err: string[] = []
        const code = await runCli(argv, {
          store: h.store,
          harvestEnv,
          workspacePath: h.origin,
          ids: h.ids,
          stdout: () => {},
          stderr: (line) => err.push(line),
        })
        if (code !== 0) {
          const message = `ab ${argv.join(' ')} exited ${code}: ${err.join('\n')}`
          h.cliErrors.push(message)
          throw new Error(message)
        }
      }
      await run(['harvest', 'context'])
      if (ctx.opts.skill === 'ab-harvest') {
        // The session stays open across dispatcher invocations until released.
        await synthesizeGate.promise
        const observations = JSON.parse(
          await readFile(join(h.origin, '.ab', 'observations.json'), 'utf8'),
        ) as Array<{ occurrence: { build: string; seq: number } }>
        const file = join(h.origin, '.ab', `proposals-${harvestEnv.run}.json`)
        await writeFile(
          file,
          JSON.stringify({
            proposals: [
              {
                action: 'create',
                title: 'Harvest the hosted defect',
                whatWhy: 'The observation exposes one actionable defect.',
                acceptanceCriteria: ['The defect no longer occurs.'],
                outOfScope: ['Unrelated cleanup.'],
                observations: observations.map((item) => item.occurrence),
              },
            ],
          }),
        )
        await run(['harvest', 'submit', file])
      } else {
        const notes = join(h.origin, '.ab', 'review.md')
        await writeFile(notes, 'approved\n')
        await run(['harvest', 'verdict', 'approve', '--notes', notes])
      }
      return defaultTurnResult('harvest CLI terminal deposited')
    },
  })

  let observation: ExecutionObservation = { state: 'running' }
  const observed: string[] = []
  const starts: HarvestExecutionStart[] = []
  const reaps: WorkspaceHandle[] = []
  let guest: Promise<unknown> | undefined
  let onObserve: (() => Promise<void>) | undefined
  const execution: HarvestExecution = {
    start: async (input) => {
      starts.push(input)
      const completion = deferred<{ exitCode: number }>()
      if (fixtureOpts.lateStart !== undefined) {
        await fixtureOpts.lateStart
      } else if (starts.length === 1) {
        guest = new HarvestRunner({
          store: h.store,
          tickets: h.tickets,
          config: h.config,
          runtimes: { scripted: { runner: harvestAgents, servesModels: [] } },
          repo: input.repo,
          workspacePath: h.origin,
          ids: h.ids,
          uuids: randomUuids(),
          clock: h.clock,
          instance: input.instance,
          ...(input.leaseHolder !== undefined ? { leaseHolder: input.leaseHolder } : {}),
          ...(input.preparedRun !== undefined ? { preparedRun: input.preparedRun } : {}),
          sessionEnv: { AB_STORE: 'memory' },
          opts: { ...guestOpts, onDiagnostic: () => {} },
        })
          .run()
          .finally(() => completion.resolve({ exitCode: 0 }))
      } else {
        // A recovery launch whose guest exits at once without work.
        completion.resolve({ exitCode: 0 })
      }
      const environmentId = `harvest-env-${starts.length}`
      const handle: BuildExecutionHandle = {
        supervision: 'environment',
        identity: {
          provider: h.workspaces.name,
          workspaceRef: environmentId,
          environmentId,
          commandId: `cmd-${starts.length}`,
        },
        completion: completion.promise,
        stop: async () => ({ outcome: 'confirmed' as const }),
        // Teardown hands the wait back while the guest keeps running.
        detach: async () => completion.resolve({ exitCode: 0 }),
      }
      return handle
    },
    observe: async (identity) => {
      observed.push(identity.commandId ?? '')
      const hook = onObserve
      onObserve = undefined
      await hook?.()
      return observation
    },
  }
  const workspaces = new Proxy(h.wiring.workspaces, {
    get(target, key, receiver) {
      if (key === 'harvestExecution') return execution
      if (key === 'recovery')
        return {
          fence: async () => ({ outcome: 'confirmed' as const }),
          reap: async (handle: WorkspaceHandle) => {
            reaps.push(handle)
            return {
              outcome: 'confirmed' as const,
              snapshots: { outcome: 'confirmed' as const, deleted: 1 },
            }
          },
        }
      return Reflect.get(target, key, receiver)
    },
  })

  /** Every lease call and repository append the dispatcher issues, in order. */
  const calls: Array<{ method: string; detail: string }> = []
  let prelaunchReached = false
  const store = new Proxy(h.wiring.store, {
    get(target, key, receiver) {
      const value = Reflect.get(target, key, receiver)
      if (typeof value !== 'function') return value
      return (...args: unknown[]) => {
        const method = String(key)
        if (/RepoLease$/.test(method)) calls.push({ method, detail: String(args[1]) })
        if (method === 'appendRepo')
          calls.push({ method, detail: (args[1] as { type: string }).type })
        // The hosted pre-launch threshold read, before `prepareHarvest`.
        if (
          method === 'ensureRepo' &&
          fixtureOpts.prelaunchGate !== undefined &&
          !prelaunchReached &&
          new Error().stack?.includes('evaluateHarvestPressureFromStore')
        ) {
          prelaunchReached = true
          return fixtureOpts.prelaunchGate.then(() => value.apply(target, args))
        }
        return value.apply(target, args)
      }
    },
  }) as BuildStore

  const repoEvents = (): Promise<RepositoryEvent[]> => h.store.getRepoEvents(h.remote)
  const count = async (type: RepositoryEvent['type']) =>
    (await repoEvents()).filter((event) => event.type === type).length
  const losses = async () =>
    (await repoEvents()).filter(
      (event) => event.type === 'harvest.failed' && event.payload.error === LOSS,
    )
  const synthesizeOpen = async () => {
    const run = reduceHarvest(await repoEvents()).latest
    const session = run?.sessions.at(-1)
    return session?.step === 'synthesize' && session.status === 'open'
  }

  /** One hosted cron invocation: `--once` bounded by a deadline whose expiry
   * the test fires. With `expireWhen`, the timer fires once that holds.
   * `bounded` runs it under an invocation budget (hosted cron); with
   * `everyDeadline`, every budget deadline (work, cleanup, final) fires,
   * repeatedly, until the invocation settles. */
  const invoke = async (
    expireWhen?: () => Promise<boolean>,
    mode: { bounded?: boolean; everyDeadline?: boolean } = {},
  ): Promise<string[]> => {
    const armed = new Map<number, () => void>()
    let next = 0
    const timers: TimerScheduler = {
      setTimeout(handler) {
        next += 1
        armed.set(next, handler)
        return next
      },
      clearTimeout(handle) {
        armed.delete(handle as number)
      },
    }
    const stderr: string[] = []
    const deadlineAt = h.clock().getTime() + 30 * 24 * 3_600_000
    const invocation = abDispatch({
      targetRepo: h.origin,
      env: {},
      exec: spawnExec,
      stdout: () => {},
      stderr: (line) => stderr.push(line),
      once: true,
      ...(mode.bounded || mode.everyDeadline
        ? {
            invocationBudget: createInvocationBudget({
              workDeadlineAt: deadlineAt,
              hardDeadlineAt: deadlineAt + 60_000,
              now: () => h.clock().getTime(),
              timers,
            }),
          }
        : { deadlineAt }),
      timers,
      wire: () => ({ ...h.wiring, workspaces, store }),
    })
    const fire = () => {
      for (const [handle, handler] of [...armed]) {
        armed.delete(handle)
        handler()
      }
    }
    if (expireWhen !== undefined) {
      await until(async () => armed.size > 0 && (await expireWhen()), 'the deadline to arm')
      fire()
    }
    if (mode.everyDeadline) {
      let settled = false
      void invocation.finally(() => {
        settled = true
      })
      await until(async () => {
        fire()
        return settled
      }, 'the invocation to settle')
    }
    await invocation
    return stderr
  }

  const seed = async (): Promise<void> => {
    const slug = 'hosted-source'
    const ticket = { source: 'fake', id: `source-${slug}`, title: slug }
    await h.store.createBuild({ slug, repo: h.remote, ticket })
    await h.store.append(slug, {
      actor: DISPATCHER,
      type: 'build.created',
      payload: { ticket, repo: h.remote, baseBranch: 'main' },
    })
    await h.store.append(slug, {
      actor: agentActor('implement', `source-session-${slug}`),
      type: 'observation.recorded',
      payload: { id: `obs-${slug}`, kind: 'latent-bug', summary: 'hosted harvest defect' },
    })
    await h.store.append(slug, {
      actor: DISPATCHER,
      type: 'build.completed',
      payload: { outcome: 'merged' },
    })
  }

  return {
    h,
    calls,
    prelaunchReached: async () => prelaunchReached,
    starts,
    reaps,
    observed,
    synthesizeGate,
    observe: (next: ExecutionObservation) => {
      observation = next
    },
    guest: () => guest,
    /** Run once inside the next provider observation: during that
     * invocation's settlement, while it holds the repository lease. */
    duringObserve: (hook: () => Promise<void>) => {
      onObserve = hook
    },
    repoEvents,
    count,
    losses,
    synthesizeOpen,
    invoke,
    seed,
  }
}

async function assertUntouched(fx: Awaited<ReturnType<typeof hostedFixture>>): Promise<void> {
  expect(fx.starts).toHaveLength(1)
  expect(await fx.count('harvest.failed')).toBe(0)
  expect(await fx.count('harvest.recovery-requested')).toBe(0)
  expect(await fx.count('harvest.execution.released')).toBe(0)
  expect(await fx.synthesizeOpen()).toBe(true)
}

test('a guest spanning launching teardown and several successor invocations completes with no loss', async () => {
  // A 1 ms interval makes every guest boundary re-check its authority. Before
  // AUT-1152 its heartbeat saw the successor's holder and the guest exited
  // `held` with its synthesize bracket open.
  const fx = await hostedFixture({ heartbeatMs: 1, leaseTtlMs: 3_600_000 })
  try {
    await fx.seed()
    await fx.invoke(fx.synthesizeOpen)
    expect(fx.starts).toHaveLength(1)
    const launching = fx.starts[0]!.leaseHolder
    expect(launching).toBeDefined()
    // `--once` teardown released the launching holder.
    expect((await fx.h.store.getRepo(fx.h.remote))?.lease?.holder).not.toBe(launching)

    expect(await fx.count('harvest.execution.started')).toBe(1)
    for (let i = 0; i < 2; i += 1) {
      await fx.invoke()
      await assertUntouched(fx)
    }
    expect(fx.observed).toEqual(['cmd-1', 'cmd-1'])

    let result: unknown
    let successor: string | undefined
    fx.duringObserve(async () => {
      successor = (await fx.h.store.getRepo(fx.h.remote))?.lease?.holder
      fx.synthesizeGate.resolve()
      result = await fx.guest()
    })
    await fx.invoke()
    expect(successor).toBeDefined()
    expect(successor).not.toBe(launching)
    expect(result).toMatchObject({ outcome: 'completed' })
    expect(await fx.count('harvest.completed')).toBe(1)
    expect(await fx.count('harvest.failed')).toBe(0)
    const run = reduceHarvest(await fx.repoEvents()).latest
    expect(run?.status).toBe('completed')
    expect(run?.sessions.every((session) => session.status === 'ended')).toBe(true)

    fx.observe({ state: 'ended', exitCode: 0 })
    await fx.invoke()
    expect(await fx.count('harvest.execution.released')).toBe(1)
    expect(await fx.losses()).toHaveLength(0)
    expect(fx.starts).toHaveLength(1)
    expect(fx.h.cliErrors).toEqual([])
  } finally {
    fx.synthesizeGate.resolve()
    await fx.guest()?.catch(() => {})
    await fx.h.cleanup()
  }
}, 60_000)

test('a killed hosted execution records exactly one runner loss and recovers', async () => {
  // Every guest boundary re-reads its authority (1 ms interval).
  const fx = await hostedFixture({ heartbeatMs: 1, leaseTtlMs: 3_600_000 })
  try {
    await fx.seed()
    await fx.invoke(fx.synthesizeOpen)
    await fx.invoke()
    await assertUntouched(fx)

    // The sandbox is gone while the guest's bracket is still open.
    fx.observe({ state: 'lost' })
    await fx.invoke()
    const events = await fx.repoEvents()
    const released = events.filter((event) => event.type === 'harvest.execution.released')
    expect(released.map((event) => event.payload.execution)).toContain(fx.starts[0]!.instance)
    const losses = await fx.losses()
    expect(losses).toHaveLength(1)
    const firstRelease = released.find(
      (event) => event.payload.execution === fx.starts[0]!.instance,
    )!
    expect(losses[0]!.seq).toBeGreaterThan(firstRelease.seq)
    expect(events.filter((event) => event.type === 'harvest.recovery-requested')).toHaveLength(1)
    expect(fx.starts).toHaveLength(2)

    await fx.invoke()
    expect(await fx.losses()).toHaveLength(1)

    // The original guest is still in its turn. Its next boundary finds its
    // execution released and replaced: it stops `held`, closing its bracket
    // with evidence, and runner loss stays judged exactly once.
    fx.synthesizeGate.resolve()
    expect(await fx.guest()).toEqual({ outcome: 'held' })
    const original = fx.starts[0]!.instance
    const run = reduceHarvest(await fx.repoEvents()).runs.find(
      (candidate) => candidate.run === fx.starts[0]!.preparedRun?.run,
    )
    expect(run?.sessions.every((session) => session.status !== 'open')).toBe(true)
    const ended = (await fx.repoEvents()).filter((event) => event.type === 'harvest.session.ended')
    const fenced = await Promise.all(
      ended.map(async (event) =>
        event.type === 'harvest.session.ended'
          ? (
              await fx.h.store.getRepoArtifact(
                fx.h.remote,
                event.payload.transcript.kind,
                event.payload.transcript.rev,
              )
            )?.meta.metadata.fenced
          : undefined,
      ),
    )
    expect(fenced.filter((reason) => reason !== undefined)).toEqual(['replaced'])
    const authorized = (await fx.repoEvents()).filter(
      (event) => event.type === 'harvest.execution.authorized',
    )
    expect(authorized.at(-1)?.payload).not.toMatchObject({ execution: original })
    expect(await fx.losses()).toHaveLength(1)
  } finally {
    fx.synthesizeGate.resolve()
    await fx.guest()?.catch(() => {})
    await fx.h.cleanup()
  }
}, 60_000)

/** No harvest instance ever held or claimed the lease, the dispatcher wrote
 * nothing to the repository after its lease release, and no lost dispatcher
 * is projected once every lease would have expired (#1385). */
async function assertLeaseNeverHarvest(
  fx: Awaited<ReturnType<typeof hostedFixture>>,
): Promise<void> {
  const claims = fx.calls.filter((call) => call.method === 'claimRepoLease')
  expect(claims.filter((call) => call.detail.includes('-harvest-'))).toEqual([])
  const release = fx.calls.findIndex((call) => call.method === 'releaseRepoLease')
  expect(release).toBeGreaterThanOrEqual(0)
  const after = fx.calls
    .slice(release + 1)
    .filter((call) => call.method === 'appendRepo' && call.detail !== 'dispatcher.run-stopped')
  expect(after).toEqual([])
  expect((await fx.h.store.getRepo(fx.h.remote))?.lease?.holder ?? '').not.toContain('-harvest-')
  const later = new Date(fx.h.clock().getTime() + 365 * 24 * 3_600_000)
  const { dispatcher } = await readDispatcherLiveness(fx.h.store, fx.h.remote, later)
  expect(dispatcher.state).not.toBe('lost')
  expect(dispatcher.expiredHolder).toBeNull()
}

const settle = (ms: number) => new Promise((resolve) => setTimeout(resolve, ms))

test.each([true, false])(
  'hosted pre-launch overlapping teardown (bounded: %p) never claims the lease as a harvest instance',
  async (bounded) => {
    const gate = deferred()
    const fx = await hostedFixture(undefined, { prelaunchGate: gate.promise })
    try {
      await fx.seed()
      // The work deadline fires while pre-launch is gated; the cleanup deadline
      // does not, so bounded teardown waits on its join.
      const invocation = fx.invoke(fx.prelaunchReached, { bounded })
      // Teardown must join the gated pre-launch; open the gate once it either
      // finished without joining or had ample time to.
      await Promise.race([invocation, settle(200)])
      gate.resolve()
      await invocation
      // Give an unjoined continuation time to act.
      await settle(100)

      expect(fx.starts).toEqual([])
      await assertLeaseNeverHarvest(fx)
    } finally {
      gate.resolve()
      await fx.h.cleanup()
    }
  },
  60_000,
)

test.each(['resolves', 'rejects'] as const)(
  'a provider start pending across every teardown deadline %s without a write after lease release',
  async (outcome) => {
    const late = deferred()
    const lateStart = late.promise.then(() => {
      if (outcome === 'rejects') throw new Error('provider start failed late')
    })
    lateStart.catch(() => {})
    const fx = await hostedFixture(undefined, { lateStart })
    try {
      await fx.seed()
      await fx.invoke(async () => fx.starts.length === 1, { everyDeadline: true })
      const seq = (await fx.repoEvents()).at(-1)!.seq
      expect(await fx.count('harvest.execution.authorized')).toBe(1)

      late.resolve()
      if (outcome === 'resolves') {
        // The late guest is torn down provider-side.
        await until(
          async () => fx.reaps.length === 1 || (await fx.count('harvest.execution.started')) > 0,
          'the late guest to be reaped or recorded',
        )
        expect(fx.reaps).toHaveLength(1)
      }
      await settle(100)

      const lateWrites = (await fx.repoEvents()).filter(
        (event) =>
          event.seq > seq &&
          (event.type === 'harvest.execution.started' ||
            event.type === 'harvest.execution.released' ||
            event.type === 'dispatcher.harvest-runner-failed'),
      )
      expect(lateWrites).toEqual([])
      await assertLeaseNeverHarvest(fx)
    } finally {
      late.resolve()
      await fx.h.cleanup()
    }
  },
  60_000,
)
