/**
 * GitHub TicketSource (SPEC §3.2, §13): the issues of the forge repository
 * are the tickets. REST over the shared `GitHubRequest` transport seam, plus
 * GraphQL for bounded counts and the bounded reopen check, so tests run
 * offline against `FakeGitHubIssues`.
 *
 * States are `autobuild:<state>` labels and closing reasons (see
 * `github-issues.ts`); blockers are GitHub's native issue dependencies; a
 * node is the exact `node` label and a target is the sub-issue relation to a
 * node's issue; assets stay in the BuildStore through the generic CLI path;
 * there are no guarded writes. `get` carries no comment history;
 * export and import read it explicitly through `readComments`. Import remaps
 * every id (`allocatesIds`) and adopts committed creates by creation key.
 *
 * Cost (CLAUDE.md "Store read cost is a correctness property", applied to
 * GitHub budget): the source holds no BuildStore handle. Recurring reads
 * (the ready listing, each hydrated ticket's dependency list, reopen checks
 * and parent issues, dependency reads, `get`, the label registry, and
 * `listTargeting`'s node, sub-issue and child reads) are conditional through
 * a durable validator store, so an unchanged repository answers a tick with
 * 304s. Those reads never trust a zero dependency summary, which lags the
 * edges by seconds; broad unremembered listings (`listAll`, non-ready
 * `listReady`) and export do, so they can omit a blocker recorded seconds
 * earlier, and never feed a claim. Counts are one fresh, bounded GraphQL
 * request per call and are never cached. Explicit history reads (export
 * snapshots and comment history), the keyed-create scan, the claim's issue
 * and dependency reads (one each per claim attempt, plus a page per further
 * 100 blockers) and every write store nothing.
 * A `readyAssignee` narrows the ready read itself
 * (its `assignee` query parameter); `"me"` costs one `GET /user` per
 * dispatcher start, sent by `prepareReadyAssignee` before the loop and never
 * during a tick. It also adds one conditional `assignee=none` read per ready
 * scan, plus one per further page, that reports ready issues with no
 * assignee as diagnostics; its failures, rate limits included, never fail
 * the scan or arm the source cooldown.
 * Assignees cost reads nothing: every issue payload already carries them. A
 * write naming assignees sends one `GET /repos/{o}/{r}/assignees/{login}` per
 * distinct login per instance (positive answers are memoized) and resolves
 * `"me"` through the same memoized `GET /user`; a dispatcher prepared it at
 * startup, so a harvest proposal filed under `createAssignee = "me"` adds no
 * `GET /user` and an idle tick adds nothing.
 * Each `search` page is one `GET /search/issues` on GitHub's separate search
 * quota, sent fresh and storing nothing; hits come from that response alone.
 * Confirmed primary search-quota exhaustion arms only a search cooldown;
 * secondary or ambiguous rate limits arm the source cooldown like any request.
 */
import { z } from 'zod'
import {
  GitHubApiError,
  githubRateLimitUntil,
  type GitHubRequest,
  type GitHubRequestOpts,
} from '../forge/github-transport'
import type {
  DependencyState,
  ExportSnapshotOptions,
  IssueLink,
  Ticket,
  TicketComment,
  TicketCreateOptions,
  TicketCriteria,
  TicketDraft,
  TicketClaimOptions,
  TicketListing,
  TicketSearchHit,
  TicketSearchPage,
  TicketSearchQuery,
  TicketSource,
  TicketStateCount,
  TicketStateInfo,
  TicketUpdate,
} from '../types'
import { TicketClaimBlockedError, TicketSourceRateLimitError } from '../types'
import {
  type CreationIntent,
  effectiveLabels,
  encodeCreationMarker,
  type GitHubIssue,
  githubIssueSchema,
  githubLabelSchema,
  githubTimelineNodeSchema,
  isClosedCompleted,
  isLinkLabel,
  isStateLabel,
  issueLinksOf,
  issueState,
  isNode,
  labelNames,
  lifecycleNames,
  linkLabel,
  linkLabelsFor,
  mergeIssueLinks,
  NODE_LABEL,
  NOT_PLANNED_STATE,
  needsReopenCheck,
  parentOf,
  parseIssueId,
  type ReopenVerdict,
  rejectedStateOf,
  reopenVerdict,
  representableState,
  splitCreationMarker,
  STATE_LABEL_PREFIX,
  stateLabel,
  stateLabelsOf,
  ticketLabelsOf,
  validCreationKey,
  writeForState,
} from './github-issues'
import {
  GITHUB_CREATE_ASSIGNEE,
  GITHUB_READY_ASSIGNEE,
  githubAssigneeForm,
} from '../../config/ready-assignee'
import { MAX_TICKET_ASSIGNEES } from './assignees'
import { type GitHubValidatorStore, MemoryGitHubValidatorStore } from './github-validators'
import { normalizeIssueLinks } from './issue-links'
import { holdsState, type TicketLifecycle } from './lifecycle'
import { ticketRevision } from './revision'
import { searchTerms, TicketSearchCursorInvalid } from './search'
import {
  matchStateNames,
  orderStates,
  resolveState,
  validateStateName,
  validateStatePurpose,
} from './states'
import { validateTicketTree } from './tree'
import { validateTicketUpdate } from './update'

const SOURCE = 'github ticket source'
const PAGE = '100'
/** A keyed create scans issues created since this long before the key's
 * reservation, which covers clock skew between the caller and GitHub. */
export const CREATION_SCAN_SKEW_MS = 10 * 60 * 1000
/** Timeline window of the reopen check; GitHub's connection maximum. */
export const REOPEN_WINDOW = 100
const LABEL_COLOR = 'ededed'
/** Repository roles GitHub lets set issue labels. */
const LABEL_ROLES = ['triage', 'push', 'maintain', 'admin']
const STATE_LABEL_DESCRIPTION = 'Autobuild ticket state'
const LINK_LABEL_DESCRIPTION = 'Autobuild issue link'
const NODE_LABEL_DESCRIPTION = 'Autobuild integration node'
/** GitHub limits a label description to 100 characters. */
const LABEL_DESCRIPTION_MAX = 100
/** Ready issues with no assignee a scan names before counting the rest. */
const UNASSIGNED_REPORT_LIMIT = 10

/** A keyed create reached the source without the key's reservation time. */
export class TicketCreationKeyReservationRequired extends Error {
  constructor() {
    super(
      'github create: a creation key requires idempotencyKeyReservedAt (the earliest time the key could first have been used)',
    )
    this.name = 'TicketCreationKeyReservationRequired'
  }
}

export interface GitHubTicketSourceOptions {
  transport: GitHubRequest
  repository: { owner: string; name: string }
  lifecycle: TicketLifecycle
  /** Labels every ready issue must also carry; `[]` removes the gate. */
  readyLabels: string[]
  validators?: GitHubValidatorStore
  now?: () => number
  /** Init validation: the reason no credential was found, if none was. */
  credentialMiss?: () => Promise<string | undefined>
}

interface Response {
  json: unknown
  link?: string
  etag?: string
}

interface Hydrated {
  ticket: Ticket
  /** False when the issue must be left out of listings (no resolved state). */
  listed: boolean
  diagnostics: string[]
  /** Listing-time fact: every blocker is in this repository and done. */
  blockersResolved: boolean
}

interface HydrateOptions {
  remember: boolean
  etag?: string
  /** The listing batch by number, so a parent in it needs no read. */
  parents?: Map<number, GitHubIssue>
  /** Parent reads that missed the batch, deduplicated within one call. */
  parentReads?: Map<number, Promise<GitHubIssue | null>>
  /** A target already known (a node's own sub-issue list); skips resolution. */
  target?: string | null
  /** False for reads that never return a target (dependency states). */
  resolveTarget?: boolean
  /** Trust a zero dependency summary instead of reading the list; only for
   * broad listings that never feed a claim decision. */
  trustEmptySummary?: boolean
}

interface Blockers {
  ids: string[]
  resolved: boolean
  /** Ids that are foreign or not closed as completed. */
  unresolved: string[]
  issues: GitHubIssue[]
}

function statusOf(error: unknown): number | undefined {
  const cause = error instanceof GitHubApiError ? error : (error as { cause?: unknown })?.cause
  return cause instanceof GitHubApiError ? cause.status : undefined
}

/** The API error's message and response body, for classifying a refusal. */
function apiDetail(error: unknown): string {
  const cause = error instanceof GitHubApiError ? error : (error as { cause?: unknown })?.cause
  if (!(cause instanceof GitHubApiError)) return message(error)
  return `${cause.message} ${JSON.stringify(cause.body ?? null)}`
}

function message(error: unknown): string {
  return error instanceof Error ? error.message : String(error)
}

function nextPage(link: string | undefined): string | undefined {
  if (link === undefined) return undefined
  for (const part of link.split(',')) {
    const match = /<([^>]+)>\s*;\s*rel="next"/.exec(part)
    if (match) return new URL(match[1]!).searchParams.get('page') ?? undefined
  }
  return undefined
}

/** The issue read's ETag as a hydration option, so a reopen check keys its
 * verdict by this read instead of reading the issue again. */
function etagOf(read: { etag?: string }): { etag?: string } {
  return read.etag !== undefined ? { etag: read.etag } : {}
}

/** Requested logins the issue does not hold, compared case-insensitively. */
function missingAssignees(issue: GitHubIssue, requested: readonly string[]): string[] {
  const held = loginSet(assigneeLogins(issue))
  return requested.filter((login) => !held.has(login.toLowerCase()))
}

function blockerList(ids: string[]): string {
  return ids.length > 0 ? ids.map((id) => `"${id}"`).join(', ') : 'none'
}

const githubCommentSchema = z
  .object({
    body: z.string().nullable().optional(),
    created_at: z.string(),
    user: z.object({ login: z.string() }).passthrough().nullable().optional(),
  })
  .passthrough()
/** Who the credential belongs to, as `prepareReadyAssignee` found it. */
type Viewer = { login: string } | { noUser: true } | { failed: string }

type AssigneeKey = 'readyAssignee' | 'createAssignee'

const NO_USER_ASSIGNEE = (key: AssigneeKey): string =>
  `github tickets: [tickets].${key} = "me" but the GitHub credential has no user (a GitHub App installation token has none) — set ${key} to a GitHub username`

/** The key-neutral form, for a write whose assignees name `me`. */
const NO_USER_WRITE =
  'the GitHub credential has no user (a GitHub App installation token has none) — name a GitHub username instead of me'

/** Logins compared as GitHub does: case-insensitively. */
function loginSet(logins: readonly string[]): Set<string> {
  return new Set(logins.map((login) => login.toLowerCase()))
}

function assigneeLogins(issue: GitHubIssue): string[] {
  return (issue.assignees ?? []).map((assignee) => assignee.login)
}

// ── Search ────────────────────────────────────────────────────────────────
//
// GitHub documentation this rests on:
// - https://docs.github.com/en/rest/search/search#search-issues-and-pull-requests
//   (`q`, `sort`, `order`, `per_page`, `page`; at most 1,000 results per
//   search; query text at most 256 characters, excluding qualifiers)
// - https://docs.github.com/en/search-github/searching-on-github/searching-issues-and-pull-requests
//   (`repo:`, `is:issue`, `is:open`/`is:closed`, `reason:`, `label:`, `in:`)
// - https://docs.github.com/en/search-github/getting-started-with-searching-on-github/understanding-the-search-syntax
//   (case-insensitive; quoted terms are literal; `-` excludes)
// - https://docs.github.com/en/rest/using-the-rest-api/rate-limits-for-the-rest-api
//   (the search quota is its own resource; secondary limits)

/** GitHub serves only the first 1,000 results of a search. */
export const SEARCH_RESULT_CAP = 1000
/** GitHub refuses query text longer than this, qualifiers excluded. */
export const SEARCH_TEXT_MAX = 256

/** The `q` of one GitHub issue search, and the fingerprint its cursors carry. */
export function githubSearchQuery(
  repository: string,
  lifecycle: TicketLifecycle,
  query: Pick<TicketSearchQuery, 'text' | 'state' | 'labels'>,
): { q: string; fingerprint: string } {
  // Every term is quoted, so text that looks like search syntax (`repo:`,
  // `OR`, a leading `-`) stays a literal word and never widens the scope.
  const terms = searchTerms(query.text)
    .map((term) => term.replaceAll('"', ''))
    .filter((term) => term !== '')
  if (terms.length === 0) throw new Error('github ticket search: the query has no searchable words')
  const quoted = terms.map((term) => `"${term}"`).join(' ')
  if (quoted.length > SEARCH_TEXT_MAX)
    throw new Error(
      `github ticket search: the query is ${quoted.length} characters once quoted; GitHub search allows at most ${SEARCH_TEXT_MAX}`,
    )
  const labels = query.labels ?? []
  for (const label of labels) {
    if (label.includes('"'))
      throw new Error(`github ticket search: label "${label}" contains a double quote`)
    // GitHub reads `label:"a,b"` as a OR b even when quoted, so a comma would
    // widen the filter instead of naming one label.
    if (label.includes(','))
      throw new Error(`github ticket search: label "${label}" contains a comma`)
  }
  const state = searchStateQualifiers(lifecycle, query.state)
  const q = [
    `repo:${repository}`,
    'is:issue',
    'in:title,body',
    ...state,
    ...labels.map((label) => `label:"${label}"`),
    quoted,
  ].join(' ')
  const key = JSON.stringify([terms, state, [...labels].map((l) => l.toLowerCase()).sort()])
  return { q, fingerprint: fnv1a(key) }
}

