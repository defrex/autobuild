/**
 * Webhook-to-dispatcher trigger (SPEC §8.10): starts a single-repository
 * hosted dispatcher pass (`GET /api/dispatch?repository=…`) after a verified
 * webhook delivery appends at least one wake signal, using the same enablement,
 * selection, and origin rules as placement publication.
 */
import type { HostedStoreEnv } from './config'
import {
  dispatcherEnabled,
  dispatcherOrigin,
  dispatcherSelection,
  parseDispatcherRepositories,
} from './dispatcher-selection'

/** Minimum durable spacing between webhook-triggered passes per project. */
export const DISPATCH_TRIGGER_INTERVAL_MS = 10_000

const DEFAULT_TRIGGER_TIMEOUT_MS = 30_000

export interface DispatchTrigger {
  /** Whether this deployment hosts dispatch for `repo`. */
  serves(repo: string): boolean
  /** Start one single-repository pass for `repo` (awaits only the fast HTTP
   * acceptance, never the pass itself). */
  start(repo: string): Promise<void>
}

export interface DispatchTriggerTimers {
  setTimeout(handler: () => void, ms: number): unknown
  clearTimeout(handle: unknown): void
}

const DEFAULT_TIMERS: DispatchTriggerTimers = {
  setTimeout(handler, ms) {
    const timer = setTimeout(handler, ms)
    ;(timer as { unref?: () => void }).unref?.()
    return timer
  },
  clearTimeout(handle) {
    clearTimeout(handle as ReturnType<typeof setTimeout>)
  },
}

export function dispatchTriggerFromEnv(
  env: HostedStoreEnv,
  deps?: {
    fetch?: typeof fetch
    timeoutMs?: number
    timers?: DispatchTriggerTimers
    report?: (error: unknown) => void
  },
): DispatchTrigger | undefined {
  if (!dispatcherEnabled(env)) return undefined
  const cronSecret = env.CRON_SECRET!.trim()
  const fetchImpl = deps?.fetch ?? fetch
  const timeoutMs = deps?.timeoutMs ?? DEFAULT_TRIGGER_TIMEOUT_MS
  const timers = deps?.timers ?? DEFAULT_TIMERS

  type Resolved = { selection: ReturnType<typeof dispatcherSelection>; origin: string }
  let resolved: Resolved | null | undefined
  let reported = false

  const resolve = (): Resolved | null => {
    if (resolved !== undefined) return resolved
    try {
      const selection = dispatcherSelection(
        parseDispatcherRepositories(env.AB_DISPATCHER_REPOSITORIES),
      )
      const origin = dispatcherOrigin(env)
      resolved = { selection, origin }
    } catch (error) {
      resolved = null
      if (!reported) {
        reported = true
        try {
          deps?.report?.(error)
        } catch {
          // Diagnostics must never alter webhook handling.
        }
      }
    }
    return resolved
  }

  return {
    serves(repo: string): boolean {
      return resolve()?.selection.includes(repo) ?? false
    },
    async start(repo: string): Promise<void> {
      const config = resolve()
      if (config === null) {
        throw new Error('hosted dispatcher trigger configuration is invalid')
      }
      const controller = new AbortController()
      const timer = timers.setTimeout(
        () => controller.abort(new DOMException('dispatch trigger timed out', 'TimeoutError')),
        timeoutMs,
      )
      try {
        const response = await fetchImpl(
          `${config.origin}/api/dispatch?repository=${encodeURIComponent(repo)}`,
          {
            method: 'GET',
            headers: {
              authorization: `Bearer ${cronSecret}`,
              'user-agent': 'autobuild-webhook-trigger',
            },
            signal: controller.signal,
          },
        )
        await response.body?.cancel().catch(() => {})
        if (!response.ok) {
          throw new Error(`dispatch trigger answered ${response.status}`)
        }
      } finally {
        timers.clearTimeout(timer)
      }
    },
  }
}
