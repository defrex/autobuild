import type { PluginFactoryContext } from '../plugins/manifest'
import { InvocationDeadlineError, withInvocationSignal } from '../processes/invocation-budget'

/** A base fetch whose every request stalls until its signal aborts, recording
 * the signal each request carried. No network, no timers. */
export function stallingFetch(): { base: typeof fetch; signals: (AbortSignal | undefined)[] } {
  const signals: (AbortSignal | undefined)[] = []
  const base = ((_input: unknown, init?: RequestInit) => {
    const signal = init?.signal ?? undefined
    signals.push(signal)
    return new Promise<Response>((_, reject) =>
      signal?.addEventListener('abort', () => reject(signal.reason), { once: true }),
    )
  }) as unknown as typeof fetch
  return { base, signals }
}

/** Drive a cooperative plugin through the plugin API 1.12 factory context:
 * inside a work phase it reads `invocationSignal()` and fetches through the
 * host `fetch`; the phase then hits its deadline. Returns what the plugin
 * observed so each port's test can assert the contract. */
export async function cancelCooperativePluginCall(
  context: PluginFactoryContext,
  signals: (AbortSignal | undefined)[],
): Promise<{
  seen: AbortSignal | undefined
  requestSignal: AbortSignal | undefined
  error: unknown
}> {
  const work = new AbortController()
  let seen: AbortSignal | undefined
  const call = withInvocationSignal(work.signal, async () => {
    seen = context.invocationSignal?.()
    return context.fetch!('https://provider.plugin.test/call')
  })
  work.abort(new InvocationDeadlineError('work'))
  const error = await call.then(
    () => undefined,
    (rejection: unknown) => rejection,
  )
  return { seen, requestSignal: signals.at(-1), error }
}
