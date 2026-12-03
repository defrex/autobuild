/**
 * GitHub webhook signals (SPEC §8.10, RFC 0008 §6): verify a delivery's
 * `X-Hub-Signature-256`, map it to the work builds it concerns through the
 * work-build index, and append one `forge.signaled` wake per build plus one
 * `forge.webhook-received` repository fact.
 *
 * Pure apart from HMAC and the store calls it is handed: no forge, git or
 * provider work, and no event-row reads. The hosted service's endpoint runs
 * it; the in-memory read-budget harness proves its cost.
 */
import { createHmac, timingSafeEqual } from 'node:crypto'
import { z } from 'zod'
import type { ForgeWebhook, ForgeWebhookSpec } from '../ports/types'
import type { BuildStore } from '../store/types'
import type { WorkBuildQuery } from '../store/wake-index'

/** The webhook events a hook must subscribe to (SPEC §8.10). */
export const GITHUB_WEBHOOK_EVENTS = [
  'pull_request',
  'pull_request_review',
  'check_suite',
  'status',
  'merge_group',
  'push',
  'issues',
] as const

export const GITHUB_WEBHOOK_CONTENT_TYPE = 'application/json'

/** The hosted delivery route; a project's hook URL is this path plus its
 * endpoint id on the service origin. */
export const GITHUB_WEBHOOK_PATH = '/webhooks/v1/github/'

/** How long a rotated-out signing key still verifies deliveries. */
export const WEBHOOK_PREVIOUS_KEY_GRACE_MS = 24 * 60 * 60 * 1000

/** `POST /webhooks/v1/key`: fetch the endpoint and, once per key
 * generation, its signing key; `rotate` replaces the key and reveals the new
 * one. */
export const webhookKeyRequestSchema = z.strictObject({
  version: z.literal(1),
  repo: z.string().min(1),
  rotate: z.boolean().optional(),
})
export type WebhookKeyRequest = z.infer<typeof webhookKeyRequestSchema>

export const webhookKeyResponseSchema = z.strictObject({
  version: z.literal(1),
  url: z.url(),
  contentType: z.literal(GITHUB_WEBHOOK_CONTENT_TYPE),
  events: z.array(z.enum(GITHUB_WEBHOOK_EVENTS)),
  generation: z.number().int().positive(),
  /** When this generation's key was revealed; null before the reveal. */
  revealedAt: z.iso.datetime().nullable(),
  refused: z.strictObject({
    count: z.number().int().nonnegative(),
    lastAt: z.iso.datetime().optional(),
  }),
  /** Present only in the one response that reveals this generation's key. */
  key: z.string().min(1).optional(),
})
export type WebhookKeyResponse = z.infer<typeof webhookKeyResponseSchema>

/** The hook whose URL equals `url` exactly. */
export function findWebhookByUrl(
  hooks: readonly ForgeWebhook[],
  url: string,
): ForgeWebhook | undefined {
  return hooks.find((hook) => hook.url === url)
}

/** The first hook delivering to `serviceOrigin`'s GitHub webhook route. */
export function findHostedWebhook(
  hooks: readonly ForgeWebhook[],
  serviceOrigin: string,
): ForgeWebhook | undefined {
  const prefix = `${serviceOrigin}${GITHUB_WEBHOOK_PATH}`
  return hooks.find((hook) => hook.url.startsWith(prefix))
}

export type WebhookDrift = 'events' | 'active' | 'contentType' | 'sslVerification'

/** How `hook` differs from `spec`; events compare as sets. Empty when it
 * matches. */
export function webhookDrift(hook: ForgeWebhook, spec: ForgeWebhookSpec): WebhookDrift[] {
  const drift: WebhookDrift[] = []
  const have = new Set(hook.events)
  const want = new Set(spec.events)
  if (have.size !== want.size || [...want].some((event) => !have.has(event))) drift.push('events')
  if (!hook.active) drift.push('active')
  if (hook.contentType !== spec.contentType) drift.push('contentType')
  if (!hook.sslVerification) drift.push('sslVerification')
  return drift
}

const SIGNATURE = /^sha256=([0-9a-f]{64})$/

/** Whether `header` is a valid `X-Hub-Signature-256` of `body` under any of
 * `keys`. Comparison is constant-time per key. */
