/**
 * Bounded-invocation budget (hosted cron dispatcher).
 *
 * One configured budget becomes three wall-time deadlines, each with its own
 * `AbortSignal`:
 *
 * - `work`: stop starting work and cancel in-flight work I/O. It falls a
 *   teardown reserve before the budget ends.
 * - `cleanup`: secondary teardown (provisioning abandonment, hooks,
 *   executions, harvest) must finish by then.
 * - `final`: the repository lease release, `dispatcher.run-stopped` and the
 *   store close must finish by the budget end.
 *
 * The current phase's signal travels in an `AsyncLocalStorage`, so a promise
 * chain started during work keeps the work signal even after teardown begins:
 * abandoned work cannot write after the work deadline. `budgetedFetch` applies
 * the ambient signal to every request made through it.
 *
 * Server-side only: this module imports `node:async_hooks`.
 */
import { AsyncLocalStorage } from 'node:async_hooks'

/** Timer seam for invocation deadlines: production uses `DEFAULT_TIMERS`;
 * tests inject a fake whose pending handles are inspectable and fireable, so
 * race outcomes are deterministic with no real-time sleeps. Handles are opaque
 * (`unknown`) so the interface stays runtime-agnostic. */
export interface TimerScheduler {
  setTimeout(handler: () => void, ms: number): unknown
  clearTimeout(handle: unknown): void
}

/** Production scheduler: real global timers, `unref()`'d so a pending expiry
 * never holds the process open. */
export const DEFAULT_TIMERS: TimerScheduler = {
  setTimeout(handler, ms) {
    const timer = setTimeout(handler, ms)
    ;(timer as { unref?: () => void }).unref?.()
    return timer
  },
  clearTimeout(handle) {
    clearTimeout(handle as ReturnType<typeof setTimeout>)
  },
}

export type InvocationPhase = 'work' | 'cleanup' | 'final'

/** The abort reason of each budget signal, naming the deadline that passed. */
export class InvocationDeadlineError extends Error {
  constructor(readonly phase: InvocationPhase) {
    super(`invocation ${phase} deadline reached`)
    this.name = 'InvocationDeadlineError'
  }
}

/** Thrown when a bounded invocation's work deadline passes before the run
 * started: nothing durable was claimed, so the caller reports it skipped. */
export class InvocationBudgetExhaustedError extends Error {
  constructor(
    message = 'invocation budget exhausted before the dispatcher run started',
    options?: ErrorOptions,
  ) {
    super(message, options)
    this.name = 'InvocationBudgetExhaustedError'
  }
}

/** Time reserved at the end of a budget for teardown: `min(30 s, budget/4)`. */
export function teardownReserveMs(budgetMs: number): number {
  return Math.min(30_000, Math.floor(budgetMs / 4))
}

export interface InvocationBudget {
  /** Epoch ms: stop starting work; in-flight work I/O is cancelled. */
  readonly workDeadlineAt: number
  /** Epoch ms: secondary teardown steps must have finished. */
  readonly cleanupDeadlineAt: number
  /** Epoch ms: the budget end; lease release and `run-stopped` finish by it. */
  readonly hardDeadlineAt: number
  readonly work: AbortSignal
  readonly cleanup: AbortSignal
  readonly final: AbortSignal
  /** Clear every pending deadline timer. */
  dispose(): void
}

export function createInvocationBudget(opts: {
  workDeadlineAt: number
  hardDeadlineAt: number
  now: () => number
  timers?: TimerScheduler
}): InvocationBudget {
  const { workDeadlineAt, hardDeadlineAt } = opts
  if (!(hardDeadlineAt > workDeadlineAt)) {
    throw new Error('invocation budget: the hard deadline must fall after the work deadline')
  }
  const cleanupDeadlineAt =
    hardDeadlineAt - Math.min(10_000, Math.floor((hardDeadlineAt - workDeadlineAt) / 3))
  const timers = opts.timers ?? DEFAULT_TIMERS
  const handles: unknown[] = []
  const arm = (phase: InvocationPhase, deadline: number): AbortSignal => {
    const controller = new AbortController()
    handles.push(
      timers.setTimeout(
        () => controller.abort(new InvocationDeadlineError(phase)),
        Math.max(0, deadline - opts.now()),
      ),
    )
    return controller.signal
  }
  const work = arm('work', workDeadlineAt)
  const cleanup = arm('cleanup', cleanupDeadlineAt)
  const final = arm('final', hardDeadlineAt)
  return {
    workDeadlineAt,
    cleanupDeadlineAt,
    hardDeadlineAt,
    work,
    cleanup,
    final,
    dispose() {
      for (const handle of handles.splice(0)) timers.clearTimeout(handle)
    },
  }
}

const ambient = new AsyncLocalStorage<AbortSignal>()

/** Run `work` with `signal` as the ambient phase signal. Every continuation
 * started inside keeps it, whatever phase the caller later enters. */
export function withInvocationSignal<T>(signal: AbortSignal, work: () => T): T {
  return ambient.run(signal, work)
}

/** The current phase's cancellation signal, or `undefined` outside a bounded
 * invocation. */
export function invocationSignal(): AbortSignal | undefined {
  return ambient.getStore()
}

/** A fetch that cancels each request at the ambient phase deadline, together
 * with any caller `init.signal`. Without an ambient signal it is `base`. */
export function budgetedFetch(base: typeof fetch = globalThis.fetch): typeof fetch {
  const wrapped = (input: Parameters<typeof fetch>[0], init?: Parameters<typeof fetch>[1]) => {
    const signal = ambient.getStore()
    if (signal === undefined) return base(input, init)
    return base(input, {
      ...init,
      signal: init?.signal ? AbortSignal.any([init.signal, signal]) : signal,
    })
  }
  return wrapped as typeof fetch
}

/** Await `work` unless `signal` aborts first. A rejection before the abort
 * rethrows; a late rejection after the abort is swallowed. */
export function untilAborted<T>(
  work: Promise<T>,
  signal: AbortSignal,
): Promise<{ settled: true; value: T } | { settled: false }> {
  work.catch(() => {})
  if (signal.aborted) return Promise.resolve({ settled: false })
  return new Promise((resolve, reject) => {
    const onAbort = (): void => resolve({ settled: false })
    signal.addEventListener('abort', onAbort, { once: true })
    work.then(
      (value) => {
        signal.removeEventListener('abort', onAbort)
        resolve({ settled: true, value })
      },
      (error: unknown) => {
        signal.removeEventListener('abort', onAbort)
        reject(error)
      },
    )
  })
}

export {
  LaunchCutByDeadline,
  isLaunchCutByDeadline,
  type CutLaunch,
} from './launch-cut'