/** Qualifiers that select a superset of the issues holding `state`, resolved
 * as `listReady` resolves it; the caller filters hits to the exact state. */
function searchStateQualifiers(lifecycle: TicketLifecycle, state: string | undefined): string[] {
  if (state === undefined) return []
  if (state.includes('"'))
    throw new Error(`github ticket search: state "${state}" contains a double quote`)
  const rejected = rejectedStateOf(lifecycle)
  // `is:closed` and not `reason:completed`: a legacy closure with no reason
  // is done, and only the local filter can keep it.
  if (holdsState(state, lifecycle.done)) return ['is:closed']
  if (holdsState(state, rejected)) return ['is:closed', '-reason:completed']
  if (holdsState(state, lifecycle.triage))
    return [
      'is:open',
      ...lifecycleNames(lifecycle)
        .filter(
          (name) =>
            !holdsState(name, lifecycle.triage) &&
            !holdsState(name, lifecycle.done) &&
            !holdsState(name, rejected),
        )
        .map((name) => `-label:"${stateLabel(name)}"`),
    ]
  const name = lifecycleNames(lifecycle).find((known) => holdsState(known, state)) ?? state
  return ['is:open', `label:"${stateLabel(name)}"`]
}

/** 32-bit FNV-1a as 8 hex digits. */
function fnv1a(text: string): string {
  let hash = 0x811c9dc5
  for (let i = 0; i < text.length; i++) {
    hash ^= text.charCodeAt(i)
    hash = Math.imul(hash, 0x01000193)
  }
  return (hash >>> 0).toString(16).padStart(8, '0')
}

export function encodeSearchCursor(offset: number, fingerprint: string): string {
  return `${offset}.${fingerprint}`
}

/** The match offset a cursor names, or `TicketSearchCursorInvalid` for a
 * cursor another search (or source) issued. */
export function decodeSearchCursor(cursor: string | undefined, fingerprint: string): number {
  if (cursor === undefined) return 0
  const match = /^(0|[1-9]\d*)\.([0-9a-f]{8})$/.exec(cursor)
  const offset = match ? Number(match[1]) : NaN
  if (!match || match[2] !== fingerprint || !(offset < SEARCH_RESULT_CAP))
    throw new TicketSearchCursorInvalid('github', cursor)
  return offset
}

/** One request's window starting exactly at `offset`: the largest page size
 * up to `limit` that divides `offset` and stays within the first 1,000. */
export function searchWindow(offset: number, limit: number): { perPage: number; page: number } {
  let perPage = Math.max(1, Math.min(limit, SEARCH_RESULT_CAP - offset))
  while (offset % perPage !== 0) perPage--
  return { perPage, page: offset / perPage + 1 }
}

/** GitHub's documented signs of a secondary rate limit. A secondary refusal
 * can also carry `x-ratelimit-remaining: 0`, so this is checked first. */
function githubSecondaryLimitEvidence(error: GitHubApiError): boolean {
  if (error.headers['retry-after'] !== undefined) return true
  const body = (error.body ?? {}) as { message?: unknown; documentation_url?: unknown }
  const secondary = /secondary rate limit|abuse detection/i
  if (secondary.test(error.message)) return true
  if (typeof body.message === 'string' && secondary.test(body.message)) return true
  return (
    typeof body.documentation_url === 'string' &&
    body.documentation_url.includes('secondary-rate-limits')
  )
}

/**
 * Whether a refusal is confirmed exhaustion of GitHub's primary search quota
 * (a resource separate from every other endpoint's), which may refuse only
 * further searches. Secondary-limit evidence takes precedence over the
 * exhaustion headers: GitHub documents that a secondary-limit response may
 * also report `x-ratelimit-remaining: 0`
 * (https://docs.github.com/en/rest/using-the-rest-api/rate-limits-for-the-rest-api#exceeding-the-rate-limit),
 * and GitHub asks integrations to stop all requests on a secondary limit.
 * Anything not confirmed here pauses the whole source.
 */
export function githubSearchQuotaExhausted(error: unknown): boolean {
  if (!(error instanceof GitHubApiError)) return false
  if (error.status !== 403 && error.status !== 429) return false
  if (githubSecondaryLimitEvidence(error)) return false
  return (
    error.headers['x-ratelimit-resource'] === 'search' &&
    error.headers['x-ratelimit-remaining'] === '0' &&
    error.headers['x-ratelimit-reset'] !== undefined
  )
}

const githubSearchResponseSchema = z
  .object({
    total_count: z.number(),
    incomplete_results: z.boolean().optional(),
    items: z.array(z.unknown()),
  })
  .passthrough()

export class GitHubTicketSource implements TicketSource {
  readonly name = 'github'
  readonly issueLinks = true
  readonly allocatesIds = true
  readonly readyAssignee = true
  readonly assignees = true
  readonly integrationTree = true
  readonly kindLabel = NODE_LABEL

  private readonly transport: GitHubRequest
  private readonly owner: string
  private readonly repo: string
  private readonly lifecycle: TicketLifecycle
  private readonly readyLabels: string[]
  private readonly validators: GitHubValidatorStore
  private readonly now: () => number
  private readonly credentialMiss?: () => Promise<string | undefined>
  private cooldown?: TicketSourceRateLimitError
  /** A rate limit hit by the unassigned-ready report, kept apart from
   * `cooldown` so it never refuses the listing or claim reads. */
  private unassignedCooldownUntil?: number
  /** Primary search-quota exhaustion, kept apart from `cooldown` so it
   * refuses only searches. */
  private searchCooldownUntil?: number
  /** Exact label name (lowercased) → the one registry write in progress. */
  private readonly pendingLabels = new Map<string, Promise<void>>()
  /** Labels this instance created or saw created, lowercased. */
  private readonly knownLabels = new Set<string>()
  /** Creation markers seen by keyed creates: every issue created since
   * `floor`, up to issue number `newest`, scanned once. Keys and numbers only. */
  private creationScan?: { floor: number; newest: number; keys: Map<string, number> }
  /** The credential's owner, memoized for the instance's lifetime. */
  private viewer?: Viewer
  /** Logins (lowercased) GitHub confirmed can be assigned issues here. */
  private readonly assignable = new Set<string>()

  constructor(opts: GitHubTicketSourceOptions) {
    for (const label of opts.readyLabels) {
      if (label.includes(','))
        throw new Error(`${SOURCE}: readyLabels entry "${label}" contains a comma`)
      if (isStateLabel(label) || isLinkLabel(label))
        throw new Error(
          `${SOURCE}: readyLabels entry "${label}" uses a reserved prefix (${STATE_LABEL_PREFIX} or autobuild-link:); states are configured with readyState`,
        )
    }
    this.transport = opts.transport
    this.owner = opts.repository.owner
    this.repo = opts.repository.name
    this.lifecycle = opts.lifecycle
    this.readyLabels = [...opts.readyLabels]
    this.validators = opts.validators ?? new MemoryGitHubValidatorStore()
    this.now = opts.now ?? Date.now
    if (opts.credentialMiss !== undefined) this.credentialMiss = opts.credentialMiss
  }

  private get fullName(): string {
    return `${this.owner}/${this.repo}`
  }

  private path(rest = ''): string {
    return `repos/${this.owner}/${this.repo}${rest}`
  }

  // ── Transport ─────────────────────────────────────────────────────────────

  /**
   * One request. A remembered GET sends the saved ETag and answers a 304 from
   * the saved JSON. 404 and 410 are `null` when `missing` is set. Rate limits
   * become a cooldown that refuses every request until the reset; nothing
   * ever falls back to a broader read.
   */
  private async request(
    operation: string,
    method: string,
    path: string,
    opts: {
      query?: Record<string, string>
      body?: unknown
      remember?: boolean
      missing?: boolean
      /** A rate limit this predicate accepts is thrown without arming the
       * source cooldown; the caller keeps its own (search's quota). */
      localRateLimit?: (error: unknown) => boolean
    } = {},
  ): Promise<Response | null> {
    if (this.cooldown !== undefined) {
      if (this.now() < this.cooldown.resetAt) throw this.cooldown
      this.cooldown = undefined
    }
    const remember = opts.remember === true && method === 'GET'
    const key = remember
      ? `GET ${path}?${new URLSearchParams(
          Object.entries(opts.query ?? {}).sort(([a], [b]) => a.localeCompare(b)),
        ).toString()}`
      : undefined
    const saved = key === undefined ? undefined : await this.validators.get(key)
    const request: GitHubRequestOpts = {
      ...(opts.query !== undefined ? { query: opts.query } : {}),
      ...(opts.body !== undefined ? { body: opts.body } : {}),
      ...(saved !== undefined ? { headers: { 'If-None-Match': saved.etag } } : {}),
    }
    let response: Awaited<ReturnType<GitHubRequest>>
    try {
      response = await this.transport(method, path, request)
    } catch (error) {
      if (opts.localRateLimit?.(error) === true) {
        const resetAt = githubRateLimitUntil(error, this.now())
        if (resetAt !== undefined)
          throw new TicketSourceRateLimitError('github', Date.parse(resetAt))
      }
      this.rateLimited(error)
      const status = statusOf(error)
      if (opts.missing && (status === 404 || status === 410)) return null
      throw new Error(`github ${operation}: ${message(error)}`, { cause: error })
    }
    if (response.status === 304 && saved !== undefined && key !== undefined) {
      await this.validators.touch(key)
      return {
        json: saved.json,
        etag: saved.etag,
        ...(saved.link !== undefined ? { link: saved.link } : {}),
      }
    }
    const etag = response.headers.etag
    const link = response.headers.link
    if (key !== undefined && etag !== undefined)
      await this.validators.set(key, {
        etag,
        json: response.json,
        ...(link !== undefined ? { link } : {}),
      })
    return {
      json: response.json,
      ...(etag !== undefined ? { etag } : {}),
      ...(link !== undefined ? { link } : {}),
    }
  }

  private async must(
    operation: string,
    method: string,
    path: string,
    opts: {
      query?: Record<string, string>
      body?: unknown
      remember?: boolean
      localRateLimit?: (error: unknown) => boolean
    } = {},
  ): Promise<Response> {
    return (await this.request(operation, method, path, opts)) as Response
  }

  /** Record and throw a documented rate limit; anything else returns. */
  private rateLimited(error: unknown): void {
    const resetAt = githubRateLimitUntil(error, this.now())
    if (resetAt === undefined) return
    this.cooldown = new TicketSourceRateLimitError('github', Date.parse(resetAt))
    throw this.cooldown
  }

  private async graphql<T>(
    operation: string,
    query: string,
    variables: Record<string, unknown>,
  ): Promise<T> {
    const response = await this.must(operation, 'POST', 'graphql', { body: { query, variables } })
    const payload = (response.json ?? {}) as {
      data?: T | null
      errors?: Array<{ message?: string; type?: string }>
    }
    if (Array.isArray(payload.errors) && payload.errors.length > 0) {
      const failure = new GitHubApiError(
        200,
        payload.errors.map((e) => e.message ?? 'GraphQL error').join('; '),
        payload,
      )
      this.rateLimited(failure)
      throw new Error(`github ${operation}: GraphQL errors — ${failure.message}`, {
        cause: failure,
      })
    }
    if (payload.data === undefined || payload.data === null)
      throw new Error(`github ${operation}: response has no data`)
    return payload.data
  }

  private parseIssue(operation: string, json: unknown): GitHubIssue {
    const parsed = githubIssueSchema.safeParse(json)
    if (!parsed.success)
      throw new Error(`github ${operation}: unexpected issue shape — ${parsed.error.message}`)
    return parsed.data
  }

  private async readIssue(
    operation: string,
    number: number,
    remember: boolean,
  ): Promise<{ issue: GitHubIssue; etag?: string } | null> {
    const response = await this.request(operation, 'GET', this.path(`/issues/${number}`), {
      remember,
      missing: true,
    })
    if (response === null) return null
    const issue = this.parseIssue(operation, response.json)
    if (issue.pull_request !== undefined) return null
    // A transferred issue answers 301 and the transport follows it, so the
    // body can be another repository's issue under another number. It is no
    // longer a ticket here: callers see an unknown ticket and write nothing.
    if (!this.isLocalIssue(issue, number)) return null
    return { issue, ...(response.etag !== undefined ? { etag: response.etag } : {}) }
  }

