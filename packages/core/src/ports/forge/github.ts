import { gitOid } from '../../events/payloads'
import { AsyncLocalStorage } from 'node:async_hooks'
import {
  classifyGitNetworkFailure,
  ForgeFailure,
  ForgeTreeUnlistable,
  ForgeWebhookDenied,
  ForgeWebhookSecretRequired,
  isForgeFailure,
  type ForgeRequestObserver,
} from '../forge-failure'
import {
  classifyWebhookAccess,
  githubContentType,
  githubWebhookSchema,
  GITHUB_WEBHOOK_PERMISSION,
  toForgeWebhook,
} from './github-webhooks'
import { findWebhookByUrl, webhookDrift } from '../../forge-signals/github'
import { matchesGitBlobOid } from './git-blob'
import {
  forgeRequestContext,
  forgeRequestExhausted,
  guardedForgeRequest,
  ForgeRequestDeferred,
} from '../forge-request-context'
import { inspectGitHubReadiness } from './github-readiness'
import type { ForgeReadinessInput } from './readiness'
import { gitRewrite, publishBranch, remoteBranchHead, refreshBranchCache } from './git-rewrite'
import { historyContainsBuild } from '../../kernel/build-identity'
import {
  landingMessage,
  neutralizeClosingReferences,
  withIssueKeywords,
} from '../../kernel/issue-keywords'
import {
  ForgeMergeQueueRejection,
  ForgeRejection,
  NoCommitsBetweenBranchesError,
  type BuildLandingOptions,
  type ForgeTreeEntry,
  type ForgeWebhook,
  type ForgeWebhookInspection,
  type ForgeWebhookSpec,
} from '../types'
import { findSummaryMarker } from './summary-marker'
import {
  GitHubSquashMessageSetting,
  GitHubSquashTitleSetting,
  githubSquashDefaults,
  needsCommitMessages,
  sameArmedMessage,
} from './github-squash-message'
/**
 * GitHubForge (SPEC §3.2): the Forge adapter for GitHub, speaking the GitHub
 * REST API through an injectable transport seam. All remote access is
 * kernel-side plumbing (SPEC §8.6 [D7]) — agents never touch the remote, so
 * forge credentials never enter the sandbox.
 *
 * The adapter never routes API calls through `gh` or reads a local checkout
 * for them: the same adapter serves a checkout-bound dispatcher and a
 * checkout-less (`--repository`) one. Credentials come from `GITHUB_TOKEN` /
 * `GH_TOKEN`, falling back to the gh CLI's stored login (`gh auth token`) so
 * a local operator needs only `gh auth login`. The one deliberate subprocess
 * exception on the API side is that probe; `pushBranch` remains `git push`
 * from the workspace — it is only ever called from worktree-side terminals
 * and contract fixtures; `vercel-sandbox` builds publish through the
 * sandbox's receive-pack proxy. Integration-node plumbing uses a separate
 * trusted kernel Git transport, with credentials scoped to this repository.
 *
 * Native auto-merge is the one operation GitHub exposes only through its
 * GraphQL schema (no REST route exists), so its enable/disable mutations
 * travel over the same transport to `POST /graphql`. Those mutations are the
 * landing path's only GraphQL: every landing read, including the squash
 * message derivation and the armed request's identity check, is REST.
 *
 * Repository coordinates (owner/name) resolve lazily and memoized: explicit
 * constructor option → `AB_REPOSITORY` (normalized) → `git remote get-url
 * origin` in `repoRoot` (checkout mode) → hard error at first use. In origin
 * mode the dispatcher exports `AB_REPOSITORY`, so coordinate discovery needs no Git call.
 */
import { z } from 'zod'
import { isValidGitBranchName, normalizeGitRemoteUrl } from '../../kernel/origin'
import type { Exec } from '../workspace/git-worktree'
import type { ForgeRateLimitObservation } from '../forge-telemetry'
import {
  GitHubApiError,
  classifyGitHubFailure,
  classifyGitHubGraphQLRefusal,
  createGitHubFetchTransport,
  isGitHubGraphQLUnavailable,
  githubCredentialRequirement,
  githubQuotaExhaustedFailure,
  githubRateLimitSnapshot,
  githubRequestResource,
  githubTokenSource,
  GitHubQuotaExhaustion,
  restPlanLimitation,
  type GitHubRequest,
  type GitHubTokenSource,
  type GitHubRequestOpts,
  type GitHubResponse,
} from './github-transport'
import {
  classifyAutoMergeEnable,
  MERGE_CLEAR_STATES,
  mergeStateStatuses,
  type MergeGatePresence,
  type MergeStateStatus,
} from '../../kernel/auto-merge'
import type {
  AutoMergeDeferralReason,
  AutoMergeResult,
  ClosePrResult,
  PrAttachmentHosting,
  Forge,
  HeadChecks,
  IssueLink,
  PrRef,
  PrState,
} from '../types'
import { classifyHeadChecks } from '../../kernel/forge-checks'
import { GitHubPrAttachmentHosting } from './github-pr-attachments'

/** One subprocess seam for every forge command: argv array, optional cwd,
 * no shell. Git commands name their cwd; the gh credential probe needs none.
 * The contract is the workspace module's, re-exported so the forge and its
 * callers name one type. */
export type { Exec, ExecResult } from '../workspace/git-worktree'

export const bunExec: Exec = async (cmd, opts) => {
  if (opts.signal?.aborted === true) {
    throw new Error(`forge command aborted before launch: ${cmd.join(' ')}`)
  }
  const proc = Bun.spawn(cmd, {
    cwd: opts.cwd,
    stdout: 'pipe',
    stderr: 'pipe',
    stdin: 'ignore',
    ...(opts.env === undefined ? {} : { env: { ...process.env, ...opts.env } }),
  })
  const abort = (): void => {
    try {
      proc.kill('SIGKILL')
    } catch {
      // A process that exited concurrently is already cancelled sufficiently.
    }
  }
  opts.signal?.addEventListener('abort', abort, { once: true })
  try {
    const [stdout, stderr, exitCode] = await Promise.all([
      new Response(proc.stdout).text(),
      new Response(proc.stderr).text(),
      proc.exited,
    ])
    return { stdout, stderr, exitCode }
  } finally {
    opts.signal?.removeEventListener('abort', abort)
  }
}

// ── Repository coordinates ───────────────────────────────────────────────────

export interface RepoCoordinates {
  owner: string
  name: string
}

/** Owner/name from an `owner/name` slug or any remote URL spelling. */
export function parseRepoCoordinates(input: string): RepoCoordinates | null {
  const normalized = normalizeGitRemoteUrl(input)
  try {
    const url = new URL(normalized)
    if (url.hostname !== '') {
      const parts = url.pathname.split('/').filter((part) => part !== '')
      if (parts.length === 2) return { owner: parts[0]!, name: parts[1]! }
      return null
    }
  } catch {
    // Slug fallback below.
  }
  const parts = normalized.split('/')
  if (parts.length === 2 && parts[0] !== '' && parts[1] !== '') {
    return { owner: parts[0]!, name: parts[1]! }
  }
  return null
}

// ── Response shapes ──────────────────────────────────────────────────────────
//
// REST responses are the forge's full objects, so shapes validate every field
// these methods rely on and pass unknown fields through — an added GitHub
// field cannot break a poll, but a changed relied-on field still fails loudly.

const restPrRef = z
  .object({
    number: z.number().int().positive(),
    html_url: z.string().min(1),
    head: z.object({ sha: z.string().min(1) }).passthrough(),
  })
  .passthrough()

const restPrState = z
  .object({
    state: z.enum(['open', 'closed']),
    merged: z.boolean(),
    auto_merge: z.object({}).passthrough().nullable().optional(),
    mergeable: z.boolean().nullable(),
    merge_commit_sha: z.string().min(1).nullable(),
    head: z
      .object({
        sha: z.string().min(1),
        ref: z.string().optional(),
        repo: z.object({ full_name: z.string() }).nullable().optional(),
      })
      .optional(),
  })
  .passthrough()
  .refine((view) => !view.merged || view.merge_commit_sha !== null, {
    message: 'GitHub reports PR merged with no merge_commit_sha',
  })

/** `GET commits/{sha}/check-runs?filter=latest`. Enumerations stay strings:
 * classification is a pure function and an unknown value is not a failure. */
const restCheckRuns = z
  .object({
    total_count: z.number().int().nonnegative(),
    check_runs: z.array(
      z
        .object({
          name: z.string(),
          status: z.string(),
          conclusion: z.string().nullable(),
          html_url: z.string().nullable().optional(),
          details_url: z.string().nullable().optional(),
        })
        .passthrough(),
    ),
  })
  .passthrough()

/** `GET commits/{sha}/status`. The combined `state` is `pending` with no
 * statuses at all, so only the individual entries are classified. */
const restCombinedStatus = z
  .object({
    total_count: z.number().int().nonnegative(),
    statuses: z.array(
      z
        .object({
          context: z.string(),
          state: z.string(),
          target_url: z.string().nullable().optional(),
        })
        .passthrough(),
    ),
  })
  .passthrough()

const restNativeAutoMerge = z
  .object({
    node_id: z.string().min(1),
    auto_merge: z.object({}).passthrough().nullable(),
  })
  .passthrough()

const restAutoMergeView = z
  .object({
    node_id: z.string().min(1),
    auto_merge: z.object({}).passthrough().nullable(),
    mergeable_state: z.string().min(1),
    mergeable: z.boolean().nullable().optional(),
    head: z.object({ ref: z.string().min(1), sha: z.string().min(1) }).passthrough(),
    base: z.object({ ref: z.string().min(1) }).passthrough(),
  })
  .passthrough()

/** The polling route's clearance from one REST PR representation. Only the
 * explicit clear states with `mergeable === true` count; anything else,
 * including an unrecognised state (which throws), never merges. */
function restMergeClear(view: { mergeable_state: string; mergeable?: boolean | null }): {
  mergeState: MergeStateStatus
  clear: boolean
} {
  const mergeState = restMergeState(view.mergeable_state)
  return { mergeState, clear: MERGE_CLEAR_STATES.has(mergeState) && view.mergeable === true }
}

/** One page of the repository activity feed (`GET /repos/{o}/{r}/activity`). */
const restActivity = z.array(z.object({ activity_type: z.string() }).passthrough())

/** The landing path's PR facts, re-parsed from the same representation the
 * `getPrState` poll fetched. `auto_merge` carries the armed request's
 * method and message overrides (null when GitHub left them unset). */
const restLandingPr = z
  .object({
    state: z.enum(['open', 'closed']),
    merged: z.boolean(),
    node_id: z.string().min(1),
    title: z.string(),
    body: z.string().nullable(),
    commits: z.number().int().nonnegative(),
    head: z.object({ sha: z.string().min(1), ref: z.string().min(1) }).passthrough(),
    base: z.object({ ref: z.string().min(1), sha: z.string().min(1) }).passthrough(),
    auto_merge: z
      .object({
        merge_method: z.string(),
        commit_title: z.string().nullable(),
        commit_message: z.string().nullable(),
      })
      .passthrough()
      .nullable(),
  })
  .passthrough()
type LandingView = z.infer<typeof restLandingPr>
const landingOpen = (view: LandingView): boolean => view.state === 'open' && !view.merged

/** One shared repository read: auto-merge permission and the squash
 * settings the landing message derives from. Fields are validated where used. */
const restRepository = z
  .object({
    allow_auto_merge: z.boolean().optional(),
    squash_merge_commit_title: z.string().optional(),
    squash_merge_commit_message: z.string().optional(),
  })
  .passthrough()

const restCommitMessages = z.array(
  z
    .object({ sha: z.string().min(1), commit: z.object({ message: z.string() }).passthrough() })
    .passthrough(),
)
const restCompareCommits = z
  .object({ total_commits: z.number().int().nonnegative(), commits: restCommitMessages })
  .passthrough()

const nodeComparison = z.object({
  base_commit: z.object({ sha: z.string().min(1) }),
  ahead_by: z.number().int().nonnegative(),
  behind_by: z.number().int().nonnegative(),
})

const restBranchHead = z
  .object({ commit: z.object({ sha: z.string().min(1) }).passthrough() })
  .passthrough()

const gitCommitTree = z.object({ tree: z.object({ sha: z.string().min(1) }) })
const gitTreeListing = z.object({
  truncated: z.boolean(),
  tree: z.array(
    z.object({
      path: z.string().min(1),
      mode: z.enum(['100644', '100755', '040000', '120000', '160000']),
      type: z.enum(['blob', 'tree', 'commit']),
      sha: z.string().min(1),
      size: z.number().int().nonnegative().optional(),
    }),
  ),
})
const gitBlobContent = z.object({ content: z.string(), encoding: z.literal('base64') })

const restRulesetRules = z.array(
  z
    .object({
      type: z.string().min(1),
      parameters: z.unknown().optional(),
    })
    .passthrough(),
)

// ── Ruleset gate classification (unchanged from the gh implementation) ───────

const pullRequestRuleParameters = z
  .object({
    required_approving_review_count: z.number().int().nonnegative(),
    require_code_owner_review: z.boolean(),
    require_last_push_approval: z.boolean(),
    required_review_thread_resolution: z.boolean(),
  })
  .passthrough()

const requiredStatusRuleParameters = z
  .object({ required_status_checks: z.array(z.unknown()) })
  .passthrough()
const requiredDeploymentsRuleParameters = z
  .object({ required_deployment_environments: z.array(z.string()) })
  .passthrough()
const requiredWorkflowsRuleParameters = z.object({ workflows: z.array(z.unknown()) }).passthrough()
const requiredCodeScanningRuleParameters = z
  .object({
    code_scanning_tools: z.array(z.unknown()).optional(),
    required_code_scanning_tools: z.array(z.unknown()).optional(),
  })
  .refine(
    (value) =>
      value.code_scanning_tools !== undefined || value.required_code_scanning_tools !== undefined,
    { message: 'a code-scanning tools array is required' },
  )
  .passthrough()
const mergeQueueRuleParameters = z.object({}).passthrough()

