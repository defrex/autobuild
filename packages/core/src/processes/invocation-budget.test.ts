import { describe, expect, test } from 'bun:test'
import {
  budgetedFetch,
  createInvocationBudget,
  type InvocationDeadlineError,
  invocationSignal,
  teardownReserveMs,
  untilAborted,
  withInvocationSignal,
  type TimerScheduler,
} from './invocation-budget'

/** Manual scheduler: nothing fires until the test fires it. */
function manualTimers() {
  const pending = new Map<number, { handler: () => void; ms: number }>()
  let next = 0
  const timers: TimerScheduler = {
    setTimeout(handler, ms) {
      next += 1
      pending.set(next, { handler, ms })
      return next
    },
    clearTimeout(handle) {
      pending.delete(handle as number)
    },
  }
  const fire = (ms: number) => {
    for (const [handle, timer] of [...pending])
      if (timer.ms === ms) {
        pending.delete(handle)
        timer.handler()
      }
  }
  return { timers, pending, fire }
}

describe('invocation budget', () => {
  test('derives the teardown reserve and the cleanup deadline', () => {
    expect(teardownReserveMs(240_000)).toBe(30_000)
    expect(teardownReserveMs(10_000)).toBe(2_500)
    const { timers } = manualTimers()
    const budget = createInvocationBudget({
      workDeadlineAt: 210_000,
      hardDeadlineAt: 240_000,
      now: () => 0,
      timers,
    })
    expect(budget.cleanupDeadlineAt).toBe(230_000)
    const short = createInvocationBudget({
      workDeadlineAt: 7_500,
      hardDeadlineAt: 10_000,
      now: () => 0,
      timers,
    })
    expect(short.cleanupDeadlineAt).toBe(10_000 - 833)
    expect(() =>
      createInvocationBudget({ workDeadlineAt: 5, hardDeadlineAt: 5, now: () => 0, timers }),
    ).toThrow(/hard deadline/)
  })

  test('each deadline aborts only its own signal, naming the phase, and dispose clears them', () => {
    const { timers, pending, fire } = manualTimers()
    const budget = createInvocationBudget({
      workDeadlineAt: 1_210,
      hardDeadlineAt: 1_240,
      now: () => 1_000,
      timers,
    })
    expect(pending.size).toBe(3)
    fire(210)
    expect(budget.work.aborted).toBe(true)
    expect(budget.cleanup.aborted).toBe(false)
    expect((budget.work.reason as InvocationDeadlineError).phase).toBe('work')
    fire(230)
    expect(budget.cleanup.aborted).toBe(true)
    expect(budget.final.aborted).toBe(false)
    expect((budget.cleanup.reason as InvocationDeadlineError).phase).toBe('cleanup')
    budget.dispose()
    expect(pending.size).toBe(0)
  })

  test('budgetedFetch passes through without an ambient signal and combines it with the caller signal', async () => {
    const seen: (RequestInit | undefined)[] = []
    const base = (async (_input: unknown, init?: RequestInit) => {
      seen.push(init)
      return new Response('ok')
    }) as unknown as typeof fetch
    const fetchFn = budgetedFetch(base)
    const init = { method: 'POST', body: 'x' }
    await fetchFn('https://example.test', init)
    expect(seen[0]).toBe(init)

    const phase = new AbortController()
    const caller = new AbortController()
    await withInvocationSignal(phase.signal, () =>
      fetchFn('https://example.test', { method: 'POST', signal: caller.signal }),
    )
    expect(seen[1]?.method).toBe('POST')
    caller.abort()
    expect(seen[1]?.signal?.aborted).toBe(true)
    await withInvocationSignal(phase.signal, () => fetchFn('https://example.test'))
    phase.abort()
    expect(seen[2]?.signal?.aborted).toBe(true)
  })

  test('work started under one phase keeps that signal after teardown enters another', async () => {
    const work = new AbortController()
    const cleanup = new AbortController()
    let release!: () => void
    const gate = new Promise<void>((resolve) => {
      release = resolve
    })
    const abandoned = withInvocationSignal(work.signal, async () => {
      await gate
      return invocationSignal()
    })
    const teardown = withInvocationSignal(cleanup.signal, () => invocationSignal())
    release()
    expect(await abandoned).toBe(work.signal)
    expect(teardown).toBe(cleanup.signal)
    expect(invocationSignal()).toBeUndefined()
  })

  test('untilAborted returns the value, abandons on abort, and swallows a late rejection', async () => {
    const live = new AbortController()
    expect(await untilAborted(Promise.resolve(7), live.signal)).toEqual({ settled: true, value: 7 })
    await expect(untilAborted(Promise.reject(new Error('early')), live.signal)).rejects.toThrow(
      'early',
    )

    const aborted = new AbortController()
    aborted.abort()
    expect(await untilAborted(new Promise(() => {}), aborted.signal)).toEqual({ settled: false })

    let reject!: (error: Error) => void
    const late = new Promise<number>((_, rejectLate) => {
      reject = rejectLate
    })
    const raced = untilAborted(late, live.signal)
    live.abort()
    expect(await raced).toEqual({ settled: false })
    // Rejects after the abort: no unhandled rejection reaches the runner.
    reject(new Error('late'))
    await Promise.resolve()
  })
})