  /** Every issue a listing query matches, in GitHub order, PRs skipped. */
  private async listIssues(
    operation: string,
    query: Record<string, string>,
    remember: boolean,
  ): Promise<GitHubIssue[]> {
    const issues: GitHubIssue[] = []
    let page: string | undefined = '1'
    while (page !== undefined) {
      const response = await this.must(operation, 'GET', this.path('/issues'), {
        query: { ...query, per_page: PAGE, page },
        remember,
      })
      for (const json of z.array(z.unknown()).parse(response.json)) {
        const issue = this.parseIssue(operation, json)
        if (issue.pull_request === undefined) issues.push(issue)
      }
      page = nextPage(response.link)
    }
    return issues
  }

  private async patchIssue(
    operation: string,
    number: number,
    body: Record<string, unknown>,
  ): Promise<GitHubIssue> {
    const response = await this.request(operation, 'PATCH', this.path(`/issues/${number}`), {
      body,
      missing: true,
    })
    if (response === null) throw new Error(`github ${operation}: unknown ticket "${number}"`)
    const issue = this.parseIssue(operation, response.json)
    // Without push access GitHub answers a label change with success and
    // keeps the old labels, so a write is applied only if they came back.
    if (Array.isArray(body.labels)) {
      const wanted = new Set((body.labels as string[]).map((name) => name.toLowerCase()))
      const held = new Set(labelNames(issue).map((name) => name.toLowerCase()))
      if (wanted.size !== held.size || [...wanted].some((name) => !held.has(name)))
        throw new Error(
          `github ${operation}: token lacks push access; label changes were dropped on #${number} (${issue.html_url})`,
        )
    }
    // Assignees the token may not set are dropped the same way.
    if (Array.isArray(body.assignees)) {
      const wanted = loginSet(body.assignees as string[])
      const held = loginSet(assigneeLogins(issue))
      if (wanted.size !== held.size || [...wanted].some((login) => !held.has(login)))
        throw new Error(
          `github ${operation}: #${number} (${issue.html_url}) was written but its assignees were not applied — GitHub holds ${
            held.size > 0 ? [...held].join(', ') : 'none (it is unassigned)'
          } instead of ${wanted.size > 0 ? [...wanted].join(', ') : 'none'}; the token needs push access to assign`,
        )
    }
    return issue
  }

  // ── Labels ────────────────────────────────────────────────────────────────

  /** The repository's labels through the remembered conditional read. Grows
   * with label count, so only explicit state discovery and the unknown-state
   * refusal call it; recurring writes look labels up by exact name. */
  private async labelRegistry(): Promise<Array<{ name: string; description?: string }>> {
    const labels: Array<{ name: string; description?: string }> = []
    let page: string | undefined = '1'
    while (page !== undefined) {
      const response = await this.must('labels', 'GET', this.path('/labels'), {
        query: { per_page: PAGE, page },
        remember: true,
      })
      for (const json of z.array(z.unknown()).parse(response.json)) {
        const label = githubLabelSchema.parse(json)
        labels.push({
          name: label.name,
          ...(label.description ? { description: label.description } : {}),
        })
      }
      page = nextPage(response.link)
    }
    for (const label of labels) this.knownLabels.add(label.name.toLowerCase())
    return labels
  }

  /** One label by exact name (GitHub matches it ignoring case), or `null`. */
  private async readLabel(
    operation: string,
    name: string,
    remember: boolean,
  ): Promise<{ name: string } | null> {
    const response = await this.request(
      operation,
      'GET',
      this.path(`/labels/${encodeURIComponent(name)}`),
      { remember, missing: true },
    )
    if (response === null) return null
    const label = githubLabelSchema.parse(response.json)
    this.knownLabels.add(label.name.toLowerCase())
    return { name: label.name }
  }

  /** Create every missing label, one exact lookup each; the registry is never
   * listed, so the cost follows the names asked for, not the label count. */
  private async ensureLabels(operation: string, names: readonly string[]): Promise<void> {
    const missing = [...new Set(names.map((name) => name.toLowerCase()))]
      .filter((key) => !this.knownLabels.has(key))
      .map((key) => names.find((name) => name.toLowerCase() === key)!)
    await Promise.all(
      missing.map(async (name) => {
        if ((await this.readLabel(operation, name, true)) === null)
          await this.createLabel(operation, name)
      }),
    )
  }

  private createLabel(operation: string, name: string, description?: string): Promise<void> {
    const key = name.toLowerCase()
    const pending = this.pendingLabels.get(key)
    if (pending !== undefined) return pending
    const write = (async () => {
      try {
        await this.must(operation, 'POST', this.path('/labels'), {
          body: {
            name,
            color: LABEL_COLOR,
            description:
              description ??
              (isStateLabel(name)
                ? STATE_LABEL_DESCRIPTION
                : isLinkLabel(name)
                  ? LINK_LABEL_DESCRIPTION
                  : ''),
          },
        })
      } catch (error) {
        // A 422 is success only when the label now reads back: someone else
        // created it between the lookup and the write.
        if (statusOf(error) !== 422 || (await this.readLabel(operation, name, false)) === null)
          throw error
      }
      this.knownLabels.add(key)
    })()
    this.pendingLabels.set(key, write)
    return write.finally(() => this.pendingLabels.delete(key))
  }

  private refuseManagedLabels(operation: string, labels: readonly string[]): void {
    const managed = labels.filter((label) => isStateLabel(label) || isLinkLabel(label))
    if (managed.length > 0)
      throw new Error(
        `github ${operation}: ${managed.map((label) => `"${label}"`).join(', ')} ${managed.length === 1 ? 'is a' : 'are'} managed label${managed.length === 1 ? '' : 's'}; move tickets with \`ab ticket move\` and set links with --issues — nothing was written`,
      )
  }

  // ── State names ───────────────────────────────────────────────────────────

  /** Count-free state names: the configured lifecycle, `not-planned` without
   * a rejected role, then every `autobuild:` label from the remembered label
   * registry. Never sends GraphQL or search. */
  private async stateNames(): Promise<string[]> {
    const names = this.configuredStates()
    for (const label of await this.labelRegistry()) {
      if (!isStateLabel(label.name)) continue
      const name = label.name.slice(STATE_LABEL_PREFIX.length)
      if (!names.some((known) => holdsState(known, name))) names.push(name)
    }
    return names
  }

  private configuredStates(): string[] {
    const names = lifecycleNames(this.lifecycle)
    if (this.lifecycle.rejected === undefined) names.push(NOT_PLANNED_STATE)
    return names
  }

  /** Resolve a write's target state without listing the label registry: a
   * configured state matches by name, any other by one exact label lookup.
   * Only an unknown state lists the registry, to name the known states. */
  private async resolveTarget(operation: string, state: string): Promise<string> {
    const configured = this.configuredStates()
    if (configured.some((known) => holdsState(known, state)))
      return resolveState(state, configured, SOURCE)
    const label = state === '' ? null : await this.readLabel(operation, stateLabel(state), true)
    if (label !== null && isStateLabel(label.name))
      return label.name.slice(STATE_LABEL_PREFIX.length)
    return resolveState(state, await this.stateNames(), SOURCE)
  }

  private lifecycleOrder(): string[] {
    return [
      this.lifecycle.triage,
      this.lifecycle.ready,
      this.lifecycle.doing,
      this.lifecycle.done,
      ...(this.lifecycle.backlog !== undefined ? [this.lifecycle.backlog] : []),
      rejectedStateOf(this.lifecycle),
    ]
  }

  // ── Hydration ─────────────────────────────────────────────────────────────

  /** One bounded GraphQL timeline read decides whether a reopened issue's
   * state label predates the reopen; the verdict is saved keyed by the
   * issue's ETag, so an unchanged issue never asks again. */
  private async reopenCheck(
    issue: GitHubIssue,
    remember: boolean,
    etag?: string,
  ): Promise<ReopenVerdict> {
    let tag = etag
    if (tag === undefined) {
      const read = await this.request('reopen check', 'GET', this.path(`/issues/${issue.number}`), {
        remember,
        missing: true,
      })
      tag = read?.etag
    }
    const key = `reopen-verdict:${issue.number}`
    const saved = tag === undefined ? undefined : await this.validators.get(key)
    if (
      saved !== undefined &&
      saved.etag === tag &&
      (saved.json === 'fresh' || saved.json === 'stale' || saved.json === 'undecidable')
    ) {
      await this.validators.touch(key)
      return saved.json
    }
    const data = await this.graphql<{
      repository: { issue: { timelineItems: { nodes: unknown[] } } | null } | null
    }>(
      'reopen check',
      `query ReopenCheck($owner: String!, $name: String!, $number: Int!) { repository(owner: $owner, name: $name) { issue(number: $number) { timelineItems(last: ${REOPEN_WINDOW}, itemTypes: [REOPENED_EVENT, LABELED_EVENT]) { nodes { __typename ... on LabeledEvent { label { name } } } } } } }`,
      { owner: this.owner, name: this.repo, number: issue.number },
    )
    const nodes = z
      .array(githubTimelineNodeSchema)
      .parse(data.repository?.issue?.timelineItems.nodes ?? [])
    const verdict = reopenVerdict(nodes, stateLabelsOf(issue)[0]!)
    if (tag !== undefined && remember) await this.validators.set(key, { etag: tag, json: verdict })
    return verdict
  }

  /** Strip a stale pre-reopen state label. Best-effort: only a rate limit
   * fails the read. */
  private async heal(issue: GitHubIssue): Promise<void> {
    try {
      await this.patchIssue('heal', issue.number, {
        labels: labelNames(issue).filter((name) => !isStateLabel(name)),
      })
    } catch (error) {
      if (error instanceof TicketSourceRateLimitError) throw error
    }
  }

  /**
   * The issue's blockers from its dependency list. GitHub's dependency
   * summary lags the edges by seconds, so a zero summary is trusted only
   * when `trustEmptySummary` says the caller is a broad listing that never
   * feeds a claim decision.
   */
  private async blockers(
    issue: GitHubIssue,
    remember: boolean,
    trustEmptySummary = false,
  ): Promise<Blockers> {
    const summary = issue.issue_dependencies_summary
    const total = summary?.total_blocked_by ?? summary?.blocked_by
    if (total === 0 && trustEmptySummary)
      return { ids: [], resolved: true, unresolved: [], issues: [] }
    const issues: GitHubIssue[] = []
    let page: string | undefined = '1'
    while (page !== undefined) {
      const response = await this.must(
        'blockers',
        'GET',
        this.path(`/issues/${issue.number}/dependencies/blocked_by`),
        { query: { per_page: PAGE, page }, remember },
      )
      for (const json of z.array(z.unknown()).parse(response.json))
        issues.push(this.parseIssue('blockers', json))
      page = nextPage(response.link)
    }
    const ids: string[] = []
    const unresolved: string[] = []
    for (const blocker of issues) {
      const repo = this.repositoryOf(blocker)
      const local = repo === undefined || repo.toLowerCase() === this.fullName.toLowerCase()
      const id = local ? String(blocker.number) : `${repo}#${blocker.number}`
      ids.push(id)
      if (!local || !isClosedCompleted(blocker)) unresolved.push(id)
    }
    return {
      ids: [...new Set(ids)],
      resolved: unresolved.length === 0,
      unresolved: [...new Set(unresolved)],
      issues,
    }
  }

  /** Whether `issue` is issue `number` of the configured repository. */
  private isLocalIssue(issue: GitHubIssue, number: number): boolean {
    if (issue.number !== number) return false
    const repo = this.repositoryOf(issue)
    return repo === undefined || repo.toLowerCase() === this.fullName.toLowerCase()
  }

  private repositoryOf(issue: GitHubIssue): string | undefined {
    const match = /\/repos\/([^/]+\/[^/]+)$/.exec(issue.repository_url ?? '')
    return match?.[1]
  }

  /** The number of the issue's parent when it is in this repository. */
  private localParent(issue: GitHubIssue): number | undefined {
    const parent = parentOf(issue)
    if (parent === undefined || parent.repo.toLowerCase() !== this.fullName.toLowerCase())
      return undefined
    return parent.number
  }

  private isLocalChild(issue: GitHubIssue): boolean {
    const repo = this.repositoryOf(issue)
    return (
      issue.pull_request === undefined &&
      (repo === undefined || repo.toLowerCase() === this.fullName.toLowerCase())
    )
  }

  /**
   * A ticket's target: its local parent issue, only when that parent carries
   * the exact `node` label. Any other parent (a non-node, another
   * repository's issue, a transferred or deleted one) is grouping. The
   * parent's label is read from the parent itself, because relabelling it
   * leaves the child's own ETag unchanged.
   */
  private async targetOf(
    issue: GitHubIssue,
    opts: HydrateOptions,
  ): Promise<{ id: string; title?: string } | undefined> {
    // A precomputed target (a node's own sub-issue list) carries no title.
    if (opts.target !== undefined) return opts.target === null ? undefined : { id: opts.target }
    if (opts.resolveTarget === false) return undefined
    const number = this.localParent(issue)
    if (number === undefined) return undefined
    let parent: GitHubIssue | null | undefined = opts.parents?.get(number)
    if (parent === undefined) {
      const reads = opts.parentReads ?? new Map<number, Promise<GitHubIssue | null>>()
      let read = reads.get(number)
      if (read === undefined) {
        read = this.readIssue('parent', number, opts.remember).then((r) => r?.issue ?? null)
        reads.set(number, read)
      }
      parent = await read
    }
    return parent !== null && isNode(parent)
      ? { id: String(number), title: parent.title }
      : undefined
  }