// Constraints on writes must not be bypassed by a privileged direct landing.
const CONTROLLED_WRITE_RULE_TYPES = new Set([
  'update',
  'commit_message_pattern',
  'commit_author_email_pattern',
  'committer_email_pattern',
  'branch_name_pattern',
  'tag_name_pattern',
  'file_path_restriction',
  'max_file_path_length',
  'file_extension_restriction',
  'max_file_size',
])
const STRUCTURAL_RULE_TYPES = new Set([
  'creation',
  'update',
  'deletion',
  'required_linear_history',
  'non_fast_forward',
  'commit_message_pattern',
  'commit_author_email_pattern',
  'committer_email_pattern',
  'branch_name_pattern',
  'tag_name_pattern',
  'file_path_restriction',
  'max_file_path_length',
  'file_extension_restriction',
  'max_file_size',
])

function parseRuleParameters<S extends z.ZodType>(
  schema: S,
  parameters: unknown,
  type: string,
): z.infer<S> {
  const parsed = schema.safeParse(parameters)
  if (!parsed.success) {
    throw new Error(`unexpected parameters for active GitHub ruleset rule ${type}: ${parsed.error}`)
  }
  return parsed.data
}

/** Whether any active repository/organization rule matching one branch
 * carries a real merge-blocking requirement. Unknown future types fail closed. */
export function rulesetsHaveMergeGate(rules: z.infer<typeof restRulesetRules>): boolean {
  let present = false
  for (const rule of rules) {
    switch (rule.type) {
      case 'merge_queue':
        parseRuleParameters(mergeQueueRuleParameters, rule.parameters, rule.type)
        present = true
        break
      case 'required_signatures':
        present = true
        break
      case 'required_status_checks': {
        const parameters = parseRuleParameters(
          requiredStatusRuleParameters,
          rule.parameters,
          rule.type,
        )
        present = parameters.required_status_checks.length > 0 || present
        break
      }
      case 'required_deployments': {
        const parameters = parseRuleParameters(
          requiredDeploymentsRuleParameters,
          rule.parameters,
          rule.type,
        )
        present = parameters.required_deployment_environments.length > 0 || present
        break
      }
      case 'workflows':
      case 'required_workflows': {
        const parameters = parseRuleParameters(
          requiredWorkflowsRuleParameters,
          rule.parameters,
          rule.type,
        )
        present = parameters.workflows.length > 0 || present
        break
      }
      case 'required_code_scanning':
      case 'code_scanning': {
        const parameters = parseRuleParameters(
          requiredCodeScanningRuleParameters,
          rule.parameters,
          rule.type,
        )
        const tools =
          parameters.code_scanning_tools ?? parameters.required_code_scanning_tools ?? []
        present = tools.length > 0 || present
        break
      }
      case 'pull_request': {
        const parameters = parseRuleParameters(
          pullRequestRuleParameters,
          rule.parameters,
          rule.type,
        )
        present =
          parameters.required_approving_review_count > 0 ||
          parameters.require_code_owner_review ||
          parameters.require_last_push_approval ||
          parameters.required_review_thread_resolution ||
          present
        break
      }
      default:
        if (!STRUCTURAL_RULE_TYPES.has(rule.type)) {
          throw new Error(
            `unknown active GitHub ruleset rule type ${JSON.stringify(rule.type)}; ` +
              'cannot prove the branch has no merge-blocking gate',
          )
        }
    }
  }
  return present
}

// ── Native auto-merge mutations (GraphQL) ────────────────────────────────────
//
// GitHub's REST API has no auto-merge route: PUT/DELETE
// /repos/{o}/{r}/pulls/{n}/auto-merge respond 404 (route-not-found) while
// adjacent PR routes on the same PR respond 401 without auth. `gh` itself
// drives native auto-merge through the GraphQL mutations below, so the forge
// does too — same transport seam, same token.

const ENABLE_AUTO_MERGE_MUTATION = `
  mutation ($pullRequestId: ID!, $mergeMethod: PullRequestMergeMethod!) {
    enablePullRequestAutoMerge(
      input: {pullRequestId: $pullRequestId, mergeMethod: $mergeMethod}
    ) {
      pullRequest { id }
    }
  }
`

const ENABLE_IDENTITY_AUTO_MERGE_MUTATION = `
  mutation ($pullRequestId: ID!, $mergeMethod: PullRequestMergeMethod!,
            $expectedHeadOid: GitObjectID!, $commitHeadline: String!, $commitBody: String!) {
    enablePullRequestAutoMerge(input: {pullRequestId: $pullRequestId, mergeMethod: $mergeMethod,
      expectedHeadOid: $expectedHeadOid, commitHeadline: $commitHeadline, commitBody: $commitBody}) {
      pullRequest { id }
    }
  }
`

const DISABLE_AUTO_MERGE_MUTATION = `
  mutation ($pullRequestId: ID!) {
    disablePullRequestAutoMerge(input: {pullRequestId: $pullRequestId}) {
      pullRequest { id }
    }
  }
`

/** A successful mutation payload: the mutated PR's node id. A null payload
 * (mutation executed but returned nothing) fails the strict parse. */
const autoMergeMutationPayload = z.object({
  pullRequest: z.object({ id: z.string().min(1) }),
})
const enableAutoMergeData = z.object({ enablePullRequestAutoMerge: autoMergeMutationPayload })
const disableAutoMergeData = z.object({ disablePullRequestAutoMerge: autoMergeMutationPayload })

/** The read-only availability probe: the cheapest query GitHub answers. */
const GRAPHQL_PROBE_QUERY = 'query { rateLimit { cost } }'
const graphqlProbeData = z.object({ rateLimit: z.object({}).passthrough().nullable() })

/** How long one GraphQL refusal suppresses further GraphQL from a forge
 * instance before availability is probed again. */
export const GITHUB_GRAPHQL_RECHECK_MS = 30 * 60_000

// ── Classic branch protection (REST) ─────────────────────────────────────────
//
// The documented Branch-protection `protection` object (GET
// /repos/{o}/{r}/branches/{b}). Subsections are present-or-null; a subsection
// missing entirely from the response is UNPROVEN, not absent — the fail-closed
// posture the GraphQL probe had via its hard parse errors.

type ClassicGateResult = { kind: 'proved'; gate: boolean } | { kind: 'unproven'; detail: string }

const requiredStatusChecksKey = 'required_status_checks'
const reviewsKey = 'required_pull_request_reviews'
const restrictionsKey = 'restrictions'

function classifyClassicProtection(protection: unknown): ClassicGateResult {
  if (protection === null) return { kind: 'proved', gate: false }
  if (typeof protection !== 'object') {
    return { kind: 'unproven', detail: `protection is ${JSON.stringify(protection)}` }
  }
  const raw = protection as Record<string, unknown>
  // An unprotected branch is not rendered as `protection: null`: GitHub
  // answers `{ enabled: false, required_status_checks: { enforcement_level:
  // "off", ... } }` with the other subsections omitted. `enabled: false` is
  // the documented proof that classic protection is absent.
  if (raw.enabled === false) return { kind: 'proved', gate: false }
  const statusChecks = raw.required_status_checks
  const reviews = raw.required_pull_request_reviews
  const restrictions = raw.restrictions
  // Type-validate every subsection that IS present: GitHub renders unset
  // subsections as null, so anything else here is a shape this classifier
  // cannot read. Malformed-but-present never proves presence or absence.
  if (statusChecks !== undefined && statusChecks !== null && typeof statusChecks !== 'object') {
    return { kind: 'unproven', detail: 'required_status_checks is neither null nor an object' }
  }
  if (restrictions !== undefined && restrictions !== null && typeof restrictions !== 'object') {
    return { kind: 'unproven', detail: 'restrictions is neither null nor an object' }
  }
  if (reviews !== undefined && reviews !== null && typeof reviews !== 'object') {
    return {
      kind: 'unproven',
      detail: 'required_pull_request_reviews is neither null nor an object',
    }
  }
  // Presence proofs — one subsection that demonstrably carries a requirement
  // settles presence regardless of what the response did with the others.
  if (statusChecks !== undefined && statusChecks !== null) {
    return { kind: 'proved', gate: true }
  }
  if (restrictions !== undefined && restrictions !== null) {
    return { kind: 'proved', gate: true }
  }
  // Absence proofs — to conclude "no gate" every subsection that could carry
  // one must have been rendered; a missing subsection is auth- or plan-scoped
  // in a way we cannot prove, so each names itself precisely.
  if (!(requiredStatusChecksKey in raw)) {
    return {
      kind: 'unproven',
      detail: 'protection.required_status_checks missing from response',
    }
  }
  if (!(restrictionsKey in raw)) {
    return { kind: 'unproven', detail: 'protection.restrictions missing from response' }
  }
  if (!(reviewsKey in raw)) {
    return {
      kind: 'unproven',
      detail:
        'protection.required_pull_request_reviews missing from response; ' +
        'a classic reviews requirement could not be ruled out',
    }
  }
  if (reviews === null) return { kind: 'proved', gate: false }
  const reviewFields = reviews as Record<string, unknown>
  for (const field of [
    'required_approving_review_count',
    'require_code_owner_reviews',
    'require_last_push_approval',
  ] as const) {
    if (!(field in reviewFields)) {
      return { kind: 'unproven', detail: `required_pull_request_reviews.${field} missing` }
    }
  }
  const count = reviewFields.required_approving_review_count
  const codeOwners = reviewFields.require_code_owner_reviews
  const lastPush = reviewFields.require_last_push_approval
  if (
    typeof count !== 'number' ||
    typeof codeOwners !== 'boolean' ||
    typeof lastPush !== 'boolean'
  ) {
    return {
      kind: 'unproven',
      detail: 'required_pull_request_reviews fields have unexpected types',
    }
  }
  return { kind: 'proved', gate: count > 0 || codeOwners || lastPush }
}

/** REST `mergeable_state` → the kernel's canonical GraphQL-spelling enum.
 * The value sets differ in spelling only; unrecognized values throw so the
 * caller's fail-closed handling defers instead of ever mapping to DIRECT. */
function restMergeState(raw: string): MergeStateStatus {
  const mapped = (
    {
      behind: 'BEHIND',
      blocked: 'BLOCKED',
      clean: 'CLEAN',
      dirty: 'DIRTY',
      draft: 'DRAFT',
      has_hooks: 'HAS_HOOKS',
      unknown: 'UNKNOWN',
      unstable: 'UNSTABLE',
    } as Record<string, MergeStateStatus>
  )[raw]
  if (mapped === undefined) {
    throw new Error(
      `unknown GitHub mergeable_state ${JSON.stringify(raw)}; ` +
        `known states: ${mergeStateStatuses.join(', ')}`,
    )
  }
  return mapped
}

/** The shared polling detail: why this landing is not armed natively. */
function pollingDetail(number: number, mergeState: MergeStateStatus): string {
  return `GitHub GraphQL is unavailable; PR #${number} reports mergeable_state '${mergeState}'`
}

// ── Forge adapter ────────────────────────────────────────────────────────────

const sleep = (ms: number): Promise<void> => new Promise((resolve) => setTimeout(resolve, ms))

/** Bounded UNKNOWN re-query schedule: 7 re-queries, ~30 s of nondecreasing
 * backoff capped at 6 s steps. Sized after AUT-392 — the prior
 * two-re-query/2 s budget (`[500, 1500]`) was exhausted by a live occurrence
 * (build `give-repo-scoped`, PR #352) while GitHub was still computing
 * mergeability after required checks completed. Single-occurrence evidence,
 * so this is a deliberate sizing bet, not a measured latency distribution;
 * the unchanged pendingAutoMerge tick backstop remains behind it for waits a
 * single tick cannot absorb. */
export const MERGEABILITY_RETRY_DELAYS_MS = [1000, 2000, 4000, 5000, 6000, 6000, 6000]

/** Bounded validated HTTP representations; eviction falls back to fresh GETs.
 * Each open finished leaf holds up to three entries (its PR, check runs and
 * statuses at its head), so beyond about 170 such leaves per dispatcher
 * evictions cost full 200 responses instead of 304s, still bounded per poll. */
const REPRESENTATION_CACHE_CAP = 512

/** A conditional GET's raw answer: the JSON body and its pagination link. */
type Representation = { json: unknown; link?: string }

/** The exact cache key of a JSON GET: its path plus its sorted query. */
function resourceKey(path: string, query?: Record<string, string>): string {
  if (query === undefined) return path
  const params = new URLSearchParams(Object.entries(query).sort(([a], [b]) => a.localeCompare(b)))
  const encoded = params.toString()
  return encoded === '' ? path : `${path}?${encoded}`
}

export class GitHubForge implements Forge {
  get rewrite() {
    return gitRewrite(
      async (cmd, opts) => {
        if (cmd.includes('push')) this.invalidateReads()
        return this.exec(cmd, opts)
      },
      false,
      (ref, sha) => this.createArchive(ref, sha),
      (ref, sha) => this.createArchiveAfterRefusal(ref, sha),
    )
  }
  get kernelRewrite() {
    return gitRewrite(
      this.kernelExec,
      false,
      (ref, sha) => this.createArchive(ref, sha),
      (ref, sha) => this.createArchiveAfterRefusal(ref, sha),
    )
  }
  /** Credentials exist only in the trusted subprocess environment, never in
   * argv, repository config, remote URLs, or the resolving agent's environment. */
  readonly kernelExec: Exec = async (cmd, opts) => {
    if (cmd.includes('push')) this.invalidateReads()
    const repo = await this.repoCoordinates()
    if (!repo) throw new Error('kernel Git requires explicit GitHub repository coordinates')
    const credential = typeof this.token === 'function' ? await this.token() : this.token
    const token = typeof credential === 'string' ? credential : credential?.token
    if (!token) throw new Error('kernel Git requires a GitHub token')
    const encoded = Buffer.from(`x-access-token:${token}`).toString('base64')
    const url = `https://github.com/${repo.owner}/${repo.name}`
    const redact = (value: string) =>
      value.replaceAll(token, '[redacted]').replaceAll(encoded, '[redacted]')
    try {
      const result = await this.exec(cmd, {
        ...opts,
        env: {
          ...opts.env,
          GIT_TERMINAL_PROMPT: '0',
          GIT_CONFIG_COUNT: '7',
          GIT_CONFIG_KEY_0: 'http.extraHeader',
          GIT_CONFIG_VALUE_0: '',
          GIT_CONFIG_KEY_1: 'http.https://github.com/.extraHeader',
          GIT_CONFIG_VALUE_1: '',
          GIT_CONFIG_KEY_2: `http.${url}.extraHeader`,
          GIT_CONFIG_VALUE_2: '',
          GIT_CONFIG_KEY_3: `http.${url}.git.extraHeader`,
          GIT_CONFIG_VALUE_3: '',
          GIT_CONFIG_KEY_4: `http.${url}.extraHeader`,
          GIT_CONFIG_VALUE_4: `Authorization: Basic ${encoded}`,
          GIT_CONFIG_KEY_5: `http.${url}.git.extraHeader`,
          GIT_CONFIG_VALUE_5: `Authorization: Basic ${encoded}`,
          GIT_CONFIG_KEY_6: 'credential.helper',
          GIT_CONFIG_VALUE_6: '',
        },
      })
      const safe = { ...result, stdout: redact(result.stdout), stderr: redact(result.stderr) }
      if (
        result.exitCode !== 0 &&
        cmd.some((arg) => ['push', 'fetch', 'ls-remote'].includes(arg))
      ) {
        const original = new Error(safe.stderr || safe.stdout)
        const classified = classifyGitNetworkFailure(original)
        if (classified !== original) throw classified
      }
      return safe
    } catch (error) {
      if (error instanceof ForgeRequestDeferred) throw error
      const classified = cmd.some((arg) => ['push', 'fetch', 'ls-remote'].includes(arg))
        ? classifyGitNetworkFailure(error)
        : error
      if (isForgeFailure(classified))
        throw new ForgeFailure(redact(classified.message), classified.details)
      throw new Error(redact(error instanceof Error ? error.message : String(error)))
    }
  }
  readonly name = 'github'
  readonly closesIssues = true
  readonly prAttachments: PrAttachmentHosting

