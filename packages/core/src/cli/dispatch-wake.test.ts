import { describe, expect, test } from 'bun:test'
import { DISPATCHER, humanActor, KERNEL } from '../events/envelope'
import type { EventWrite } from '../events/catalog'
import { MemoryBuildStore } from '../store/memory'
import { localWakeReadBudget } from '../testing/reduced-read-budget'
import { LOCAL_WAKE_CHECK_MS, localWakeCheckMs, sleepUntilWake } from './dispatch-wake'

const repo = 'wake/local'
const write = (type: string, payload: unknown, actor = DISPATCHER) =>
  ({ actor, type, payload }) as unknown as EventWrite

async function fixture() {
  const store = new MemoryBuildStore({ clock: () => new Date('2026-11-23T00:00:00.000Z') })
  await store.ensureRepo(repo)
  await store.createBuild({
    slug: 'b',
    repo,
    created: write('build.created', {
      ticket: { source: 'file', id: 'T-1' },
      repo,
      baseBranch: 'main',
      kind: 'work',
    }) as never,
  })
  return store
}

/** Runs one wake sleep over a manual clock; `during(step)` runs inside each
 * step's delay, as another process's write would land while sleeping. */
async function sleep(opts: {
  ms?: number
  baseline: string
  readHead: () => Promise<string>
  during?: (step: number) => Promise<unknown> | void
  stopped?: (step: number) => boolean
  jump?: (step: number) => number
}) {
  let clock = 0
  const steps: number[] = []
  let reads = 0
  const outcome = await sleepUntilWake({
    ms: opts.ms ?? 10_000,
    checkMs: 1_000,
    baseline: opts.baseline,
    readHead: () => {
      reads++
      return opts.readHead()
    },
    delay: async (ms) => {
      steps.push(ms)
      clock += ms + (opts.jump?.(steps.length) ?? 0)
      await opts.during?.(steps.length)
    },
    now: () => clock,
    stopped: () => opts.stopped?.(steps.length) ?? false,
  })
  return { outcome, steps, reads }
}

describe('sleepUntilWake over a store', () => {
  test('a wake build event ends the sleep at the next check', async () => {
    const store = await fixture()
    const result = await sleep({
      baseline: await store.getRepoWakeHead(repo),
      readHead: () => store.getRepoWakeHead(repo),
      during: (step) =>
        step === 2
          ? store.append('b', write('build.priority-set', { priority: 'urgent' }, humanActor('o')))
          : undefined,
    })
    expect(result).toEqual({ outcome: 'woke', steps: [1000, 1000], reads: 2 })
  })

  test('a repository wake event ends the sleep', async () => {
    const store = await fixture()
    const result = await sleep({
      baseline: await store.getRepoWakeHead(repo),
      readHead: () => store.getRepoWakeHead(repo),
      during: (step) =>
        step === 1
          ? store.appendRepo(repo, {
              actor: humanActor('o'),
              type: 'dispatcher.intake-set',
              payload: { enabled: false },
            })
          : undefined,
    })
    expect(result.outcome).toBe('woke')
  })

  const quiet: Record<string, (store: MemoryBuildStore) => Promise<unknown>> = {
    'quiet build events': async (store) => {
      await store.append(
        'b',
        write('observation.recorded', { id: 'o_1', kind: 'followup', summary: 'noted' }, KERNEL),
      )
      await store.append(
        'b',
        write('target.distance', {
          branch: 'main',
          sha: 'a'.repeat(40),
          head: 'b'.repeat(40),
          count: 1,
        }),
      )
    },
    'dispatcher bookkeeping': async (store) => {
      await store.appendRepo(repo, {
        actor: DISPATCHER,
        type: 'dispatcher.tick-started',
        payload: { run: 'r1' },
      })
      await store.appendRepo(repo, {
        actor: DISPATCHER,
        type: 'dispatcher.pass-cursors',
        payload: { cursors: { executions: '1' } },
      } as never)
      await store.appendRepo(repo, {
        actor: DISPATCHER,
        type: 'dispatcher.tick-failed',
        payload: { run: 'r1', error: 'boom' },
      })
    },
    'lease renewals and heartbeats': async (store) => {
      await store.claimRepoLease(repo, 'run-1', 60_000)
      await store.claimRepoLease(repo, 'run-1', 60_000)
      await store.heartbeatRepo(repo, 'run-1')
      await store.claimLease('b', 'runner-1', 60_000)
      await store.heartbeat('b', 'runner-1')
    },
  }
  for (const [name, touch] of Object.entries(quiet)) {
    test(`${name} do not wake a sleeping dispatcher`, async () => {
      const store = await fixture()
      const result = await sleep({
        baseline: await store.getRepoWakeHead(repo),
        readHead: () => store.getRepoWakeHead(repo),
        during: () => touch(store),
      })
      expect(result.outcome).toBe('elapsed')
      expect(result.steps).toEqual(Array(10).fill(1000))
      expect(result.reads).toBe(9)
    })
  }
})