  private async hydrate(issue: GitHubIssue, opts: HydrateOptions): Promise<Hydrated> {
    const diagnostics: string[] = []
    const n = issue.number
    const links = issueLinksOf(issue)
    for (const name of links.invalid)
      diagnostics.push(
        `github #${n}: ignoring malformed issue link label "${name}" — expected autobuild-link:closes #<n> or autobuild-link:refs #<n>`,
      )
    let current = issue
    let state: string | undefined
    const read = issueState(issue, this.lifecycle)
    if ('malformed' in read) {
      diagnostics.push(
        `github #${n}: has ${read.malformed.length} state labels (${read.malformed.join(', ')}); a ticket holds one state — remove all but one`,
      )
    } else {
      state = read.state
      if (needsReopenCheck(issue)) {
        const verdict = await this.reopenCheck(issue, opts.remember, opts.etag)
        if (verdict === 'stale') {
          await this.heal(issue)
          current = {
            ...issue,
            labels: labelNames(issue).filter((name) => !isStateLabel(name)),
          }
          state = this.lifecycle.triage
        } else if (verdict === 'undecidable') {
          diagnostics.push(
            `github #${n}: reopened with ${stateLabelsOf(issue)[0]}, but neither the reopen nor that label's event is among its last ${REOPEN_WINDOW} label or reopen events; remove and re-add the label`,
          )
          state = undefined
        }
      }
    }
    const blockers = await this.blockers(issue, opts.remember, opts.trustEmptySummary)
    const target = await this.targetOf(issue, opts)
    return {
      ticket: this.toTicket(current, state, blockers.ids, links.links, target),
      listed: state !== undefined,
      diagnostics,
      blockersResolved: blockers.resolved,
    }
  }

  private toTicket(
    issue: GitHubIssue,
    state: string | undefined,
    blockedBy: string[],
    issueLinks: IssueLink[],
    target: { id: string; title?: string } | undefined,
  ): Ticket {
    const { body, marker } = splitCreationMarker(issue.body)
    const resolved = state !== undefined && isClosedCompleted(issue)
    const ticket: Ticket = {
      kind: isNode(issue) ? 'node' : 'work',
      ...(target !== undefined ? { target: target.id } : {}),
      // Not part of the revision: ticketRevision picks its fields explicitly.
      ...(target?.title !== undefined ? { targetTitle: target.title } : {}),
      revision: '',
      ref: { source: this.name, id: String(issue.number), url: issue.html_url, title: issue.title },
      ...(marker !== undefined ? { creationKey: marker.key } : {}),
      title: issue.title,
      body,
      ...(state !== undefined ? { state } : {}),
      resolved,
      ...(resolved && issue.closed_at && !Number.isNaN(Date.parse(issue.closed_at))
        ? { resolvedAt: new Date(issue.closed_at).toISOString() }
        : {}),
      labels: ticketLabelsOf(issue),
      ...(blockedBy.length > 0 ? { blockedBy } : {}),
      issueLinks,
      // Not part of the revision: ticketRevision picks its fields explicitly.
      assignees: assigneeLogins(issue),
    }
    ticket.revision = ticketRevision(ticket)
    return ticket
  }

  // ── Reads ─────────────────────────────────────────────────────────────────

  async get(id: string): Promise<Ticket | null> {
    const number = parseIssueId(id)
    if (number === null) return null
    const read = await this.readIssue('get', number, true)
    if (read === null) return null
    return (await this.hydrate(read.issue, { remember: true, ...etagOf(read) })).ticket
  }

  /**
   * One page of GitHub issue search: exactly one `GET /search/issues`, sent
   * fresh on GitHub's separate search quota, with every hit built from its
   * items (no read per hit, so hits carry no target, and a reopened issue's
   * stale label reports its label's state until a listing heals it). A state
   * filter queries a superset and keeps hits holding exactly that state, so a
   * page can be shorter than `limit` and still carry a cursor. Only the first
   * 1,000 matches are reachable. See the doc links above `SEARCH_RESULT_CAP`.
   */
  async search(query: TicketSearchQuery): Promise<TicketSearchPage> {
    const { q, fingerprint } = githubSearchQuery(this.fullName, this.lifecycle, query)
    const offset = decodeSearchCursor(query.cursor, fingerprint)
    if (this.searchCooldownUntil !== undefined) {
      if (this.now() < this.searchCooldownUntil)
        throw new TicketSourceRateLimitError('github', this.searchCooldownUntil)
      this.searchCooldownUntil = undefined
    }
    const { perPage, page } = searchWindow(offset, query.limit)
    let response: Response
    try {
      response = await this.must('search', 'GET', 'search/issues', {
        query: {
          q,
          sort: 'created',
          order: 'desc',
          per_page: String(perPage),
          page: String(page),
        },
        localRateLimit: githubSearchQuotaExhausted,
      })
    } catch (error) {
      // Not the source cooldown: confirmed search-quota exhaustion.
      if (error instanceof TicketSourceRateLimitError && error !== this.cooldown)
        this.searchCooldownUntil = error.resetAt
      throw error
    }
    const parsed = githubSearchResponseSchema.safeParse(response.json)
    if (!parsed.success)
      throw new Error(`github search: unexpected response shape — ${parsed.error.message}`)
    const { total_count: total, incomplete_results: incomplete, items } = parsed.data
    const tickets: TicketSearchHit[] = []
    const diagnostics: string[] = []
    for (const json of items) {
      const issue = this.parseIssue('search', json)
      if (!this.isLocalChild(issue)) continue
      const read = issueState(issue, this.lifecycle)
      if ('malformed' in read) {
        diagnostics.push(
          `github #${issue.number}: has ${read.malformed.length} state labels (${read.malformed.join(', ')}); a ticket holds one state — remove all but one`,
        )
        continue
      }
      if (query.state !== undefined && !holdsState(read.state, query.state)) continue
      tickets.push({
        id: String(issue.number),
        title: issue.title,
        state: read.state,
        labels: ticketLabelsOf(issue),
        kind: isNode(issue) ? 'node' : 'work',
      })
    }
    const next = offset + perPage
    const full = items.length === perPage
    if (full && next >= SEARCH_RESULT_CAP && total > SEARCH_RESULT_CAP)
      diagnostics.push(
        `GitHub search returns only the first ${SEARCH_RESULT_CAP} of ${total} matches; narrow the query`,
      )
    if (incomplete === true)
      diagnostics.push('GitHub search timed out and returned partial results for this page')
    return {
      tickets,
      ...(full && next < Math.min(total, SEARCH_RESULT_CAP)
        ? { cursor: encodeSearchCursor(next, fingerprint) }
        : {}),
      diagnostics,
    }
  }

  // ── Export and import ─────────────────────────────────────────────────────

  /** Comment history, oldest first, through GitHub's "List issue comments"
   * route. An explicit history read for export and import only: stores
   * nothing and never runs on a recurring path. */
  async readComments(id: string): Promise<TicketComment[] | null> {
    const number = parseIssueId(id)
    if (number === null) return null
    if ((await this.readIssue('comments', number, false)) === null) return null
    return this.listComments(number)
  }

  /** One issue's comment pages; `null` when the issue is gone. */
  private async listComments(number: number): Promise<TicketComment[] | null> {
    const comments: TicketComment[] = []
    let page: string | undefined = '1'
    while (page !== undefined) {
      const response = await this.request(
        'comments',
        'GET',
        this.path(`/issues/${number}/comments`),
        { query: { per_page: PAGE, page }, missing: true },
      )
      if (response === null) return null
      for (const json of z.array(z.unknown()).parse(response.json)) {
        const comment = githubCommentSchema.parse(json)
        comments.push({
          body: comment.body ?? '',
          createdAt: comment.created_at,
          ...(comment.user?.login ? { author: comment.user.login } : {}),
        })
      }
      page = nextPage(response.link)
    }
    return comments
  }

  /** Every issue, closed included, with blockers, link labels and comment
   * history. Unremembered; an issue that cannot be read as a ticket fails
   * the export rather than leaving it out. */
  async readExportSnapshot(opts: ExportSnapshotOptions = {}): Promise<Ticket[]> {
    opts.signal?.throwIfAborted()
    const issues = await this.listIssues('export', { state: 'all' }, false)
    const tickets: Ticket[] = []
    const diagnostics: string[] = []
    for (const issue of issues) {
      opts.signal?.throwIfAborted()
      const hydrated = await this.hydrate(issue, { remember: false, trustEmptySummary: true })
      diagnostics.push(...hydrated.diagnostics)
      if (!hydrated.listed && hydrated.diagnostics.length === 0)
        diagnostics.push(`github #${issue.number}: has no readable state`)
      if (diagnostics.length > 0) continue
      opts.signal?.throwIfAborted()
      const comments =
        (issue as { comments?: unknown }).comments === 0
          ? []
          : await this.listComments(issue.number)
      if (comments === null) throw new Error(`ticket disappeared: ${issue.number}`)
      tickets.push({ ...hydrated.ticket, comments })
      opts.progress?.({ completed: tickets.length, total: issues.length })
    }
    if (diagnostics.length > 0)
      throw new Error(`incomplete ticket scan:\n${[...new Set(diagnostics)].join('\n')}`)
    return tickets
  }

  /** What an import would refuse, all at once and before any write: states
   * GitHub cannot hold as `autobuild:` labels or a closing reason, labels
   * that collide with the managed prefixes, and creation keys the marker
   * cannot carry. */
  async importProblems(input: {
    states: string[]
    labels: string[]
    creationKeys: string[]
  }): Promise<string[]> {
    const problems: string[] = []
    const configured = lifecycleNames(this.lifecycle)
    for (const state of input.states) {
      if (this.lifecycle.rejected === undefined && holdsState(state, NOT_PLANNED_STATE))
        problems.push(
          `state "${state}": closed-as-not-planned holds no movable state on GitHub; configure [tickets].rejectedState`,
        )
      else if (!configured.some((name) => holdsState(name, state)) && !representableState(state))
        problems.push(
          `state "${state}" cannot be a GitHub state: "${stateLabel(state)}" must be a lowercase state name of at most 40 characters that Autobuild does not apply itself`,
        )
    }
    for (const label of input.labels)
      if (isStateLabel(label) || isLinkLabel(label))
        problems.push(
          `label "${label}" would collide with an ${isStateLabel(label) ? `${STATE_LABEL_PREFIX} state` : 'autobuild-link: issue link'} label`,
        )
    for (const key of input.creationKeys)
      if (!validCreationKey(key))
        problems.push(
          `creation key "${key}" must be 1-200 letters, digits, dots, colons, underscores or hyphens`,
        )
    return [...new Set(problems)].sort()
  }

  async listAll(): Promise<TicketListing> {
    return this.listing(
      await this.listIssues('listAll', { state: 'all' }, false),
      () => true,
      false,
      true,
    )
  }

  async listReady(criteria: TicketCriteria): Promise<TicketListing> {
    const labels = criteria.labels ?? []
    for (const label of labels)
      if (label.includes(',')) throw new Error(`${SOURCE}: label "${label}" contains a comma`)
    const login =
      criteria.assignee !== undefined ? await this.assigneeLogin(criteria.assignee) : undefined
    const labelQuery = (extra: string[] = []): Record<string, string> => {
      const all = [...extra, ...labels]
      return {
        ...(all.length > 0 ? { labels: all.join(',') } : {}),
        ...(login !== undefined ? { assignee: login } : {}),
      }
    }
    // GitHub narrows the read server-side; the explicit membership check
    // keeps "ready when the user is one of several assignees" independent of
    // that, and drops issues before hydration reads their blockers.
    const listIssues = async (
      operation: string,
      query: Record<string, string>,
      remember: boolean,
    ): Promise<GitHubIssue[]> => {
      const issues = await this.listIssues(operation, query, remember)
      if (login === undefined) return issues
      const wanted = login.toLowerCase()
      return issues.filter((issue) =>
        (issue.assignees ?? []).some((assignee) => assignee.login.toLowerCase() === wanted),
      )
    }
    if (criteria.state === undefined)
      return this.listing(
        await listIssues('list', { state: 'all', ...labelQuery() }, false),
        () => true,
        false,
        true,
      )
    const wanted = criteria.state
    const holds = (ticket: Ticket) => holdsState(ticket.state, wanted)
    if (
      holdsState(wanted, this.lifecycle.done) ||
      holdsState(wanted, rejectedStateOf(this.lifecycle))
    )
      return this.listing(
        await listIssues('list', { state: 'closed', ...labelQuery() }, false),
        holds,
        false,
        true,
      )
    if (holdsState(wanted, this.lifecycle.triage))
      return this.listing(
        await listIssues('list', { state: 'open', ...labelQuery() }, false),
        holds,
        false,
        true,
      )
    // A label state: the ready listing is the recurring dispatcher read, so
    // it alone is remembered, oldest first for a stable order. It alone also
    // confirms a zero dependency summary, since it feeds claim decisions.
    const recurring = holdsState(wanted, this.lifecycle.ready)
    const listing = await this.listing(
      await listIssues(
        'listReady',
        {
          state: 'open',
          sort: 'created',
          direction: 'asc',
          ...labelQuery([stateLabel(wanted)]),
        },
        recurring,
      ),
      holds,
      recurring,
      !recurring,
    )
    if (!recurring || login === undefined) return listing
    return {
      tickets: listing.tickets,
      diagnostics: [...listing.diagnostics, ...(await this.unassignedReady(wanted, labels, login))],
    }
  }

