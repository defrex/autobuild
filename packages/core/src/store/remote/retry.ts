import { AsyncLocalStorage } from 'node:async_hooks'
import { errorBodySchema } from './protocol'

/**
 * Transient-failure retries for the hosted clients (SPEC "Transient remote
 * retries"). The happy path is one request: no timer, clone, buffer or probe.
 * Only a failure that could be retried creates the retry bound — the earlier
 * of `retryWindowMs` after that failure and the scoped invocation deadline —
 * and every later piece of retry work (sleeps, retry requests, async safety
 * checks, response-body buffering) is tied to it.
 */

/** `idempotent` retries any transient status or transport failure; `unsafe`
 * retries only a `429` or a transport failure proven to precede delivery. */
export type RetrySafety = 'idempotent' | 'unsafe'

export interface RemoteRetryPolicy {
  /** The first attempt plus retries. */
  maxAttempts: number
  baseDelayMs: number
  maxDelayMs: number
  /** A `Retry-After` longer than this is not retried. */
  maxRetryAfterMs: number
  /** Retry work ends this long after the first retryable failure. */
  retryWindowMs: number
  now(): number
  /** Resolves after `ms`, or early when `signal` aborts. */
  sleep(ms: number, signal: AbortSignal): Promise<void>
  random(): number
  /** A cancellable timeout signal; the helper always cancels it before returning. */
  timeout(ms: number): { signal: AbortSignal; cancel(): void }
}

/** `false` is a single attempt; a partial merges over the defaults. */
export type RemoteRetryOptions = Partial<RemoteRetryPolicy> | false

export const DEFAULT_REMOTE_RETRY: RemoteRetryPolicy = {
  maxAttempts: 3,
  baseDelayMs: 500,
  maxDelayMs: 2000,
  maxRetryAfterMs: 5000,
  retryWindowMs: 10_000,
  now: () => Date.now(),
  sleep: (ms, signal) =>
    new Promise<void>((resolve) => {
      if (signal.aborted) return resolve()
      const done = () => {
        clearTimeout(timer)
        signal.removeEventListener('abort', done)
        resolve()
      }
      const timer = setTimeout(done, ms)
      signal.addEventListener('abort', done, { once: true })
    }),
  random: () => Math.random(),
  timeout: (ms) => {
    const controller = new AbortController()
    const timer = setTimeout(
      () => controller.abort(new DOMException('remote retry bound reached', 'TimeoutError')),
      ms,
    )
    return { signal: controller.signal, cancel: () => clearTimeout(timer) }
  },
}

export function resolveRemoteRetry(
  options: RemoteRetryOptions | undefined,
): RemoteRetryPolicy | false {
  if (options === false) return false
  return { ...DEFAULT_REMOTE_RETRY, ...options }
}

const deadlineScope = new AsyncLocalStorage<{ deadlineAt: number }>()

/** Runs `fn` with an invocation deadline that bounds every retry it causes. */
export function withRemoteRetryDeadline<T>(deadlineAt: number, fn: () => T): T {
  return deadlineScope.run({ deadlineAt }, fn)
}

/** The exhausted (or bounded) form of a transient remote failure. */
export class RemoteUnavailableError extends Error {
  override readonly name = 'RemoteUnavailableError'
  readonly status: number | undefined
  readonly attempts: number

  constructor(
    message: string,
    options: { status?: number; attempts?: number; cause?: unknown } = {},
  ) {
    super(message, options.cause === undefined ? undefined : { cause: options.cause })
    this.status = options.status
    this.attempts = options.attempts ?? 1
  }
}

export const isTransientRemoteFailure = (error: unknown): error is RemoteUnavailableError =>
  error instanceof RemoteUnavailableError

/** Milliseconds a `Retry-After` header asks for (delta-seconds or HTTP-date). */
export function retryAfterMs(header: string | null, now: number): number | undefined {
  if (header === null) return undefined
  const value = header.trim()
  if (/^\d+$/.test(value)) return Number(value) * 1000
  const at = Date.parse(value)
  return Number.isNaN(at) ? undefined : Math.max(0, at - now)
}

const PRE_DELIVERY_CODES = new Set([
  'ConnectionRefused',
  'ECONNREFUSED',
  'FailedToOpenSocket',
  'ENOTFOUND',
  'EAI_AGAIN',
  'UND_ERR_CONNECT_TIMEOUT',
])

const codeOf = (error: unknown): unknown =>
  error !== null && typeof error === 'object' ? (error as { code?: unknown }).code : undefined

/** A transport failure that provably happened before the request was delivered. */
export function isPreDeliveryFailure(error: unknown): boolean {
  const cause =
    error !== null && typeof error === 'object' ? (error as { cause?: unknown }).cause : undefined
  return [codeOf(error), codeOf(cause)].some(
    (code) => typeof code === 'string' && PRE_DELIVERY_CODES.has(code),
  )
}

