/**
 * The operator tools' repository-argument contract, stated once for every
 * binding: the registry's validation, the deployment-wide `/mcp` endpoint
 * (whose SDK validation renders the same zod messages), the repository-scoped
 * `/mcp/<host>/<path>` endpoints and the operator HTTP tool route.
 */
import type { z } from 'zod'

export const REPO_ARGUMENT_CONTRACT =
  'Operator tools name the repository with `repo`, never `repository`. The deployment-wide /mcp endpoint requires `repo` (call repositories.list for the identities it serves); a repository-scoped /mcp/<host>/<path> endpoint binds the repository from its URL and takes no `repo` argument.'

function isObject(input: unknown): input is object {
  return input !== null && typeof input === 'object' && !Array.isArray(input)
}

/** True when `input` is an object carrying its own `repository` key. */
export function hasRepositoryArgument(input: unknown): boolean {
  return isObject(input) && Object.hasOwn(input, 'repository')
}

export const REPOSITORY_ARGUMENT_MESSAGE = `unexpected argument \`repository\`: ${REPO_ARGUMENT_CONTRACT}`
const MISSING_REPO_MESSAGE = `missing \`repo\`: ${REPO_ARGUMENT_CONTRACT}`

/** A zod error customizer for a tool's top-level input: an input carrying
 * `repository` reports the contract; any other issue keeps zod's message. */
export function repoArgumentIssue(issue: z.core.$ZodRawIssue): string | undefined {
  if (hasRepositoryArgument(issue.input)) return REPOSITORY_ARGUMENT_MESSAGE
  // A union reports one issue for every member; name the missing `repo`
  // rather than zod's bare "Invalid input".
  if (
    issue.code === 'invalid_union' &&
    isObject(issue.input) &&
    !Object.hasOwn(issue.input, 'repo')
  )
    return MISSING_REPO_MESSAGE
  return undefined
}

/** A zod error customizer for the `repo` field itself: a missing `repo`
 * reports the contract. */
export function missingRepoIssue(issue: z.core.$ZodRawIssue): string | undefined {
  return issue.input === undefined ? MISSING_REPO_MESSAGE : undefined
}