  private readonly transport: GitHubRequest
  /** Quotas a successful response reported exhausted. The adapter, not the
   * guard, remembers them: only it knows which quota a request consumes, so
   * an exhausted `graphql` quota never holds back `core` work. */
  private readonly quotaExhaustion = new GitHubQuotaExhaustion()
  /** Subprocess seam for workspace pushes and trusted kernel Git operations;
   * every API operation goes through the HTTP transport. */
  private readonly exec: Exec
  private readonly token: GitHubTokenSource
  private readonly explicitRepository?: string
  private readonly repoRoot?: string
  private readonly env: Readonly<Record<string, string | undefined>>
  private coordinates?: RepoCoordinates | null
  private readonly representations = new Map<string, { etag: string } & Representation>()
  private readonly reads = new AsyncLocalStorage<Map<string, Promise<unknown>>>()

  private readonly activeScopes = new Set<Map<string, Promise<unknown>>>()
  private readEpoch = 0

  async withReadScope<T>(work: () => Promise<T>): Promise<T> {
    const scope = new Map<string, Promise<unknown>>()
    this.activeScopes.add(scope)
    try {
      return await this.reads.run(scope, work)
    } finally {
      scope.clear()
      this.activeScopes.delete(scope)
    }
  }

  private memo<T>(key: string, work: () => Promise<T>): Promise<T> {
    const scope = this.reads.getStore()
    if (!scope || !this.activeScopes.has(scope)) return work()
    const existing = scope.get(key)
    if (existing) return existing as Promise<T>
    const result = Promise.resolve().then(work)
    scope.set(key, result)
    return result
  }

  private invalidateReads(): void {
    this.readEpoch++
    for (const scope of this.activeScopes) scope.clear()
    this.representations.clear()
  }

  /** These reads all use GET with the transport's fixed JSON representation
   * headers. The full repository-qualified path plus its sorted query is
   * therefore the exact resource key; raw/file/readiness reads stay separate.
   * Both caching layers — the cross-tick ETag cache and the tick-scope memo —
   * hold the raw representation, and every caller validates it with its own
   * schema, so consumers of one path share one wire request and one
   * validator without seeing each other's parsed view. A representation
   * that fails a caller's validation loses its validator. */
  private async revalidate<T>(
    schema: z.ZodType<T>,
    path: string,
    operation: string,
    query?: Record<string, string>,
  ): Promise<T> {
    const key = resourceKey(path, query)
    const raw = await this.memo(`http:${key}`, () =>
      this.fetchRepresentation(path, operation, query),
    )
    return this.validated(schema, key, raw, operation).value
  }

  /** Unmemoized conditional read for reads documented as fresh: it reaches
   * GitHub every time (a 304 still proves currency), reusing only the ETag. */
  private async revalidateResource<T>(
    schema: z.ZodType<T>,
    path: string,
    operation: string,
    query?: Record<string, string>,
  ): Promise<{ value: T; link?: string }> {
    const key = resourceKey(path, query)
    return this.validated(
      schema,
      key,
      await this.fetchRepresentation(path, operation, query),
      operation,
    )
  }

  private validated<T>(
    schema: z.ZodType<T>,
    key: string,
    raw: Representation,
    operation: string,
  ): { value: T; link?: string } {
    try {
      const value = this.parse(schema, { status: 200, headers: {}, json: raw.json }, operation)
      return { value, ...(raw.link !== undefined ? { link: raw.link } : {}) }
    } catch (error) {
      // Only validated representations keep validators: evict the one this
      // caller rejected, unless a newer representation already replaced it.
      if (this.representations.get(key)?.json === raw.json) this.representations.delete(key)
      throw error
    }
  }

  private async fetchRepresentation(
    path: string,
    operation: string,
    query?: Record<string, string>,
  ): Promise<Representation> {
    const key = resourceKey(path, query)
    const epoch = this.readEpoch
    const cached = this.representations.get(key)
    try {
      const opts: GitHubRequestOpts = {
        ...(query !== undefined ? { query } : {}),
        ...(cached ? { headers: { 'If-None-Match': cached.etag } } : {}),
      }
      const response = await this.request(
        'GET',
        path,
        Object.keys(opts).length > 0 ? opts : undefined,
      )
      if (response.status === 304) {
        if (!cached) throw new Error(`unsolicited GitHub 304 for ${operation}`)
        return { json: cached.json, ...(cached.link !== undefined ? { link: cached.link } : {}) }
      }
      const link = response.headers.link
      const representation: Representation = {
        json: response.json,
        ...(link !== undefined ? { link } : {}),
      }
      if (epoch !== this.readEpoch) return representation
      this.representations.delete(key)
      if (response.headers.etag && response.json !== undefined)
        this.representations.set(key, { etag: response.headers.etag, ...representation })
      while (this.representations.size > REPRESENTATION_CACHE_CAP) {
        this.representations.delete(this.representations.keys().next().value!)
      }
      return representation
    } catch (error) {
      if (epoch === this.readEpoch) this.representations.delete(key)
      throw error
    }
  }

  /** Bounded waits between mergeability re-queries on the UNKNOWN path. */
  private readonly mergeabilityRetryDelaysMs: number[]

  /** Per-instance GraphQL availability. Liveness of this environment, never
   * a durable fact: another dispatcher may reach GraphQL. A refusal holds for
   * {@link GITHUB_GRAPHQL_RECHECK_MS}; any successful GraphQL call proves it
   * available. */
  private graphqlState:
    | { kind: 'unknown' }
    | { kind: 'available' }
    | {
        kind: 'unavailable'
        until: number
      } = { kind: 'unknown' }
  private graphqlProbe?: Promise<boolean>

  /** Whether GraphQL is reachable, probing at most once per recheck window
   * with a read-only query. Single-flight: the window is armed before the
   * probe is sent, and a probe that fails for any other reason restores the
   * previous state and re-throws. */
  private async graphqlAvailable(): Promise<boolean> {
    const state = this.graphqlState
    if (state.kind === 'available') return true
    if (state.kind === 'unavailable' && this.now() < state.until) return false
    if (this.graphqlProbe !== undefined) return this.graphqlProbe
    this.graphqlState = { kind: 'unavailable', until: this.now() + GITHUB_GRAPHQL_RECHECK_MS }
    const probe = (async () => {
      try {
        await this.graphql('rateLimit', graphqlProbeData, GRAPHQL_PROBE_QUERY, {})
        return true
      } catch (error) {
        if (isGitHubGraphQLUnavailable(error)) return false
        this.graphqlState = state
        throw error
      }
    })()
    this.graphqlProbe = probe
    try {
      return await probe
    } finally {
      this.graphqlProbe = undefined
    }
  }

  private readonly now: () => number

  constructor(
    opts: {
      now?: () => number
      transport?: GitHubRequest
      exec?: Exec
      /** Literal token, or a resolver. Absent: the adapter resolves
       * `GITHUB_TOKEN`, `GH_TOKEN`, then the gh CLI login lazily through its
       * own exec seam. */
      token?: GitHubTokenSource
      repository?: string
      repoRoot?: string
      env?: Readonly<Record<string, string | undefined>>
      /** Bounded waits between mergeability re-queries when GitHub reports
       * `mergeable_state: 'unknown'` (mergeability still being computed).
       * Defaults to `MERGEABILITY_RETRY_DELAYS_MS` (7 re-queries, ~30 s);
       * tests inject `[0, 0]` or all-zero schedules so no test sleeps. */
      mergeabilityRetryDelaysMs?: number[]
      /** Process label: the default transport refuses to send a request
       * without a credential. Absent, the environment's
       * `AB_GITHUB_REQUIRE_CREDENTIAL` marker decides. */
      requireCredential?: string
      /** Request seam for the default transport; absent ⇒ global `fetch`. */
      fetchFn?: typeof fetch
    } = {},
  ) {
    this.now = opts.now ?? Date.now
    this.exec = opts.exec ?? bunExec
    this.env = opts.env ?? {}
    this.token = opts.token !== undefined ? opts.token : githubTokenSource(this.env, this.exec)
    // Credential order: explicit token → GITHUB_TOKEN/GH_TOKEN → the gh CLI's
    // stored login, probed lazily through this adapter's exec seam on the
    // first request. A request that still goes out anonymously carries the
    // miss reason in its error, so nothing is probed at construction time.
    const requireCredential = githubCredentialRequirement(this.env, opts.requireCredential)
    const transport =
      opts.transport ??
      createGitHubFetchTransport({
        token: this.token,
        ...(requireCredential !== undefined ? { requireCredential } : {}),
        ...(opts.fetchFn !== undefined ? { fetchFn: opts.fetchFn } : {}),
      })
    this.transport = async (...args) =>
      guardedForgeRequest(async () => {
        // A request for a quota a successful response already reported
        // exhausted fails as the refusal it would have met, without being
        // sent, so the guard's cooldown starts without an avoidable
        // rejection. Thrown before the observers below: a skipped call is
        // not a provider request.
        const resource = githubRequestResource(args[0], args[1])
        const exhausted = this.quotaExhaustion.admit(resource, this.now())
        if (resource !== undefined && exhausted !== undefined) {
          const failure = githubQuotaExhaustedFailure(resource, exhausted)
          // Only an explicit override of evidence the kernel recorded lets
          // the request through as a probe; its answer decides what follows.
          if (
            (await forgeRequestExhausted(failure, { quota: resource, seq: exhausted.seq })) !==
            'probe'
          )
            throw failure
          this.quotaExhaustion.release(resource, exhausted.seq)
        }
        const context = forgeRequestContext()
        let outcome: 'restPrimary' | 'restNotModified' | 'graphql' | undefined
        // Captured opportunistically from every answer, 304s and limited
        // failures included; no `/rate_limit` request is ever made for it.
        let rateLimit: ForgeRateLimitObservation | undefined
        if (args[1] === 'graphql') outcome = 'graphql'
        try {
          const response = await transport(...args)
          outcome ??= response.status === 304 ? 'restNotModified' : 'restPrimary'
          rateLimit = githubRateLimitSnapshot(response.headers ?? {})
          // Refusals are classified below as before; only successes add evidence.
          this.quotaExhaustion.observe(rateLimit, response.unauthenticated, this.now())
          return response
        } catch (error) {
          if (error instanceof GitHubApiError) {
            outcome ??= 'restPrimary'
            // Read before classification: a `ForgeFailure` drops the headers.
            rateLimit = githubRateLimitSnapshot(error.headers ?? {})
          }
          let classified = classifyGitHubFailure(error, this.now())
          if (args[1] === 'graphql') {
            classified = classifyGitHubGraphQLRefusal(classified)
            if (isGitHubGraphQLUnavailable(classified))
              this.graphqlState = {
                kind: 'unavailable',
                until: this.now() + GITHUB_GRAPHQL_RECHECK_MS,
              }
          }
          throw classified
        } finally {
          for (const observer of this.requestObservers)
            observer({
              ...context,
              ...(outcome ? { outcome } : {}),
              ...(rateLimit ? { rateLimit } : {}),
            })
        }
      })
    if (opts.repository !== undefined && opts.repository !== '') {
      this.explicitRepository = opts.repository
    } else if (this.env.AB_REPOSITORY !== undefined && this.env.AB_REPOSITORY !== '') {
      this.explicitRepository = this.env.AB_REPOSITORY
    }
    this.repoRoot = opts.repoRoot
    this.mergeabilityRetryDelaysMs = opts.mergeabilityRetryDelaysMs ?? MERGEABILITY_RETRY_DELAYS_MS
    this.prAttachments = new GitHubPrAttachmentHosting({ transport: this.transport })
  }

  /** Memoized owner/name. `null` means "could not prove coordinates" — the
   * caller decides whether that is fatal (direct calls) or a deferral
   * (auto-merge gate probes). */
  private async repoCoordinates(): Promise<RepoCoordinates | null> {
    this.coordinates ??= await this.resolveCoordinates()
    return this.coordinates
  }

  private async resolveCoordinates(): Promise<RepoCoordinates | null> {
    if (this.explicitRepository !== undefined) return parseRepoCoordinates(this.explicitRepository)
    // Worktree/checkout mode only: the last-resort probe reads the checkout's
    // origin. Origin mode always exports AB_REPOSITORY, so this never runs.
    if (this.repoRoot !== undefined) {
      try {
        const result = await this.exec(['git', 'remote', 'get-url', 'origin'], {
          cwd: this.repoRoot,
          signal: undefined,
        })
        if (result.exitCode === 0) {
          const raw = result.stdout.trim()
          if (raw !== '') return parseRepoCoordinates(raw)
        }
      } catch {
        // Fall through to the error.
      }
    }
    return null
  }