  /**
   * Ready issues no `readyAssignee` read can see because nobody is assigned:
   * one remembered `assignee=none` listing, never hydrated. It only reports;
   * a failure becomes a diagnostic and leaves the source cooldown as it was,
   * so assigned tickets are still listed and claimed.
   */
  private async unassignedReady(state: string, labels: string[], login: string): Promise<string[]> {
    const failed = (reason: string) => [
      `github tickets: could not check ready issues for a missing assignee (${reason}); assigned ready issues are unaffected`,
    ]
    const rateLimited = (resetAt: number) =>
      failed(`rate limited until ${new Date(resetAt).toISOString()}`)
    if (this.unassignedCooldownUntil !== undefined) {
      if (this.now() < this.unassignedCooldownUntil)
        return rateLimited(this.unassignedCooldownUntil)
      this.unassignedCooldownUntil = undefined
    }
    const prior = this.cooldown
    let issues: GitHubIssue[]
    try {
      issues = await this.listIssues(
        'listReadyUnassigned',
        {
          state: 'open',
          sort: 'created',
          direction: 'asc',
          labels: [stateLabel(state), ...labels].join(','),
          assignee: 'none',
        },
        true,
      )
    } catch (error) {
      this.cooldown = prior
      if (error instanceof TicketSourceRateLimitError) {
        this.unassignedCooldownUntil = error.resetAt
        return rateLimited(error.resetAt)
      }
      return failed(message(error))
    }
    const required = labels.map((label) => label.toLowerCase())
    const numbers = issues
      .filter((issue) => {
        if (issue.state !== 'open' || (issue.assignees ?? []).length > 0) return false
        const current = issueState(issue, this.lifecycle)
        if ('malformed' in current || !holdsState(current.state, state)) return false
        const held = ticketLabelsOf(issue).map((label) => label.toLowerCase())
        return required.every((label) => held.includes(label))
      })
      .map((issue) => issue.number)
      .sort((a, b) => a - b)
    const diagnostics = numbers
      .slice(0, UNASSIGNED_REPORT_LIMIT)
      .map(
        (number) =>
          `github #${number}: ready but unassigned — [tickets].readyAssignee claims only issues assigned to ${login}; assign it to make it claimable`,
      )
    const more = numbers.length - UNASSIGNED_REPORT_LIMIT
    if (more > 0)
      diagnostics.push(
        `github: ${more} more ready issues are unassigned and unclaimed — assign them to make them claimable`,
      )
    return diagnostics
  }

  private async listing(
    issues: GitHubIssue[],
    keep: (ticket: Ticket) => boolean,
    remember: boolean,
    trustEmptySummary: boolean,
  ): Promise<TicketListing> {
    const parents = new Map(issues.map((issue) => [issue.number, issue]))
    const parentReads = new Map<number, Promise<GitHubIssue | null>>()
    return this.collect(issues, keep, { remember, parents, parentReads, trustEmptySummary })
  }

  private async collect(
    issues: GitHubIssue[],
    keep: (ticket: Ticket) => boolean,
    opts: HydrateOptions,
  ): Promise<TicketListing> {
    const tickets: Ticket[] = []
    const diagnostics: string[] = []
    for (const issue of issues) {
      const hydrated = await this.hydrate(issue, opts)
      diagnostics.push(...hydrated.diagnostics)
      if (!hydrated.listed || !keep(hydrated.ticket)) continue
      tickets.push({ ...hydrated.ticket, blockersResolved: hydrated.blockersResolved })
    }
    return { tickets, diagnostics }
  }

  /**
   * The tickets targeting one node, read from the node's side: the node
   * issue, then (unless its summary counts none) its paginated sub-issues,
   * all conditional. Every local sub-issue of a node targets it, so this
   * equals `listAll` filtered by target at a cost that follows the node's
   * children, not the repository.
   */
  async listTargeting(nodeId: string): Promise<TicketListing> {
    const empty: TicketListing = { tickets: [], diagnostics: [] }
    const number = parseIssueId(nodeId)
    if (number === null) return empty
    const read = await this.readIssue('listTargeting', number, true)
    if (read === null || !isNode(read.issue)) return empty
    if (read.issue.sub_issues_summary?.total === 0) return empty
    const children = (await this.subIssues('listTargeting', number, true)).filter((child) =>
      this.isLocalChild(child),
    )
    return this.collect(children, () => true, { remember: true, target: String(number) })
  }

  /** Every sub-issue of issue `number`, exhausting pagination. */
  private async subIssues(
    operation: string,
    number: number,
    remember: boolean,
  ): Promise<GitHubIssue[]> {
    const issues: GitHubIssue[] = []
    let page: string | undefined = '1'
    while (page !== undefined) {
      const response = await this.must(
        operation,
        'GET',
        this.path(`/issues/${number}/sub_issues`),
        {
          query: { per_page: PAGE, page },
          remember,
        },
      )
      for (const json of z.array(z.unknown()).parse(response.json))
        issues.push(this.parseIssue(operation, json))
      page = nextPage(response.link)
    }
    return issues
  }