export function verifyGitHubSignature(
  keys: readonly string[],
  body: Uint8Array,
  header: string | null,
): boolean {
  const match = header === null ? null : SIGNATURE.exec(header)
  if (!match) return false
  const given = Buffer.from(match[1]!, 'hex')
  let verified = false
  for (const key of keys) {
    const expected = createHmac('sha256', key).update(body).digest()
    if (expected.length === given.length && timingSafeEqual(expected, given)) verified = true
  }
  return verified
}

const sha = z
  .string()
  .regex(/^(?:[0-9a-f]{40}|[0-9a-f]{64})$/i)
  .transform((value) => value.toLowerCase())
const number = z.number().int().positive()
const HEADS = 'refs/heads/'

const PULL_REQUEST_ACTIONS = new Set([
  'closed',
  'reopened',
  'edited',
  'synchronize',
  'ready_for_review',
  'converted_to_draft',
  'auto_merge_enabled',
  'auto_merge_disabled',
])
const REVIEW_ACTIONS = new Set(['submitted', 'dismissed'])
const ISSUE_ACTIONS = new Set(['edited', 'labeled', 'unlabeled'])

const pullRequestPayload = z.looseObject({
  action: z.string(),
  pull_request: z.looseObject({ number, head: z.looseObject({ sha }) }),
})
const reviewPayload = z.looseObject({
  action: z.string(),
  pull_request: z.looseObject({ number }),
})
const checkSuitePayload = z.looseObject({
  action: z.string(),
  check_suite: z.looseObject({ head_sha: sha }),
})
const statusPayload = z.looseObject({ sha })
const mergeGroupPayload = z.looseObject({
  action: z.string().min(1).max(100).optional().catch(undefined),
  merge_group: z.looseObject({ head_sha: sha, base_ref: z.string() }),
})
const pushPayload = z.looseObject({
  ref: z.string(),
  after: sha,
  deleted: z.boolean().optional(),
})
const issuesPayload = z.looseObject({ action: z.string(), issue: z.looseObject({ number }) })

export type ForgeSignalSubject =
  | { kind: 'pull-request'; number: number }
  | { kind: 'commit'; sha: string }
  | { kind: 'branch'; branch: string; sha?: string }
  | { kind: 'merge-group'; baseBranch: string; headSha: string }
  | { kind: 'ticket'; source: string; id: string }

/** What one delivery signals: its subject, the work-build lookups that find
 * the builds it concerns, and the filters applied to them. */
export interface GitHubSignalPlan {
  action?: string
  subject: ForgeSignalSubject
  lookups: WorkBuildQuery[]
  /** Keep only builds with a PR. */
  requirePr?: true
  /** Drop builds the kernel published this SHA for: their own push. */
  ownSha?: string
}

/** The plan for one delivery, or null when it signals nothing: an unlisted
 * event or action, a ping, a tag push or an unparseable payload. */