  private requireCoordinates(): Promise<RepoCoordinates> {
    return this.repoCoordinates().then((coordinates) => {
      if (coordinates === null) {
        throw new Error(
          'GitHub forge could not resolve the repository owner/name — pass ' +
            "--repository <origin>, export AB_REPOSITORY, or set the checkout's origin remote",
        )
      }
      return coordinates
    })
  }

  private readonly requestObservers = new Set<ForgeRequestObserver>()
  observeRequests(observer: ForgeRequestObserver): () => void {
    this.requestObservers.add(observer)
    return () => {
      this.requestObservers.delete(observer)
    }
  }

  private async request(
    method: string,
    path: string,
    opts?: GitHubRequestOpts,
  ): Promise<GitHubResponse> {
    if (method !== 'GET' && path !== 'graphql') this.invalidateReads()
    return this.transport(method, path, opts)
  }

  private parse<T>(schema: z.ZodType<T>, response: GitHubResponse, operation: string): T {
    const parsed = schema.safeParse(response.json)
    if (!parsed.success) {
      throw new Error(`unexpected GitHub response for ${operation}: ${parsed.error.message}`)
    }
    return parsed.data
  }

  private async getJson<T>(
    schema: z.ZodType<T>,
    path: string,
    operation: string,
    opts?: GitHubRequestOpts,
  ): Promise<T> {
    return this.parse(schema, await this.request('GET', path, opts), operation)
  }

  /** One GraphQL operation over the shared transport: POST the document,
   * validate the envelope, and surface the API-level `errors` array as a
   * thrown error — GitHub answers HTTP 200 even when the mutation failed. */
  private async graphql<T>(
    operation: string,
    schema: z.ZodType<T>,
    query: string,
    variables: Record<string, unknown>,
  ): Promise<T> {
    if (/^\s*mutation\b/.test(query)) this.invalidateReads()
    const response = await this.request('POST', 'graphql', { body: { query, variables } })
    const envelope = z
      .object({
        data: z.unknown().optional(),
        errors: z.array(z.object({ message: z.string() }).passthrough()).optional(),
      })
      .safeParse(response.json)
    if (!envelope.success) {
      throw new Error(
        `unexpected GitHub GraphQL envelope for ${operation}: ${envelope.error.message}`,
      )
    }
    const errors = envelope.data.errors
    if (errors !== undefined && errors.length > 0) {
      throw classifyGitHubFailure(
        new GitHubApiError(
          response.status,
          `GitHub GraphQL ${operation} failed: ${errors.map((e) => e.message).join('; ')}`,
          response.json,
          response.headers,
        ),
        this.now(),
      )
    }
    // Any answered operation proves the endpoint reachable from here.
    this.graphqlState = { kind: 'available' }
    if (envelope.data.data === undefined || envelope.data.data === null) {
      throw new Error(`GitHub GraphQL ${operation} returned no data`)
    }
    const parsed = schema.safeParse(envelope.data.data)
    if (!parsed.success) {
      throw new Error(`unexpected GitHub GraphQL data for ${operation}: ${parsed.error.message}`)
    }
    return parsed.data
  }

  // ── Forge operations ───────────────────────────────────────────────────────

  /** Ordinary phase publication extends history; reconcile uses the separate guarded rewrite capability.
   * Only ever called from worktree-side terminals and contract fixtures. */
  async confirmPublication(workspacePath: string, branch: string, sha: string): Promise<boolean> {
    this.invalidateReads()
    if ((await remoteBranchHead(this.exec, workspacePath, branch)) !== sha) return false
    await refreshBranchCache(this.exec, workspacePath, branch, sha)
    return true
  }

  async pushBranch(workspacePath: string, branch: string, sha?: string): Promise<void> {
    this.invalidateReads()
    await publishBranch(this.exec, workspacePath, branch, sha)
  }

  async openPr(opts: {
    workspacePath: string
    head: string
    base: string
    title: string
    body: string
    mergeMessage?: string
    issueLinks?: readonly IssueLink[]
  }): Promise<PrRef> {
    // Idempotent by head branch (SPEC §8.7 crash paths): finalize's `ab done`
    // opens the PR BEFORE appending finalize.completed, so a crash or store
    // failure between the two makes the retry call openPr again. Adopting the
    // open PR instead of erroring on the duplicate makes the re-run a
    // harmless retry — the same rationale that makes push-before-event safe
    // for implement.
    const { owner, name } = await this.requireCoordinates()
    const repoPath = `repos/${encodeURIComponent(owner)}/${encodeURIComponent(name)}`
    const probe = async () => {
      const listed = await this.getJson(
        z.array(
          restPrRef.extend({
            head: z.object({ sha: z.string().min(1), ref: z.string().min(1) }),
            base: z.object({ ref: z.string().min(1) }),
          }),
        ),
        `${repoPath}/pulls?head=${encodeURIComponent(`${owner}:${opts.head}`)}&base=${encodeURIComponent(opts.base)}&state=open`,
        'open PR probe',
      )
      const existing = listed.find((pr) => pr.head.ref === opts.head && pr.base.ref === opts.base)
      if (existing === undefined) return undefined
      return { number: existing.number, url: existing.html_url, headSha: existing.head.sha }
    }
    const links = opts.issueLinks ?? []
    const repository = `${owner}/${name}`
    // An adopted PR keeps its title and prose, but its keyword lines converge
    // to the same canonical form a fresh PR gets, so a retry, re-finalize or
    // hand-opened PR never keeps stale or closing references.
    const adopt = async (pr: PrRef): Promise<PrRef> => {
      if (links.length > 0) await this.convergeIssueKeywords(pr.number, links)
      return pr
    }
    const existing = await probe()
    if (existing) return adopt(existing)
    try {
      const created = this.parse(
        restPrRef,
        await this.request('POST', `${repoPath}/pulls`, {
          body: {
            title: neutralizeClosingReferences(opts.title, links, { repository }),
            head: opts.head,
            base: opts.base,
            body: withIssueKeywords(opts.body, links, { repository, trailers: false }),
          },
        }),
        'PR create',
      )
      return { number: created.number, url: created.html_url, headSha: created.head.sha }
    } catch (error) {
      if (isForgeFailure(error) || error instanceof ForgeRequestDeferred) throw error
      if (!(error instanceof GitHubApiError) || error.status < 400 || error.status > 499)
        throw error
      if (error.status === 422) {
        const raced = await probe()
        if (raced) return adopt(raced)
      }
      // Any other client error is a rejection a retry cannot fix. GitHub's
      // documented error body is `message` plus optional `errors[]` entries
      // that may carry their own `message`.
      const validation = z
        .object({
          message: z.string().optional(),
          errors: z.array(z.object({ message: z.string().optional() }).passthrough()).optional(),
        })
        .passthrough()
        .safeParse(error.body)
      const details = validation.success
        ? (validation.data.errors ?? []).flatMap((item) => (item.message ? [item.message] : []))
        : []
      const summary = validation.success ? validation.data.message : undefined
      const forgeMessage = summary
        ? details.length > 0
          ? `${summary}: ${details.join('; ')}`
          : summary
        : error.message
      const noCommits =
        error.status === 422 ? details.find((item) => /no commits between/i.test(item)) : undefined
      if (noCommits) throw new NoCommitsBetweenBranchesError(noCommits, { forgeMessage })
      throw new ForgeRejection(error.message, {
        forge: 'GitHub',
        status: error.status,
        forgeMessage,
      })
    }
  }

  /** Janitor poll (SPEC §15.7): merged / closed / mergeability for one PR.
   * With a cached ETag the read revalidates via `If-None-Match`: a 304 Not
   * Modified returns the cached previous result — the same result the previous
   * poll produced — and a 200 refreshes the cached ETag alongside the parsed
   * state (terminal `merged`/`closed` results included, uniformly). Without a
   * cached ETag (first poll, cache loss) or when the provider omits an `ETag`
   * response header, this is byte-for-byte the unconditional poll: 304
   * handling only ever applies to requests that carry conditional headers. */
  async getPrState(_workspacePath: string, number: number): Promise<PrState> {
    const { owner, name } = await this.requireCoordinates()
    const prPath = `repos/${encodeURIComponent(owner)}/${encodeURIComponent(name)}/pulls/${number}`
    const view = await this.prView(number, prPath)
    let state: PrState
    if (view.merged) {
      // §15.7 [D1]: pr.merged records the squash commit as the landing
      // point — a merged PR without one is unusable, not mappable.
      if (view.merge_commit_sha === null) {
        throw new Error(`GitHub reports PR #${number} merged with no merge_commit_sha`)
      }
      state = {
        state: 'merged',
        sha: view.merge_commit_sha,
        ...(view.head ? { headSha: view.head.sha } : {}),
      }
    } else {
      switch (view.state) {
        case 'closed':
          state = { state: 'closed' }
          break
        case 'open':
          state = {
            state: 'open',
            mergeable: view.mergeable,
            ...(view.auto_merge !== undefined ? { nativeAutoMerge: view.auto_merge !== null } : {}),
            ...(view.head ? { headSha: view.head.sha } : {}),
          }
      }
    }
    return state
  }

  /** Forge CI at one exact commit: two conditional GETs through the ETag
   * representation cache, so an unchanged head costs two 304s. Errors
   * propagate; the caller treats them as unknown CI. */
  async inspectHeadChecks(_workspacePath: string, sha: string): Promise<HeadChecks> {
    const { owner, name } = await this.requireCoordinates()
    const commit = `repos/${encodeURIComponent(owner)}/${encodeURIComponent(name)}/commits/${encodeURIComponent(sha)}`
    const [runs, statuses] = await Promise.all([
      this.revalidate(
        restCheckRuns,
        `${commit}/check-runs?filter=latest&per_page=100`,
        `check runs at ${sha}`,
      ),
      this.revalidate(restCombinedStatus, `${commit}/status?per_page=100`, `statuses at ${sha}`),
    ])
    return classifyHeadChecks(
      runs.check_runs.map((run) => ({
        name: run.name,
        status: run.status,
        conclusion: run.conclusion,
        ...((run.html_url ?? run.details_url) ? { url: (run.html_url ?? run.details_url)! } : {}),
      })),
      statuses.statuses.map((status) => ({
        context: status.context,
        state: status.state,
        ...(status.target_url ? { url: status.target_url } : {}),
      })),
      runs.total_count > runs.check_runs.length || statuses.total_count > statuses.statuses.length,
    )
  }

  private async hooksPath(): Promise<string> {
    const { owner, name } = await this.requireCoordinates()
    return `repos/${encodeURIComponent(owner)}/${encodeURIComponent(name)}/hooks`
  }

  /** Every repository hook (GitHub caps them at 20, so one page) and the
   * first page's `X-OAuth-Scopes`. Throws the transport's error. */
  private async listWebhooks(): Promise<{ hooks: ForgeWebhook[]; scopes?: string }> {
    const path = await this.hooksPath()
    const hooks: ForgeWebhook[] = []
    let scopes: string | undefined
    for (let page = 1; page <= 10; page++) {
      const response = await this.request('GET', path, {
        query: { per_page: '100', page: String(page) },
      })
      if (page === 1) scopes = response.headers['x-oauth-scopes']
      const listed = this.parse(z.array(githubWebhookSchema), response, 'repository webhooks')
      hooks.push(...listed.map(toForgeWebhook))
      if (listed.length < 100) break
    }
    return { hooks, ...(scopes !== undefined ? { scopes } : {}) }
  }

  async inspectWebhooks(): Promise<ForgeWebhookInspection> {
    try {
      const { hooks, scopes } = await this.listWebhooks()
      return { ...classifyWebhookAccess(scopes), webhooks: hooks }
    } catch (error) {
      const denied = webhookRefusal(error)
      if (denied) return { access: 'denied', detail: denied.detail, webhooks: [] }
      throw error
    }
  }

  async ensureWebhook(spec: ForgeWebhookSpec): Promise<{
    outcome: 'created' | 'updated' | 'verified'
    webhook: ForgeWebhook
  }> {
    const contentType = githubContentType(spec.contentType)
    if (spec.contentType !== 'application/json' || contentType === undefined)
      throw new Error(`unsupported webhook content type ${spec.contentType}`)
    try {
      const path = await this.hooksPath()
      const existing = findWebhookByUrl((await this.listWebhooks()).hooks, spec.url)
      if (existing !== undefined && webhookDrift(existing, spec).length === 0 && !spec.secret)
        return { outcome: 'verified', webhook: existing }
      if (!spec.secret) throw new ForgeWebhookSecretRequired(spec.url)
      // Every write sets the secret: GitHub removes a previously set secret
      // from a hook updated without one.
      const body = {
        active: true,
        events: [...spec.events],
        config: {
          url: spec.url,
          content_type: contentType,
          insecure_ssl: '0',
          secret: spec.secret,
        },
      }
      const response =
        existing === undefined
          ? await this.request('POST', path, { body: { name: 'web', ...body } })
          : await this.request('PATCH', `${path}/${encodeURIComponent(existing.id)}`, { body })
      const operation = existing === undefined ? 'webhook create' : 'webhook update'
      const parsed = githubWebhookSchema.safeParse(response.json)
      if (!parsed.success) throw new Error(`unexpected GitHub response for ${operation}`)
      return {
        outcome: existing === undefined ? 'created' : 'updated',
        webhook: toForgeWebhook(parsed.data),
      }
    } catch (error) {
      throw webhookRefusal(error) ?? error
    }
  }

  async pingWebhook(id: string): Promise<void> {
    try {
      await this.request('POST', `${await this.hooksPath()}/${encodeURIComponent(id)}/pings`)
    } catch (error) {
      throw webhookRefusal(error) ?? error
    }
  }

  private prView(number: number, path: string) {
    return this.memo(`pr:${number}`, () => this.revalidate(restPrState, path, `PR #${number} poll`))
  }

