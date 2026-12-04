import { describe, expect, test } from 'bun:test'
import { dispatchTriggerFromEnv } from './dispatch-trigger'

const REPO = 'https://github.com/acme/hooked'
const OTHER = 'https://github.com/acme/other'

describe('dispatchTriggerFromEnv', () => {
  test('returns undefined when CRON_SECRET is unset or blank', () => {
    expect(
      dispatchTriggerFromEnv({ AB_DISPATCHER_ORIGIN: 'https://hosted.example' }),
    ).toBeUndefined()
    expect(
      dispatchTriggerFromEnv({
        CRON_SECRET: '   ',
        AB_DISPATCHER_ORIGIN: 'https://hosted.example',
      }),
    ).toBeUndefined()
  })

  test('selection excludes repositories outside AB_DISPATCHER_REPOSITORIES', () => {
    const trigger = dispatchTriggerFromEnv({
      CRON_SECRET: 'cron-secret',
      AB_DISPATCHER_ORIGIN: 'https://hosted.example',
      AB_DISPATCHER_REPOSITORIES: REPO,
    })
    expect(trigger).toBeDefined()
    expect(trigger!.serves(REPO)).toBe(true)
    expect(trigger!.serves(OTHER)).toBe(false)
  })

  test('invalid AB_DISPATCHER_ORIGIN returns serves=false and reports once naming the variable', () => {
    const reported: unknown[] = []
    const trigger = dispatchTriggerFromEnv(
      {
        CRON_SECRET: 'cron-secret',
        AB_DISPATCHER_ORIGIN: 'not-a-url',
      },
      { report: (error) => reported.push(error) },
    )
    expect(trigger).toBeDefined()
    expect(trigger!.serves(REPO)).toBe(false)
    expect(trigger!.serves(REPO)).toBe(false)
    expect(reported).toHaveLength(1)
    expect((reported[0] as Error).message).toContain('AB_DISPATCHER_ORIGIN')
  })

  test('start sends GET with encoded repository query, bearer token, and trigger user agent', async () => {
    const calls: Array<{ url: string; init?: RequestInit }> = []
    const trigger = dispatchTriggerFromEnv(
      {
        CRON_SECRET: 'super-secret-cron',
        AB_DISPATCHER_ORIGIN: 'https://hosted.example',
      },
      {
        fetch: (async (input: RequestInfo | URL, init?: RequestInit) => {
          calls.push({ url: String(input), init })
          return Response.json({ ok: true, accepted: true, repository: REPO }, { status: 202 })
        }) as typeof fetch,
      },
    )
    await trigger!.start(REPO)
    expect(calls).toHaveLength(1)
    expect(calls[0]!.url).toBe(
      `https://hosted.example/api/dispatch?repository=${encodeURIComponent(REPO)}`,
    )
    expect(calls[0]!.init?.method).toBe('GET')
    const headers = new Headers(calls[0]!.init?.headers)
    expect(headers.get('authorization')).toBe('Bearer super-secret-cron')
    expect(headers.get('user-agent')).toBe('autobuild-webhook-trigger')
    expect(calls[0]!.init?.signal).toBeDefined()
  })

  test('non-2xx responses reject without leaking the cron secret', async () => {
    const secret = 'super-secret-cron'
    const trigger = dispatchTriggerFromEnv(
      {
        CRON_SECRET: secret,
        AB_DISPATCHER_ORIGIN: 'https://hosted.example',
      },
      {
        fetch: (async () =>
          new Response(`unauthorized: ${secret}`, { status: 503 })) as unknown as typeof fetch,
      },
    )
    let message = ''
    try {
      await trigger!.start(REPO)
    } catch (error) {
      message = error instanceof Error ? error.message : String(error)
    }
    expect(message).toBe('dispatch trigger answered 503')
    expect(message).not.toContain(secret)
  })

  test('timeout timer is cleared on settlement and aborts the signal when it fires', async () => {
    const active = new Map<number, { handler: () => void; ms: number }>()
    let nextId = 1
    const timers = {
      setTimeout(handler: () => void, ms: number): unknown {
        const id = nextId++
        active.set(id, { handler, ms })
        return id
      },
      clearTimeout(handle: unknown): void {
        active.delete(handle as number)
      },
    }

    const okTrigger = dispatchTriggerFromEnv(
      { CRON_SECRET: 'cron-secret', AB_DISPATCHER_ORIGIN: 'https://hosted.example' },
      {
        timers,
        fetch: (async () =>
          Response.json({ ok: true }, { status: 202 })) as unknown as typeof fetch,
      },
    )
    await okTrigger!.start(REPO)
    expect(active.size).toBe(0)

    let capturedSignal: AbortSignal | undefined
    const stalledTrigger = dispatchTriggerFromEnv(
      { CRON_SECRET: 'cron-secret', AB_DISPATCHER_ORIGIN: 'https://hosted.example' },
      {
        timers,
        timeoutMs: 1234,
        fetch: ((_input: RequestInfo | URL, init?: RequestInit) => {
          capturedSignal = init?.signal ?? undefined
          return new Promise<Response>((_resolve, reject) => {
            init?.signal?.addEventListener('abort', () => reject(init.signal!.reason), {
              once: true,
            })
          })
        }) as typeof fetch,
      },
    )
    const pending = stalledTrigger!.start(REPO)
    expect(active.size).toBe(1)
    const [entry] = [...active.values()]
    expect(entry!.ms).toBe(1234)
    entry!.handler()
    await expect(pending).rejects.toMatchObject({ name: 'TimeoutError' })
    expect(capturedSignal?.aborted).toBe(true)
    expect(active.size).toBe(0)
  })
})