export function githubSignalPlan(event: string, payload: unknown): GitHubSignalPlan | null {
  switch (event) {
    case 'pull_request': {
      const parsed = pullRequestPayload.safeParse(payload)
      if (!parsed.success || !PULL_REQUEST_ACTIONS.has(parsed.data.action)) return null
      const { action, pull_request: pr } = parsed.data
      return {
        action,
        subject: { kind: 'pull-request', number: pr.number },
        lookups: [{ prNumber: pr.number }],
        ...(action === 'synchronize' ? { ownSha: pr.head.sha } : {}),
      }
    }
    case 'pull_request_review': {
      const parsed = reviewPayload.safeParse(payload)
      if (!parsed.success || !REVIEW_ACTIONS.has(parsed.data.action)) return null
      const { number } = parsed.data.pull_request
      return {
        action: parsed.data.action,
        subject: { kind: 'pull-request', number },
        lookups: [{ prNumber: number }],
      }
    }
    case 'check_suite': {
      const parsed = checkSuitePayload.safeParse(payload)
      if (!parsed.success || parsed.data.action !== 'completed') return null
      const headSha = parsed.data.check_suite.head_sha
      return {
        action: 'completed',
        subject: { kind: 'commit', sha: headSha },
        lookups: [{ headSha }],
      }
    }
    case 'status': {
      const parsed = statusPayload.safeParse(payload)
      if (!parsed.success) return null
      return {
        subject: { kind: 'commit', sha: parsed.data.sha },
        lookups: [{ headSha: parsed.data.sha }],
      }
    }
    case 'merge_group': {
      // The payload names no member PRs; every member targets `base_ref`, so
      // every work build with a PR on that branch is signaled.
      const parsed = mergeGroupPayload.safeParse(payload)
      if (!parsed.success) return null
      const { base_ref: baseRef, head_sha: headSha } = parsed.data.merge_group
      if (!baseRef.startsWith(HEADS) || baseRef.length === HEADS.length) return null
      const baseBranch = baseRef.slice(HEADS.length)
      return {
        ...(parsed.data.action !== undefined ? { action: parsed.data.action } : {}),
        subject: { kind: 'merge-group', baseBranch, headSha },
        lookups: [{ targetBranch: baseBranch }],
        requirePr: true,
      }
    }
    case 'push': {
      const parsed = pushPayload.safeParse(payload)
      if (!parsed.success) return null
      const { ref, after, deleted } = parsed.data
      if (!ref.startsWith(HEADS) || ref.length === HEADS.length) return null
      const branch = ref.slice(HEADS.length)
      return {
        subject: { kind: 'branch', branch, ...(deleted ? {} : { sha: after }) },
        lookups: [{ targetBranch: branch }, { branch }],
        ...(deleted ? {} : { ownSha: after }),
      }
    }
    case 'issues': {
      const parsed = issuesPayload.safeParse(payload)
      if (!parsed.success || !ISSUE_ACTIONS.has(parsed.data.action)) return null
      // The GitHub ticket source's ref: `{source: 'github', id: String(number)}`.
      const ticket = { source: 'github', id: String(parsed.data.issue.number) }
      return {
        action: parsed.data.action,
        subject: { kind: 'ticket', ...ticket },
        lookups: [{ ticket }],
      }
    }
    default:
      return null
  }
}

export interface GitHubDelivery {
  /** `X-GitHub-Event`. */
  event: string
  /** `X-GitHub-Delivery`. */
  deliveryId: string
  payload: unknown
}

export const WEBHOOK_ACTOR = { kind: 'ingester', source: 'github-webhook' } as const

/**
 * Signal one verified delivery: run the plan's lookups once each, de-duplicate
 * in first-seen order, apply its filters, append `forge.signaled` to each
 * remaining build, then record `forge.webhook-received` (pings and unmapped
 * deliveries included). Reads only `listWorkBuilds` and the keyed repository
 * row: zero event rows, and a cost proportional to the builds matched.
 */
export async function signalGitHubDelivery(
  store: Pick<BuildStore, 'listWorkBuilds' | 'append' | 'ensureRepo' | 'appendRepo'>,
  repo: string,
  delivery: GitHubDelivery,
): Promise<{ signaled: string[] }> {
  const plan = githubSignalPlan(delivery.event, delivery.payload)
  const signaled: string[] = []
  if (plan) {
    const seen = new Set<string>()
    for (const lookup of plan.lookups)
      for (const build of await store.listWorkBuilds(repo, lookup)) {
        if (seen.has(build.slug)) continue
        seen.add(build.slug)
        if (plan.requirePr && build.prNumber === undefined) continue
        signaled.push(build.slug)
      }
    // Publication provenance only: a build's head also follows observed
    // heads, so head equality never proves the kernel pushed the SHA.
    if (plan.ownSha !== undefined && signaled.length > 0) {
      const own = new Set(
        (await store.listWorkBuilds(repo, { publishedSha: plan.ownSha })).map((b) => b.slug),
      )
      for (let index = signaled.length - 1; index >= 0; index--)
        if (own.has(signaled[index]!)) signaled.splice(index, 1)
    }
    for (const slug of signaled)
      await store.append(slug, {
        actor: WEBHOOK_ACTOR,
        type: 'forge.signaled',
        payload: {
          forge: 'github',
          deliveryId: delivery.deliveryId,
          event: delivery.event,
          ...(plan.action !== undefined ? { action: plan.action } : {}),
          subject: plan.subject,
        },
      })
  }
  // A registered project may not have a repository stream yet: one keyed upsert.
  await store.ensureRepo(repo)
  await store.appendRepo(repo, {
    actor: WEBHOOK_ACTOR,
    type: 'forge.webhook-received',
    payload: { forge: 'github', event: delivery.event, deliveryId: delivery.deliveryId },
  })
  return { signaled }
}