  async primeNodeReads(input: {
    workspacePath: string
    parent: string
    head: string
    prNumber?: number
  }): Promise<void> {
    const scope = this.reads.getStore()
    if (!scope || !this.activeScopes.has(scope)) return
    const epoch = this.readEpoch
    const { owner, name } = await this.requireCoordinates()
    const root = `repos/${encodeURIComponent(owner)}/${encodeURIComponent(name)}`
    let headSha: string
    let parentSha: string
    let ahead: number
    if (input.prNumber !== undefined) {
      const view = await this.prView(input.prNumber, `${root}/pulls/${input.prNumber}`)
      if (view.merged || view.state === 'closed') return
      if (
        view.head?.ref !== input.head ||
        view.head.repo?.full_name.toLowerCase() !== `${owner}/${name}`.toLowerCase()
      )
        return
      headSha = view.head.sha
      const comparison = await this.revalidate(
        nodeComparison,
        `${root}/compare/${encodeURIComponent(input.parent)}...${encodeURIComponent(headSha)}`,
        'node observation',
      )
      parentSha = comparison.base_commit.sha
      ahead = comparison.ahead_by
    } else {
      parentSha = await this.remoteBranchSha(input.parent)
      const comparison = await this.revalidate(
        nodeComparison,
        `${root}/compare/${encodeURIComponent(input.head)}...${encodeURIComponent(parentSha)}`,
        'node observation',
      )
      headSha = comparison.base_commit.sha
      ahead = comparison.behind_by
    }
    if (epoch !== this.readEpoch) return this.primeNodeReads(input)
    if (!this.activeScopes.has(scope)) return
    scope.set(`branch:${input.parent}`, Promise.resolve(parentSha))
    scope.set(`branch:${input.head}`, Promise.resolve(headSha))
    scope.set(
      `compare:${input.parent}:${input.head}`,
      Promise.resolve({ parentSha, headSha, ahead }),
    )
  }

  async mergeLinearStack(
    _workspacePath: string,
    number: number,
    expectedHead: string,
  ): Promise<string> {
    const { owner, name } = await this.requireCoordinates()
    const response = await this.request(
      'PUT',
      `repos/${encodeURIComponent(owner)}/${encodeURIComponent(name)}/pulls/${number}/merge`,
      { body: { sha: expectedHead, merge_method: 'rebase' } },
    )
    const result = this.parse(
      z.object({ merged: z.literal(true), sha: z.string().min(1), message: z.string() }),
      response,
      'linear stack merge',
    )
    return result.sha
  }
  async inspectReadiness(input: ForgeReadinessInput) {
    const { owner, name } = await this.requireCoordinates()
    return inspectGitHubReadiness({ request: this.request.bind(this), owner, name, input })
  }

  async inspectMergeFreshness(branch: string): Promise<{ fenced: boolean; evidence: string[] }> {
    const evidence: string[] = []
    try {
      const { owner, name } = await this.requireCoordinates()
      const protectionSchema = z.object({
        enforce_admins: z.object({ enabled: z.boolean() }),
        required_status_checks: z
          .object({
            strict: z.boolean(),
            contexts: z.array(z.string()).optional(),
            checks: z.array(z.object({ context: z.string() })).optional(),
          })
          .nullable(),
      })
      const { value: protection } = await this.revalidateResource(
        protectionSchema,
        `repos/${encodeURIComponent(owner)}/${encodeURIComponent(name)}/branches/${encodeURIComponent(branch)}/protection`,
        'merge freshness protection read',
      )
      const checks = protection.required_status_checks
      if (
        protection.enforce_admins.enabled &&
        checks?.strict &&
        (checks.contexts?.length ?? 0) + (checks.checks?.length ?? 0) > 0
      )
        return {
          fenced: true,
          evidence: [
            `Classic protection on ${branch} requires current branches and nonempty checks, including administrators.`,
          ],
        }
      evidence.push('Classic protection does not prove enforced freshness for all merge actors.')
    } catch (error) {
      // A rate limit or cooldown is an unreadable forge, never best-effort evidence.
      if (isForgeFailure(error) || error instanceof ForgeRequestDeferred) throw error
      evidence.push('Classic freshness protection could not be inspected authoritatively.')
    }
    try {
      const { owner, name } = await this.requireCoordinates()
      const root = `repos/${encodeURIComponent(owner)}/${encodeURIComponent(name)}`
      const ruleSchema = z.object({
        type: z.string(),
        ruleset_id: z.number().int().positive().optional(),
        parameters: z.unknown().optional(),
      })
      const rules: z.infer<typeof ruleSchema>[] = []
      for (let page = 1; ; page++) {
        const { value: batch } = await this.revalidateResource(
          z.array(ruleSchema),
          `${root}/rules/branches/${encodeURIComponent(branch)}`,
          'merge freshness rules read',
          { per_page: '100', page: String(page) },
        )
        rules.push(...batch)
        if (batch.length < 100) break
      }
      for (const rule of rules) {
        if (rule.type !== 'required_status_checks' || !rule.ruleset_id) continue
        const parameters = z
          .object({
            strict_required_status_checks_policy: z.boolean(),
            required_status_checks: z.array(z.object({ context: z.string() })),
          })
          .safeParse(rule.parameters)
        if (
          !parameters.success ||
          !parameters.data.strict_required_status_checks_policy ||
          !parameters.data.required_status_checks.length
        )
          continue
        // Repository ruleset reads include inherited organization rulesets.
        // Omitted bypass data is uncertainty, never proof of an empty list.
        const { value: ruleset } = await this.revalidateResource(
          z.object({ enforcement: z.literal('active'), bypass_actors: z.array(z.unknown()) }),
          `${root}/rulesets/${rule.ruleset_id}`,
          'merge freshness ruleset read',
          { includes_parents: 'true' },
        )
        if (!ruleset.bypass_actors.length)
          return {
            fenced: true,
            evidence: [
              `Effective ruleset ${rule.ruleset_id} requires current branches and nonempty checks with no bypass actors.`,
            ],
          }
      }
      evidence.push('Effective rules do not prove strict freshness without bypass actors.')
    } catch (error) {
      if (isForgeFailure(error) || error instanceof ForgeRequestDeferred) throw error
      evidence.push(
        'Effective freshness rules or bypass permissions could not be inspected completely.',
      )
    }
    return { fenced: false, evidence }
  }

  async retargetPr(workspacePath: string, number: number, base: string): Promise<void> {
    const before = await this.inspectLandingPr(workspacePath, number)
    if (!before.open) throw new Error(`PR #${number} is no longer open`)
    if (before.base === base) return
    const { owner, name } = await this.requireCoordinates()
    const response = await this.request(
      'PATCH',
      `repos/${encodeURIComponent(owner)}/${encodeURIComponent(name)}/pulls/${number}`,
      { body: { base } },
    )
    const pr = this.parse(
      z.object({
        number: z.number().int(),
        state: z.string(),
        merged: z.boolean(),
        base: z.object({ ref: z.string() }),
        head: z.object({ ref: z.string(), sha: z.string() }),
      }),
      response,
      `retarget PR #${number}`,
    )
    if (
      response.status !== 200 ||
      pr.number !== number ||
      pr.state !== 'open' ||
      pr.merged ||
      pr.base.ref !== base ||
      pr.head.ref !== before.head ||
      pr.head.sha !== before.headSha
    )
      throw new Error(`PR #${number} retarget acknowledgement disagrees with requested base/head`)
    this.invalidateReads()
  }

  /** Rewrite a node PR's keyword paragraph for its set and confirm it by
   * readback. Prose is preserved; stale lines for linked issues are
   * replaced, so a later downgrade flips `Closes` to `Refs`, and a closing
   * reference to a `refs` issue in the title is neutralized. */
  async updatePrIssueLinks(
    _workspacePath: string,
    number: number,
    issueLinks: readonly IssueLink[],
  ): Promise<void> {
    await this.convergeIssueKeywords(number, issueLinks)
  }

  /** Bring an open PR's title and body to the canonical keyword form for
   * `issueLinks`: neutralize the title, recompose the body's keyword lines,
   * PATCH only the fields that differ, and confirm both by readback. The
   * title and prose are otherwise kept. Idempotent. */
  private async convergeIssueKeywords(
    number: number,
    issueLinks: readonly IssueLink[],
  ): Promise<void> {
    const { owner, name } = await this.requireCoordinates()
    const path = `repos/${encodeURIComponent(owner)}/${encodeURIComponent(name)}/pulls/${number}`
    const repository = `${owner}/${name}`
    const view = z.object({
      state: z.string(),
      merged: z.boolean().optional(),
      title: z.string(),
      body: z.string().nullable(),
    })
    // Unconditional on purpose: the readback follows a PATCH that cleared
    // every validator, and the first read decides that PATCH.
    const read = async (operation: string) =>
      this.parse(view, await this.request('GET', path), operation)
    const normalize = (body: string | null): string => (body ?? '').replace(/\r\n/g, '\n')
    const before = await read(`PR #${number} body`)
    if (before.state !== 'open' || before.merged === true)
      throw new Error(`PR #${number} is not open; issue keywords not updated`)
    const current = normalize(before.body)
    const desired = withIssueKeywords(current, issueLinks, { repository, trailers: false })
    const title = neutralizeClosingReferences(before.title, issueLinks, { repository })
    const patch = {
      ...(title !== before.title ? { title } : {}),
      ...(current.trimEnd() !== desired.trimEnd() ? { body: desired } : {}),
    }
    if (Object.keys(patch).length > 0) {
      await this.request('PATCH', path, { body: patch })
      this.invalidateReads()
    }
    const after = await read(`PR #${number} body readback`)
    if (after.title !== title)
      throw new Error(`PR #${number} title readback disagrees with issue keywords`)
    if (normalize(after.body).trimEnd() !== desired.trimEnd())
      throw new Error(`PR #${number} body readback disagrees with issue keywords`)
  }

  async inspectLandingPr(_workspacePath: string, number: number) {
    const { owner, name } = await this.requireCoordinates()
    const schema = z.object({
      state: z.enum(['open', 'closed']),
      merged: z.boolean(),
      draft: z.boolean(),
      base: z.object({ ref: z.string() }),
      head: z.object({ ref: z.string(), sha: z.string() }),
    })
    // Fresh: unmemoized, conditional on the PR path's shared validator.
    const { value: pr } = await this.revalidateResource(
      schema,
      `repos/${encodeURIComponent(owner)}/${encodeURIComponent(name)}/pulls/${number}`,
      `node merge PR #${number}`,
    )
    return {
      base: pr.base.ref,
      head: pr.head.ref,
      headSha: pr.head.sha,
      open: pr.state === 'open' && !pr.merged && !pr.draft,
    }
  }

  async closePr(workspacePath: string, number: number): Promise<ClosePrResult> {
    const before = await this.getPrState(workspacePath, number)
    if (before.state === 'merged' || before.state === 'closed') return before

    const { owner, name } = await this.requireCoordinates()
    const prPath = `repos/${encodeURIComponent(owner)}/${encodeURIComponent(name)}/pulls/${number}`
    let closeError: unknown
    try {
      await this.request('PATCH', prPath, { body: { state: 'closed' } })
    } catch (error) {
      if (isForgeFailure(error) || error instanceof ForgeRequestDeferred) throw error
      closeError = error
    }
    // Re-read even after a mutation failure: GitHub may have merged the PR in
    // the inspection-to-close race, and merged state must never be overwritten.
    const after = await this.getPrState(workspacePath, number)
    if (after.state === 'merged' || after.state === 'closed') return after
    if (closeError !== undefined) throw closeError
    throw new Error(`GitHub PR #${number} remained open after the close request`)
  }

  async deleteBranch(_workspacePath: string, branch: string): Promise<void> {
    const ref = `refs/heads/${branch}`
    if (!isValidGitBranchName(branch)) {
      throw new Error(`GitHub branch cleanup rejected invalid ref ${ref}`)
    }
    const { owner, name } = await this.requireCoordinates()
    const repoPath = `repos/${encodeURIComponent(owner)}/${encodeURIComponent(name)}`
    try {
      // Unconditional on purpose: a one-shot probe before the DELETE.
      await this.request('GET', `${repoPath}/git/ref/heads/${encodeURIComponent(branch)}`)
    } catch (error) {
      if (isForgeFailure(error) || error instanceof ForgeRequestDeferred) throw error
      if (error instanceof GitHubApiError && error.status === 404) return // idempotent
      throw error
    }
    try {
      await this.request('DELETE', `${repoPath}/git/refs/heads/${branch}`)
    } catch (error) {
      if (isForgeFailure(error) || error instanceof ForgeRequestDeferred) throw error
      // A probe/delete race (branch deleted elsewhere) is still a success.
      if (error instanceof GitHubApiError && error.status === 404) return
      throw error
    }
  }

  /** Read the provider's projected native desired state, plus the PR's node
   * id — the GraphQL mutations key on the node id, not the PR number.
   * Mutations are not acknowledgements: only an independent follow-up
   * observation can make an `applied` result durable. */
  private async nativeAutoMergeView(number: number): Promise<{ enabled: boolean; nodeId: string }> {
    const { owner, name } = await this.requireCoordinates()
    const { value: view } = await this.revalidateResource(
      restNativeAutoMerge,
      `repos/${encodeURIComponent(owner)}/${encodeURIComponent(name)}/pulls/${number}`,
      `PR #${number} native auto-merge read`,
    )
    return { enabled: view.auto_merge !== null, nodeId: view.node_id }
  }

  async inspectLandingGate(branch: string): Promise<import('../types').LandingGateInspection> {
    const result = await this.mergeGatePresence(branch, false, true)
    if (result.kind === 'deferred') return { kind: 'unproven', reason: result.reason.detail }
    return result.presence === 'absent'
      ? { kind: 'proved-ungated' }
      : { kind: 'gated', reason: `Branch ${branch} has merge-blocking protection or rules` }
  }