function isAbortError(error: unknown): boolean {
  const name =
    error !== null && typeof error === 'object' ? (error as { name?: unknown }).name : undefined
  return name === 'AbortError' || name === 'TimeoutError'
}

const RETRY_STATUSES = new Set([429, 500, 502, 503, 504])

/** Whether a final status is transient. A `500` is transient unless its body
 * is a protocol error of a kind other than `internal` (`checkpoint-integrity`,
 * say). `body` is the parsed JSON body, or `undefined` when it had none. */
export function isTransientStatus(status: number, body: unknown): boolean {
  if (status !== 500) return RETRY_STATUSES.has(status)
  const parsed = errorBodySchema.safeParse(body)
  return !parsed.success || parsed.data.kind === 'internal'
}

function parseJson(bytes: Uint8Array): unknown {
  try {
    return JSON.parse(new TextDecoder().decode(bytes))
  } catch {
    return undefined
  }
}

/** How many attempts produced a response the helper returned. */
const attemptsByResponse = new WeakMap<Response, number>()
export const responseAttempts = (response: Response): number =>
  attemptsByResponse.get(response) ?? 1

class BoundAborted extends Error {}

/** Settles with `promise`, or rejects with `BoundAborted` when `signal` aborts. */
function raceAbort<T>(promise: Promise<T>, signal: AbortSignal): Promise<T> {
  promise.catch(() => {})
  if (signal.aborted) return Promise.reject(new BoundAborted())
  return new Promise<T>((resolve, reject) => {
    const onAbort = () => reject(new BoundAborted())
    signal.addEventListener('abort', onAbort, { once: true })
    promise.then(
      (value) => {
        signal.removeEventListener('abort', onAbort)
        resolve(value)
      },
      (error) => {
        signal.removeEventListener('abort', onAbort)
        reject(error)
      },
    )
  })
}

/** Reads a whole body through an owned reader. When `bound` aborts the reader
 * is cancelled without awaiting cleanup, which also ends a network body whose
 * `fetch` never saw `bound`. */
async function readAllUnderBound(
  response: Response,
  bound: AbortSignal,
): Promise<Uint8Array<ArrayBuffer>> {
  if (!response.body) return new Uint8Array()
  const reader = response.body.getReader()
  const chunks: Uint8Array[] = []
  let size = 0
  try {
    for (;;) {
      const result = await raceAbort(reader.read(), bound)
      if (result.done) break
      chunks.push(result.value)
      size += result.value.byteLength
    }
  } catch (error) {
    if (bound.aborted) {
      void reader.cancel(bound.reason).catch(() => {})
      throw new BoundAborted()
    }
    throw error
  }
  reader.releaseLock()
  const bytes = new Uint8Array(size)
  let offset = 0
  for (const chunk of chunks) {
    bytes.set(chunk, offset)
    offset += chunk.byteLength
  }
  return bytes
}

const NULL_BODY_STATUSES = new Set([204, 205, 304])

function rebuild(response: Response, bytes: Uint8Array<ArrayBuffer>, attempts: number): Response {
  const rebuilt = new Response(NULL_BODY_STATUSES.has(response.status) ? null : bytes, {
    status: response.status,
    statusText: response.statusText,
    headers: response.headers,
  })
  attemptsByResponse.set(rebuilt, attempts)
  return rebuilt
}

type Failure =
  | { kind: 'status'; response: Response; bytes: Uint8Array<ArrayBuffer> }
  | { kind: 'transport'; error: unknown }

function describe(failure: Failure, label: string): string {
  if (failure.kind === 'transport')
    return failure.error instanceof Error ? failure.error.message : String(failure.error)
  const body = parseJson(failure.bytes)
  const error =
    body !== null && typeof body === 'object' ? (body as { error?: unknown }).error : undefined
  return typeof error === 'string' ? error : `${label} responded ${failure.response.status}`
}

/** A transport failure the client surfaces once retries end: an abort is the
 * caller's own and rethrows unchanged; anything else is transient. */
function transportOutcome(error: unknown, attempts: number): unknown {
  if (isAbortError(error)) return error
  return new RemoteUnavailableError(error instanceof Error ? error.message : String(error), {
    attempts,
    cause: error,
  })
}

/**
 * One logical request: `attempt(signal)` issues it. The first call passes the
 * caller's signal unchanged; each retry passes the bound. Returns the final
 * response (live when no retry bound was ever created, otherwise rebuilt from
 * bytes buffered under the bound), or throws `RemoteUnavailableError` for an
 * exhausted transport failure or a bound cut-off, or the caller's abort reason.
 */