describe('sleepUntilWake bounds', () => {
  const steady = () => Promise.resolve('5')

  test('a head below the baseline is a reset and wakes', async () => {
    const result = await sleep({ baseline: '5', readHead: () => Promise.resolve('0') })
    expect(result).toEqual({ outcome: 'woke', steps: [1000], reads: 1 })
  })

  test('never sleeps past the interval and skips the final read', async () => {
    expect(await sleep({ ms: 2500, baseline: '5', readHead: steady })).toEqual({
      outcome: 'elapsed',
      steps: [1000, 1000, 500],
      reads: 2,
    })
    // A clock jump past the deadline ends the sleep without another step.
    expect(
      await sleep({ baseline: '5', readHead: steady, jump: (step) => (step === 2 ? 20_000 : 0) }),
    ).toEqual({ outcome: 'elapsed', steps: [1000, 1000], reads: 1 })
  })

  test('an interval within one step is one delay and no read', async () => {
    expect(await sleep({ ms: 1, baseline: '5', readHead: steady })).toEqual({
      outcome: 'elapsed',
      steps: [1],
      reads: 0,
    })
  })

  test('stopping ends the sleep with no further delay or read', async () => {
    expect(await sleep({ baseline: '5', readHead: steady, stopped: (step) => step === 3 })).toEqual(
      { outcome: 'stopped', steps: [1000, 1000, 1000], reads: 2 },
    )
  })

  test('a failed read neither ends nor extends the sleep', async () => {
    let n = 0
    const flaky = () =>
      ++n === 1 ? Promise.reject(new Error('busy')) : Promise.resolve(n === 3 ? '6' : '5')
    expect(await sleep({ baseline: '5', readHead: flaky })).toEqual({
      outcome: 'woke',
      steps: [1000, 1000, 1000],
      reads: 3,
    })
    const failing = await sleep({ baseline: '5', readHead: () => Promise.reject(new Error('x')) })
    expect(failing.outcome).toBe('elapsed')
    expect(failing.steps.reduce((a, b) => a + b, 0)).toBe(10_000)
  })
})

describe('localWakeCheckMs', () => {
  test('remote stores never wake; local stores wake unless a test injects sleep', () => {
    expect(
      localWakeCheckMs({
        storeRef: 'https://store.example.test',
        sleepInjected: false,
        wakeCheckMs: 5,
      }),
    ).toBeUndefined()
    expect(localWakeCheckMs({ storeRef: '/tmp/store', sleepInjected: false })).toBe(
      LOCAL_WAKE_CHECK_MS,
    )
    expect(localWakeCheckMs({ storeRef: '/tmp/store', sleepInjected: true })).toBeUndefined()
    expect(
      localWakeCheckMs({ storeRef: '/tmp/store', sleepInjected: true, wakeCheckMs: 250 }),
    ).toBe(250)
  })
})

test('the wake check is one constant head read with no event rows', async () => {
  await localWakeReadBudget()
})
