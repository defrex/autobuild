/**
 * The hosted webhook endpoint (SPEC §8.10): the owner-authenticated key route
 * that reveals a project's signing key once per generation, and the GitHub
 * delivery route, authenticated only by `X-Hub-Signature-256`. A delivery
 * does no forge, git or provider work: it verifies, maps through the
 * work-build index, appends wake facts, and when eligible starts the project's
 * single-repository hosted dispatcher pass in the background.
 */
import { AccessError } from '@defrex/autobuild-postgres-store/organizations'
import type { WebhookKeys } from '@defrex/autobuild-postgres-store/webhook-keys'
import {
  GITHUB_WEBHOOK_CONTENT_TYPE,
  GITHUB_WEBHOOK_EVENTS,
  GITHUB_WEBHOOK_PATH,
  signalGitHubDelivery,
  verifyGitHubSignature,
  webhookKeyRequestSchema,
  type WebhookKeyResponse,
} from '@defrex/autobuild/forge-signals'
import { ProjectSecretError } from '@defrex/autobuild/project-secrets'
import {
  AUTOBUILD_VERSION_HEADER,
  clientIdentityError,
  REMOTE_STORE_PROTOCOL_VERSION_HEADER,
} from '@defrex/autobuild/remote-store'
import type { BuildStore } from '@defrex/autobuild/store-adapter'
import { DISPATCH_TRIGGER_INTERVAL_MS, type DispatchTrigger } from './dispatch-trigger'
import { MachineAuthError, requireProjectOwner, type MachineAuth } from './machine-auth'
import { isPostgresSaturationError, saturatedResponse } from './saturation'

export const WEBHOOK_KEY_PATH = '/webhooks/v1/key'
export { GITHUB_WEBHOOK_PATH }
/** GitHub caps a delivery at 25 MB. */
export const GITHUB_WEBHOOK_MAX_BYTES = 25 * 1024 * 1024
const KEY_REQUEST_MAX_BYTES = 4096
const ENDPOINT = /^[A-Za-z0-9_-]{32}$/
const EVENT = /^[a-z_]{1,100}$/

const json = (body: unknown, status = 200) =>
  Response.json(body, { status, headers: { 'cache-control': 'no-store' } })

/** The request body, or null when it exceeds `max` bytes. */
async function boundedBody(request: Request, max: number): Promise<Uint8Array | null> {
  const declared = Number(request.headers.get('content-length'))
  if (Number.isFinite(declared) && declared > max) return null
  const reader = request.body?.getReader()
  if (!reader) return new Uint8Array()
  const chunks: Uint8Array[] = []
  let bytes = 0
  try {
    for (;;) {
      const { value, done } = await reader.read()
      if (done) break
      bytes += value.length
      if (bytes > max) {
        await reader.cancel()
        return null
      }
      chunks.push(value)
    }
  } finally {
    reader.releaseLock()
  }
  return Buffer.concat(chunks)
}

/** `POST /webhooks/v1/key`: the project's endpoint URL and, once per key
 * generation, its signing key. Owner credentials only. */
export function webhookKeyHandler(options: {
  auth: () => MachineAuth
  canAccess: (user: string, repo: string) => Promise<boolean>
  keys: () => Promise<WebhookKeys>
  origin: (request: Request) => string
  /** Receives database-saturation failures only: every other failure here may
   * carry crypto detail and never reaches a generic reporter. */
  onInternalError?: (error: unknown, request: Request) => unknown | Promise<unknown>
}) {
  return async (request: Request): Promise<Response> => {
    try {
      if (request.method !== 'POST') return json({ error: 'unknown webhooks route' }, 404)
      const mismatch = clientIdentityError(
        request.headers.get(AUTOBUILD_VERSION_HEADER),
        request.headers.get(REMOTE_STORE_PROTOCOL_VERSION_HEADER),
      )
      if (mismatch) return json({ error: 'incompatible client', kind: 'conflict' }, 409)
      const principal = requireProjectOwner(await options.auth().authenticate(request))
      if (!(await options.canAccess(principal.user, principal.repo)))
        throw new MachineAuthError(403, 'project membership required')
      const body = await boundedBody(request, KEY_REQUEST_MAX_BYTES)
      if (body === null) return json({ error: 'webhook key request too large' }, 413)
      let parsed: unknown
      try {
        parsed = JSON.parse(new TextDecoder().decode(body))
      } catch {
        return json({ error: 'invalid webhook key request' }, 400)
      }
      const input = webhookKeyRequestSchema.safeParse(parsed)
      if (!input.success) return json({ error: 'invalid webhook key request' }, 400)
      if (input.data.repo !== principal.repo) throw new MachineAuthError(403, 'wrong project')
      const fetched = await (await options.keys()).fetch(principal.repo, {
        rotate: input.data.rotate === true,
      })
      const response: WebhookKeyResponse = {
        version: 1,
        url: `${options.origin(request)}${GITHUB_WEBHOOK_PATH}${fetched.endpoint}`,
        contentType: GITHUB_WEBHOOK_CONTENT_TYPE,
        events: [...GITHUB_WEBHOOK_EVENTS],
        generation: fetched.generation,
        revealedAt: fetched.revealedAt,
        refused: fetched.refused,
        ...(fetched.key !== undefined ? { key: fetched.key } : {}),
      }
      return json(response)
    } catch (error) {
      if (error instanceof MachineAuthError || error instanceof AccessError)
        return json({ error: error.message, kind: 'auth' }, error.status)
      if (error instanceof ProjectSecretError)
        return json({ error: error.message, kind: error.code }, 503)
      if (isPostgresSaturationError(error)) {
        try {
          await options.onInternalError?.(error, request)
        } catch {
          // Diagnostics must never alter the public response.
        }
        return saturatedResponse({ 'cache-control': 'no-store' })
      }
      return json({ error: 'webhook keys unavailable', kind: 'internal' }, 503)
    }
  }
}