  /** Probe both GitHub gate systems for the PR's exact base branch. The one
   * non-success ruleset response that proves absence is GitHub's documented
   * account-plan limitation; even then classic protection must independently
   * parse successfully. Every other uncertainty is returned as a typed,
   * fail-closed deferral rather than escaping into finalize or the janitor. */
  private async mergeGatePresence(
    baseRefName: string,
    requireIdentity = false,
    controlledLanding = false,
  ): Promise<
    | { kind: 'proved'; presence: MergeGatePresence }
    | { kind: 'deferred'; reason: AutoMergeDeferralReason; mergeQueue?: true }
  > {
    const unproven = (detail: string) =>
      ({
        kind: 'deferred',
        reason: { code: 'unproven-gate-state', detail },
      }) as const
    const errorMessage = (error: unknown): string =>
      error instanceof Error ? error.message : String(error)

    const coordinates = await this.repoCoordinates()
    if (coordinates === null) {
      return unproven(
        'GitHub auto-merge gate repository inspection failed: could not resolve the repository owner/name',
      )
    }
    const { owner, name } = coordinates
    const repoPath = `repos/${encodeURIComponent(owner)}/${encodeURIComponent(name)}`
    const branchPath = `${repoPath}/branches/${encodeURIComponent(baseRefName)}`

    let classicGate: boolean | undefined
    let classicError: string | undefined
    try {
      // Scope-local only: a direct squash re-checks the gate the same tick's
      // enable inspection just read, without repeating the requests.
      // The raw branch representation is shared with `remoteBranchSha`.
      const view: Record<string, unknown> = await this.revalidate(
        z.record(z.string(), z.unknown()),
        branchPath,
        'gate branch read',
      )
      if (view.protected === false) {
        // The branch view's own flag proves classic protection absent even
        // when the nested protection object is the unprotected stub.
        classicGate = false
      } else {
        const protection = view.protection
        if (protection === undefined) {
          throw new Error('branch response carries no protection object')
        }
        const classic = classifyClassicProtection(protection)
        if (classic.kind === 'unproven') throw new Error(classic.detail)
        classicGate =
          classic.gate ||
          (controlledLanding &&
            typeof protection === 'object' &&
            protection !== null &&
            'required_pull_request_reviews' in protection &&
            protection.required_pull_request_reviews !== null)
      }
    } catch (error) {
      if (isForgeFailure(error) || error instanceof ForgeRequestDeferred) throw error
      classicError = errorMessage(error)
    }

    let rulesetGate = false
    let planLimited = false
    let rulesPagesRead = 0
    try {
      // Exhaust effective rules, including organization rules. A truncated
      // first page cannot prove absence, even for a bypass-capable token.
      // Scope-local like the branch read above; the outcome carries how many
      // pages succeeded so a memoized failure classifies identically.
      const outcome = await this.memo(`rules:${baseRefName}`, async () => {
        const rules: import('zod').infer<typeof restRulesetRules> = []
        let pagesRead = 0
        try {
          for (let page = 1; ; page++) {
            if (page > 1000) throw new Error('ruleset pagination did not terminate')
            // A 304 replays the cached page and its `link`, so pagination
            // is identical on a cache hit.
            const { value: batch, link } = await this.revalidateResource(
              restRulesetRules,
              `${repoPath}/rules/branches/${encodeURIComponent(baseRefName)}`,
              'ruleset probe',
              { per_page: '100', page: String(page) },
            )
            pagesRead++
            rules.push(...batch)
            const more = link?.includes('rel="next"') === true
            if (batch.length < 100 && !more) break
            if (batch.length === 0) throw new Error('incomplete ruleset pagination')
          }
          return { rules, pagesRead }
        } catch (error) {
          return { error, pagesRead }
        }
      })
      rulesPagesRead = outcome.pagesRead
      if ('error' in outcome) throw outcome.error
      const parsed = outcome.rules
      if (requireIdentity && parsed.some((rule) => rule.type === 'merge_queue')) {
        return {
          ...unproven(
            'GitHub merge queues ignore squash message overrides; merge through a human or change the queue policy to preserve Autobuild-Build identity',
          ),
          mergeQueue: true,
        }
      }
      rulesetGate =
        rulesetsHaveMergeGate(parsed) ||
        (controlledLanding &&
          parsed.some(
            (rule) => rule.type === 'pull_request' || CONTROLLED_WRITE_RULE_TYPES.has(rule.type),
          ))
    } catch (error) {
      if (isForgeFailure(error) || error instanceof ForgeRequestDeferred) throw error
      if (
        rulesPagesRead === 0 &&
        error instanceof GitHubApiError &&
        error.status === 403 &&
        restPlanLimitation.safeParse(error.body).success
      ) {
        planLimited = true
      } else {
        return unproven(`GitHub auto-merge ruleset probe failed: ${errorMessage(error)}`)
      }
    }

    if (planLimited) {
      if (classicGate === undefined) {
        return {
          kind: 'deferred',
          reason: {
            code: 'github-plan-limitation',
            detail:
              'GitHub returned its documented rulesets plan-limitation response, but classic ' +
              `branch protection could not be proven absent: ${classicError ?? 'unknown failure'}`,
          },
        }
      }
      return { kind: 'proved', presence: classicGate ? 'present' : 'absent' }
    }

    if (classicGate === undefined) {
      // The classic response was incomplete, but a ruleset probe that
      // succeeded and found merge-blocking rules proves the branch is gated
      // no matter what the classic response hid — native auto-merge is the
      // correct application either way.
      if (rulesetGate) return { kind: 'proved', presence: 'present' }
      return unproven(
        `GitHub auto-merge classic branch-protection probe failed: ${classicError ?? 'unknown failure'}; ` +
          `the ruleset probe for branch '${baseRefName}' found no merge-blocking rules, ` +
          'so a classic reviews requirement could not be ruled out',
      )
    }
    return {
      kind: 'proved',
      presence: classicGate || rulesetGate ? 'present' : 'absent',
    }
  }

  /**
   * Enable-path PR inspection with bounded mergeability re-query. GitHub's
   * `mergeable_state: 'unknown'` means mergeability is still being computed —
   * transient, commonly observed just after required checks finish — so the
   * same view is re-GET after short waits before concluding, stopping early if
   * native auto-merge appears applied (another actor enabled it; the caller
   * acknowledges adoption without a mutation). Unknown *unrecognized* state
   * strings still throw into the caller's fail-closed handling — only the
   * mapped UNKNOWN value re-queries.
   */
  private async inspectAutoMergeView(
    repoPath: string,
    number: number,
    initial?: LandingView,
  ): Promise<{
    view: z.infer<typeof restAutoMergeView>
    mergeState: MergeStateStatus
    requeries: number
    waitedMs: number
  }> {
    const parsedInitial = initial === undefined ? undefined : restAutoMergeView.safeParse(initial)
    if (parsedInitial?.success === false) {
      throw new Error(
        `unexpected GitHub response for PR #${number} auto-merge inspection: ${parsedInitial.error.message}`,
      )
    }
    const view =
      parsedInitial?.data ??
      (
        await this.revalidateResource(
          restAutoMergeView,
          `${repoPath}/pulls/${number}`,
          `PR #${number} auto-merge inspection`,
        )
      ).value
    let current = view
    let requeries = 0
    let waitedMs = 0
    while (
      current.auto_merge === null &&
      restMergeState(current.mergeable_state) === 'UNKNOWN' &&
      requeries < this.mergeabilityRetryDelaysMs.length
    ) {
      const delay = this.mergeabilityRetryDelaysMs[requeries] ?? 0
      await sleep(delay)
      waitedMs += delay
      requeries += 1
      current = (
        await this.revalidateResource(
          restAutoMergeView,
          `${repoPath}/pulls/${number}`,
          `PR #${number} auto-merge inspection`,
        )
      ).value
    }
    return {
      view: current,
      mergeState: restMergeState(current.mergeable_state),
      requeries,
      waitedMs,
    }
  }

  /**
   * Reconcile native auto-merge state. A native idempotent hit is acknowledged
   * immediately. Otherwise enabling is classified from authoritative gate
   * existence plus the complete current merge-state enum; only a proved
   * ungated stable PR is returned as a direct candidate. A successful mutation
   * is confirmed with a second native-state read before returning `applied`.
   */
  async setAutoMerge(
    _workspacePath: string,
    number: number,
    enabled: boolean,
    options?: BuildLandingOptions,
  ): Promise<AutoMergeResult> {
    // Cancellation must remain usable when GitHub adds a merge-state enum:
    // inspect only the fields disabling actually needs. The mutation itself
    // sits outside the enable path's catch on purpose — a failed cancellation
    // is a hard janitor-tick error (as `gh pr merge --disable-auto` was
    // before), never a silent deferral of live consent revocation.
    if (!enabled) {
      const native = await this.nativeAutoMergeView(number)
      if (!native.enabled) {
        return { kind: 'applied' }
      }
      await this.graphql(
        'disablePullRequestAutoMerge',
        disableAutoMergeData,
        DISABLE_AUTO_MERGE_MUTATION,
        { pullRequestId: native.nodeId },
      )
      return (await this.nativeAutoMergeView(number)).enabled
        ? { kind: 'deferred' }
        : { kind: 'applied' }
    }

    try {
      const { owner, name } = await this.requireCoordinates()
      const repoPath = `repos/${encodeURIComponent(owner)}/${encodeURIComponent(name)}`
      // A matching native request needs only the PR representation the poll
      // already read and the shared repository settings, even after a
      // dispatcher restart. Consent is refreshed only before mutations. Merge
      // queues are re-checked by every mutating path, not on this quiet poll.
      const landing = options === undefined ? undefined : await this.landingView(number)
      if (landing !== undefined && options !== undefined) {
        if (!landingOpen(landing)) return { kind: 'deferred' }
        if (options.baseBranch !== undefined && landing.base.ref !== options.baseBranch)
          return {
            kind: 'deferred',
            reason: {
              code: 'unproven-gate-state',
              detail: `GitHub PR #${number} base ${landing.base.ref} differs from the build's base ${options.baseBranch}`,
            },
          }
        if (await this.identityMessageMatches(number, landing, options)) return { kind: 'applied' }
        if (options.polling === true) {
          // Quiet polling tick: the poll's own PR read answers it. No gate,
          // queue or GraphQL request until GitHub reports the PR clear.
          const quiet = restAutoMergeView.safeParse(landing)
          if (!quiet.success)
            throw new Error(
              `unexpected GitHub response for PR #${number} polling inspection: ${quiet.error.message}`,
            )
          const { mergeState, clear } = restMergeClear(quiet.data)
          if (!clear)
            return {
              kind: 'polling',
              headSha: landing.head.sha,
              clear: false,
              detail: pollingDetail(number, mergeState),
            }
        }
      }
      const { view, mergeState, requeries, waitedMs } = await this.inspectAutoMergeView(
        repoPath,
        number,
        landing,
      )
      if (view.auto_merge !== null && options === undefined) return { kind: 'applied' }
      if (
        landing !== undefined &&
        (landing.head.sha !== view.head.sha || landing.base.ref !== view.base.ref)
      )
        return { kind: 'deferred' }

      const gate = await this.mergeGatePresence(view.base.ref, options !== undefined)
      if (gate.kind === 'deferred') {
        if (gate.mergeQueue && options !== undefined && !(await this.graphqlAvailable()))
          return {
            kind: 'human-merge',
            cause: 'merge-queue-rule',
            detail: `GitHub GraphQL is unavailable and ${view.base.ref} requires its merge queue (ruleset)`,
          }
        return { kind: 'deferred', reason: gate.reason }
      }
      const disposition =
        view.auto_merge !== null && options !== undefined && mergeState !== 'DIRTY'
          ? { kind: 'native' as const }
          : classifyAutoMergeEnable(mergeState, gate.presence)
      // Queue activity is checked on every full-path evaluation with GraphQL
      // unavailable, whatever the merge state or disposition, so a blocked,
      // draft or conflicted PR on a queued base settles on its first
      // evaluation. Only a proved ungated direct candidate skips it.
      if (
        options !== undefined &&
        disposition.kind !== 'direct' &&
        !(await this.graphqlAvailable()) &&
        (await this.baseMergeQueueActivity(view.base.ref))
      )
        return {
          kind: 'human-merge',
          cause: 'merge-queue-activity',
          detail: `GitHub GraphQL is unavailable and GitHub reports merge-queue merges on ${view.base.ref}`,
        }
      switch (disposition.kind) {
        case 'native': {
          if (options !== undefined && !(await this.graphqlAvailable())) {
            // Repository auto-merge permission is irrelevant to a REST squash.
            const { clear } = restMergeClear(view)
            return {
              kind: 'polling',
              headSha: view.head.sha,
              clear,
              detail: pollingDetail(number, mergeState),
            }
          }
          const repository = await this.repositorySettings()
          if (typeof repository.allow_auto_merge !== 'boolean')
            throw new Error('unexpected GitHub response for repository auto-merge read')
          if (!repository.allow_auto_merge) {
            return {
              kind: 'deferred',
              reason: {
                code: 'repository-auto-merge-disabled',
                detail: 'GitHub reports allow_auto_merge=false; the PR was left open for a human',
              },
            }
          }
          if (options !== undefined)
            return await this.applyIdentityAutoMerge(number, view.head.sha, options, landing!)
          await this.graphql(
            'enablePullRequestAutoMerge',
            enableAutoMergeData,
            ENABLE_AUTO_MERGE_MUTATION,
            { pullRequestId: view.node_id, mergeMethod: 'SQUASH' },
          )
          return (await this.nativeAutoMergeView(number)).enabled
            ? { kind: 'applied' }
            : {
                kind: 'deferred',
                reason: {
                  code: 'unproven-gate-state',
                  detail:
                    'enablePullRequestAutoMerge was accepted but the follow-up native read ' +
                    `reports auto_merge unset for PR #${number}`,
                },
              }
        }
        case 'direct':
          return { kind: 'ungated', headSha: view.head.sha }
        case 'deferred':
          if (mergeState === 'UNKNOWN') {
            // Not a persistent indeterminacy: mergeability was still being
            // computed (transient) after the bounded re-queries. pendingAutoMerge
            // keeps the consent pending, so a later janitor tick retries.
            return {
              kind: 'deferred',
              reason: {
                code: 'mergeability-uncomputed',
                detail:
                  `GitHub reported mergeable_state 'UNKNOWN' for PR #${number} — mergeability ` +
                  `was still being computed (transient) after ${requeries} re-quer${requeries === 1 ? 'y' : 'ies'} ` +
                  `over ${waitedMs} ms; native auto-merge was not enabled`,
              },
            }
          }
          if (mergeState === 'DIRTY') {
            // A persistent, definite state: GitHub has computed merge
            // conflicts with the base branch, so native auto-merge cannot be
            // enabled against it. The recovery is updating the branch or
            // resolving the conflicts — not gate-state investigation — and
            // pendingAutoMerge keeps the consent pending so a later janitor
            // tick re-examines it once the conflict is resolved.
            return {
              kind: 'deferred',
              reason: {
                code: 'merge-conflicts',
                detail:
                  `GitHub reports mergeable_state 'DIRTY' for PR #${number} — the head branch has ` +
                  `merge conflicts with '${view.base.ref}'; update the branch or resolve the conflicts ` +
                  'and the pending consent will be re-examined on a later tick. ' +
                  'Native auto-merge was not enabled',
              },
            }
          }
          return {
            kind: 'deferred',
            reason: {
              code: 'unproven-gate-state',
              detail: `GitHub reports mergeable_state '${mergeState}' for PR #${number}; native auto-merge was not enabled`,
            },
          }
        case 'error':
          throw new Error(disposition.reason)
      }
    } catch (error) {
      if (isForgeFailure(error) || error instanceof ForgeRequestDeferred) throw error
      // The refusal set the availability memo: the next tick routes to
      // polling. Nothing for an operator to act on, so no reason.
      if (isGitHubGraphQLUnavailable(error)) return { kind: 'deferred' }
      return {
        kind: 'deferred',
        reason: {
          code: 'unproven-gate-state',
          detail:
            'GitHub auto-merge gate inspection or native application failed: ' +
            (error instanceof Error ? error.message : String(error)),
        },
      }
    }
  }