export async function fetchWithRetry(
  attempt: (signal: AbortSignal | undefined) => Promise<Response>,
  opts: {
    safety: RetrySafety | (() => Promise<RetrySafety>)
    signal?: AbortSignal
    policy: RemoteRetryPolicy | false
    /** Names the server in a status-only failure description. */
    label?: string
    /** After a retry ends in a non-transient answer, an alternative request
     * issued on the retry bound; its body is read under the bound, and an ok
     * answer replaces the final one. */
    recover?: (final: Response, bound: AbortSignal) => Promise<Response> | undefined
  },
): Promise<Response> {
  const { policy, signal: caller } = opts
  const label = opts.label ?? 'store server'
  let response: Response | undefined
  let error: unknown
  try {
    response = await attempt(caller)
  } catch (thrown) {
    error = thrown
  }
  const staticUnsafe = opts.safety === 'unsafe'
  if (response !== undefined) {
    if (
      policy === false ||
      !RETRY_STATUSES.has(response.status) ||
      (staticUnsafe && response.status !== 429)
    )
      return response
  } else if (
    policy === false ||
    isAbortError(error) ||
    caller?.aborted ||
    (staticUnsafe && !isPreDeliveryFailure(error))
  ) {
    // The caller's own abort rethrows exactly as fetch raised it.
    throw caller?.aborted ? error : transportOutcome(error, 1)
  }

  // A retryable failure: everything from here on is bounded.
  const scoped = deadlineScope.getStore()?.deadlineAt
  const start = policy.now()
  const boundAt = Math.min(start + policy.retryWindowMs, scoped ?? Infinity)
  const timer = policy.timeout(Math.max(0, boundAt - start))
  const bound = caller ? AbortSignal.any([caller, timer.signal]) : timer.signal
  let attempts = 1
  let failure: Failure | undefined
  let safety: RetrySafety | undefined = typeof opts.safety === 'string' ? opts.safety : undefined

  const boundOutcome = (): unknown => {
    if (caller?.aborted) return caller.reason
    const last = failure
    return new RemoteUnavailableError(
      `${last ? describe(last, label) : `${label} unavailable`} (retries stopped at the retry bound)`,
      {
        ...(last?.kind === 'status' ? { status: last.response.status } : {}),
        attempts,
        cause: last?.kind === 'transport' ? last.error : undefined,
      },
    )
  }
  const giveUp = (): Response => {
    if (failure === undefined) throw boundOutcome()
    if (failure.kind === 'status') return rebuild(failure.response, failure.bytes, attempts)
    throw transportOutcome(failure.error, attempts)
  }

  const recovered = async (final: Response): Promise<Response> => {
    let alternative: Response | undefined
    try {
      const pending = opts.recover!(final, bound)
      if (pending === undefined) return final
      alternative = await raceAbort(pending, bound)
      const bytes = await readAllUnderBound(alternative, bound)
      return alternative.ok ? rebuild(alternative, bytes, attempts) : final
    } catch (thrown) {
      if (thrown instanceof BoundAborted || bound.aborted) throw boundOutcome()
      throw transportOutcome(thrown, attempts)
    }
  }

  try {
    for (;;) {
      if (response !== undefined) {
        let bytes: Uint8Array<ArrayBuffer>
        try {
          bytes = await readAllUnderBound(response, bound)
        } catch (thrown) {
          if (thrown instanceof BoundAborted) throw boundOutcome()
          // The body failed mid-stream: a transport failure of this attempt.
          response = undefined
          error = thrown
          continue
        }
        if (!isTransientStatus(response.status, parseJson(bytes))) {
          const final = rebuild(response, bytes, attempts)
          return attempts > 1 && opts.recover ? await recovered(final) : final
        }
        failure = { kind: 'status', response, bytes }
      } else {
        if (caller?.aborted) throw caller.reason
        if (isAbortError(error)) throw error
        failure = { kind: 'transport', error }
      }

      if (attempts >= policy.maxAttempts) return giveUp()
      if (safety === undefined) {
        try {
          safety = await raceAbort((opts.safety as () => Promise<RetrySafety>)(), bound)
        } catch {
          if (caller?.aborted) throw caller.reason
          safety = 'unsafe'
        }
      }
      const admitted =
        failure.kind === 'status'
          ? safety === 'idempotent' || failure.response.status === 429
          : safety === 'idempotent' || isPreDeliveryFailure(failure.error)
      if (!admitted || bound.aborted) return giveUp()

      const requested =
        failure.kind === 'status'
          ? retryAfterMs(failure.response.headers.get('retry-after'), policy.now())
          : undefined
      if (requested !== undefined && requested > policy.maxRetryAfterMs) return giveUp()
      const ceiling = Math.min(policy.maxDelayMs, policy.baseDelayMs * 2 ** (attempts - 1))
      const delay = Math.max(requested ?? 0, ceiling / 2 + policy.random() * (ceiling / 2))
      if (policy.now() + delay >= boundAt) return giveUp()

      await policy.sleep(delay, bound)
      if (bound.aborted) throw boundOutcome()
      if (policy.now() >= boundAt) return giveUp()

      attempts += 1
      try {
        response = await attempt(bound)
        error = undefined
      } catch (thrown) {
        if (bound.aborted) throw boundOutcome()
        response = undefined
        error = thrown
      }
    }
  } finally {
    timer.cancel()
  }
}