/** `POST /webhooks/v1/github/{endpoint}`: verify one delivery and signal the
 * builds it concerns, then start a single-repository dispatcher pass when
 * eligible. Refused deliveries are counted, never journaled. */
export function githubWebhookHandler(options: {
  keys: () => Promise<WebhookKeys>
  store: () => Promise<
    Pick<BuildStore, 'listWorkBuilds' | 'append' | 'ensureRepo' | 'appendRepo' | 'getRepo'>
  >
  maxBytes?: number
  trigger?: DispatchTrigger
  background?: (work: Promise<unknown>) => void
  now?: () => number
  onInternalError?: (error: unknown, request: Request) => unknown | Promise<unknown>
}) {
  const maxBytes = options.maxBytes ?? GITHUB_WEBHOOK_MAX_BYTES
  const now = options.now ?? Date.now
  return async (request: Request): Promise<Response> => {
    try {
      const endpoint = new URL(request.url).pathname.slice(GITHUB_WEBHOOK_PATH.length)
      if (request.method !== 'POST' || !ENDPOINT.test(endpoint))
        return json({ error: 'unknown webhook endpoint' }, 404)
      const keys = await options.keys()
      const resolved = await keys.resolve(endpoint)
      if (resolved === null) return json({ error: 'unknown webhook endpoint' }, 404)
      const body = await boundedBody(request, maxBytes)
      if (body === null) return json({ error: 'delivery too large' }, 413)
      if (!verifyGitHubSignature(resolved.keys, body, request.headers.get('x-hub-signature-256'))) {
        await keys.refuse(endpoint)
        return json({ error: 'signature refused' }, 401)
      }
      const event = request.headers.get('x-github-event') ?? ''
      const deliveryId = request.headers.get('x-github-delivery') ?? ''
      if (!EVENT.test(event) || deliveryId.length < 1 || deliveryId.length > 200)
        return json({ error: 'missing delivery headers' }, 400)
      const contentType = (request.headers.get('content-type') ?? '').split(';')[0]!.trim()
      if (contentType.toLowerCase() !== GITHUB_WEBHOOK_CONTENT_TYPE)
        return json({ error: `deliveries must be ${GITHUB_WEBHOOK_CONTENT_TYPE}` }, 415)
      let payload: unknown
      try {
        payload = JSON.parse(new TextDecoder().decode(body))
      } catch {
        return json({ error: 'invalid delivery body' }, 400)
      }
      const store = await options.store()
      const { signaled } = await signalGitHubDelivery(store, resolved.repo, {
        event,
        deliveryId,
        payload,
      })
      let triggered = false
      if (signaled.length > 0 && options.trigger?.serves(resolved.repo)) {
        try {
          const lease = (await store.getRepo(resolved.repo))?.lease
          const leaseLive = lease !== undefined && Date.parse(lease.expiresAt) > now()
          if (!leaseLive) {
            triggered = await keys.claimDispatchTrigger(resolved.repo, DISPATCH_TRIGGER_INTERVAL_MS)
          }
        } catch (error) {
          try {
            await options.onInternalError?.(error, request)
          } catch {
            // Diagnostics must never alter the public response.
          }
        }
        if (triggered) {
          const started = options.trigger.start(resolved.repo).catch(async (error) => {
            try {
              await options.onInternalError?.(error, request)
            } catch {
              // Diagnostics must never alter the public response.
            }
          })
          if (options.background) options.background(started)
          else void started
        }
      }
      return json({ signaled: signaled.length, triggered })
    } catch (error) {
      if (error instanceof ProjectSecretError)
        return json({ error: 'webhook keys unavailable', kind: error.code }, 503)
      // The project was deleted while this delivery was in flight.
      if (error instanceof AccessError) return json({ error: 'unknown webhook endpoint' }, 404)
      try {
        await options.onInternalError?.(error, request)
      } catch {
        // Diagnostics must never alter the public response.
      }
      if (isPostgresSaturationError(error))
        return saturatedResponse({ 'cache-control': 'no-store' })
      return json({ error: 'webhook delivery failed', kind: 'internal' }, 500)
    }
  }
}
