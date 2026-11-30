import type { ErrorKind } from '@defrex/autobuild/remote-store'
export { isPostgresSaturationError } from '@defrex/autobuild-postgres-store/pool'

/** Seconds a client should wait before retrying a saturated request. */
export const HOSTED_SATURATION_RETRY_AFTER_SECONDS = 2

/** The retryable answer for a saturated database (connection slots or pool
 * acquisition) and for a service that is shutting down: `503` with
 * `Retry-After` and kind `unavailable`. It never carries the original error
 * text. `headers` adds route-specific headers such as `cache-control`. */
export function saturatedResponse(headers: Record<string, string> = {}): Response {
  return Response.json(
    {
      error: 'hosted store is temporarily overloaded; retry later',
      kind: 'unavailable' satisfies ErrorKind,
    },
    {
      status: 503,
      headers: { ...headers, 'retry-after': String(HOSTED_SATURATION_RETRY_AFTER_SECONDS) },
    },
  )
}
