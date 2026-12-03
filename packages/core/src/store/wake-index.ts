/**
 * The work-build index's shared vocabulary (RFC 0008 §5.2–§5.3, SPEC §7.2):
 * the answer shapes every BuildStore adapter returns from `listWorkBuilds`,
 * the query validation and its URL codec.
 *
 * A work build is a build the dispatcher still owes something: every open
 * build, and every completed build with a pending cleanup duty. Each carries
 * the change position of its latest wake, its due time and the forge mapping
 * fields, all kept by the store in the writing transaction.
 *
 * Browser-safe: no `Buffer` and no Bun APIs, because the operator web app
 * bundles the store contract and the remote protocol.
 */
import { BuildFeedValidationError, resolveInstant } from './build-feed'

/** Why a build is in the work-build index, in reporting order. */
export const WORK_DUTIES = [
  'open',
  'workspace-release',
  'attachment-reclaim',
  'attempt-rejection',
  'execution',
  'integration-audit',
] as const

export type WorkDuty = (typeof WORK_DUTIES)[number]

/** The due-time components of one work build, each an ISO instant. */
export interface WorkBuildDue {
  /** The janitor failure backoff: the latest failure's `nextAttemptAt`. */
  janitor?: string
  /** A node's idle poll: when it next owes a `node.poll-checked`. */
  nodePoll?: string
  /** The execution lease's expiry while a holder is recorded. */
  lease?: string
  /** When an optimization node's active hours reach its hours budget. */
  optimizationHours?: string
}

/** One entry of `listWorkBuilds`. */
export interface WorkBuild {
  slug: string
  /** The change position of the build's latest wake, a canonical unsigned
   * decimal; `"0"` only for a build whose latest write was quiet when the
   * index was first built. */
  wakePosition: string
  /** Nonempty, in `WORK_DUTIES` order. */
  duties: WorkDuty[]
  /** The earliest due component; absent when none is set. */
  dueAt?: string
  due?: WorkBuildDue
  prNumber?: number
  headSha?: string
  targetBranch?: string
}

/** At most one key: none lists every work build; `dueBy` the ones due at or
 * before an instant; the others look a build up by forge identity. */
export type WorkBuildQuery =
  | Record<string, never>
  | { dueBy: string }
  | { prNumber: number }
  | { headSha: string }
  | { targetBranch: string }
  | { branch: string }
  | { ticket: { source: string; id: string } }
  | { publishedSha: string }

/** A validated query: its kind and normalized value. */
export type ResolvedWorkBuildQuery =
  | { kind: 'all' }
  | { kind: 'dueBy'; value: string }
  | { kind: 'prNumber'; value: number }
  | { kind: 'headSha'; value: string }
  | { kind: 'targetBranch'; value: string }
  | { kind: 'branch'; value: string }
  | { kind: 'ticket'; value: { source: string; id: string } }
  | { kind: 'publishedSha'; value: string }

const QUERY_KEYS = [
  'dueBy',
  'prNumber',
  'headSha',
  'targetBranch',
  'branch',
  'ticket',
  'publishedSha',
] as const

const GIT_OID = /^(?:[0-9a-f]{40}|[0-9a-f]{64})$/

const nonempty = (key: string, value: unknown): string => {
  if (typeof value !== 'string' || value === '')
    throw new BuildFeedValidationError(
      `work build ${key} must be a nonempty string, got ${JSON.stringify(value)}`,
    )
  return value
}

/** Validate a work-build query. `dueBy` becomes its `toISOString()` form; more
 * than one key, an unknown key or an invalid value rejects with
 * `BuildFeedValidationError`. */
export function resolveWorkBuildQuery(query: unknown = {}): ResolvedWorkBuildQuery {
  if (query === null || typeof query !== 'object' || Array.isArray(query))
    throw new BuildFeedValidationError('work build query must be an object')
  const entries = Object.entries(query).filter(([, value]) => value !== undefined)
  if (entries.length === 0) return { kind: 'all' }
  if (entries.length > 1)
    throw new BuildFeedValidationError(
      `work build query takes at most one of ${QUERY_KEYS.join(', ')}`,
    )
  const [key, value] = entries[0]!
  switch (key) {
    case 'dueBy':
      return { kind: 'dueBy', value: resolveInstant('work build dueBy', value) }
    case 'prNumber':
      if (typeof value !== 'number' || !Number.isSafeInteger(value) || value < 1)
        throw new BuildFeedValidationError(
          `work build prNumber must be a positive integer, got ${JSON.stringify(value)}`,
        )
      return { kind: 'prNumber', value }
    case 'headSha':
    case 'targetBranch':
    case 'branch':
      return { kind: key, value: nonempty(key, value) }
    case 'publishedSha': {
      const sha = nonempty(key, value).toLowerCase()
      if (!GIT_OID.test(sha))
        throw new BuildFeedValidationError(
          `work build publishedSha must be a git object id, got ${JSON.stringify(value)}`,
        )
      return { kind: key, value: sha }
    }
    case 'ticket': {
      if (value === null || typeof value !== 'object' || Array.isArray(value))
        throw new BuildFeedValidationError('work build ticket must be a {source, id} object')
      const { source, id, ...rest } = value as Record<string, unknown>
      if (Object.keys(rest).length > 0)
        throw new BuildFeedValidationError('work build ticket takes only source and id')
      return {
        kind: key,
        value: { source: nonempty('ticket source', source), id: nonempty('ticket id', id) },
      }
    }
    default:
      throw new BuildFeedValidationError(`unknown work build query key ${JSON.stringify(key)}`)
  }
}

/** The query parameters for a resolved query. */
export function workBuildQueryParams(query: ResolvedWorkBuildQuery): URLSearchParams {
  if (query.kind === 'all') return new URLSearchParams()
  if (query.kind === 'ticket')
    return new URLSearchParams({ ticketSource: query.value.source, ticketId: query.value.id })
  return new URLSearchParams({ [query.kind]: String(query.value) })
}

/** Parse query parameters; an absent parameter is no key, and more than one,
 * an empty value or an invalid one rejects. `ticketSource` and `ticketId`
 * are one key and must appear together. */
export function parseWorkBuildQueryParams(params: URLSearchParams): ResolvedWorkBuildQuery {
  const raw: Record<string, unknown> = {}
  const ticketSource = params.get('ticketSource')
  const ticketId = params.get('ticketId')
  if ((ticketSource === null) !== (ticketId === null))
    throw new BuildFeedValidationError('work build ticketSource and ticketId must appear together')
  if (ticketSource !== null) raw.ticket = { source: ticketSource, id: ticketId }
  for (const name of QUERY_KEYS) {
    if (name === 'ticket') continue
    const value = params.get(name)
    if (value === null) continue
    if (name === 'prNumber') {
      if (!/^[1-9][0-9]{0,15}$/.test(value))
        throw new BuildFeedValidationError(
          `work build prNumber must be a positive integer, got ${JSON.stringify(value)}`,
        )
      raw[name] = Number(value)
    } else raw[name] = value
  }
  return resolveWorkBuildQuery(raw)
}