  /** Whether GitHub reports merge-queue merges on `base`: REST-visible
   * evidence of a merge queue that classic branch protection does not
   * expose. One page of one item is enough. Memoized per tick scope; a
   * response the token cannot read counts as no evidence, because the
   * guarded squash's refusal still catches a queue at merge time. */
  private async baseMergeQueueActivity(base: string): Promise<boolean> {
    const { owner, name } = await this.requireCoordinates()
    const repoPath = `repos/${encodeURIComponent(owner)}/${encodeURIComponent(name)}`
    return this.memo(`activity:${base}`, async () => {
      try {
        const { value: activity } = await this.revalidateResource(
          restActivity,
          `${repoPath}/activity`,
          'merge-queue activity read',
          { ref: `refs/heads/${base}`, activity_type: 'merge_queue_merge', per_page: '1' },
        )
        return activity.some((entry) => entry.activity_type === 'merge_queue_merge')
      } catch (error) {
        if (isForgeFailure(error) || error instanceof ForgeRequestDeferred) throw error
        if (error instanceof GitHubApiError && [403, 404, 422].includes(error.status)) return false
        throw error
      }
    })
  }

  /** The PR as the landing path sees it. By default this is the
   * representation the same tick's `getPrState` poll already fetched (shared
   * memo and ETag). `fresh` bypasses the tick memo with its own conditional
   * read, for post-mutation readback and the direct squash; mutations clear
   * validators, so a readback after one is an unconditional 200. */
  private async landingView(number: number, fresh = false): Promise<LandingView> {
    const { owner, name } = await this.requireCoordinates()
    const path = `repos/${encodeURIComponent(owner)}/${encodeURIComponent(name)}/pulls/${number}`
    const raw = fresh
      ? (await this.revalidateResource(restPrState, path, `PR #${number} landing read`)).value
      : await this.prView(number, path)
    const parsed = restLandingPr.safeParse(raw)
    if (!parsed.success) {
      throw new Error(
        `unexpected GitHub response for PR #${number} landing read: ${parsed.error.message}`,
      )
    }
    return parsed.data
  }

  /** Conditional, and shared by every build in a tick scope. */
  private async repositorySettings(): Promise<z.infer<typeof restRepository>> {
    const { owner, name } = await this.requireCoordinates()
    return this.revalidate(
      restRepository,
      `repos/${encodeURIComponent(owner)}/${encodeURIComponent(name)}`,
      'repository settings read',
    )
  }

  /** The PR's commit messages in chronological order, cached under the PR's
   * commit-set identity. A PR's commit list is BASE..HEAD, so a fixed head
   * is not enough: a base advance that absorbs head commits changes the
   * PR's `commits` count (and `base.sha`), which misses the cache. A
   * same-count base rewrite with an unchanged `base.sha` is an accepted
   * residual risk; guarding it would need a base read on every poll. */
  private readonly commitMessageCache = new Map<string, string[]>()

  private async prCommitMessages(number: number, view: LandingView): Promise<string[]> {
    const count = view.commits
    const key = `${number}:${view.head.sha}:${view.base.ref}:${view.base.sha}:${count}`
    const cached = this.commitMessageCache.get(key)
    if (cached !== undefined && cached.length === count) return cached
    const { owner, name } = await this.requireCoordinates()
    const repoPath = `repos/${encodeURIComponent(owner)}/${encodeURIComponent(name)}`
    const raced = (detail: string) =>
      new Error(`GitHub PR #${number} head or base changed during commit read (${detail}); retry`)
    const listed: { sha: string; message: string }[] = []
    const pages = Math.ceil(count / 100)
    // Unconditional on purpose: the commit-set identity cache above already
    // skips these reads until the PR's commits change.
    if (count <= 250) {
      // GitHub caps this listing at 250 commits.
      for (let page = 1; page <= pages; page++) {
        const response = await this.request('GET', `${repoPath}/pulls/${number}/commits`, {
          query: { per_page: '100', page: String(page) },
        })
        const batch = this.parse(restCommitMessages, response, `PR #${number} commit list`)
        listed.push(...batch.map((entry) => ({ sha: entry.sha, message: entry.commit.message })))
      }
      if (listed.length !== count || listed.at(-1)?.sha !== view.head.sha)
        throw raced(`listed ${listed.length} of ${count} commits ending at ${listed.at(-1)?.sha}`)
    } else {
      // Past the listing cap, the paginated compare returns every commit.
      const comparePath = `${repoPath}/compare/${encodeURIComponent(view.base.ref)}...${view.head.sha}`
      let total: number | undefined
      for (let page = 1; total === undefined || listed.length < total; page++) {
        if (page > pages + 1) throw raced('compare pagination did not terminate')
        const response = await this.request('GET', comparePath, {
          query: { per_page: '100', page: String(page) },
        })
        const batch = this.parse(restCompareCommits, response, `PR #${number} commit compare`)
        if (total !== undefined && batch.total_commits !== total)
          throw raced(`compare total changed from ${total} to ${batch.total_commits}`)
        total = batch.total_commits
        if (total !== count)
          throw raced(`compare reports ${total} commits where the PR reports ${count}`)
        if (batch.commits.length === 0 && listed.length < total)
          throw raced(`compare page ${page} was empty after ${listed.length} of ${total}`)
        listed.push(
          ...batch.commits.map((entry) => ({ sha: entry.sha, message: entry.commit.message })),
        )
        if (batch.commits.length < 100 && listed.length < total)
          throw raced(`compare page ${page} was short after ${listed.length} of ${total}`)
      }
      if (listed.length !== total || !listed.some((entry) => entry.sha === view.head.sha))
        throw raced(`compare listed ${listed.length} of ${total} commits without the PR head`)
    }
    const messages = listed.map((entry) => entry.message)
    this.commitMessageCache.delete(key)
    this.commitMessageCache.set(key, messages)
    while (this.commitMessageCache.size > REPRESENTATION_CACHE_CAP) {
      this.commitMessageCache.delete(this.commitMessageCache.keys().next().value!)
    }
    return messages
  }

  /** The squash headline and body this build lands with: GitHub's squash
   * settings applied to the PR, then the shared identity composition. */
  private async expectedLanding(
    number: number,
    view: LandingView,
    options: BuildLandingOptions,
  ): Promise<{ headline: string; body: string }> {
    const repository = await this.repositorySettings()
    const titleSetting = repository.squash_merge_commit_title
    const messageSetting = repository.squash_merge_commit_message
    if (titleSetting === undefined || messageSetting === undefined) {
      throw new Error(
        `GitHub repository response omits ${titleSetting === undefined ? 'squash_merge_commit_title' : 'squash_merge_commit_message'}; ` +
          'GitHub shows merge settings only to tokens with contents:write',
      )
    }
    const title = GitHubSquashTitleSetting.safeParse(titleSetting)
    const message = GitHubSquashMessageSetting.safeParse(messageSetting)
    const commits =
      title.success &&
      message.success &&
      needsCommitMessages(title.data, message.data, view.commits)
        ? await this.prCommitMessages(number, view)
        : []
    return this.landingSquashMessage(
      githubSquashDefaults({
        titleSetting,
        messageSetting,
        number,
        title: view.title,
        body: view.body,
        commits,
      }),
      options,
    )
  }

  /** The landed squash headline and body. Writers and the identity
   * comparison share this one composition, so they cannot diverge. */
  private async landingSquashMessage(
    defaults: { headline: string; body: string },
    options: BuildLandingOptions,
  ): Promise<{ headline: string; body: string }> {
    const links = options.issueLinks ?? []
    if (links.length === 0)
      return {
        headline: defaults.headline,
        body: landingMessage(defaults.body, options.buildSlug, links),
      }
    const { owner, name } = await this.requireCoordinates()
    const repository = `${owner}/${name}`
    return {
      headline: neutralizeClosingReferences(defaults.headline, links, { repository }),
      body: landingMessage(defaults.body, options.buildSlug, links, { repository }),
    }
  }

  private async identityMessageMatches(
    number: number,
    view: LandingView,
    options: BuildLandingOptions,
  ): Promise<boolean> {
    const armed = view.auto_merge
    if (armed === null || armed.merge_method !== 'squash') return false
    if (armed.commit_title === null || armed.commit_message === null) return false
    return sameArmedMessage(
      { title: armed.commit_title, message: armed.commit_message },
      await this.expectedLanding(number, view, options),
    )
  }

  private async applyIdentityAutoMerge(
    number: number,
    expectedHead: string,
    options: BuildLandingOptions,
    view: LandingView,
  ): Promise<AutoMergeResult> {
    const expectedBase = view.base.ref
    const matches = (current: LandingView): Promise<boolean> =>
      this.identityMessageMatches(number, current, options)
    if (!landingOpen(view) || view.head.sha !== expectedHead) return { kind: 'deferred' }
    if (await matches(view)) return { kind: 'applied' }
    if (options.canApply !== undefined && !(await options.canApply())) return { kind: 'deferred' }
    if (view.auto_merge !== null) {
      await this.graphql(
        'disablePullRequestAutoMerge',
        disableAutoMergeData,
        DISABLE_AUTO_MERGE_MUTATION,
        { pullRequestId: view.node_id },
      )
      view = await this.landingView(number, true)
      if (
        !landingOpen(view) ||
        view.head.sha !== expectedHead ||
        view.base.ref !== expectedBase ||
        view.auto_merge !== null
      )
        return { kind: 'deferred' }
    }
    if (options.canApply !== undefined && !(await options.canApply())) return { kind: 'deferred' }
    const landing = await this.expectedLanding(number, view, options)
    await this.graphql(
      'enablePullRequestAutoMerge',
      enableAutoMergeData,
      ENABLE_IDENTITY_AUTO_MERGE_MUTATION,
      {
        pullRequestId: view.node_id,
        mergeMethod: 'SQUASH',
        expectedHeadOid: view.head.sha,
        commitHeadline: landing.headline,
        commitBody: landing.body,
      },
    )
    const after = await this.landingView(number, true)
    return landingOpen(after) &&
      after.head.sha === view.head.sha &&
      after.base.ref === expectedBase &&
      (await matches(after))
      ? { kind: 'applied' }
      : {
          kind: 'deferred',
          reason: {
            code: 'unproven-gate-state',
            detail: 'Native squash message was not confirmed; retry provider inspection',
          },
        }
  }

  async readCommitMessage(_workspacePath: string, sha: string): Promise<string> {
    const { owner, name } = await this.requireCoordinates()
    const { value: view } = await this.revalidateResource(
      z.object({ commit: z.object({ message: z.string() }) }),
      `repos/${encodeURIComponent(owner)}/${encodeURIComponent(name)}/commits/${encodeURIComponent(sha)}`,
      'merged commit message',
    )
    return view.commit.message
  }

  async containsBuild(_workspacePath: string, branch: string, buildSlug: string): Promise<boolean> {
    if (!isValidGitBranchName(branch)) throw new Error('invalid branch')
    const { owner, name } = await this.requireCoordinates()
    const forge = this
    async function* messages() {
      for (let page = 1; ; page++) {
        const { value: commits } = await forge.revalidateResource(
          z.array(z.object({ commit: z.object({ message: z.string() }) })),
          `repos/${encodeURIComponent(owner)}/${encodeURIComponent(name)}/commits`,
          'branch history read',
          { sha: branch, per_page: '100', page: String(page) },
        )
        for (const commit of commits) yield commit.commit.message
        if (commits.length < 100) return
      }
    }
    return historyContainsBuild(messages(), buildSlug)
  }

