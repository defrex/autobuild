/**
 * Local dispatcher wake (SPEC §7.2, RFC 0008 §7.2): a watch-mode dispatcher
 * on a local store sleeps between ticks in short steps and rereads the
 * repository wake head after each one, so a build that wakes starts its next
 * tick within about a second instead of after the full interval.
 *
 * Pure: no timers or clock of its own. The watch loop supplies the
 * interruptible delay, the clock and the one constant head read.
 */
import { isRemoteStoreRef } from './store-ref'

/** How often a sleeping local dispatcher rereads the repository wake head. */
export const LOCAL_WAKE_CHECK_MS = 1000

export type WakeSleepOutcome = 'woke' | 'elapsed' | 'stopped'

export interface WakeSleepInput {
  /** The full sleep: the configured tick interval. Never exceeded. */
  ms: number
  /** Step between head reads (`LOCAL_WAKE_CHECK_MS` in production). */
  checkMs: number
  /** The head read just before the tick that preceded this sleep. */
  baseline: string
  /** One constant read: `() => store.getRepoWakeHead(repo)`. */
  readHead: () => Promise<string>
  /** Interruptible delay; returns early on abort (the loop's own sleep). */
  delay: (ms: number) => Promise<void>
  /** Wall clock in ms, for the never-exceed bound. */
  now: () => number
  /** True once the loop should stop (signal aborted, watch stopped, superseded). */
  stopped: () => boolean
}

/**
 * Sleep up to `ms`, rereading the wake head every `checkMs`. Returns `'woke'`
 * as soon as the head differs from `baseline` (a head below it is a reset and
 * counts as a change), `'stopped'` when the loop stops, else `'elapsed'`.
 * The final step reads nothing because the tick runs next anyway, and a
 * failed read neither shortens nor lengthens the sleep: the next tick reports
 * store failures.
 */
export async function sleepUntilWake(input: WakeSleepInput): Promise<WakeSleepOutcome> {
  const { ms, checkMs, baseline, readHead, delay, now, stopped } = input
  const deadline = now() + ms
  let slept = 0
  // Counting steps as well as the clock bounds the loop when the delay
  // returns instantly or the clock stands still.
  const remaining = () => Math.min(ms - slept, deadline - now())
  for (;;) {
    const left = remaining()
    if (left <= 0) return 'elapsed'
    const step = Math.min(checkMs, left)
    await delay(step)
    slept += step
    if (stopped()) return 'stopped'
    if (remaining() <= 0) return 'elapsed'
    let head: string
    try {
      head = await readHead()
    } catch {
      continue
    }
    if (head !== baseline) return 'woke'
  }
}

/**
 * The wake check step for this loop, or `undefined` when wake is off: always
 * off for a remote store (a per-second read from every local dispatcher is the
 * recurring read the store rules forbid), and off when a test injects `sleep`
 * without opting in, so those tests keep one sleep call per gap.
 */
export function localWakeCheckMs(input: {
  storeRef: string
  sleepInjected: boolean
  wakeCheckMs?: number
}): number | undefined {
  if (isRemoteStoreRef(input.storeRef)) return undefined
  if (input.wakeCheckMs !== undefined) return input.wakeCheckMs
  if (input.sleepInjected) return undefined
  return LOCAL_WAKE_CHECK_MS
}
