/**
 * GitHub repository webhook vocabulary (REST API 2022-11-28, repos/webhooks):
 * the hook schema shared by list, create and update responses, the mapping to
 * the port's `ForgeWebhook`, and token-permission classification.
 */
import { z } from 'zod'
import type { ForgeWebhook, ForgeWebhookInspection } from '../types'

/** Who may manage hooks, named in every denial and in the guidance. */
export const GITHUB_WEBHOOK_PERMISSION =
  'classic `admin:repo_hook`, `write:repo_hook` or `repo` (or `public_repo` on a public ' +
  'repository), or the fine-grained Webhooks read-and-write permission; webhook management ' +
  'also requires repository admin'

/** One hook as list (`GET hooks`), create (`POST hooks`, 201) and update
 * (`PATCH hooks/{id}`, 200) all return it. `config.secret` is never read. */
export const githubWebhookSchema = z.looseObject({
  id: z.number().int(),
  active: z.boolean(),
  events: z.array(z.string()),
  config: z.looseObject({
    url: z.string().optional(),
    content_type: z.string().optional(),
    insecure_ssl: z.union([z.string(), z.number()]).optional(),
  }),
})
export type GitHubWebhook = z.infer<typeof githubWebhookSchema>

/** GitHub's `config.content_type` is `json` or `form`, not a MIME type. */
const CONTENT_TYPES: Record<string, string> = {
  json: 'application/json',
  form: 'application/x-www-form-urlencoded',
}

export function githubContentType(mime: string): string | undefined {
  return Object.entries(CONTENT_TYPES).find(([, value]) => value === mime)?.[0]
}

export function toForgeWebhook(hook: GitHubWebhook): ForgeWebhook {
  const contentType = hook.config.content_type ?? 'form'
  return {
    id: String(hook.id),
    url: hook.config.url ?? '',
    contentType: CONTENT_TYPES[contentType] ?? contentType,
    events: [...hook.events],
    active: hook.active,
    sslVerification: String(hook.config.insecure_ssl ?? '0') === '0',
  }
}

/** Classic scopes that grant hook writes on any repository the token can
 * administer. */
const MANAGING_SCOPES = new Set(['repo', 'write:repo_hook', 'admin:repo_hook'])

/**
 * Classify a successful hook listing's credential from `X-OAuth-Scopes`.
 *
 * GitHub's OAuth scopes reference, `admin:repo_hook` row: "The `repo` and
 * `public_repo` scopes grant full access to repositories, including repository
 * hooks." `public_repo` covers public repositories only, so a token carrying
 * it is `unknown` and the write itself settles access. A header that is
 * absent means a fine-grained or App token, also `unknown`. Scopes match
 * exactly after splitting on `,`.
 */
export function classifyWebhookAccess(
  scopesHeader: string | undefined,
): Pick<ForgeWebhookInspection, 'access' | 'detail'> {
  if (scopesHeader === undefined)
    return {
      access: 'unknown',
      detail: 'token scopes are not reported (fine-grained or app token); the write decides',
    }
  const scopes = scopesHeader
    .split(',')
    .map((scope) => scope.trim())
    .filter((scope) => scope !== '')
  if (scopes.some((scope) => MANAGING_SCOPES.has(scope))) return { access: 'manage' }
  if (scopes.includes('public_repo'))
    return {
      access: 'unknown',
      detail: '`public_repo` manages hooks on public repositories only; the write decides',
    }
  return {
    access: 'denied',
    detail: `token scopes (${scopes.length === 0 ? 'none' : scopes.join(', ')}) cannot manage webhooks; needs ${GITHUB_WEBHOOK_PERMISSION}`,
  }
}