  /** Normal guarded squash — no admin, force, rebase, or native-auto flag.
   * A 409 (head moved) surfaces as a hard error, preserving the contract's
   * moved-head rejection. With `requireClearState` (the polling route), a
   * fresh read must report the PR clear at the expected head, consent is
   * rechecked last, and GitHub's refusal of the merge itself is raised as a
   * `ForgeRejection`; nothing relies on GitHub refusing a premature merge. */
  async squashMerge(
    _workspacePath: string,
    number: number,
    expectedHeadSha: string,
    options?: BuildLandingOptions,
  ): Promise<void> {
    const { owner, name } = await this.requireCoordinates()
    let landing: { headline: string; body: string } | undefined
    if (options !== undefined) {
      const view = await this.landingView(number, true)
      if (!landingOpen(view) || view.head.sha !== expectedHeadSha) {
        throw new Error('GitHub squash message head changed; retry inspection')
      }
      if (options.baseBranch !== undefined && view.base.ref !== options.baseBranch) {
        throw new Error(
          `GitHub PR #${number} base ${view.base.ref} differs from the build's base ${options.baseBranch}; retry inspection`,
        )
      }
      if (options.requireClearState === true) {
        const current = restAutoMergeView.safeParse(view)
        if (!current.success || !restMergeClear(current.data).clear)
          throw new Error(`GitHub no longer reports PR #${number} clear to merge; retry inspection`)
      }
      // The dispatcher squashes only after inspection returned `ungated` or a
      // clear `polling`; this re-checks merge queues, which ignore message
      // overrides.
      const gate = await this.mergeGatePresence(view.base.ref, true)
      if (gate.kind === 'deferred') throw new Error(gate.reason.detail)
      if (options.requireClearState === true && (await this.baseMergeQueueActivity(view.base.ref)))
        throw new ForgeMergeQueueRejection(
          `GitHub reports merge-queue merges on ${view.base.ref}; PR #${number} was not merged`,
          {
            forge: 'GitHub',
            forgeMessage: `GitHub reports merge-queue merges on ${view.base.ref}`,
          },
        )
      landing = await this.expectedLanding(number, view, options)
      if (
        options.requireClearState === true &&
        options.canApply !== undefined &&
        !(await options.canApply())
      )
        return
    }
    try {
      await this.request(
        'PUT',
        `repos/${encodeURIComponent(owner)}/${encodeURIComponent(name)}/pulls/${number}/merge`,
        {
          body: {
            merge_method: 'squash',
            sha: expectedHeadSha,
            ...(landing !== undefined
              ? { commit_title: landing.headline, commit_message: landing.body }
              : {}),
          },
        },
      )
    } catch (error) {
      // Only the polling route settles on a refusal: GitHub declined a PR it
      // had just reported clear at this exact head. 409 (head moved) and 404
      // stay hard errors.
      if (
        options?.requireClearState === true &&
        error instanceof GitHubApiError &&
        [403, 405, 422].includes(error.status)
      )
        throw new ForgeRejection(`GitHub refused to merge PR #${number}: ${error.message}`, {
          forge: 'GitHub',
          status: error.status,
          forgeMessage: error.message,
        })
      throw error
    }
  }

  /** The build's summary comment (SPEC §7.5) — links into the store. */
  async commentOnPr(_workspacePath: string, number: number, body: string): Promise<void> {
    const { owner, name } = await this.requireCoordinates()
    const root = `repos/${encodeURIComponent(owner)}/${encodeURIComponent(name)}`
    const collection = `${root}/issues/${number}/comments`
    const marker = findSummaryMarker(body)
    if (marker !== undefined) {
      const schema = z.array(z.object({ id: z.number().int().positive(), body: z.string() }))
      // A failed discovery never authorizes creation. Re-scan once if an edit
      // races deletion; an uncertain POST is rediscovered on the next phase.
      for (let scan = 0; scan < 2; scan++) {
        let match: { id: number; body: string } | undefined
        for (let page = 1; ; page++) {
          const { value: comments } = await this.revalidateResource(
            schema,
            collection,
            `PR #${number} comment listing`,
            { per_page: '100', page: String(page) },
          )
          match ??= comments.find((comment) => findSummaryMarker(comment.body) === marker)
          if (comments.length < 100) break
        }
        if (match === undefined) break
        if (match.body === body) return
        try {
          await this.request('PATCH', `${root}/issues/comments/${match.id}`, { body: { body } })
          return
        } catch (error) {
          if (isForgeFailure(error) || error instanceof ForgeRequestDeferred) throw error
          if (!(error instanceof GitHubApiError) || error.status !== 404 || scan !== 0) throw error
        }
      }
    }
    await this.request('POST', collection, { body: { body } })
  }

  // ── Optional capabilities (checkout-less dispatcher) ──────────────────────

  /** Current tip of a remote branch. Throws (including 404) when the branch
   * does not exist; the provider seam maps that to `undefined`. */
  private async nodeRef(branch: string): Promise<string> {
    if (!isValidGitBranchName(branch)) throw new Error('invalid node branch')
    const { owner, name } = await this.requireCoordinates()
    return this.memo(`branch:${branch}`, async () => {
      const result = await this.revalidate(
        z.object({ object: z.object({ sha: z.string().min(1) }) }),
        `repos/${encodeURIComponent(owner)}/${encodeURIComponent(name)}/git/ref/heads/${encodeURIComponent(branch)}`,
        'node ref',
      )
      return result.object.sha
    })
  }

  private async compareShas(parentSha: string, headSha: string) {
    return this.memo(`comparison:${parentSha}:${headSha}`, async () => {
      const { owner, name } = await this.requireCoordinates()
      return this.revalidate(
        z.object({
          ahead_by: z.number().int().nonnegative(),
          behind_by: z.number().int().nonnegative(),
          status: z.enum(['ahead', 'behind', 'diverged', 'identical']).optional(),
        }),
        `repos/${encodeURIComponent(owner)}/${encodeURIComponent(name)}/compare/${encodeURIComponent(parentSha)}...${encodeURIComponent(headSha)}`,
        'commit comparison',
      )
    })
  }

  async isCommitAncestor(ancestor: string, descendant: string): Promise<boolean> {
    if (!gitOid.safeParse(ancestor).success || !gitOid.safeParse(descendant).success)
      throw new Error('invalid ancestry OID')
    const result = await this.compareShas(ancestor, descendant)
    if (result.status === undefined) throw new Error('commit comparison omitted ancestry status')
    return result.status === 'ahead' || result.status === 'identical'
  }

  private async createArchive(ref: string, sha: string): Promise<void> {
    const { owner, name } = await this.requireCoordinates()
    this.parse(
      z.object({
        ref: z.literal(ref),
        object: z.object({ sha: z.literal(sha), type: z.literal('commit') }),
      }),
      await this.request(
        'POST',
        `repos/${encodeURIComponent(owner)}/${encodeURIComponent(name)}/git/refs`,
        { body: { ref, sha } },
      ),
      'archive create',
    )
  }

  /** Environments such as Claude Code on the web refuse non-branch git pushes but
   * allow REST, so the identical create-only ref goes through the API instead. A
   * 422 means the ref exists or GitHub lacks the commit; only a 404 commit probe
   * proves the latter, and the caller's readback judges every other outcome. The
   * Vercel Sandbox provider uses it too when its guest git transport is refused. */
  async createArchiveAfterRefusal(ref: string, sha: string): Promise<void> {
    try {
      await this.createArchive(ref, sha)
    } catch (error) {
      if (isForgeFailure(error) || error instanceof ForgeRequestDeferred) throw error
      if (!(error instanceof GitHubApiError && error.status === 422)) throw error
      const { owner, name } = await this.requireCoordinates()
      try {
        // Unconditional on purpose: a one-shot, mutation-adjacent probe.
        await this.request(
          'GET',
          `repos/${encodeURIComponent(owner)}/${encodeURIComponent(name)}/git/commits/${sha}`,
        )
      } catch (probe) {
        if (isForgeFailure(probe) || probe instanceof ForgeRequestDeferred) throw probe
        if (probe instanceof GitHubApiError && probe.status === 404)
          throw new Error(
            `commit ${sha} exists only in the local workspace; this environment refuses non-branch git pushes, and GitHub REST can create ${ref} only for a commit already on GitHub. Publish the commit on a build branch from an environment that permits archive pushes, or allow refs/autobuild/archive/ pushes`,
            { cause: error },
          )
      }
      throw error
    }
  }

  async createNodeBranch(branch: string, sha: string): Promise<string> {
    if (!isValidGitBranchName(branch)) throw new Error('invalid node branch')
    const { owner, name } = await this.requireCoordinates()
    const adopt = async () => {
      const head = await this.nodeRef(branch)
      if ((await this.compareShas(sha, head)).behind_by !== 0)
        throw new Error(`node branch collision: ${branch} does not contain opening commit ${sha}`)
      return head
    }
    try {
      return await adopt()
    } catch (error) {
      if (isForgeFailure(error) || error instanceof ForgeRequestDeferred) throw error
      if (!(error instanceof GitHubApiError && error.status === 404)) throw error
    }
    try {
      const result = this.parse(
        z.object({
          ref: z.literal(`refs/heads/${branch}`),
          object: z.object({ sha: z.literal(sha) }),
        }),
        await this.request(
          'POST',
          `repos/${encodeURIComponent(owner)}/${encodeURIComponent(name)}/git/refs`,
          { body: { ref: `refs/heads/${branch}`, sha } },
        ),
        'node branch create',
      )
      return result.object.sha
    } catch (error) {
      if (isForgeFailure(error) || error instanceof ForgeRequestDeferred) throw error
      if (!(error instanceof GitHubApiError && error.status === 422)) throw error
      return adopt()
    }
  }

  async compareBranches(parent: string, head: string) {
    return this.memo(`compare:${parent}:${head}`, async () => {
      const parentSha = await this.nodeRef(parent)
      const headSha = await this.nodeRef(head)
      return { parentSha, headSha, ahead: (await this.compareShas(parentSha, headSha)).ahead_by }
    })
  }

  async remoteBranchSha(branch: string): Promise<string> {
    const { owner, name } = await this.requireCoordinates()
    return this.memo(`branch:${branch}`, async () => {
      const branchHead = await this.revalidate(
        restBranchHead,
        `repos/${encodeURIComponent(owner)}/${encodeURIComponent(name)}/branches/${encodeURIComponent(branch)}`,
        `remote branch ${branch}`,
      )
      return branchHead.commit.sha
    })
  }

  /** Exact-match branch existence on the remote. 404 is proven absence; any
   * other failure throws. Deliberately unmemoized: a cached answer would hide
   * a branch another store publishes later. */
  async remoteBranchExists(branch: string): Promise<boolean> {
    if (!isValidGitBranchName(branch)) throw new Error(`invalid branch ${branch}`)
    const { owner, name } = await this.requireCoordinates()
    try {
      // Conditional, never memoized: a 304 still proves current existence.
      await this.revalidateResource(
        z.unknown(),
        `repos/${encodeURIComponent(owner)}/${encodeURIComponent(name)}/git/ref/heads/${encodeURIComponent(branch)}`,
        'branch existence',
      )
      return true
    } catch (error) {
      if (isForgeFailure(error) || error instanceof ForgeRequestDeferred) throw error
      if (error instanceof GitHubApiError && error.status === 404) return false
      throw error
    }
  }

  /** Complete recursive tree of `commit` (Git Trees API). A truncated
   * recursive listing is completed one subtree at a time, as GitHub
   * documents; only a directory with too many direct entries to list at all
   * throws `ForgeTreeUnlistable`. */
  async readTree(commit: string): Promise<ForgeTreeEntry[]> {
    const { owner, name } = await this.requireCoordinates()
    const base = `repos/${encodeURIComponent(owner)}/${encodeURIComponent(name)}/git`
    const listing = (sha: string, recursive: boolean) =>
      this.getJson(
        gitTreeListing,
        `${base}/trees/${encodeURIComponent(sha)}`,
        'git tree',
        recursive ? { query: { recursive: '1' } } : undefined,
      )
    const entries = (
      prefix: string,
      tree: z.infer<typeof gitTreeListing>['tree'],
    ): ForgeTreeEntry[] =>
      tree.map((entry) => ({
        path: prefix === '' ? entry.path : `${prefix}/${entry.path}`,
        mode: entry.mode,
        type: entry.type,
        oid: entry.sha,
        ...(entry.size !== undefined ? { size: entry.size } : {}),
      }))
    const walk = async (prefix: string, sha: string): Promise<ForgeTreeEntry[]> => {
      const direct = await listing(sha, false)
      if (direct.truncated) throw new ForgeTreeUnlistable(prefix)
      const out = entries(prefix, direct.tree)
      for (const child of out.filter((entry) => entry.type === 'tree')) {
        const below = await listing(child.oid, true)
        out.push(
          ...(below.truncated
            ? await walk(child.path, child.oid)
            : entries(child.path, below.tree)),
        )
      }
      return out
    }
    const root = (
      await this.getJson(
        gitCommitTree,
        `${base}/commits/${encodeURIComponent(commit)}`,
        'git commit',
      )
    ).tree.sha
    const recursive = await listing(root, true)
    return recursive.truncated ? walk('', root) : entries('', recursive.tree)
  }

  /** Exact bytes of blob `oid` (Git Blobs API), verified against the id. */
  async readBlob(oid: string): Promise<Uint8Array> {
    const { owner, name } = await this.requireCoordinates()
    const blob = await this.getJson(
      gitBlobContent,
      `repos/${encodeURIComponent(owner)}/${encodeURIComponent(name)}/git/blobs/${encodeURIComponent(oid)}`,
      'git blob',
    )
    const bytes = new Uint8Array(Buffer.from(blob.content.replace(/\s+/g, ''), 'base64'))
    if (!matchesGitBlobOid(oid, bytes))
      throw new Error(`GitHub blob ${oid} returned content that does not match its id`)
    return bytes
  }

  /** Raw file bytes from the repository. Ref omitted → the repository's
   * default branch. Throws (including 404) when the path does not exist. */
  async readFile(path: string, ref?: string): Promise<string> {
    const { owner, name } = await this.requireCoordinates()
    const query = ref !== undefined ? { ref } : undefined
    // Unconditional on purpose: a raw-media read outside the JSON cache.
    const response = await this.request(
      'GET',
      `repos/${encodeURIComponent(owner)}/${encodeURIComponent(name)}/contents/${path}`,
      {
        headers: { Accept: 'application/vnd.github.raw' },
        ...(query !== undefined ? { query } : {}),
      },
    )
    if (response.bytes === undefined) {
      throw new Error(`GitHub contents read of ${path} returned no raw bytes`)
    }
    return new TextDecoder().decode(response.bytes)
  }
}

/** The host-side archive fallback a guest git transport (Vercel Sandbox) uses
 * after its archive push is refused; credentials stay in the dispatcher. Only the
 * GitHub adapter has one. */
export function refusedArchiveFallback(
  forge: Forge,
): ((ref: string, sha: string) => Promise<void>) | undefined {
  if (!(forge instanceof GitHubForge)) return undefined
  return (ref, sha) => forge.createArchiveAfterRefusal(ref, sha)
}

/** A 401/403/404 on a hook route: this credential may not manage hooks.
 * Other failures, rate limits included, propagate unchanged. */
function webhookRefusal(error: unknown): ForgeWebhookDenied | undefined {
  if (!(error instanceof GitHubApiError) || ![401, 403, 404].includes(error.status)) return
  return new ForgeWebhookDenied(
    `GitHub answered ${error.status} (${error.message}); needs ${GITHUB_WEBHOOK_PERMISSION}`,
  )
}
