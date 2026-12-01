import { describe, expect, test } from 'bun:test'
import {
  RemoteUnavailableError,
  fetchWithRetry,
  resolveRemoteRetry,
  withRemoteRetryDeadline,
  type RemoteRetryPolicy,
  type RetrySafety,
} from './retry'

/** A fully fake policy: no real timers. `sleep` resolves immediately unless
 * `hold` is set; `timeout` hands the test its controller. */
function fakePolicy(overrides: Partial<RemoteRetryPolicy> = {}) {
  let clock = 1_000_000
  const delays: number[] = []
  const timeouts: number[] = []
  const controllers: AbortController[] = []
  let cancels = 0
  let hold: ((ms: number, signal: AbortSignal) => Promise<void>) | undefined
  const policy = resolveRemoteRetry({
    now: () => clock,
    random: () => 0.5,
    sleep: (ms, signal) => {
      delays.push(ms)
      if (hold) return hold(ms, signal)
      clock += ms
      return Promise.resolve()
    },
    timeout: (ms) => {
      timeouts.push(ms)
      const controller = new AbortController()
      controllers.push(controller)
      return { signal: controller.signal, cancel: () => void cancels++ }
    },
    ...overrides,
  }) as RemoteRetryPolicy
  return {
    policy,
    delays,
    timeouts,
    get cancels() {
      return cancels
    },
    fire: () => controllers.at(-1)!.abort(new DOMException('bound', 'TimeoutError')),
    advance: (ms: number) => {
      clock += ms
    },
    hold: (fn: typeof hold) => {
      hold = fn
    },
  }
}

const json = (status: number, body: unknown, headers: Record<string, string> = {}) =>
  new Response(JSON.stringify(body), {
    status,
    headers: { 'content-type': 'application/json', ...headers },
  })
const internal = () => json(500, { error: 'hosted store is unavailable', kind: 'internal' })

function scripted(
  responses: Array<Response | Error | ((signal?: AbortSignal) => Promise<Response>)>,
) {
  const signals: Array<AbortSignal | undefined> = []
  const attempt = async (signal: AbortSignal | undefined) => {
    signals.push(signal)
    const next = responses.shift()
    if (next === undefined) throw new Error('unexpected attempt')
    if (next instanceof Error) throw next
    if (typeof next === 'function') return next(signal)
    return next
  }
  return { attempt, signals }
}

const codeError = (code: string, cause = false) => {
  const error = new Error(`fetch failed (${code})`)
  if (cause) Object.assign(error, { cause: { code } })
  else Object.assign(error, { code })
  return error
}

/** A body that emits one chunk then stalls; `cancel` records its reason and
 * never resolves, proving the helper does not await cleanup. */
function stalledBody(signal?: AbortSignal) {
  const cancelled: unknown[] = []
  const body = new ReadableStream<Uint8Array>({
    start(controller) {
      controller.enqueue(new TextEncoder().encode('{"partial":'))
      signal?.addEventListener('abort', () => controller.error(signal.reason))
    },
    cancel(reason) {
      cancelled.push(reason)
      return new Promise<void>(() => {})
    },
  })
  return { body, cancelled }
}

const never = (signal?: AbortSignal) =>
  new Promise<Response>((_, reject) =>
    signal?.addEventListener('abort', () => reject(signal.reason)),
  )