  async dependencyStates(ids: string[]): Promise<DependencyState[]> {
    const results: DependencyState[] = []
    for (const id of ids) {
      const foreign = /^([^/\s#]+\/[^/\s#]+)#([1-9][0-9]*)$/.exec(id)
      if (foreign && foreign[1]!.toLowerCase() !== this.fullName.toLowerCase()) {
        // GitHub allows cross-repository dependencies; they never resolve here.
        results.push({ id, exists: true, resolved: false, blockedBy: [] })
        continue
      }
      const number = foreign ? Number(foreign[2]) : parseIssueId(id)
      const read = number === null ? null : await this.readIssue('dependencyStates', number, true)
      if (read === null) {
        results.push({ id, exists: false, resolved: false, blockedBy: [] })
        continue
      }
      const { ticket } = await this.hydrate(read.issue, {
        remember: true,
        resolveTarget: false,
        ...etagOf(read),
      })
      results.push({
        id,
        exists: true,
        resolved: ticket.resolved,
        ...(ticket.state !== undefined ? { state: ticket.state } : {}),
        blockedBy: ticket.blockedBy ?? [],
      })
    }
    return results
  }

  // ── Claim and projections ─────────────────────────────────────────────────

  /**
   * Claim-before-launch (SPEC §12): a fresh, unconditional read re-checks the
   * issue is open, in the ready state and carries every ready label; then a
   * fresh, unconditional read of the dependency list refuses an unresolved
   * blocker the caller's dependency check did not evaluate, because GitHub's
   * dependency summary lags its edges. Only then does the ready label become
   * the claimed one. The pair is not transactional, which the single-writer
   * dispatcher (§12) makes acceptable.
   */
  async claim(id: string, opts: TicketClaimOptions = {}): Promise<boolean> {
    const number = parseIssueId(id)
    if (number === null) return false
    const read = await this.readIssue('claim', number, false)
    if (read === null) return false
    const { issue } = read
    if (issue.state !== 'open') return false
    const current = issueState(issue, this.lifecycle)
    if ('malformed' in current || !holdsState(current.state, this.lifecycle.ready)) return false
    const labels = ticketLabelsOf(issue).map((label) => label.toLowerCase())
    if (!this.readyLabels.every((label) => labels.includes(label.toLowerCase()))) return false
    if (needsReopenCheck(issue)) {
      const verdict = await this.reopenCheck(issue, true, read.etag)
      if (verdict === 'stale') await this.heal(issue)
      if (verdict !== 'fresh') return false
    }
    const blockers = await this.blockers(issue, false)
    const evaluated = new Set(opts.blockedBy ?? [])
    const added = blockers.unresolved.filter((blocker) => !evaluated.has(blocker))
    if (added.length > 0) throw new TicketClaimBlockedError(this.name, String(number), added)
    await this.ensureLabels('claim', [stateLabel(this.lifecycle.doing)])
    await this.patchIssue('claim', number, {
      labels: [
        ...labelNames(issue).filter((name) => !isStateLabel(name)),
        stateLabel(this.lifecycle.doing),
      ],
    })
    return true
  }

  async comment(id: string, body: string): Promise<void> {
    const number = parseIssueId(id)
    const response =
      number === null
        ? null
        : await this.request('comment', 'POST', this.path(`/issues/${number}/comments`), {
            body: { body },
            missing: true,
          })
    if (response === null) throw new Error(`github comment: unknown ticket "${id}"`)
  }

  async transition(id: string, state: string): Promise<void> {
    const number = parseIssueId(id)
    if (number === null) throw new Error(`github transition: unknown ticket "${id}"`)
    const target = await this.resolveTarget('transition', state)
    const read = await this.readIssue('transition', number, false)
    if (read === null) throw new Error(`github transition: unknown ticket "${id}"`)
    await this.applyState('transition', read.issue, target)
  }

  /**
   * Put an issue in `state`. Reopening into a label state strips state labels
   * on the reopen and adds the target label in a second write, so a `labeled`
   * event always follows the `reopened` one and the label reads as fresh.
   */
  private async applyState(operation: string, issue: GitHubIssue, state: string): Promise<void> {
    const write = writeForState(state, this.lifecycle, labelNames(issue))
    const target = write.labels.filter(isStateLabel)
    await this.ensureLabels(operation, target)
    if (write.state === 'closed') {
      // GitHub ignores state_reason unless the state changes, so a closed
      // issue whose completion differs from the target's is reopened first.
      const completed = write.state_reason === 'completed'
      if (issue.state === 'closed' && isClosedCompleted(issue) !== completed)
        await this.patchIssue(operation, issue.number, {
          state: 'open',
          labels: write.labels,
        })
      await this.patchIssue(operation, issue.number, {
        state: 'closed',
        state_reason: write.state_reason,
        labels: write.labels,
      })
      return
    }
    const kept = write.labels.filter((name) => !isStateLabel(name))
    const reopening = issue.state === 'closed'
    const relabel =
      issue.state === 'open' &&
      needsReopenCheck(issue) &&
      target.some((name) =>
        stateLabelsOf(issue).some((held) => held.toLowerCase() === name.toLowerCase()),
      )
    if (reopening || relabel) {
      await this.patchIssue(operation, issue.number, {
        ...(reopening ? { state: 'open' } : {}),
        labels: kept,
      })
      if (target.length > 0)
        await this.patchIssue(operation, issue.number, { labels: write.labels })
      return
    }
    const before = labelNames(issue)
      .map((name) => name.toLowerCase())
      .sort()
    const after = write.labels.map((name) => name.toLowerCase()).sort()
    if (before.join('\n') === after.join('\n')) return
    await this.patchIssue(operation, issue.number, { labels: write.labels })
  }

  // ── Create ────────────────────────────────────────────────────────────────

  async create(draft: TicketDraft, opts: TicketCreateOptions = {}): Promise<Ticket> {
    if (opts.requestedId !== undefined) throw new Error('github does not support requested ids')
    let labels: string[]
    try {
      labels = effectiveLabels(draft.kind, draft.labels, []) ?? []
    } catch (error) {
      throw new Error(
        `github create: ticket "${draft.title}": ${message(error)} — nothing was written`,
      )
    }
    this.refuseManagedLabels('create', labels)
    const links = mergeIssueLinks(normalizeIssueLinks(draft.issueLinks ?? []))
    const blockedBy = [...new Set(draft.blockedBy ?? [])]
    for (const blocker of blockedBy)
      if (parseIssueId(blocker) === null)
        throw new Error(
          `github create: blocker "${blocker}" is not an issue number in ${this.fullName} — nothing was written`,
        )
    const key = opts.idempotencyKey
    let reservedAt: number | undefined
    if (key !== undefined) {
      if (!validCreationKey(key))
        throw new Error(
          `github create: creation key "${key}" must be 1-200 letters, digits, dots, colons, underscores or hyphens`,
        )
      reservedAt =
        opts.idempotencyKeyReservedAt === undefined
          ? Number.NaN
          : Date.parse(opts.idempotencyKeyReservedAt)
      if (!Number.isFinite(reservedAt)) throw new TicketCreationKeyReservationRequired()
    }
    const requested = [
      ...(draft.assignees ?? []),
      ...(opts.readyAssignee !== undefined ? [opts.readyAssignee] : []),
    ]
    const assignees = requested.length === 0 ? [] : await this.resolveAssignees('create', requested)
    const state = await this.resolveTarget('create', opts.state ?? this.lifecycle.create)
    const target =
      draft.target === undefined || draft.target === null
        ? undefined
        : await this.validateTarget('create', undefined, draft.title, draft.target)
    if (labels.includes(NODE_LABEL)) await this.ensureNodeLabel('create')
    const write = writeForState(state, this.lifecycle, [...labels, ...links.map(linkLabel)])
    if (key !== undefined && reservedAt !== undefined) {
      const adopted = await this.findByCreationKey(key, reservedAt)
      if (adopted !== undefined) return this.adopt(adopted, blockedBy, assignees, labels)
    }
    // A closing create state opens the issue without a state label and
    // closes it as a follow-up. A ready-bound create with blockers opens
    // staged in triage and moves to ready only after every blocker is
    // recorded, so no dispatcher can claim it unblocked.
    const initial = this.stagesCreate(state, blockedBy)
      ? write.labels.filter((name) => !isStateLabel(name))
      : write.labels
    await this.ensureLabels('create', initial)
    const intent: CreationIntent = {
      state,
      issueLinks: links,
      blockedBy,
      ...(target !== undefined ? { target } : {}),
    }
    const response = await this.must('create', 'POST', this.path('/issues'), {
      body: {
        title: draft.title,
        body: key === undefined ? draft.body : encodeCreationMarker(draft.body, key, intent),
        labels: initial,
        ...(assignees.length > 0 ? { assignees } : {}),
      },
    })
    const issue = this.parseIssue('create', response.json)
    const held = labelNames(issue).map((name) => name.toLowerCase())
    if (!initial.every((name) => held.includes(name.toLowerCase())))
      throw new Error(
        `github create: token lacks push access; labels were dropped on #${issue.number} (${issue.html_url})`,
      )
    // GitHub silently drops assignees the token may not set. A keyed create's
    // marker stays pending, so a retry adopts this issue and reconciles them.
    const dropped = missingAssignees(issue, assignees)
    if (dropped.length > 0)
      throw new Error(
        `github create: #${issue.number} (${issue.html_url}) was created but is unassigned — GitHub dropped assignee(s) ${dropped.join(', ')}; the token needs push access to assign`,
      )
    return this.finishCreate(issue, intent, key, false)
  }

  /**
   * The issue a creation key opened, among issues created since the key's
   * reservation (less clock skew), through the consistent list endpoint
   * newest first; search lags writes. The first call scans back to the floor
   * and indexes every marker it sees. Later calls with the same or a later
   * floor page newest first only down to the newest issue already indexed:
   * issue numbers increase with creation, so nothing is missed, whoever
   * created it. An import of N tickets therefore costs one scan plus one list
   * page per create, not N full scans. A hit is re-read, because a follow-up
   * may have rewritten its marker since it was indexed.
   */
  private async findByCreationKey(
    key: string,
    reservedAt: number,
  ): Promise<GitHubIssue | undefined> {
    const floor = reservedAt - CREATION_SCAN_SKEW_MS
    const scan =
      this.creationScan !== undefined && this.creationScan.floor <= floor
        ? this.creationScan
        : { floor, newest: 0, keys: new Map<string, number>() }
    let newest = scan.newest
    let page: string | undefined = '1'
    scanning: while (page !== undefined) {
      const response = await this.must('create', 'GET', this.path('/issues'), {
        query: {
          state: 'all',
          sort: 'created',
          direction: 'desc',
          per_page: PAGE,
          page,
        },
      })
      for (const json of z.array(z.unknown()).parse(response.json)) {
        const issue = this.parseIssue('create', json)
        if (issue.number <= scan.newest) break scanning
        newest = Math.max(newest, issue.number)
        if (issue.pull_request !== undefined) continue
        if (issue.created_at !== undefined && Date.parse(issue.created_at) < scan.floor)
          break scanning
        const marker = splitCreationMarker(issue.body).marker?.key
        if (marker !== undefined && !scan.keys.has(marker)) scan.keys.set(marker, issue.number)
      }
      page = nextPage(response.link)
    }
    scan.newest = newest
    this.creationScan = scan
    const number = scan.keys.get(key)
    if (number === undefined) return undefined
    const read = await this.readIssue('create', number, false)
    if (read === null || splitCreationMarker(read.issue.body).marker?.key !== key) {
      scan.keys.delete(key)
      return undefined
    }
    return read.issue
  }

  /** A retry found the issue its key opened. Missing requested assignees and
   * ticket labels are added first, keeping everything the issue holds. A
   * pending marker finishes the first attempt's recorded
   * intent; a plain one reconciles only missing blockers from this retry, as
   * Linear does. */
  private async adopt(
    found: GitHubIssue,
    retryBlockers: string[],
    assignees: string[],
    labels: string[],
  ): Promise<Ticket> {
    let issue = found
    if (missingAssignees(issue, assignees).length > 0) {
      const held = assigneeLogins(issue)
      issue = await this.patchIssue('create', issue.number, {
        assignees: [...held, ...missingAssignees(issue, assignees)],
      })
    }
    const heldLabels = labelNames(issue)
    const missingLabels = labels.filter(
      (name) => !heldLabels.some((label) => label.toLowerCase() === name.toLowerCase()),
    )
    if (missingLabels.length > 0) {
      await this.ensureLabels('create', missingLabels)
      issue = await this.patchIssue('create', issue.number, {
        labels: [...heldLabels, ...missingLabels],
      })
    }
    const marker = splitCreationMarker(issue.body).marker!
    if (marker.pending !== undefined)
      return this.finishCreate(issue, marker.pending, marker.key, true)
    if (retryBlockers.length > 0) await this.recordBlockers(issue, retryBlockers, true, true)
    return this.fresh('create', issue.number)
  }

  /** Whether a create into `state` with `blockedBy` opens staged in triage:
   * the ready state is the one a dispatcher claims from. */
  private stagesCreate(state: string, blockedBy: readonly string[]): boolean {
    return blockedBy.length > 0 && holdsState(state, this.lifecycle.ready)
  }

  /**
   * The create's follow-ups, shared by a first attempt and a recovery so both
   * run the same idempotent steps: the closure, any missing link labels, the
   * target, the blockers, a staged create's deferred ready state, then the
   * marker rewritten to its plain (complete) form.
   */
  private async finishCreate(
    issue: GitHubIssue,
    intent: CreationIntent,
    key: string | undefined,
    adopting: boolean,
  ): Promise<Ticket> {
    let current = issue
    const write = intent.state === '' ? undefined : writeForState(intent.state, this.lifecycle, [])
    if (write?.state === 'closed' && current.state === 'open') {
      // A recovery never undoes a person's reopen: close only an issue that
      // has never been closed.
      const neverClosed = !adopting || (await this.closedEvents(current.number)) === 0
      if (neverClosed)
        current = await this.patchIssue('create', current.number, {
          state: 'closed',
          state_reason: write.state_reason,
          labels: labelNames(current).filter((name) => !isStateLabel(name)),
        })
    }
    if (adopting) {
      const wanted = linkLabelsFor(current.number, intent.issueLinks)
      const held = labelNames(current)
      const missing = wanted.filter(
        (name) => !held.some((label) => label.toLowerCase() === name.toLowerCase()),
      )
      if (missing.length > 0) {
        await this.ensureLabels('create', missing)
        current = await this.patchIssue('create', current.number, { labels: [...held, ...missing] })
      }
    }
    if (intent.target !== undefined)
      await this.recordTarget(current, intent.target, adopting, key !== undefined)
    const staged = this.stagesCreate(intent.state, intent.blockedBy)
    if (intent.blockedBy.length > 0)
      await this.recordBlockers(current, intent.blockedBy, adopting, key !== undefined, staged)
    // A recovery publishes only an issue still staged (open, no state label);
    // one a person has moved since is left alone.
    if (staged && current.state === 'open' && stateLabelsOf(current).length === 0)
      await this.publishStaged(current, intent.state, key !== undefined)
    if (key !== undefined) {
      const { body } = splitCreationMarker(current.body)
      await this.patchIssue('create', current.number, { body: encodeCreationMarker(body, key) })
    }
    return this.fresh('create', current.number)
  }

  private async closedEvents(number: number): Promise<number> {
    const data = await this.graphql<{
      repository: { issue: { timelineItems: { totalCount: number } } | null } | null
    }>(
      'create',
      'query ClosedEvents($owner: String!, $name: String!, $number: Int!) { repository(owner: $owner, name: $name) { issue(number: $number) { timelineItems(itemTypes: [CLOSED_EVENT], first: 1) { totalCount } } } }',
      { owner: this.owner, name: this.repo, number },
    )
    return data.repository?.issue?.timelineItems.totalCount ?? 0
  }

  /** Move a staged create into its intended ready state once every blocker
   * is recorded. A failure says the issue exists, with its blockers, and was
   * left in triage. */
  private async publishStaged(
    issue: GitHubIssue,
    state: string,
    retryableByKey: boolean,
  ): Promise<void> {
    try {
      await this.applyState('create', issue, state)
    } catch (error) {
      throw new Error(
        `github create: ticket "${issue.number}" ${retryableByKey ? 'already exists' : 'was created'} at ${issue.html_url} ` +
          `and every blocker was recorded, but it was left in ${this.lifecycle.triage} instead of ${state}. ` +
          (retryableByKey
            ? 'Retry with the same creation key; GitHub will adopt this ticket and finish only what is missing. '
            : `Do not rerun ticket creation; move it with \`ab ticket move ${issue.number} ${state}\`. `) +
          `Underlying failure: ${message(error)}`,
        { cause: error },
      )
    }
  }

  /** Record blockers on a created issue. Every failure says the issue exists,
   * and which blockers were and were not recorded, so a retry adopts it
   * rather than duplicating it. A staged create says it was left in triage. */
  private async recordBlockers(
    issue: GitHubIssue,
    requested: string[],
    readExisting: boolean,
    retryableByKey: boolean,
    staged = false,
  ): Promise<void> {
    const recorded: string[] = []
    try {
      if (readExisting) recorded.push(...(await this.blockers(issue, false)).ids)
      for (const blocker of requested) {
        if (recorded.includes(blocker)) continue
        await this.postBlocker('create', issue.number, blocker)
        recorded.push(blocker)
      }
    } catch (error) {
      // A staged create always says the issue exists: it is not where the
      // caller asked for it.
      if (
        error instanceof TicketSourceRateLimitError &&
        recorded.length === 0 &&
        !retryableByKey &&
        staged === false
      )
        throw error
      const unrecorded = requested.filter((id) => !recorded.includes(id))
      const ready = staged ? this.lifecycle.ready : undefined
      throw new Error(
        `github create: ticket "${issue.number}" ${retryableByKey ? 'already exists' : 'was created'} at ${issue.html_url}, ` +
          'but its blockers were not all recorded. ' +
          `Blockers recorded: ${blockerList(requested.filter((id) => recorded.includes(id)))}. ` +
          `Blockers not recorded: ${blockerList(unrecorded)}. ` +
          (ready !== undefined
            ? `It was left in ${this.lifecycle.triage} instead of ${ready} so no dispatcher claims it. `
            : '') +
          (retryableByKey
            ? 'Retry with the same creation key; GitHub will adopt this ticket and finish only what is missing. '
            : ready !== undefined
              ? `Do not rerun ticket creation; repair the blockers on the existing ticket, then move it with \`ab ticket move ${issue.number} ${ready}\`. `
              : 'Do not rerun ticket creation; repair the blockers on the existing ticket. ') +
          `Underlying failure: ${message(error)}`,
        { cause: error },
      )
    }
  }

  /** Make a created issue a sub-issue of its target. A recovery leaves a
   * parent a person has set since alone, and revalidates the recorded target
   * before writing it, since the target may have changed since the first
   * attempt. A failure says the issue exists, so a retry adopts it rather
   * than duplicating it. */
  private async recordTarget(
    issue: GitHubIssue,
    target: string,
    adopting: boolean,
    retryableByKey: boolean,
  ): Promise<void> {
    const parent = parentOf(issue)
    if (parent !== undefined && (adopting || this.localParent(issue) === Number(target))) return
    if (adopting) {
      try {
        await this.checkTarget('create', String(issue.number), target)
      } catch (error) {
        throw new Error(
          `github create: ticket "${issue.number}" already exists at ${issue.html_url}, ` +
            `but its recorded target #${target} is no longer valid, so it was not recorded: ${message(error)}. ` +
            `Make #${target} a node again and retry with the same creation key, or choose a target with \`ab ticket update ${issue.number} --target <node>\`.`,
          { cause: error },
        )
      }
    }
    try {
      await this.setParent('create', issue, Number(target), false)
    } catch (error) {
      throw new Error(
        `github create: ticket "${issue.number}" ${retryableByKey ? 'already exists' : 'was created'} at ${issue.html_url}, ` +
          `but its target #${target} was not recorded. ` +
          (retryableByKey
            ? 'Retry with the same creation key; GitHub will adopt this ticket and finish only what is missing. '
            : `Do not rerun ticket creation; set it with \`ab ticket update ${issue.number} --target ${target}\`. `) +
          `Underlying failure: ${message(error)}`,
        { cause: error },
      )
    }
  }

  private async fresh(operation: string, number: number): Promise<Ticket> {
    const ticket = await this.readTicket(operation, number)
    if (ticket === null) throw new Error(`github ${operation}: issue #${number} disappeared`)
    return ticket
  }

  /** A fresh, unconditional read of a ticket, or `null` when there is none. */
  private async readTicket(operation: string, number: number | null): Promise<Ticket | null> {
    const read = number === null ? null : await this.readIssue(operation, number, false)
    if (read === null) return null
    return (await this.hydrate(read.issue, { remember: false })).ticket
  }

  // ── Integration tree ──────────────────────────────────────────────────────

  /** The shared target checks (exists, is a node, no cycle) over fresh reads;
   * returns the canonical target id. */
  private async validateTarget(
    operation: string,
    id: string | undefined,
    name: string,
    target: string,
  ): Promise<string> {
    try {
      return await this.checkTarget(operation, id, target)
    } catch (error) {
      throw new Error(
        `github ${operation}: ticket "${name}": ${message(error)} — nothing was written`,
        {
          cause: error,
        },
      )
    }
  }

  private async checkTarget(
    operation: string,
    id: string | undefined,
    target: string,
  ): Promise<string> {
    const canonical = await validateTicketTree(
      {
        name: this.name,
        get: (ticket) => this.readTicket(operation, parseIssueId(ticket)),
        listAll: () => this.listAll(),
      },
      id,
      { target },
    )
    return canonical as string
  }

  /** A node keeps its kind while any local sub-issue targets it; the node's
   * own sub-issue list, fully paginated, says whether one does. */
  private async refuseDemotion(operation: string, id: string, issue: GitHubIssue): Promise<void> {
    if (issue.sub_issues_summary?.total === 0) return
    const child = (await this.subIssues(operation, issue.number, false)).find((sub) =>
      this.isLocalChild(sub),
    )
    if (child !== undefined)
      throw new Error(
        `github ${operation}: cannot change node ${id} to work: ticket ${child.number} targets it — nothing was written`,
      )
  }

  /** The repository's `node` label, created on demand. GitHub label names are
   * unique ignoring case, so a label cased otherwise would stand in for it
   * and every node would read as work: that is refused. */
  private async ensureNodeLabel(operation: string): Promise<void> {
    const label = await this.readLabel(operation, NODE_LABEL, true)
    if (label === null) {
      await this.createLabel(operation, NODE_LABEL, NODE_LABEL_DESCRIPTION)
      return
    }
    if (label.name !== NODE_LABEL)
      throw new Error(
        `github ${operation}: repository label "${label.name}" stands in for the ${NODE_LABEL} label; rename it to "${NODE_LABEL}" on GitHub — nothing was written`,
      )
  }

  /** Make `child` a sub-issue of issue `target`. GitHub answers 422 both for
   * an existing relation and for a refused one (the child cap, the depth
   * limit); only the child's parent, read back, says the write already holds. */
  private async setParent(
    operation: string,
    child: GitHubIssue,
    target: number,
    replace: boolean,
  ): Promise<void> {
    try {
      await this.must(operation, 'POST', this.path(`/issues/${target}/sub_issues`), {
        body: { sub_issue_id: child.id, ...(replace ? { replace_parent: true } : {}) },
      })
    } catch (error) {
      if (statusOf(error) !== 422) throw error
      const read = await this.readIssue(operation, child.number, false)
      if (read === null || this.localParent(read.issue) !== target) throw error
    }
  }

  private async clearParent(operation: string, child: GitHubIssue, parent: number): Promise<void> {
    try {
      await this.must(operation, 'DELETE', this.path(`/issues/${parent}/sub_issue`), {
        body: { sub_issue_id: child.id },
      })
    } catch (error) {
      if (statusOf(error) !== 404) throw error
    }
  }

  // ── Grooming writes ───────────────────────────────────────────────────────

  async update(id: string, patch: TicketUpdate): Promise<void> {
    const validated = validateTicketUpdate(patch)
    const number = parseIssueId(id)
    if (number === null) throw new Error(`github update: unknown ticket "${id}"`)
    if (validated.labels !== undefined) this.refuseManagedLabels('update', validated.labels)
    const links =
      validated.issueLinks === undefined ? undefined : mergeIssueLinks(validated.issueLinks)
    if (links?.some((link) => link.issue === number && link.intent === 'refs'))
      throw new Error(
        `github update: ticket "${id}" is issue #${number}, which it always closes; it cannot also only refer to it — nothing was written`,
      )
    const read = await this.readIssue('update', number, false)
    if (read === null) throw new Error(`github update: unknown ticket "${id}"`)
    const { issue } = read
    const held = labelNames(issue)
    // Every kind and target check runs before any write.
    let ticketLabels = validated.labels
    let parentWrite: { set: number; replace: boolean } | { clear: number } | undefined
    if (
      validated.kind !== undefined ||
      validated.target !== undefined ||
      validated.labels !== undefined
    ) {
      try {
        ticketLabels = effectiveLabels(validated.kind, validated.labels, ticketLabelsOf(issue))
      } catch (error) {
        throw new Error(`github update: ticket "${id}": ${message(error)} — nothing was written`)
      }
      const currentKind = isNode(issue) ? 'node' : 'work'
      const effectiveKind =
        ticketLabels === undefined
          ? currentKind
          : ticketLabels.includes(NODE_LABEL)
            ? 'node'
            : 'work'
      if (currentKind === 'node' && effectiveKind === 'work')
        await this.refuseDemotion('update', id, issue)
      if (validated.target !== undefined) {
        const parent = parentOf(issue)
        const local = this.localParent(issue)
        const parentIssue =
          local === undefined ? null : await this.readIssue('update', local, false)
        const parentIsNode = parentIssue !== null && isNode(parentIssue.issue)
        if (validated.target === null) {
          // A grouping parent is no target, so there is nothing to clear.
          if (parentIsNode) parentWrite = { clear: local! }
        } else {
          const canonical = Number(await this.validateTarget('update', id, id, validated.target))
          if (parent !== undefined && !parentIsNode) {
            const named = local !== undefined ? `#${local}` : `${parent.repo}#${parent.number}`
            throw new Error(
              `github update: ticket "${id}" is a sub-issue of ${named}, which is not a node; remove it from ${named} or label ${named} ${NODE_LABEL} on GitHub — nothing was written`,
            )
          }
          if (local !== canonical) parentWrite = { set: canonical, replace: parentIsNode }
        }
      }
    }
    const assignees =
      validated.assignees === undefined
        ? undefined
        : await this.resolveAssignees('update', validated.assignees)
    // The first write: every refusal above, assignees included, writes nothing.
    if (ticketLabels?.includes(NODE_LABEL) && !held.includes(NODE_LABEL))
      await this.ensureNodeLabel('update')
    const body: Record<string, unknown> = {}
    if (validated.title !== undefined) body.title = validated.title
    if (validated.body !== undefined) {
      const { body: stored } = splitCreationMarker(issue.body)
      const marker = (issue.body ?? '').slice(stored.length)
      body.body = validated.body + marker
    }
    if (ticketLabels !== undefined || links !== undefined) {
      const labels = [
        ...(ticketLabels ?? held.filter((name) => !isStateLabel(name) && !isLinkLabel(name))),
        ...held.filter(isStateLabel),
        ...(links === undefined ? held.filter(isLinkLabel) : linkLabelsFor(number, links)),
      ]
      await this.ensureLabels('update', labels)
      body.labels = [...new Set(labels)]
    }
    if (assignees !== undefined) body.assignees = assignees
    const fields = Object.keys(body)
    if (fields.length > 0) await this.patchIssue('update', number, body)
    if (parentWrite === undefined) return
    try {
      if ('set' in parentWrite)
        await this.setParent('update', issue, parentWrite.set, parentWrite.replace)
      else await this.clearParent('update', issue, parentWrite.clear)
    } catch (error) {
      if (fields.length === 0) throw error
      const change = 'set' in parentWrite ? `target #${parentWrite.set}` : 'target removal'
      throw new Error(
        `github update: ticket "${id}" had ${fields.join(', ')} applied, but its ${change} was not recorded; rerun the target change. Underlying failure: ${message(error)}`,
        { cause: error },
      )
    }
  }

  async addBlocker(id: string, blockerId: string): Promise<void> {
    const number = parseIssueId(id)
    const target = number === null ? null : await this.readIssue('addBlocker', number, false)
    if (target === null) throw new Error(`github addBlocker: unknown ticket "${id}"`)
    const blocker = parseIssueId(blockerId)
    if (blocker === number || id === blockerId)
      throw new Error(`github addBlocker: ticket "${id}" cannot block itself`)
    if (blocker === null)
      throw new Error(
        `github addBlocker: unknown blocker "${blockerId}" — blockers are issue numbers in ${this.fullName}; add cross-repository dependencies on GitHub`,
      )
    const existing = await this.blockers(target.issue, false)
    if (existing.ids.includes(String(blocker))) return
    await this.postBlocker('addBlocker', number!, String(blocker))
  }

  private async postBlocker(operation: string, number: number, blockerId: string): Promise<void> {
    const blockerNumber = parseIssueId(blockerId)
    const blocker =
      blockerNumber === null ? null : await this.readIssue(operation, blockerNumber, false)
    if (blocker === null) throw new Error(`github ${operation}: unknown blocker "${blockerId}"`)
    if (blocker.issue.number === number)
      throw new Error(`github ${operation}: ticket "${number}" cannot block itself`)
    try {
      await this.must(operation, 'POST', this.path(`/issues/${number}/dependencies/blocked_by`), {
        body: { issue_id: blocker.issue.id },
      })
    } catch (error) {
      // GitHub answers 422 both for an existing dependency and for a refused
      // one; only the edge itself, read back, says the retry already holds.
      if (statusOf(error) !== 422) throw error
      if (!(await this.holdsBlocker(operation, number, blocker.issue.id))) throw error
    }
  }

  /** Whether issue `number` is blocked by the issue with database id `id`,
   * read unconditionally from the dependency list. */
  private async holdsBlocker(operation: string, number: number, id: number): Promise<boolean> {
    let page: string | undefined = '1'
    while (page !== undefined) {
      const response = await this.must(
        operation,
        'GET',
        this.path(`/issues/${number}/dependencies/blocked_by`),
        { query: { per_page: PAGE, page } },
      )
      for (const json of z.array(z.unknown()).parse(response.json))
        if (this.parseIssue(operation, json).id === id) return true
      page = nextPage(response.link)
    }
    return false
  }

  async removeBlocker(id: string, blockerId: string): Promise<void> {
    const number = parseIssueId(id)
    const target = number === null ? null : await this.readIssue('removeBlocker', number, false)
    if (target === null) throw new Error(`github removeBlocker: unknown ticket "${id}"`)
    const existing = await this.blockers(target.issue, false)
    const index = existing.ids.indexOf(
      parseIssueId(blockerId) === null ? blockerId : String(parseIssueId(blockerId)),
    )
    if (index < 0) return
    const blocker = existing.issues[index]!
    try {
      await this.must(
        'removeBlocker',
        'DELETE',
        this.path(`/issues/${number}/dependencies/blocked_by/${blocker.id}`),
      )
    } catch (error) {
      if (statusOf(error) !== 404) throw error
    }
  }

  // ── States and counts ─────────────────────────────────────────────────────

  async listStates(): Promise<TicketStateInfo[]> {
    const counts = await this.readCounts({ open: true, closed: true, labels: true })
    const names = [...counts.names]
    const ordered = orderStates(names, this.lifecycleOrder())
    return ordered.map((name) => ({
      name,
      tickets: counts.count(name),
      ...(counts.about.get(name) !== undefined ? { about: counts.about.get(name)! } : {}),
    }))
  }

  async countStates(names: readonly string[]): Promise<TicketStateCount[]> {
    const rejected = rejectedStateOf(this.lifecycle)
    const closedOnly = names.every(
      (name) => holdsState(name, this.lifecycle.done) || holdsState(name, rejected),
    )
    const triage = names.some((name) => holdsState(name, this.lifecycle.triage))
    const closed = names.some(
      (name) => holdsState(name, this.lifecycle.done) || holdsState(name, rejected),
    )
    if (names.length === 0) return []
    const counts = await this.readCounts({ open: triage, closed, labels: !closedOnly })
    return matchStateNames(names, counts.names).map((name) => ({
      name,
      tickets: counts.count(name),
    }))
  }

  /**
   * One fresh GraphQL request (plus one per further 100 `autobuild:` labels)
   * whose fields are bounded counts: open and closed totals, each state
   * label's open count, and one documented `reason:completed` search. Never
   * cached, never reads issue rows.
   */
  private async readCounts(want: { open: boolean; closed: boolean; labels: boolean }): Promise<{
    names: string[]
    about: Map<string, string>
    count: (name: string) => number
  }> {
    const labelField = (after: boolean) =>
      `labels(query: "${STATE_LABEL_PREFIX}", first: 100${after ? ', after: $labelsAfter' : ''}) { nodes { name description issues(states: OPEN) { totalCount } } pageInfo { hasNextPage endCursor } }`
    const fields = [
      ...(want.open ? ['open: issues(states: OPEN) { totalCount }'] : []),
      ...(want.closed ? ['closed: issues(states: CLOSED) { totalCount }'] : []),
      ...(want.labels ? [labelField(false)] : []),
    ]
    const search = `repo:${this.fullName} is:issue is:closed reason:completed`
    type CountData = {
      repository: {
        open?: { totalCount: number }
        closed?: { totalCount: number }
        labels?: {
          nodes: Array<{
            name: string
            description?: string | null
            issues: { totalCount: number }
          }>
          pageInfo: { hasNextPage: boolean; endCursor: string | null }
        }
      } | null
      completed?: { issueCount: number }
    }
    const data = await this.graphql<CountData>(
      'counts',
      `query StateCounts($owner: String!, $name: String!${want.closed ? ', $search: String!' : ''}) { repository(owner: $owner, name: $name) { ${fields.join(' ')} }${want.closed ? ' completed: search(type: ISSUE, query: $search) { issueCount }' : ''} }`,
      { owner: this.owner, name: this.repo, ...(want.closed ? { search } : {}) },
    )
    if (data.repository === null)
      throw new Error(`github counts: repository ${this.fullName} is not readable`)
    const labelNodes = [...(data.repository.labels?.nodes ?? [])]
    let pageInfo = data.repository.labels?.pageInfo
    while (pageInfo?.hasNextPage && pageInfo.endCursor) {
      const more = await this.graphql<CountData>(
        'counts',
        `query StateLabelCounts($owner: String!, $name: String!, $labelsAfter: String) { repository(owner: $owner, name: $name) { ${labelField(true)} } }`,
        { owner: this.owner, name: this.repo, labelsAfter: pageInfo.endCursor },
      )
      labelNodes.push(...(more.repository?.labels?.nodes ?? []))
      pageInfo = more.repository?.labels?.pageInfo
    }
    const rejected = rejectedStateOf(this.lifecycle)
    const names = lifecycleNames(this.lifecycle)
    if (this.lifecycle.rejected === undefined) names.push(NOT_PLANNED_STATE)
    const labelCounts = new Map<string, number>()
    const about = new Map<string, string>()
    for (const node of labelNodes) {
      // `labels(query:)` also matches names merely containing the prefix.
      if (!isStateLabel(node.name)) continue
      const suffix = node.name.slice(STATE_LABEL_PREFIX.length)
      const name = names.find((known) => holdsState(known, suffix)) ?? suffix
      if (!names.includes(name)) names.push(name)
      labelCounts.set(name, (labelCounts.get(name) ?? 0) + node.issues.totalCount)
      if (node.description) about.set(name, node.description)
    }
    const completed = data.completed?.issueCount ?? 0
    const closedTotal = data.repository.closed?.totalCount ?? 0
    const openTotal = data.repository.open?.totalCount ?? 0
    const count = (name: string): number => {
      if (holdsState(name, this.lifecycle.done)) return completed
      if (holdsState(name, rejected)) return Math.max(0, closedTotal - completed)
      if (holdsState(name, this.lifecycle.triage)) {
        let labelled = 0
        for (const [state, tickets] of labelCounts)
          if (!holdsState(state, this.lifecycle.triage)) labelled += tickets
        return Math.max(0, openTotal - labelled)
      }
      return labelCounts.get(name) ?? 0
    }
    return { names, about, count }
  }

  async addState(
    name: string,
    opts: { about?: string } = {},
  ): Promise<{ state: TicketStateInfo; created: boolean }> {
    validateStateName(name, SOURCE)
    if (!representableState(name))
      throw new Error(
        `${SOURCE}: "${stateLabel(name)}" is a label Autobuild itself applies, so "${name}" cannot be a state`,
      )
    const about = validateStatePurpose(opts.about, SOURCE)
    if (about !== undefined && about.length > LABEL_DESCRIPTION_MAX)
      throw new Error(
        `${SOURCE}: a state purpose is at most ${LABEL_DESCRIPTION_MAX} characters (GitHub's label description limit)`,
      )
    const clash = (await this.stateNames()).find((known) => holdsState(known, name))
    if (clash !== undefined)
      throw new Error(
        `${SOURCE}: state "${name}" already exists as "${clash}" — state names are unique ignoring letter case`,
      )
    try {
      await this.must('addState', 'POST', this.path('/labels'), {
        body: { name: stateLabel(name), color: LABEL_COLOR, description: about ?? '' },
      })
    } catch (error) {
      if (statusOf(error) === 422)
        throw new Error(`${SOURCE}: state "${name}" already exists`, { cause: error })
      throw error
    }
    this.knownLabels.add(stateLabel(name).toLowerCase())
    return { state: { name, tickets: 0, ...(about !== undefined ? { about } : {}) }, created: true }
  }

  // ── Ready assignee ────────────────────────────────────────────────────────

  /** The credential's owner: one `GET /user`. A credential with no user
   * (an App installation token) answers 401, 403 or 404. */
  private async readViewer(): Promise<Viewer> {
    let response: Response | null
    try {
      response = await this.request('readyAssignee', 'GET', 'user', { missing: true })
    } catch (error) {
      const status = statusOf(error)
      if (status === 401 || status === 403) return { noUser: true }
      throw error
    }
    if (response === null) return { noUser: true }
    return { login: z.object({ login: z.string() }).passthrough().parse(response.json).login }
  }

  /** Dispatcher startup, before the loop: resolve the credential's owner once,
   * so neither a tick nor a reload ever sends `GET /user`. */
  async prepareReadyAssignee(): Promise<void> {
    if (this.viewer !== undefined && !('failed' in this.viewer)) return
    try {
      this.viewer = await this.readViewer()
    } catch (error) {
      this.viewer = { failed: message(error) }
      throw error
    }
  }

  private assigneeRefusal(key: AssigneeKey, value: string): string | undefined {
    const form = key === 'readyAssignee' ? GITHUB_READY_ASSIGNEE : GITHUB_CREATE_ASSIGNEE
    if (!form.accepts(value)) return form.message
    if (value !== 'me') return undefined
    if (this.viewer === undefined || 'failed' in this.viewer)
      return `github tickets: [tickets].${key} = "me" but the GitHub credential owner could not be resolved at dispatcher startup (${
        this.viewer === undefined ? 'not prepared' : this.viewer.failed
      }); restart dispatch to enable ${key} = "me"`
    return 'noUser' in this.viewer ? NO_USER_ASSIGNEE(key) : undefined
  }

  readyAssigneeRefusal(value: string): string | undefined {
    return this.assigneeRefusal('readyAssignee', value)
  }

  createAssigneeRefusal(value: string): string | undefined {
    return this.assigneeRefusal('createAssignee', value)
  }

  /** The login a value names. An unprepared one-shot surface (`ab ticket
   * list`, `ab ticket create`, init validation) resolves `"me"` once, lazily. */
  private async assigneeLogin(value: string, noUser = NO_USER_ASSIGNEE('readyAssignee')) {
    if (value !== 'me') return value
    if (this.viewer === undefined || 'failed' in this.viewer) this.viewer = await this.readViewer()
    if ('noUser' in this.viewer) throw new Error(noUser)
    return (this.viewer as { login: string }).login
  }

  /** Whether GitHub lets `login` be assigned issues here: one 204/404 read,
   * memoized when positive. */
  private async canAssign(operation: string, login: string): Promise<boolean> {
    if (this.assignable.has(login.toLowerCase())) return true
    const check = await this.request(
      operation,
      'GET',
      this.path(`/assignees/${encodeURIComponent(login)}`),
      { missing: true },
    )
    if (check === null) return false
    this.assignable.add(login.toLowerCase())
    return true
  }

  private async describeAssignee(key: AssigneeKey, value: string): Promise<string> {
    if (value === 'me') await this.prepareReadyAssignee()
    const refusal = this.assigneeRefusal(key, value)
    if (refusal !== undefined) throw new Error(refusal)
    const login = await this.assigneeLogin(value, NO_USER_ASSIGNEE(key))
    if (!(await this.canAssign(key, login)))
      throw new Error(
        `github tickets: [tickets].${key} "${login}" cannot be assigned issues in ${this.fullName} — use a GitHub username with access to the repository, or "me"`,
      )
    return `${value} → @${login}`
  }

  async describeReadyAssignee(value: string): Promise<string> {
    return this.describeAssignee('readyAssignee', value)
  }

  async describeCreateAssignee(value: string): Promise<string> {
    return this.describeAssignee('createAssignee', value)
  }

  /**
   * The exact logins a write names, before anything is written: each entry's
   * form, at most ten (GitHub's limit), `me` resolved to the credential's
   * owner, duplicates dropped, and each login confirmed assignable.
   */
  private async resolveAssignees(operation: string, entries: readonly string[]): Promise<string[]> {
    const form = githubAssigneeForm('createAssignee')
    for (const entry of entries)
      if (!form.accepts(entry))
        throw new Error(
          `github ${operation}: assignee "${entry}" must be "me" or a GitHub username — nothing was written`,
        )
    const logins: string[] = []
    const seen = new Set<string>()
    for (const entry of entries) {
      let login: string
      try {
        login = await this.assigneeLogin(entry, NO_USER_WRITE)
      } catch (error) {
        throw new Error(`github ${operation}: ${message(error)} — nothing was written`, {
          cause: error,
        })
      }
      if (seen.has(login.toLowerCase())) continue
      seen.add(login.toLowerCase())
      logins.push(login)
    }
    if (logins.length > MAX_TICKET_ASSIGNEES)
      throw new Error(
        `github ${operation}: at most ${MAX_TICKET_ASSIGNEES} assignees per issue — nothing was written`,
      )
    for (const login of logins)
      if (!(await this.canAssign(operation, login)))
        throw new Error(
          `github ${operation}: "${login}" cannot be assigned issues in ${this.fullName} — nothing was written`,
        )
    return logins
  }

  // ── Init validation ───────────────────────────────────────────────────────

  /** One specific message per access problem, for `ab init --validate`. */
  async validateAccess(): Promise<void> {
    const miss = await this.credentialMiss?.()
    if (miss !== undefined) throw new Error(`github tickets: no GitHub token — ${miss}`)
    let repository: Response | null
    try {
      repository = await this.request('validate', 'GET', this.path(), { missing: true })
    } catch (error) {
      if (statusOf(error) === 401 || statusOf(error) === 403)
        throw new Error(`github tickets: token cannot read ${this.fullName} — ${message(error)}`)
      throw error
    }
    if (repository === null) throw new Error(`github tickets: token cannot read ${this.fullName}`)
    const info = z
      .object({
        has_issues: z.boolean().optional(),
        permissions: z.record(z.string(), z.unknown()).optional(),
      })
      .passthrough()
      .parse(repository.json)
    if (info.has_issues === false)
      throw new Error(`github tickets: issues are disabled on ${this.fullName}`)
    try {
      await this.request('validate', 'GET', this.path('/issues'), { query: { per_page: '1' } })
    } catch (error) {
      const status = statusOf(error)
      if (status === 403 || status === 404 || status === 410)
        throw new Error(
          `github tickets: token cannot read the issues of ${this.fullName} — ${message(error)}`,
        )
      throw error
    }
    // Repository push access says nothing about a fine-grained or App token's
    // Issues permission, so probe issue creation itself with no title: GitHub
    // authorizes before it validates, so a writer is refused for the missing
    // title (422) and nothing is created, while a reader is refused (403/404).
    const readOnly = new Error(
      `github tickets: token cannot write the issues of ${this.fullName} — grant Issues: read and write`,
    )
    try {
      await this.must('validate', 'POST', this.path('/issues'), { body: {} })
    } catch (error) {
      const status = statusOf(error)
      if (status === 403 || status === 404) throw readOnly
      if (status === 422 && /title/i.test(apiDetail(error))) {
        this.assertLabelRole(info.permissions)
        return
      }
      throw new Error(
        `github tickets: could not confirm the token can write the issues of ${this.fullName} — ${message(error)}`,
        { cause: error },
      )
    }
    throw new Error(
      `github tickets: could not confirm the token can write the issues of ${this.fullName} — GitHub accepted an issue without a title`,
    )
  }

  // GitHub silently drops label changes from a user below triage, and ticket
  // states are labels. App tokens report no user permissions; their Issues
  // permission alone governs labels, which the write probe checks.
  private assertLabelRole(roles: Record<string, unknown> | undefined): void {
    if (roles !== undefined && !LABEL_ROLES.some((role) => roles[role] === true))
      throw new Error(
        `github tickets: token cannot set labels on ${this.fullName} — GitHub silently drops label changes without triage or push access; grant the token's user write (or triage) access`,
      )
  }
}