describe('fetchWithRetry', () => {
  test('honors Retry-After (delta and HTTP-date) and refuses one past the cap', async () => {
    const fake = fakePolicy()
    const run = scripted([json(503, {}, { 'retry-after': '2' }), json(200, { ok: true })])
    const response = await fetchWithRetry(run.attempt, {
      safety: 'idempotent',
      policy: fake.policy,
    })
    expect(await response.json()).toEqual({ ok: true })
    expect(run.signals).toHaveLength(2)
    expect(fake.delays[0]).toBeGreaterThanOrEqual(2000)

    const dated = fakePolicy()
    const at = new Date(dated.policy.now() + 3000).toUTCString()
    const datedRun = scripted([json(503, {}, { 'retry-after': at }), json(200, {})])
    await fetchWithRetry(datedRun.attempt, { safety: 'idempotent', policy: dated.policy })
    expect(dated.delays[0]).toBeGreaterThanOrEqual(2000)

    const capped = fakePolicy()
    const cappedRun = scripted([json(503, {}, { 'retry-after': '30' })])
    const final = await fetchWithRetry(cappedRun.attempt, {
      safety: 'idempotent',
      policy: capped.policy,
    })
    expect(final.status).toBe(503)
    expect(cappedRun.signals).toHaveLength(1)
    expect(capped.cancels).toBe(1)
  })

  test('classifies transient statuses', async () => {
    for (const first of [
      () => json(502, {}),
      () => json(504, {}),
      () => json(429, {}),
      internal,
      () => new Response('<html>gateway</html>', { status: 500 }),
    ]) {
      const fake = fakePolicy()
      const run = scripted([first(), json(200, {})])
      expect(
        (await fetchWithRetry(run.attempt, { safety: 'idempotent', policy: fake.policy })).status,
      ).toBe(200)
    }
    for (const first of [
      () => json(500, { error: 'bad checkpoint', kind: 'checkpoint-integrity' }),
      ...[400, 401, 403, 404, 409, 422, 501].map((status) => () => json(status, {})),
    ]) {
      const fake = fakePolicy()
      const run = scripted([first()])
      const response = await fetchWithRetry(run.attempt, {
        safety: 'idempotent',
        policy: fake.policy,
      })
      expect(run.signals).toHaveLength(1)
      expect(response.ok).toBe(false)
    }
  })

  test('an always-503 makes exactly three attempts with banded delays', async () => {
    const fake = fakePolicy({ random: () => 0.99 })
    const run = scripted([json(503, {}), json(503, {}), json(503, {})])
    const response = await fetchWithRetry(run.attempt, {
      safety: 'idempotent',
      policy: fake.policy,
    })
    expect(response.status).toBe(503)
    expect(run.signals).toHaveLength(3)
    expect(fake.delays[0]).toBeGreaterThanOrEqual(250)
    expect(fake.delays[0]).toBeLessThanOrEqual(500)
    expect(fake.delays[1]).toBeGreaterThanOrEqual(500)
    expect(fake.delays[1]).toBeLessThanOrEqual(1000)
    expect(fake.cancels).toBe(1)
  })

  test('the bound comes from the window or the scoped deadline, and never on the happy path', async () => {
    const scopedFake = fakePolicy()
    await withRemoteRetryDeadline(scopedFake.policy.now() + 3000, () =>
      fetchWithRetry(scripted([json(503, {}), json(200, {})]).attempt, {
        safety: 'idempotent',
        policy: scopedFake.policy,
      }),
    )
    expect(scopedFake.timeouts).toEqual([3000])

    const windowFake = fakePolicy()
    await fetchWithRetry(scripted([json(503, {}), json(200, {})]).attempt, {
      safety: 'idempotent',
      policy: windowFake.policy,
    })
    expect(windowFake.timeouts).toEqual([10_000])

    const happy = fakePolicy()
    const ok = json(200, {})
    expect(
      await fetchWithRetry(scripted([ok]).attempt, { safety: 'idempotent', policy: happy.policy }),
    ).toBe(ok)
    await fetchWithRetry(scripted([json(404, {})]).attempt, {
      safety: 'idempotent',
      policy: happy.policy,
    })
    expect(happy.timeouts).toEqual([])
  })

  test('an in-flight retry hung past the bound ends as RemoteUnavailableError', async () => {
    const fake = fakePolicy()
    let retrySignal: AbortSignal | undefined
    const run = scripted([
      json(503, { error: 'hosted store is unavailable', kind: 'internal' }),
      (signal) => {
        retrySignal = signal
        queueMicrotask(fake.fire)
        return never(signal)
      },
    ])
    const error = await fetchWithRetry(run.attempt, {
      safety: 'idempotent',
      policy: fake.policy,
    }).catch((e) => e)
    expect(retrySignal).toBeDefined()
    expect(error).toBeInstanceOf(RemoteUnavailableError)
    expect(error.attempts).toBe(2)
    expect(error.message).toContain('hosted store is unavailable')
    expect(run.signals).toHaveLength(2)
    expect(fake.cancels).toBe(1)
  })

  test('a caller abort during an in-flight retry rethrows the caller reason', async () => {
    const fake = fakePolicy()
    const caller = new AbortController()
    const reason = new Error('caller stopped')
    const run = scripted([
      json(503, {}),
      (signal) => {
        queueMicrotask(() => caller.abort(reason))
        return never(signal)
      },
    ])
    await expect(
      fetchWithRetry(run.attempt, {
        safety: 'idempotent',
        signal: caller.signal,
        policy: fake.policy,
      }),
    ).rejects.toBe(reason)
    expect(run.signals[0]).toBe(caller.signal)
    expect(run.signals).toHaveLength(2)
  })

  test('the bound firing during the sleep stops without another request', async () => {
    const fake = fakePolicy()
    fake.hold((_, signal) => {
      queueMicrotask(fake.fire)
      return new Promise((resolve) => signal.addEventListener('abort', () => resolve()))
    })
    const run = scripted([json(503, {})])
    const error = await fetchWithRetry(run.attempt, {
      safety: 'idempotent',
      policy: fake.policy,
    }).catch((e) => e)
    expect(error).toBeInstanceOf(RemoteUnavailableError)
    expect(error.attempts).toBe(1)
  })

  test('no retry starts at or after the bound, nor after a late async safety answer', async () => {
    const fake = fakePolicy()
    fake.hold(async (ms) => fake.advance(ms + 10_000))
    const run = scripted([json(503, {})])
    expect(
      (await fetchWithRetry(run.attempt, { safety: 'idempotent', policy: fake.policy })).status,
    ).toBe(503)
    expect(run.signals).toHaveLength(1)

    const late = fakePolicy()
    const lateRun = scripted([json(503, {})])
    const response = await fetchWithRetry(lateRun.attempt, {
      safety: () =>
        new Promise<RetrySafety>((resolve) => {
          late.fire()
          queueMicrotask(() => resolve('idempotent'))
        }),
      policy: late.policy,
    })
    expect(response.status).toBe(503)
    expect(lateRun.signals).toHaveLength(1)
  })

  test('a delay that would cross the bound gives up without sleeping', async () => {
    const fake = fakePolicy()
    const run = scripted([json(503, {})])
    const response = await withRemoteRetryDeadline(fake.policy.now() + 100, () =>
      fetchWithRetry(run.attempt, { safety: 'idempotent', policy: fake.policy }),
    )
    expect(response.status).toBe(503)
    expect(fake.delays).toEqual([])
  })

  test('transport failures follow the safety class', async () => {
    const reset = () => codeError('ECONNRESET')
    const idem = scripted([reset(), json(200, {})])
    await fetchWithRetry(idem.attempt, { safety: 'idempotent', policy: fakePolicy().policy })
    expect(idem.signals).toHaveLength(2)

    const original = reset()
    const unsafe = scripted([original])
    const error = await fetchWithRetry(unsafe.attempt, {
      safety: 'unsafe',
      policy: fakePolicy().policy,
    }).catch((e) => e)
    expect(error).toBeInstanceOf(RemoteUnavailableError)
    expect(error.cause).toBe(original)
    expect(unsafe.signals).toHaveLength(1)

    for (const refused of [codeError('ConnectionRefused'), codeError('ECONNREFUSED', true)]) {
      const run = scripted([refused, json(200, {})])
      await fetchWithRetry(run.attempt, { safety: 'unsafe', policy: fakePolicy().policy })
      expect(run.signals).toHaveLength(2)
    }

    const abort = new DOMException('aborted', 'AbortError')
    const aborted = scripted([abort])
    await expect(
      fetchWithRetry(aborted.attempt, { safety: 'idempotent', policy: fakePolicy().policy }),
    ).rejects.toBe(abort)

    const unsafe503 = scripted([json(503, {})])
    await fetchWithRetry(unsafe503.attempt, { safety: 'unsafe', policy: fakePolicy().policy })
    expect(unsafe503.signals).toHaveLength(1)
    const unsafe429 = scripted([json(429, {}), json(200, {})])
    await fetchWithRetry(unsafe429.attempt, { safety: 'unsafe', policy: fakePolicy().policy })
    expect(unsafe429.signals).toHaveLength(2)
  })

  test('a function-valued safety is consulted only for a retry candidate', async () => {
    let calls = 0
    const safety = async (): Promise<RetrySafety> => {
      calls++
      return 'idempotent'
    }
    await fetchWithRetry(scripted([json(200, {})]).attempt, { safety, policy: fakePolicy().policy })
    await fetchWithRetry(scripted([json(409, {})]).attempt, { safety, policy: fakePolicy().policy })
    expect(calls).toBe(0)
    await fetchWithRetry(scripted([json(503, {}), json(503, {}), json(200, {})]).attempt, {
      safety,
      policy: fakePolicy().policy,
    })
    expect(calls).toBe(1)
  })

  describe('streaming bodies', () => {
    test('a stalled first error body with no caller signal is cancelled at the bound', async () => {
      for (const status of [503, 500]) {
        const fake = fakePolicy()
        const stalled = stalledBody()
        const run = scripted([
          new Response(stalled.body, { status, headers: { 'retry-after': '30' } }),
        ])
        const pending = fetchWithRetry(run.attempt, { safety: 'idempotent', policy: fake.policy })
        await Promise.resolve()
        fake.fire()
        const error = await pending.catch((e) => e)
        expect(error).toBeInstanceOf(RemoteUnavailableError)
        expect(error.attempts).toBe(1)
        expect(stalled.cancelled).toHaveLength(1)
        expect((stalled.cancelled[0] as DOMException).message).toBe('bound')
        expect(fake.cancels).toBe(1)
      }
    })

    test('a successful retry whose body stalls is cut off at the bound', async () => {
      const fake = fakePolicy()
      let cancelled: unknown[] = []
      const run = scripted([
        json(503, {}),
        async () => {
          const stalled = stalledBody()
          cancelled = stalled.cancelled
          queueMicrotask(fake.fire)
          return new Response(stalled.body, { status: 200 })
        },
      ])
      const error = await fetchWithRetry(run.attempt, {
        safety: 'idempotent',
        policy: fake.policy,
      }).catch((e) => e)
      expect(error).toBeInstanceOf(RemoteUnavailableError)
      expect(error.attempts).toBe(2)
      expect(cancelled).toHaveLength(1)
      expect(fake.cancels).toBe(1)
    })

    test('a completed retry body is returned from memory after the timer is cancelled', async () => {
      const fake = fakePolicy()
      const run = scripted([json(503, {}), json(200, { value: 7 }, { 'x-echo': 'yes' })])
      const response = await fetchWithRetry(run.attempt, {
        safety: 'idempotent',
        policy: fake.policy,
      })
      expect(fake.cancels).toBe(1)
      expect(response.status).toBe(200)
      expect(response.headers.get('x-echo')).toBe('yes')
      expect(await response.json()).toEqual({ value: 7 })
    })

    test('a caller abort during buffering rethrows the caller reason and cancels the stream', async () => {
      const fake = fakePolicy()
      const caller = new AbortController()
      const reason = new Error('caller stopped')
      const stalled = stalledBody()
      const run = scripted([new Response(stalled.body, { status: 503 })])
      const pending = fetchWithRetry(run.attempt, {
        safety: 'idempotent',
        signal: caller.signal,
        policy: fake.policy,
      })
      await Promise.resolve()
      caller.abort(reason)
      await expect(pending).rejects.toBe(reason)
      expect(stalled.cancelled).toEqual([reason])
    })

    test('without a bound the live response is returned unbuffered', async () => {
      const fake = fakePolicy()
      for (const status of [200, 404]) {
        const live = new Response(stalledBody().body, { status })
        expect(
          await fetchWithRetry(scripted([live]).attempt, {
            safety: 'idempotent',
            policy: fake.policy,
          }),
        ).toBe(live)
      }
      expect(fake.timeouts).toEqual([])
    })
  })
})
