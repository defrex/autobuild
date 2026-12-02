import { readBuildPage } from '../store/event-reads'
import { abortDestinationSchema, unmeasuredSettlementPolicySchema } from '../events/payloads'
import { readRepositoryAttentionPage } from './repository-events'
import { getOperatorAttention } from './attention'
import { requestNodeRestack } from './restack'
import { reviseObjective, settleUnmeasuredAttempt, stopObjective } from './optimization'
import { objectiveEpsilonSchema } from '../objective'
import { listOperatorLandings } from './landings'
import { getOperatorTicketTree } from './tickets'
import { openOperatorTickets, operatorControlTickets } from './tickets'
import { TicketRevisionConflict, TicketRevisionUnsupported } from '../ports/tickets/revision'
import { TicketIssueLinksUnsupported } from '../ports/tickets/issue-links'
import {
  buildPrioritySchema,
  START_TIERS,
  TicketPriorityUnsupported,
} from '../ports/tickets/priority'
import { TicketAssigneesUnsupported } from '../ports/tickets/assignees'
/**
 * The agent tool registry — one typed table that is the single source of
 * truth for the agent-facing operator surface (AUT-338).
 *
 * Every entry names a tool, describes it for a model, declares its Zod input
 * schema (every field documented), carries MCP annotations and an approval
 * class, and binds a handler that calls the same control/query/ticket service
 * the operator API route calls — never a reimplementation. Bindings (the
 * in-process registry itself, `ab mcp` over stdio, later transports) are
 * generated from this table, so adding a tool here makes it appear in every
 * face. The table never widens beyond the operator services.
 *
 * Wire-encoding invariant: every handler returns a JSON-serializable plain
 * value — never a `Uint8Array` or other non-JSON type. Binary content is
 * carried as base64 strings at the entry level (`builds.artifact`'s
 * `contentBase64` is the base64 of the exact artifact bytes), so a binding's
 * `JSON.stringify` can never silently corrupt bytes. The contract suite
 * (packages/hosted-store-service/src/registry.contract.integration.test.ts) asserts the
 * round-trip for every tool.
 *
 * Risk classes live in `operator/annotations.ts` (checked in, enforced by the
 * contract suite). The registry itself enforces only what every binding needs
 * identically: input validation before the handler, attributed identity for
 * every mutator, and — for constrained bindings — repository targeting.
 */
import { z } from 'zod'
import { listOperatorMergedBuilds } from './merged-builds'
import {
  hasRepositoryArgument,
  missingRepoIssue,
  REPOSITORY_ARGUMENT_MESSAGE,
  repoArgumentIssue,
} from './repo-argument'
import {
  controlBuild,
  BuildControlError,
  parseConsentHead,
  type BuildControlAction,
} from '../cli/build-control'
import type { Via } from '../events/envelope'
import { bulkControlRepository, BulkWalkError } from '../cli/bulk-control'
import { systemClock, type BuildStore, type Clock } from '../store/types'
import { BuildFeedUnsupportedError, BuildFeedValidationError } from '../store/build-feed'
import { TicketOperationError } from '../ports/tickets/operations'
import { TicketSearchCursorInvalid, TicketSearchUnsupported } from '../ports/tickets/search'
import {
  TICKET_COMPLETION_SCAN_LIMIT,
  TicketCompletionRangeTooBroad,
} from '../ports/tickets/completion'
import { controlTicketStart } from './ticket-start'
import {
  attachOperatorTicketAsset,
  getOperatorTicketAsset,
  removeOperatorTicketAsset,
} from './ticket-assets'
import { TICKET_ASSET_MAX_BYTES, TicketAssetValidationError } from '../store/ticket-assets'
import { OPERATOR_NOTES_REPO_KIND } from '../store/retention'
import {
  clearForgeDegradation,
  OperatorControlError,
  setRepositorySetting,
  toggleHarvestGate,
  toggleRepositorySetting,
  controlHarvestRun,
} from './control'
import {
  getHarvestStatus,
  getOperatorBuild,
  getRepositoryStatus,
  listOperatorBuilds,
  OperatorQueryError,
} from './query'
import {
  answerRequestSchema,
  harvestControlRequestSchema,
  reopenRequestSchema,
  ticketBlockerRequestSchema,
  ticketCreateRequestSchema,
  exactlyOneMoveTarget,
  MOVE_TARGET_MESSAGE,
  ticketMoveRequestShape,
  ticketUpdateRequestSchema,
  type OperatorAnswerRequest,
  type OperatorReopenRequest,
} from './protocol'
import { OPERATOR_TOOL_ANNOTATIONS, type OperatorToolName } from './annotations'
import {
  answerAction,
  controlPrechecks,
  reopenAction,
  requireRouteBuild,
  RouteRefusalError,
} from './requests'
import { SandboxOperationError } from '../ports/workspace/operator-sandbox'
import { readAgentContext } from '../store/agent-context'
import {
  contextIndex,
  contextSource,
  readContextFile,
  type CanonicalSkillBundle,
} from './agent-context-serve'
import { defaultCanonicalSkills } from './canonical-skills'
import type { OperatorSandboxService } from './sandbox'
import { SandboxUnavailableError } from './sandbox-resolver'
import {
  prepareOperatorTicketAssets,
  listOperatorTicketStates,
  createOperatorTicketState,
  getOperatorTicket,
  listOperatorTickets,
  searchOperatorTickets,
  mutateOperatorTicket,
  type OperatorTicketBackend,
} from './tickets'

/** The retention-managed repository artifact kind the notes tools serve. */
export const OPERATOR_NOTES_ARTIFACT = OPERATOR_NOTES_REPO_KIND

/** One tool invocation's full context: who is calling, and what to operate on. */
export interface ToolContext {
  /** The opened store the handler operates through. */
  store: BuildStore
  /** The operator ticket backend; required only by the ticket tools. */
  tickets?: OperatorTicketBackend
  clock: Clock
  /** The caller's attributed identity (the operator user every write names). */
  identity?: string
  /** Optional binding marker recorded with the caller's identity (e.g. which
   * MCP client executed the call). Only human actors may carry `via`.
   * (SPEC §15.1) */
  via?: Via
  /** The operator-sandbox backend; required only by the sandbox tools. */
  sandbox?: OperatorSandboxService
  /** Lazy per-call backend resolution (the hosted mode): invoked only by a
   * sandbox handler, and only when `sandbox` is absent. It may throw
   * `SandboxUnavailableError`, which maps to a typed `sandbox-<reason>`
   * refusal. */
  sandboxFor?: () => Promise<OperatorSandboxService>
  /** The canonical skill bundle the context tools serve when a repository
   * has no captured agent context. Default: the serving distribution's
   * `skills/` tree, read once per process. */
  canonicalSkills?: () => Promise<CanonicalSkillBundle>
}

/** The failure body shape the operator API emits, mapped one-to-one so a tool
 * and its route fail identically. HTTP status is a route concern; the kinds
 * are shared vocabulary. */
export interface ToolFailureBody {
  kind: 'validation' | 'auth' | 'not-found' | 'conflict' | 'refusal' | 'internal'
  error: string
  code?: string
  progress?: unknown
  /** The operator sandbox's lifecycle state, on `sandbox-not-ready`. */
  state?: string
}

export type RegistryErrorReason =
  | 'validation'
  | 'no-identity'
  | 'unknown-tool'
  | 'repo-mismatch'
  | 'domain'

/** Every registry-level refusal. `reason` is the registry's own vocabulary;
 * `body` is the operator-API-shaped failure a binding should surface. */
export class RegistryError extends Error {
  override readonly name = 'RegistryError'

  constructor(
    readonly reason: RegistryErrorReason,
    message: string,
    readonly body: ToolFailureBody,
    options?: { cause?: unknown },
  ) {
    super(message, options)
  }
}

export type ToolApproval = 'never' | 'default'

/** Handlers receive the schema-validated input (typed `never` so the only
 * invocation path is `registry.call`, which validates first) and the context. */
export type ToolHandler = (input: never, ctx: ToolContext) => Promise<unknown>

export interface ToolEntry {
  name: OperatorToolName
  /** Written for a model: what the tool does and what it returns. */
  description: string
  /** Zod schema; every field carries its own `.describe()`. */
  inputSchema: z.ZodType
  /** Appended to the description by bindings that can show it. */
  outputDescription: string
  /** MCP annotation hints, from the checked-in annotations table. */
  annotations: {
    readOnlyHint: boolean
    destructiveHint: boolean
    idempotentHint: boolean
  }
  approval: ToolApproval
  handler: ToolHandler
}

/** The attribution rule every mutating handler shares: refuse without a
 * caller identity, else return it. `call()` enforces this before the handler
 * runs; handlers call it again so a directly-invoked handler cannot write
 * unattributed. */
export function attributed(ctx: ToolContext): string {
  const identity = ctx.identity?.trim()
  if (identity === undefined || identity === '') {
    throw new RegistryError(
      'no-identity',
      'this tool mutates durable state and requires an attributed operator identity',
      {
        kind: 'auth',
        error: 'this tool mutates durable state and requires an attributed operator identity',
      },
    )
  }
  return identity
}

/** The ticket tools need the backend; the route refuses without one and so
 * does the registry (same conflict body as the route). */
function ticketsOf(ctx: ToolContext): OperatorTicketBackend {
  if (ctx.tickets === undefined) {
    throw new RouteRefusalError({
      kind: 'conflict',
      error: 'ticket operator backend is not configured',
    })
  }
  return ctx.tickets
}

/** The sandbox tools need the backend: the static one, else the call's lazy
 * resolution; otherwise the same refusal shape as `ticketsOf`. */
async function sandboxOf(ctx: ToolContext): Promise<OperatorSandboxService> {
  if (ctx.sandbox !== undefined) return ctx.sandbox
  if (ctx.sandboxFor !== undefined) return ctx.sandboxFor()
  throw new RouteRefusalError({
    kind: 'conflict',
    error: 'operator sandbox backend is not configured',
  })
}

/** Extend every member of a request-union schema with shared routing fields
 * (repo, slug) while preserving each member's own strict semantics — the
 * `"{repo, slug} & request"` shape the routes express with URL + body. */
function extendUnion(schema: z.ZodType, extra: z.ZodRawShape): z.ZodType {
  const options = (schema as unknown as { options?: readonly z.ZodObject[] }).options
  if (!Array.isArray(options) || options.length === 0) {
    throw new Error('extendUnion requires a union schema with options')
  }
  return z.union(
    options.map((option) => option.extend(extra)),
    { error: repoArgumentIssue },
  )
}

/** A tool's top-level input: a strict object whose issues for an input
 * carrying `repository` state the `repo` contract. */
function toolInput<Shape extends z.ZodRawShape>(shape: Shape) {
  return z.strictObject(shape, { error: repoArgumentIssue })
}

// ── Shared input fields ──────────────────────────────────────────────────────

const repoField = z
  .string({ error: missingRepoIssue })
  .min(1)
  .describe(
    'Repository identity as the store keys it: the checkout’s normalized origin URL (e.g. "https://github.com/acme/widgets"). The argument is `repo`, never `repository`; a repository-scoped MCP endpoint binds the repository from its URL and takes no `repo`.',
  )
const slugField = z.string().min(1).describe('Build slug identifying one build in the store.')
const ticketIdField = z
  .string()
  .min(1)
  .describe('Ticket id in the configured ticket source (e.g. "AUT-8").')

const MERGED_ONLY_FIELDS = ['since', 'until', 'limit', 'cursor'] as const

const buildListInput = toolInput({
  repo: repoField,
  scope: z
    .enum(['active', 'queued', 'all', 'merged'])
    .default('active')
    .describe(
      'Which builds to include: "active" (running, paused, or blocked — the default), "queued", "all", or "merged" (most recently merged first, paged; the call for a "what shipped since T" digest — use "active" and "queued" for what lands next).',
    ),
  since: z
    .string()
    .optional()
    .describe(
      'Scope "merged" only: an ISO-8601 instant with a zone; include builds merged at or after it.',
    ),
  until: z
    .string()
    .optional()
    .describe(
      'Scope "merged" only: an ISO-8601 instant with a zone; include builds merged before it (exclusive).',
    ),
  limit: z
    .number()
    .int()
    .min(1)
    .max(100)
    .optional()
    .describe('Scope "merged" only: page size, 1 to 100; default 25.'),
  cursor: z
    .string()
    .min(1)
    .optional()
    .describe(
      'Scope "merged" only: the `next` value from the previous page, requested with the same since and until.',
    ),
}).superRefine((value, ctx) => {
  if (value.scope === 'merged') return
  for (const field of MERGED_ONLY_FIELDS)
    if (value[field] !== undefined)
      ctx.addIssue({
        code: 'custom',
        path: [field],
        message: 'since, until, limit and cursor apply only to scope "merged"',
      })
})

const buildDetailInput = toolInput({ repo: repoField, slug: slugField })

const ticketDetailInput = toolInput({ repo: repoField, id: ticketIdField })

const contextListInput = toolInput({ repo: repoField })
const contextReadInput = toolInput({
  repo: repoField,
  path: z
    .string()
    .min(1)
    .describe(
      'A path from context.list (e.g. ".agents/skills/ab-operate/SKILL.md" or "AGENTS.md"), or a relative link from a file you read, with `from`.',
    ),
  from: z
    .string()
    .min(1)
    .optional()
    .describe(
      'The path of the file whose relative link `path` is (e.g. ".agents/skills/ab-spec/SKILL.md" with path "../ab-guide/references/spec-standard.md").',
    ),
})

/** The context view for one repository: its captured record (one
 * latest-revision artifact read), else the canonical bundle. A record that
 * fails to decode propagates; it never falls back. */
async function contextViewFor(ctx: ToolContext, repo: string) {
  const captured = await readAgentContext(ctx.store, repo)
  if (captured !== null) return contextSource(captured.record, null)
  return contextSource(null, await (ctx.canonicalSkills ?? defaultCanonicalSkills)())
}

/** Strict, padded standard base64: whole 4-character groups of the standard
 * alphabet, `=` only as one or two trailing pad characters. Buffer.from would
 * silently drop anything else. A linear scan, not a regex: a repeated-group
 * pattern exhausts the regex engine on multi-megabyte payloads. */
function isPaddedBase64(value: string): boolean {
  if (value.length % 4 !== 0) return false
  const padding = value.endsWith('==') ? 2 : value.endsWith('=') ? 1 : 0
  for (let i = 0; i < value.length - padding; i++) {
    const c = value.charCodeAt(i)
    const ok =
      (c >= 65 && c <= 90) || // A-Z
      (c >= 97 && c <= 122) || // a-z
      (c >= 48 && c <= 57) || // 0-9
      c === 43 || // +
      c === 47 // /
    if (!ok) return false
  }
  return true
}

const contentBase64Field = z
  .string()
  .max(Math.ceil(TICKET_ASSET_MAX_BYTES / 3) * 4)
  .refine(isPaddedBase64, { message: 'contentBase64 must be padded standard base64' })
  .describe('The file’s exact bytes, standard padded base64 ("" for an empty file).')
const assetKindField = z
  .string()
  .min(1)
  .describe('Asset kind, a label such as "design" or "reference".')
const assetNameField = z
  .string()
  .min(1)
  .describe('Asset name, unique per kind on the ticket (e.g. "checkout-canvas").')
const ticketAssetAttachInput = toolInput({
  repo: repoField,
  id: ticketIdField,
  kind: assetKindField,
  name: assetNameField,
  layout: z
    .enum(['file', 'tree'])
    .describe(
      '"file": exactly one file entry, a single-file asset. "tree": any number of entries, a folder (an empty tree is allowed).',
    ),
  entries: z
    .array(
      z.discriminatedUnion('type', [
        z.strictObject({
          type: z.literal('file'),
          path: z
            .string()
            .describe('Relative "/"-separated path inside the asset (e.g. "img/a.png").'),
          contentBase64: contentBase64Field,
        }),
        z.strictObject({
          type: z.literal('dir'),
          path: z
            .string()
            .describe('Relative "/"-separated path of an explicit, possibly empty, directory.'),
        }),
      ]),
    )
    .describe('The asset’s files and explicit directories.'),
})
const ticketAssetGetInput = toolInput({
  repo: repoField,
  id: ticketIdField,
  kind: assetKindField,
  name: assetNameField,
  rev: z
    .number()
    .int()
    .min(0)
    .safe()
    .optional()
    .describe(
      'Exact revision to read. Omit for the latest; a removed asset is readable only by revision.',
    ),
})
const ticketAssetRemoveInput = toolInput({
  repo: repoField,
  id: ticketIdField,
  kind: assetKindField,
  name: assetNameField,
})

const objectiveReviseInput = toolInput({
  repo: repoField,
  slug: slugField,
  threshold: z.number().optional().describe('Stop when the node head reaches this value.'),
  epsilon: objectiveEpsilonSchema
    .optional()
    .describe('The smallest gain that counts: {absolute: n} or {relative: 0 < n < 1}.'),
  maxAttempts: z.number().int().min(1).optional(),
  maxHours: z.number().gt(0).optional(),
  plateau: z
    .number()
    .int()
    .min(1)
    .optional()
    .describe('Consecutive no-improvement or declined attempts that stop the node.'),
  stopMode: z.enum(['abort', 'drain']).optional(),
  concurrency: z.number().int().min(1).optional().describe('Attempts in flight.'),
}).refine(
  ({ repo: _repo, slug: _slug, ...changes }) =>
    Object.values(changes).some((value) => value !== undefined),
  'revise at least one field',
)

const objectiveStopInput = toolInput({
  repo: repoField,
  slug: slugField,
  mode: z
    .enum(['abort', 'drain'])
    .optional()
    .describe(
      'Override the objective’s stop mode for this stop; omitted, the objective’s mode applies.',
    ),
})

const objectiveSettleUnmeasuredInput = toolInput({
  repo: repoField,
  slug: slugField,
  attempt: z
    .string()
    .min(1)
    .describe('The unmeasured merged attempt: its proposal id or its build slug.'),
  policy: unmeasuredSettlementPolicySchema.describe(
    'The explicit settlement policy. release-unmeasured releases the attempt’s concurrency slot and records its measurement as absent; it never counts as accepted or moves any value.',
  ),
  note: z.string().max(4000).optional().describe('A note recorded with the settlement.'),
})

const buildEventsInput = toolInput({
  repo: repoField,
  slug: slugField,
  cursor: z
    .number()
    .int()
    .min(0)
    .safe()
    .describe(
      'Event sequence cursor: return build events with seq strictly greater than this (0 = the first page).',
    ),
  waitSeconds: z
    .number()
    .int()
    .min(0)
    .max(30)
    .default(0)
    .describe(
      'Bounded wait: hold the call for at most this many seconds waiting for at least one new event before returning an empty page (0–30; 0 returns immediately).',
    ),
})

const buildArtifactInput = toolInput({
  repo: repoField,
  slug: slugField,
  kind: z.string().min(1).describe('Artifact kind to download (e.g. "spec", "plan", "notes").'),
  rev: z
    .number()
    .int()
    .min(0)
    .optional()
    .describe('Artifact revision to fetch; omit for the latest revision of the kind.'),
})

const buildControlInput = toolInput({
  head: z
    .string()
    .min(1)
    .optional()
    .describe(
      'Only with "merge"/"land": the candidate head (full SHA or ≥7-character prefix) the operator reviewed. Consent is refused, with nothing recorded, unless it is the current candidate head.',
    ),

  repo: repoField,
  slug: slugField,
  action: z
    .enum([
      'pause',
      'cancel-pause',
      'resume',
      'merge',
      'land',
      'hold',
      'priority',
      'abort',
      'discard',
    ])
    .describe(
      'Control to request: "pause" (or "cancel-pause" to revoke a pending pause), "resume" a paused build, "merge" (deprecated alias "land") for merge consent or "hold" to withdraw consent, "priority" to set the build\'s slot-admission priority — or the destructive "abort" (cancels the build, cleans up its PR and workspace, hands the ticket back to triage, or to ready with `to`) and "discard" (dequeue a queued build).',
    ),
  priority: buildPrioritySchema
    .optional()
    .describe(
      'Required with, and only valid with, "priority": the build\'s level, "urgent", "high", "normal" or "low". Free slots go to each level\'s parked work and then its ticket claims, urgent first and low last. Running work is never preempted and the ticket is unchanged.',
    ),
  to: abortDestinationSchema
    .optional()
    .describe(
      'Abort only: where cleanup hands the ticket back — "triage" (the default) or "ready" (blockers kept, redispatched once they merge; falls back to triage when the ticket no longer conforms to the spec standard).',
    ),
  reason: z
    .string()
    .optional()
    .describe(
      'Abort or hold: why, 1–2000 characters after trimming; abort quotes it in the hand-back ticket comment, hold shows it wherever the hold is displayed.',
    ),
})

const repositoryEventsInput = toolInput({
  repo: repoField,
  cursor: z
    .number()
    .int()
    .min(0)
    .safe()
    .optional()
    .describe(
      'Repository journal cursor: return events with seq strictly greater than this. Omit to receive no events and a baseline cursor for the current head.',
    ),
  waitSeconds: z
    .number()
    .int()
    .min(0)
    .max(30)
    .default(0)
    .describe(
      'Bounded wait: hold the call for at most this many seconds waiting for a new event before returning an empty page (0–30; 0 returns immediately).',
    ),
  filter: z
    .enum(['attention', 'all'])
    .default('attention')
    .describe(
      '"attention" (the default) returns only the repository events `ab watch --operator` reports by default, such as ticket.handed-back; "all" returns every scanned event.',
    ),
})

const repositoryAttentionInput = toolInput({
  repo: repoField,
  cursor: z
    .number()
    .int()
    .min(0)
    .safe()
    .optional()
    .describe(
      'Repository journal cursor from the previous attention call: report attention events with seq strictly greater than this. Omit on the first call to receive no events and a baseline cursor for the current head.',
    ),
})

const buildsAnswerInput = extendUnion(answerRequestSchema, { repo: repoField, slug: slugField })

const buildsReopenInput = toolInput({
  ...reopenRequestSchema.shape,
  repo: repoField,
  slug: slugField,
})

const repositoryStatusInput = toolInput({ repo: repoField })

const repositorySettingsInput = toolInput({
  repo: repoField,
  setting: z.enum(['intake']).describe('"intake" gates whether new tickets may be claimed.'),
  enabled: z
    .boolean()
    .optional()
    .describe('Set the value explicitly; omit to toggle the current durable value.'),
})

const bulkControlInput = toolInput({
  repo: repoField,
  action: z
    .enum(['pause', 'resume'])
    .describe(
      '"pause" holds every queued build, turns intake off, and requests pause on every running build without a pending pause; "resume" reverses all three.',
    ),
})

const harvestStatusInput = toolInput({ repo: repoField })

const harvestControlInput = extendUnion(harvestControlRequestSchema, { repo: repoField })

/** The largest `tickets.list` page, and the page size used when paging or
 * filter arguments arrive without `limit`. */
export const TICKETS_LIST_MAX_LIMIT = 200

const ticketsListInput = toolInput({
  repo: repoField,
  state: z
    .string()
    .min(1)
    .optional()
    .describe(
      'Provider state to list; defaults to the effective triage state from the repository’s effective config, or to the effective done state when `since` or `until` is given.',
    ),
  labels: z
    .array(z.string().min(1))
    .optional()
    .describe('Narrow the list to tickets carrying every named label.'),
  excludeLabels: z
    .array(z.string().min(1))
    .optional()
    .describe('Omit tickets carrying any named label; `total` counts after the exclusion.'),
  since: z
    .string()
    .datetime({ offset: true })
    .optional()
    .describe(
      `Inclusive lower bound on completion time (\`resolvedAt\`), ISO-8601 with offset. Tickets without a completion time never match; defaults \`state\` to done. A hosted range over more than ${TICKET_COMPLETION_SCAN_LIMIT} tickets is refused.`,
    ),
  until: z
    .string()
    .datetime({ offset: true })
    .optional()
    .describe(
      'Exclusive upper bound on completion time (`resolvedAt`), ISO-8601 with offset; defaults `state` to done.',
    ),
  summary: z
    .boolean()
    .optional()
    .describe('Omit ticket bodies and comments, keeping every other field.'),
  limit: z
    .number()
    .int()
    .min(0)
    .max(TICKETS_LIST_MAX_LIMIT)
    .optional()
    .describe(
      `Return at most this many tickets; \`total\` still counts every match. Defaults to ${TICKETS_LIST_MAX_LIMIT} when \`offset\`, \`order\`, \`since\`, \`until\` or \`excludeLabels\` is given.`,
    ),
  offset: z.number().int().min(0).optional().describe('Skip this many tickets first.'),
  order: z
    .enum(['oldest', 'newest', 'completed'])
    .optional()
    .describe(
      'Priority order, urgent then high then normal then low tickets, each in the source order (the default); newest filed first regardless of priority; or most recently completed first, then tickets without a completion time newest filed first.',
    ),
}).refine(
  (input) =>
    input.since === undefined ||
    input.until === undefined ||
    Date.parse(input.since) < Date.parse(input.until),
  { message: '`since` must be earlier than `until`', path: ['until'] },
)

const ticketsSearchInput = toolInput({
  repo: repoField,
  query: z
    .string()
    .regex(/\S/, 'query must contain a nonblank word')
    .describe(
      'Words to find in ticket titles and bodies; every word must appear, case-insensitively.',
    ),
  state: z
    .string()
    .min(1)
    .optional()
    .describe(
      'Only tickets in this provider state; omitted searches every state, including completed and rejected tickets.',
    ),
  labels: z
    .array(z.string().min(1))
    .optional()
    .describe('Only tickets carrying every named label.'),
  limit: z.number().int().min(1).max(100).optional().describe('Page size; default 20.'),
  cursor: z
    .string()
    .min(1)
    .optional()
    .describe('The `cursor` from the previous page of the same search.'),
})

const ticketsCreateInput = toolInput({ ...ticketCreateRequestSchema.shape, repo: repoField })

const ticketsUpdateInput = toolInput({
  ...ticketUpdateRequestSchema.shape,
  repo: repoField,
  id: ticketIdField,
}).refine(
  (value) =>
    value.title !== undefined ||
    value.body !== undefined ||
    value.labels !== undefined ||
    value.issueLinks !== undefined ||
    value.priority !== undefined ||
    value.assignees !== undefined ||
    value.kind !== undefined ||
    value.target !== undefined,
  'update must name at least one field',
)

const ticketsBlockersInput = toolInput({
  ...ticketBlockerRequestSchema.shape,
  repo: repoField,
  id: ticketIdField,
  blockerIds: z
    .array(z.string().min(1))
    .min(1)
    .describe(
      'Blocker ticket ids to relate (at least one); the first id is the ticket being changed.',
    ),
})

const ticketsStartInput = toolInput({
  repo: repoField,
  id: ticketIdField,
  priority: z
    .enum(START_TIERS)
    .optional()
    .describe(
      'Slot-admission tier for the request (default "manual"): manual goes ahead of all waiting work; urgent, high, normal or low waits for parked work at that level or above and for the start requests and ticket claims of every higher level, and goes ahead of that level\'s ready tickets. Not allowed with cancel.',
    ),
  cancel: z
    .boolean()
    .optional()
    .describe('Cancel the pending start request for this ticket instead of requesting one.'),
})

const ticketsMoveInput = toolInput({
  ...ticketMoveRequestShape.shape,
  repo: repoField,
  id: ticketIdField,
  state: z
    .string()
    .min(1)
    .optional()
    .describe(
      'Provider state to move the ticket into; give this or `role`, not both. Destructive: moving a ticket into the repository’s configured ready state queues it for dispatch.',
    ),
}).refine(exactlyOneMoveTarget, MOVE_TARGET_MESSAGE)

const notesReadInput = toolInput({ repo: repoField })

const notesWriteInput = toolInput({
  repo: repoField,
  document: z
    .string()
    .describe(
      'The complete replacement notes document (UTF-8 text); an empty string clears the notes.',
    ),
})

const sandboxExecInput = toolInput({
  repo: repoField,
  command: z.string().min(1).describe('Shell command to run inside the operator sandbox.'),
  cwd: z
    .string()
    .optional()
    .describe(
      'Working directory for the command, relative to the checkout; defaults to the checkout root. Absolute paths and ".." escapes are refused.',
    ),
  timeoutSeconds: z
    .number()
    .int()
    .min(1)
    .max(300)
    .optional()
    .describe(
      'Bounded wait for the command, 1-300 seconds (default 120). On expiry the command is killed and the tool fails with code "sandbox-exec-timeout".',
    ),
})

const sandboxStartInput = toolInput({
  repo: repoField,
  command: z
    .string()
    .min(1)
    .describe('Shell command to launch detached inside the operator sandbox.'),
  cwd: z
    .string()
    .optional()
    .describe(
      'Working directory for the command, relative to the checkout; defaults to the checkout root. Absolute paths and ".." escapes are refused.',
    ),
})

const sandboxWaitInput = toolInput({
  repo: repoField,
  commandId: z.string().min(1).describe('Command id returned by a previous sandbox.start.'),
  waitSeconds: z
    .number()
    .int()
    .min(0)
    .max(300)
    .describe(
      'Bounded wait, 0-300 seconds. Returns state "running" (no output on remote providers, which report output only after exit) or "exited" with the exit code and output so far.',
    ),
})

const sandboxReadFileInput = toolInput({
  repo: repoField,
  path: z
    .string()
    .min(1)
    .describe('File path relative to the checkout. Absolute paths and ".." escapes are refused.'),
})

const sandboxWriteFileInput = toolInput({
  repo: repoField,
  path: z
    .string()
    .min(1)
    .describe('File path relative to the checkout. Absolute paths and ".." escapes are refused.'),
  content: z.string().describe('File content (see encoding); at most 1 MiB after decoding.'),
  encoding: z
    .enum(['utf8', 'base64'])
    .default('utf8')
    .describe('How to decode `content`: "utf8" (default) or "base64".'),
})

const sandboxResetInput = toolInput({ repo: repoField })
const sandboxOpenInput = toolInput({ repo: repoField })
const sandboxStatusInput = toolInput({ repo: repoField })
const sandboxCloseInput = toolInput({ repo: repoField })
const sandboxRefreshInput = toolInput({ repo: repoField })

const sandboxPublishInput = toolInput({
  repo: repoField,
  title: z.string().min(1).max(200).describe('Pull-request title, 1-200 characters.'),
  body: z
    .string()
    .max(65_536)
    .optional()
    .describe(
      'Optional pull-request body, at most 65,536 characters; an attribution block naming the operator and session is appended automatically.',
    ),
  commit: z
    .string()
    .min(1)
    .optional()
    .describe(
      'Optional commit-ish to publish instead of the checkout HEAD; must resolve to a commit that is a descendant of the base head recorded at provision, refresh, or reset time.',
    ),
})

// ── The closed version-one table ─────────────────────────────────────────────

function defineTool(
  name: OperatorToolName,
  description: string,
  inputSchema: z.ZodType,
  outputDescription: string,
  handler: ToolHandler,
): ToolEntry {
  const table = OPERATOR_TOOL_ANNOTATIONS[name]
  return {
    name,
    description,
    inputSchema,
    outputDescription,
    annotations: {
      readOnlyHint: table.readOnlyHint,
      destructiveHint: table.destructiveHint,
      idempotentHint: table.idempotentHint,
    },
    approval: table.approval,
    handler,
  }
}

/** The closed version-one tool table. Adding a tool means adding an entry
 * here and a row in `operator/annotations.ts`; the contract suite proves the
 * two stay in lockstep. */
export const TOOLS: readonly ToolEntry[] = [
  defineTool(
    'merges.list',
    'List ready merges awaiting consent or held, with frozen effective targets and verification evidence.',
    repositoryStatusInput,
    'JSON array ordered by slug: kind, target, branch, candidate, reason, verification and node completeness.',
    async (raw, ctx) => listOperatorLandings({ store: ctx.store, ...(raw as { repo: string }) }),
  ),
  defineTool(
    'landings.list',
    'Deprecated alias for merges.list. List ready merges awaiting consent or held, with frozen effective targets and verification evidence.',
    repositoryStatusInput,
    'JSON array ordered by slug: kind, target, branch, candidate, reason, verification and node completeness.',
    async (raw, ctx) => listOperatorLandings({ store: ctx.store, ...(raw as { repo: string }) }),
  ),
  defineTool(
    'tickets.tree',
    'Read the exhaustive source ticket tree, including completed tickets and empty nodes.',
    repositoryStatusInput,
    '{root, children, diagnostics}: source metadata ancestry, distinct from frozen build targets.',
    async (raw, ctx) =>
      getOperatorTicketTree({
        store: ctx.store,
        backend: ticketsOf(ctx),
        ...(raw as { repo: string }),
      }),
  ),
  defineTool(
    'builds.list',
    'List one repository’s builds, newest first, with effective status derived from the build log; or, with scope "merged", the builds merged in a time window, most recently merged first, one page at a time.',
    buildListInput,
    'Scope "merged": {builds, next}, where each build is {slug, mergedAt, kind: "leaf" | "node", ticket?: {source, id, title?, url?}, pr?: {number, url}, target?: {build, ticket}} (`mergedAt` is when it merged, never a later cleanup; `target` is the node a child build targets), and `next` is a cursor to pass back with the same since and until, or null on the last page. Other scopes: a JSON array of build summaries: slug, ticket ref, effective status, phase/round/attempt, PR number/url/state, updatedAt, lease health, durable-event progress, any ticket wait (`wait` with its state and tickets; `waitOnly` when the wait is the only open escalation), an optimization node’s objective progress (`objective`), and each nonterminal build’s slot state (`slot`: `{state: "held"}`, `{state: "requested", request, priority?: "urgent" | "high" | "low"}` or `{state: "none"}`; absent means unknown, never none).',
    async (raw, ctx) => {
      const input = raw as z.infer<typeof buildListInput>
      if (input.scope === 'merged')
        return listOperatorMergedBuilds({
          store: ctx.store,
          repo: input.repo,
          ...(input.since !== undefined ? { since: input.since } : {}),
          ...(input.until !== undefined ? { until: input.until } : {}),
          ...(input.limit !== undefined ? { limit: input.limit } : {}),
          ...(input.cursor !== undefined ? { cursor: input.cursor } : {}),
        })
      return listOperatorBuilds({
        store: ctx.store,
        repo: input.repo,
        scope: input.scope,
        now: ctx.clock(),
      })
    },
  ),
  defineTool(
    'builds.get',
    'Show detailed state for one build: open escalations, verify progress, PR lifecycle, lease health, and the dashboard row.',
    buildDetailInput,
    '{detail, dashboardRow}: the full build detail projection and the dashboard row a terminal dashboard would render (null when the build has no dashboard row). An optimization node carries its objective progress as `detail.objective` and `dashboardRow.objectiveRow`. A nonterminal build reports its slot state as `detail.slot` and `dashboardRow.slot`, shaped as in builds.list.',
    async (raw, ctx) => {
      const input = raw as z.infer<typeof buildDetailInput>
      return getOperatorBuild({
        store: ctx.store,
        repo: input.repo,
        slug: input.slug,
        now: ctx.clock(),
      })
    },
  ),
  defineTool(
    'builds.events',
    'Read one build’s event log after a cursor, optionally waiting (bounded, ≤30s) for new events — the polling companion to builds.get.',
    buildEventsInput,
    '{events, cursor, hasMore}: at most 256 new events in sequence order (each with seq, ts, actor, type, payload) and the cursor to pass next time — the last returned event’s seq, or the requested cursor when the page is empty.',
    async (raw, ctx) => {
      const input = raw as z.infer<typeof buildEventsInput>
      await requireRouteBuild(ctx.store, input.repo, input.slug)
      return readBuildPage(ctx.store, input.slug, input.cursor, { waitSeconds: input.waitSeconds })
    },
  ),
  defineTool(
    'builds.artifact',
    'Download one of a build’s deposited artifacts by kind and optional revision.',
    buildArtifactInput,
    'The artifact metadata {kind, revision, blobRef, createdAt} plus contentBase64: the exact artifact bytes base64-encoded. Decode contentBase64 to recover the download; the bytes are identical to the operator API’s artifact download body.',
    async (raw, ctx) => {
      const input = raw as z.infer<typeof buildArtifactInput>
      await requireRouteBuild(ctx.store, input.repo, input.slug)
      const artifact = await ctx.store.getArtifact(input.slug, input.kind, input.rev)
      if (artifact === null) {
        throw new RouteRefusalError({
          kind: 'not-found',
          error: `artifact ${input.kind}${input.rev === undefined ? '' : `@${input.rev}`} not found`,
        })
      }
      return {
        meta: {
          kind: artifact.meta.kind,
          revision: artifact.meta.revision,
          blobRef: artifact.meta.blobRef,
          createdAt: artifact.meta.createdAt,
        },
        contentBase64: Buffer.from(artifact.content).toString('base64'),
      }
    },
  ),
  defineTool(
    'builds.restack',
    'Request a node restack onto its parent. Paused or blocked nodes retain demand until normal safety gates permit execution; refuses leaves, unopened and terminal nodes.',
    buildDetailInput,
    '{slug, request, coalesced, waiting}: a durable request receipt; execution is asynchronous.',
    async (raw, ctx) => {
      const input = raw as { repo: string; slug: string }
      return requestNodeRestack({
        store: ctx.store,
        ...input,
        user: attributed(ctx),
        ...(ctx.via ? { via: ctx.via } : {}),
      })
    },
  ),
  defineTool(
    'optimization.revise',
    'Revise an optimization node’s objective knobs: threshold, epsilon, budget, plateau, stop mode or concurrency. Running attempts are unaffected and nothing is replanned; the metric, harness and purpose change only through a node spec revision. Refuses work builds, plain nodes and terminal nodes.',
    objectiveReviseInput,
    '{slug, revision, changes}: the recorded objective revision.',
    async (raw, ctx) => {
      const { repo, slug, ...changes } = raw as z.infer<typeof objectiveReviseInput>
      return reviseObjective({
        store: ctx.store,
        repo,
        slug,
        changes,
        user: attributed(ctx),
        ...(ctx.via ? { via: ctx.via } : {}),
      })
    },
  ),
  defineTool(
    'optimization.stop',
    'Stop a running optimization node. Abort cancels queued attempts and aborts running ones, and all of them settle as stopped; drain cancels queued attempts and lets running ones finish and face the landing gate. Without mode the objective’s stop mode applies (abort by default). No proposer runs after a stop, and a stop is final. Stopping is not merge consent: land with builds.control merge once the node is complete. Refuses work builds, plain nodes, terminal nodes and a node that has already stopped.',
    objectiveStopInput,
    '{slug, cause, mode}: the recorded stop.',
    async (raw, ctx) => {
      const { repo, slug, mode } = raw as z.infer<typeof objectiveStopInput>
      return stopObjective({
        store: ctx.store,
        repo,
        slug,
        ...(mode !== undefined ? { mode } : {}),
        user: attributed(ctx),
        ...(ctx.via ? { via: ctx.via } : {}),
      })
    },
  ),
  defineTool(
    'optimization.settle-unmeasured',
    'Settle an optimization attempt that merged on the forge without a landing measurement of its merged head. Such an attempt stays in flight, holding a concurrency slot, and optimization progress lists it under unmeasuredMerges. The policy is required: release-unmeasured records the settlement as merged-unmeasured, releasing the slot exactly once without claiming an improvement, moving the current or best value, or touching the plateau. Works on a stopped node. Refuses work builds, plain nodes, terminal nodes, settled or unmerged attempts, and heads with a valid measurement.',
    objectiveSettleUnmeasuredInput,
    '{slug, proposal, build, outcome, policy}: the recorded settlement.',
    async (raw, ctx) => {
      const input = raw as z.infer<typeof objectiveSettleUnmeasuredInput>
      return settleUnmeasuredAttempt({
        store: ctx.store,
        ...input,
        user: attributed(ctx),
        ...(ctx.via ? { via: ctx.via } : {}),
      })
    },
  ),
  defineTool(
    'builds.control',
    "Pause immediately suspends a live agent session. Resume continues where stopped when supported; remote and unsupported sessions rerun fresh. Request a durable control for one active build: pause/cancel-pause, resume, hold or merge — or the destructive abort and discard. Merge requires a ready candidate, and an optional head binds consent to the reviewed head; hold withdraws merge consent, with an optional reason. Priority sets the build's slot-admission level (urgent, high, normal or low) to expedite or defer waiting work without aborting it.",
    buildControlInput,
    'Either {kind: "command", slug, command, event} for an accepted control, or {kind: "answer-required", slug, escalationIds} when a resume needs its open escalations answered first.',
    async (raw, ctx) => {
      const received = raw as z.infer<typeof buildControlInput>
      const input = {
        ...received,
        action: received.action === 'merge' ? ('land' as const) : received.action,
      }
      let head: string | undefined
      if (input.head !== undefined) {
        if (input.action !== 'land')
          throw new RouteRefusalError({
            kind: 'validation',
            error: 'head applies only to the merge action',
          })
        head = parseConsentHead(input.head)
        if (head === undefined)
          throw new RouteRefusalError({
            kind: 'validation',
            error: 'head must be a nonblank commit SHA without whitespace',
          })
      }
      if (input.action !== 'abort' && input.to !== undefined) {
        const error = `"to" applies only to the abort action, not "${received.action}"`
        throw new RegistryError('validation', error, { kind: 'validation', error })
      }
      if (input.action !== 'abort' && input.action !== 'hold' && input.reason !== undefined) {
        const error = `"reason" applies only to the abort and hold actions, not "${received.action}"`
        throw new RegistryError('validation', error, { kind: 'validation', error })
      }
      if ((input.action === 'priority') !== (input.priority !== undefined)) {
        const error =
          input.action === 'priority'
            ? '"priority" is required with the priority action'
            : `"priority" applies only to the priority action, not "${received.action}"`
        throw new RegistryError('validation', error, { kind: 'validation', error })
      }
      await controlPrechecks(ctx.store, input.repo, input.slug, input.action)
      // The route maps BOTH pause and cancel-pause to `dashboard-pause`:
      // on a running build it requests a pause, and on a build with a pending
      // pause the reducer-supersede rule makes the same command cancel it.
      // Only `resume` maps to `dashboard-resume`.
      const action: BuildControlAction =
        input.action === 'pause' || input.action === 'cancel-pause'
          ? { kind: 'dashboard-pause' }
          : input.action === 'resume'
            ? { kind: 'dashboard-resume' }
            : input.action === 'land' && head !== undefined
              ? { kind: 'land', head }
              : input.action === 'abort'
                ? {
                    kind: 'abort',
                    ...(input.to !== undefined ? { to: input.to } : {}),
                    ...(input.reason !== undefined ? { reason: input.reason } : {}),
                  }
                : input.action === 'hold'
                  ? {
                      kind: 'hold',
                      ...(input.reason !== undefined ? { reason: input.reason } : {}),
                    }
                  : input.action === 'priority'
                    ? { kind: 'priority', priority: input.priority! }
                    : { kind: input.action }
      return controlBuild({
        store: ctx.store,
        ...operatorControlTickets({ store: ctx.store, repo: input.repo, backend: ctx.tickets }),
        repo: input.repo,
        slug: input.slug,
        user: attributed(ctx),
        ...(ctx.via !== undefined ? { via: ctx.via } : {}),
        action,
      })
    },
  ),
  defineTool(
    'builds.answer',
    'Answer a blocked build’s open escalations: guidance text, a bare retry, a dismissal of the cited findings, a review-round ceiling, accept-target (answers only a leaf’s target-rewritten escalation: restack its own commits onto the rewritten target), or a spec revision (destructive — replaces the spec). Leaves require an escalation and restart from plan; idle collecting or verification-failed nodes may revise without an escalation and recollect for verification. On a done build it only acknowledges open escalations (guidance or retry), leaving it done; other resolutions are refused.',
    buildsAnswerInput,
    'The controlBuild answer result: {kind: "answered", slug, count, resolution, resumed, …} describing how many escalations were answered and with what; acknowledged: true when a done build’s escalations were only closed.',
    async (raw, ctx) => {
      const input = raw as OperatorAnswerRequest & { repo: string; slug: string }
      await requireRouteBuild(ctx.store, input.repo, input.slug)
      const { action, readTicketBody } = answerAction(input)
      return controlBuild({
        store: ctx.store,
        ticketSource: async () => {
          if (!ctx.tickets) throw new Error('ticket source unavailable')
          return (
            await openOperatorTickets({ store: ctx.store, repo: input.repo, backend: ctx.tickets })
          ).source
        },
        repo: input.repo,
        slug: input.slug,
        user: attributed(ctx),
        ...(ctx.via !== undefined ? { via: ctx.via } : {}),
        action,
        ...(readTicketBody !== undefined
          ? {
              readTicketBody,
              prepareTicketAssets: (ref, store, repo) =>
                prepareOperatorTicketAssets({ ref, store, repo, backend: ctx.tickets }),
            }
          : {}),
      })
    },
  ),
  defineTool(
    'builds.reopen',
    'Send a settled, unmerged leaf that waits for its merge decision back into execution, keeping its open PR and branch. Feedback alone returns it to implement with the feedback in its phase context; a spec revision (destructive — replaces the spec) restarts it from plan. Merge consent is revoked (a hold stays) and the dispatcher cancels any armed native auto-merge; the leaf then waits for a slot. Refused for integration nodes, optimization attempts, terminal builds, merged or closed PRs (a fixup is a new ticket), leaves still running or blocked (use builds.answer), and pending abort or discard.',
    buildsReopenInput,
    'The controlBuild reopen result: {kind: "reopened", slug, route: "implement" | "plan", event?, specRev?, completedEarlier?}. completedEarlier means this call finished an earlier recorded spec reopen and did not use its own arguments.',
    async (raw, ctx) => {
      const input = raw as OperatorReopenRequest & { repo: string; slug: string }
      await requireRouteBuild(ctx.store, input.repo, input.slug)
      const { action, readTicketBody } = reopenAction(input)
      return controlBuild({
        store: ctx.store,
        repo: input.repo,
        slug: input.slug,
        user: attributed(ctx),
        ...(ctx.via !== undefined ? { via: ctx.via } : {}),
        action,
        ...(readTicketBody !== undefined
          ? {
              readTicketBody,
              prepareTicketAssets: (ref, store, repo) =>
                prepareOperatorTicketAssets({ ref, store, repo, backend: ctx.tickets }),
            }
          : {}),
      })
    },
  ),
  defineTool(
    'repository.forge_clear',
    'Explicitly clear erroneous forge cooldown state with an audited reason; does not prove provider recovery.',
    toolInput({
      repo: repoField,
      forge: z.string().trim().min(1).describe('Forge adapter name.'),
      reason: z.string().trim().min(1).describe('Reason for the operator override.'),
    }),
    '{event}: the durable human-attributed recovery fact.',
    async (raw, ctx) => {
      const input = raw as { repo: string; forge: string; reason: string }
      return clearForgeDegradation({
        ...input,
        store: ctx.store,
        user: attributed(ctx),
        ...(ctx.via !== undefined ? { via: ctx.via } : {}),
      })
    },
  ),
  defineTool(
    'repository.status',
    'Report one repository’s durable dispatcher settings and journal state.',
    repositoryStatusInput,
    'The repository status projection: dispatcherRunning is true for a holder, expired holder or unfinished draining handoff; ticket intake, repository-wide pause, claim-time auto-merge default, and the harvest/dispatch journal state the sessionless CLI and dashboard read. capacity.slots maps each nonterminal build to its slot state, shaped as in builds.list; occupied counts its held entries. operator.presence is "unavailable" here because this tool does not load presence registrations; that is not evidence that no operator is present.',
    async (raw, ctx) => {
      const input = raw as z.infer<typeof repositoryStatusInput>
      return getRepositoryStatus(ctx.store, input.repo)
    },
  ),
  defineTool(
    'repository.events',
    'Read one repository’s journal after a cursor, optionally waiting (bounded, ≤30s) for a new event — the connected agent’s repository attention watch, matching `ab watch --operator`’s default repository filter (for example ticket.handed-back after a ticket hand-back). Build attention comes from builds.events.',
    repositoryEventsInput,
    '{events, cursor, hasMore}: the matching events among at most 256 scanned journal rows in sequence order, and the cursor to pass next time — the last scanned seq, which advances past filtered events. hasMore means more rows are already waiting. An expired cursor fails with code "cursor-too-old": re-baseline by omitting the cursor and reconcile with repository.status.',
    async (raw, ctx) => {
      const input = raw as z.infer<typeof repositoryEventsInput>
      return readRepositoryAttentionPage(ctx.store, input.repo, {
        ...(input.cursor !== undefined ? { cursor: input.cursor } : {}),
        waitSeconds: input.waitSeconds,
        filter: input.filter,
      })
    },
  ),
  defineTool(
    'repository.attention',
    'One read of everything waiting on the operator for a repository — blocked builds with their open escalation questions, merges awaiting consent or held, repository attention events after the cursor, builds paused/stalled/failing verification, and dispatcher attention — each item naming the tool call that resolves it. The first call of each operator round.',
    repositoryAttentionInput,
    '{repo, generatedAt, escalations, merges, events: {items, cursor, hasMore}, waiting, dispatcher}. escalations: open builds with open escalations (as builds.get reports them), wait-only builds excluded. merges: the merges.list entries with each build’s PR. events: the repository.events attention page after the cursor; pass events.cursor back next call. waiting: builds paused, stalled (live lease, no durable event for an hour), failing node verification or failing forge CI, each with a reason and detail. dispatcher: no holder, a current upgrade failure, a rollback hold or a forge cooldown from repository.status. Every item carries resolve: [{tool, input, by, note?}], primary first; input is partial, and by "human" means no agent call fixes it — the tool reads the evidence to report. An omitted cursor returns no events and a baseline cursor beside every current-state section; an expired cursor fails with code "cursor-too-old": call again without one.',
    async (raw, ctx) => {
      const input = raw as z.infer<typeof repositoryAttentionInput>
      return getOperatorAttention({
        store: ctx.store,
        repo: input.repo,
        ...(input.cursor !== undefined ? { cursor: input.cursor } : {}),
        now: ctx.clock(),
      })
    },
  ),
  defineTool(
    'repository.settings',
    'Set or toggle a durable repository setting: ticket intake or the claim-time auto-merge default.',
    repositorySettingsInput,
    '{enabled, event}: the resulting durable value and the appended repository event.',
    async (raw, ctx) => {
      const input = raw as z.infer<typeof repositorySettingsInput>
      const user = attributed(ctx)
      return input.enabled === undefined
        ? toggleRepositorySetting({
            store: ctx.store,
            repo: input.repo,
            user,
            ...(ctx.via !== undefined ? { via: ctx.via } : {}),
            setting: input.setting,
          })
        : setRepositorySetting({
            store: ctx.store,
            repo: input.repo,
            user,
            ...(ctx.via !== undefined ? { via: ctx.via } : {}),
            setting: input.setting,
            enabled: input.enabled,
          })
    },
  ),
  defineTool(
    'repository.bulk_control',
    'Pause or resume the whole repository: hold queued builds, set intake, and request per-build pause/resume in one walk.',
    bulkControlInput,
    '{direction, slugs, paused, intake}: the direction, the slugs that received a durable request, and the repository-wide hold/intake values written. A partial walk surfaces as a refusal with code "bulk-partial" and a progress object naming which writes were recorded before the walk stopped.',
    async (raw, ctx) => {
      const input = raw as z.infer<typeof bulkControlInput>
      return bulkControlRepository({
        store: ctx.store,
        repo: input.repo,
        user: attributed(ctx),
        ...(ctx.via !== undefined ? { via: ctx.via } : {}),
        direction: input.action,
      })
    },
  ),
  defineTool(
    'harvest.status',
    'Report one repository’s observation-harvest state: unresolved workflows, pending proposals, and their paper trail.',
    harvestStatusInput,
    'The harvest status projection the sessionless `ab harvest status` renders.',
    async (raw, ctx) => {
      const input = raw as z.infer<typeof harvestStatusInput>
      return getHarvestStatus(ctx.store, input.repo)
    },
  ),
  defineTool(
    'harvest.control',
    'Toggle the repository’s harvest gate, or act on the concrete harvest run the dashboard captured.',
    harvestControlInput,
    'For "toggle-gate": {command: "pause"|"resume", event}. For a run action: {action, event} — the action the dashboard offered for that run.',
    async (raw, ctx) => {
      const input = raw as { repo: string } & (
        | { action: 'toggle-gate' }
        | { action: 'run'; run: string }
      )
      const user = attributed(ctx)
      return input.action === 'toggle-gate'
        ? toggleHarvestGate({
            store: ctx.store,
            repo: input.repo,
            user,
            ...(ctx.via !== undefined ? { via: ctx.via } : {}),
          })
        : controlHarvestRun({
            store: ctx.store,
            repo: input.repo,
            user,
            ...(ctx.via !== undefined ? { via: ctx.via } : {}),
            run: input.run,
          })
    },
  ),
  defineTool(
    'tickets.states',
    'List all ticket states with ticket counts and optional purposes.',
    toolInput({ repo: repoField }),
    'Array of {name,tickets,about?}.',
    async (raw, ctx) => {
      const input = raw as { repo: string }
      return listOperatorTicketStates({
        store: ctx.store,
        repo: input.repo,
        backend: ticketsOf(ctx),
      })
    },
  ),
  defineTool(
    'tickets.state.create',
    'Create a custom ticket state with an optional one-line purpose. Hosted duplicates are refused.',
    toolInput({ repo: repoField, name: z.string(), about: z.string().optional() }),
    '{state: {name,tickets,about?},created}.',
    async (raw, ctx) => {
      const input = raw as { repo: string; name: string; about?: string }
      return createOperatorTicketState({ store: ctx.store, backend: ticketsOf(ctx), ...input })
    },
  ),
  defineTool(
    'tickets.list',
    'List the repository’s ticket grooming queue from the configured ticket source.',
    ticketsListInput,
    `{states, tickets, diagnostics, criteria, triageState, readyState, doneState, total}: the queue listing (one page when \`limit\`, \`offset\`, \`order\`, \`since\`, \`until\` or \`excludeLabels\` is set), the effective lifecycle names, the criteria actually applied (state, labels, excludeLabels, since, until), and the match count before paging. Tickets carry \`resolvedAt\` (completion time) when the source knows it and \`targetTitle\` beside \`target\`; \`summary\` omits \`body\` and \`comments\`. Hosted completion queries (\`since\`/\`until\`, \`order: "completed"\`, \`excludeLabels\`) examine at most ${TICKET_COMPLETION_SCAN_LIMIT} tickets of the state and range; broader ones refuse with \`completion-range-too-broad\` — narrow \`since\`/\`until\`.`,
    async (raw, ctx) => {
      const input = raw as z.infer<typeof ticketsListInput>
      const paged =
        input.limit !== undefined ||
        input.offset !== undefined ||
        input.order !== undefined ||
        input.since !== undefined ||
        input.until !== undefined ||
        input.excludeLabels !== undefined
      return listOperatorTickets({
        store: ctx.store,
        repo: input.repo,
        backend: ticketsOf(ctx),
        ...(input.state !== undefined ? { state: input.state } : {}),
        ...(input.labels !== undefined ? { labels: input.labels } : {}),
        ...(input.excludeLabels !== undefined ? { excludeLabels: input.excludeLabels } : {}),
        ...(input.since !== undefined ? { since: input.since } : {}),
        ...(input.until !== undefined ? { until: input.until } : {}),
        ...(input.summary !== undefined ? { summary: input.summary } : {}),
        ...(paged
          ? {
              page: {
                limit: input.limit ?? TICKETS_LIST_MAX_LIMIT,
                ...(input.offset !== undefined ? { offset: input.offset } : {}),
                ...(input.order !== undefined ? { order: input.order } : {}),
              },
            }
          : {}),
      })
    },
  ),
  defineTool(
    'tickets.search',
    'Search the repository’s tickets by title and body text across every state, to find duplicates before filing. Sources without search refuse; nothing falls back to listing.',
    ticketsSearchInput,
    '{tickets, cursor?, diagnostics}: matches as {id, title, state, labels, kind, target?} in source order; cursor continues the search and is absent on the last page.',
    async (raw, ctx) => {
      const input = raw as z.infer<typeof ticketsSearchInput>
      return searchOperatorTickets({
        store: ctx.store,
        repo: input.repo,
        backend: ticketsOf(ctx),
        query: input.query,
        ...(input.state !== undefined ? { state: input.state } : {}),
        ...(input.labels !== undefined ? { labels: input.labels } : {}),
        ...(input.limit !== undefined ? { limit: input.limit } : {}),
        ...(input.cursor !== undefined ? { cursor: input.cursor } : {}),
      })
    },
  ),
  defineTool(
    'tickets.get',
    'Show one ticket with its hosted comments, blockers, any related build and its current assets.',
    ticketDetailInput,
    '{ticket, blockers, build, assets}: the ticket (including hosted ticket.comments when available), its dependency states, the most relevant build for it (null when none), and its current assets as `ab ticket show --json` lists them, each {kind, name, revision, size, layout, fileCount}.',
    async (raw, ctx) => {
      const input = raw as z.infer<typeof ticketDetailInput>
      return getOperatorTicket({
        store: ctx.store,
        repo: input.repo,
        backend: ticketsOf(ctx),
        id: input.id,
      })
    },
  ),
  defineTool(
    'tickets.create',
    'Create a ticket in the configured source, optionally labelled (explicit labels are unioned with the [tickets].createLabels default), pre-blocked, linked to the forge issues it addresses, at a priority level (ready work dispatches by level: urgent, high, normal, then low), assigned (explicit assignees replace the [tickets].createAssignee default), or filed in a nondefault state.',
    ticketsCreateInput,
    '{ticket, blockers, build}: the created ticket and its (usually empty) dependency states.',
    async (raw, ctx) => {
      const input = raw as z.infer<typeof ticketsCreateInput>
      const {
        repo,
        title,
        body,
        labels,
        state,
        blockedBy,
        issueLinks,
        priority,
        assignees,
        kind,
        target,
      } = input
      return mutateOperatorTicket({
        store: ctx.store,
        repo,
        backend: ticketsOf(ctx),
        operation: {
          kind: 'create',
          ...(kind !== undefined ? { ticketKind: kind } : {}),
          ...(target !== undefined ? { target } : {}),
          title,
          body,
          ...(labels !== undefined ? { labels } : {}),
          ...(state !== undefined ? { state } : {}),
          ...(blockedBy !== undefined ? { blockedBy } : {}),
          ...(issueLinks !== undefined ? { issueLinks } : {}),
          ...(priority !== undefined ? { priority } : {}),
          ...(assignees !== undefined ? { assignees } : {}),
        },
      })
    },
  ),
  defineTool(
    'tickets.update',
    'Partially replace a ticket’s editable fields (title, body, labels, issue links, priority, assignees, kind, target); ready work dispatches by level (urgent, high, normal, then low), "normal" clears the level, and assignees replace the whole set ([] clears). State is never changed here.',
    ticketsUpdateInput,
    '{ticket, blockers, build}: the updated ticket.',
    async (raw, ctx) => {
      const input = raw as z.infer<typeof ticketsUpdateInput>
      const { repo, id, expectedRevision, ...patch } = input
      return mutateOperatorTicket({
        store: ctx.store,
        repo,
        backend: ticketsOf(ctx),
        operation: { kind: 'update', id, patch, expectedRevision },
      })
    },
  ),
  defineTool(
    'tickets.block',
    'Add dependency edges: make one ticket blocked by one or more blockers.',
    ticketsBlockersInput,
    '{ticket, blockers, build}: the ticket after the edges were added.',
    async (raw, ctx) => {
      const input = raw as z.infer<typeof ticketsBlockersInput>
      return mutateOperatorTicket({
        store: ctx.store,
        repo: input.repo,
        backend: ticketsOf(ctx),
        operation: {
          kind: 'block',
          id: input.id,
          blockerIds: input.blockerIds,
          expectedRevision: input.expectedRevision,
        },
      })
    },
  ),
  defineTool(
    'tickets.unblock',
    'Remove dependency edges from one ticket.',
    ticketsBlockersInput,
    '{ticket, blockers, build}: the ticket after the edges were removed.',
    async (raw, ctx) => {
      const input = raw as z.infer<typeof ticketsBlockersInput>
      return mutateOperatorTicket({
        store: ctx.store,
        repo: input.repo,
        backend: ticketsOf(ctx),
        operation: {
          kind: 'unblock',
          id: input.id,
          blockerIds: input.blockerIds,
          expectedRevision: input.expectedRevision,
        },
      })
    },
  ),
  defineTool(
    'tickets.move',
    'Move one ticket to a provider state. Destructive when the target is the repository’s configured ready state: the ticket becomes dispatchable.',
    ticketsMoveInput,
    '{ticket, blockers, build}: the ticket in its new state.',
    async (raw, ctx) => {
      const input = raw as z.infer<typeof ticketsMoveInput>
      return mutateOperatorTicket({
        store: ctx.store,
        repo: input.repo,
        backend: ticketsOf(ctx),
        operation: {
          kind: 'move',
          id: input.id,
          ...(input.role !== undefined ? { role: input.role } : { state: input.state! }),
          expectedRevision: input.expectedRevision,
        },
      })
    },
  ),
  defineTool(
    'tickets.start',
    "Ask the running dispatcher to start one ticket by id, even while intake is off. Records a durable, attributed request that the dispatcher (local or hosted) honours on its next tick with a free slot in the request's priority tier (manual by default, ahead of all waiting work; or urgent, high, normal or low, each after that level's parked work and ahead of its ready tickets), claiming no other ticket. The claimed build takes the request's level, or its ticket's level for a manual request. Every gate still applies: ready state, spec standard, resolved blockers, no active build, capacity and repository pause. Repeating the request with another priority updates the pending request. With cancel, cancels the pending request instead.",
    ticketsStartInput,
    'For a request: {status: "pending", existing, updated, request, priority, requestedAt, ticket, event?} — existing is true when a request for the ticket was already pending; updated is true when its priority was changed to this one (event is the update), and false with no event when nothing was written. For cancel: {cancelled: true, request, ticket, event} or {cancelled: false, id} when nothing was pending. The settlement arrives later as a ticket.start-settled repository event (repository.events) and in repository.status ticketStarts.',
    async (raw, ctx) => {
      const input = raw as z.infer<typeof ticketsStartInput>
      return controlTicketStart({
        store: ctx.store,
        repo: input.repo,
        backend: ticketsOf(ctx),
        id: input.id,
        user: attributed(ctx),
        ...(ctx.via !== undefined ? { via: ctx.via } : {}),
        ...(input.cancel === true ? { cancel: true } : {}),
        ...(input.priority !== undefined ? { priority: input.priority } : {}),
      })
    },
  ),
  defineTool(
    'tickets.asset.attach',
    'Attach one asset to a ticket by kind and name, like `ab ticket attach`: a single file (layout "file") or a folder (layout "tree"), with every file’s bytes as base64. Each attach stores a new revision; earlier revisions stay retrievable with tickets.asset.get rev. The CLI’s naming, path and layout rules apply, and so does the store’s size limit (25 MiB of file bytes by default, lower on stores with a request ceiling; a remote MCP transport may bound requests lower still). Leaves a note on the ticket. A build freezes its assets at the claim, so a running build keeps the ones it has.',
    ticketAssetAttachInput,
    '{asset, replaced, activeBuilds, noteError?}: the stored revision’s metadata (as `ab ticket attach --json` prints it), whether it replaced a current asset of that kind and name, the active builds for the ticket that keep their frozen assets, and noteError when the asset was stored but the note failed (do not retry: that stores another revision).',
    async (raw, ctx) => {
      const input = raw as z.infer<typeof ticketAssetAttachInput>
      attributed(ctx)
      return attachOperatorTicketAsset({ store: ctx.store, backend: ticketsOf(ctx), ...input })
    },
  ),
  defineTool(
    'tickets.asset.get',
    'Read one ticket asset, like `ab ticket asset get`: the latest revision, or an exact one by rev. Each file entry carries its exact bytes as base64.',
    ticketAssetGetInput,
    '{asset, entries}: the revision’s metadata and its entries in manifest order, each {type: "file", path, size, contentBase64} or {type: "dir", path}. Decode contentBase64 to recover the exact bytes.',
    async (raw, ctx) => {
      const input = raw as z.infer<typeof ticketAssetGetInput>
      return getOperatorTicketAsset({
        store: ctx.store,
        backend: ticketsOf(ctx),
        repo: input.repo,
        id: input.id,
        kind: input.kind,
        name: input.name,
        ...(input.rev !== undefined ? { rev: input.rev } : {}),
      })
    },
  ),
  defineTool(
    'tickets.asset.remove',
    'Destructive: remove one asset from the ticket’s current assets, like `ab ticket asset rm`. Its revisions stay retrievable with tickets.asset.get rev. Leaves a note on the ticket; running builds keep the assets they froze at the claim.',
    ticketAssetRemoveInput,
    '{removed, activeBuilds, noteError?}: the metadata of the revision that was current, the active builds for the ticket, and noteError when the asset was removed but the note failed.',
    async (raw, ctx) => {
      const input = raw as z.infer<typeof ticketAssetRemoveInput>
      attributed(ctx)
      return removeOperatorTicketAsset({ store: ctx.store, backend: ticketsOf(ctx), ...input })
    },
  ),
  defineTool(
    'notes.read',
    'Read the repository’s operator-notes artifact — the shared notes an operator agent leaves for the next round.',
    notesReadInput,
    '{document, revision, metadata}: the latest revision’s UTF-8 text, its artifact revision, and its deposit metadata (writer identity). An empty document with null revision/metadata when no notes exist yet.',
    async (raw, ctx) => {
      const input = raw as z.infer<typeof notesReadInput>
      if ((await ctx.store.getRepo(input.repo)) === null) {
        return { document: '', revision: null, metadata: null }
      }
      const artifact = await ctx.store.getRepoArtifact(input.repo, OPERATOR_NOTES_ARTIFACT)
      if (artifact === null) {
        return { document: '', revision: null, metadata: null }
      }
      return {
        document: new TextDecoder().decode(artifact.content),
        revision: artifact.meta.revision,
        metadata: artifact.meta.metadata,
      }
    },
  ),
  defineTool(
    'notes.write',
    'Deposit a new revision of the repository’s operator-notes artifact, attributed to the caller.',
    notesWriteInput,
    '{revision, blobRef, createdAt}: the newly deposited revision. The kind is retention-managed: only the newest 200 revisions (the store’s configured maxRevisions) survive.',
    async (raw, ctx) => {
      const input = raw as z.infer<typeof notesWriteInput>
      const user = attributed(ctx)
      await ctx.store.ensureRepo(input.repo)
      // The `Via` object serializes into artifact metadata unchanged; no
      // reader constrains its shape.
      const meta = await ctx.store.putRepoArtifact(input.repo, {
        kind: OPERATOR_NOTES_ARTIFACT,
        content: input.document,
        metadata: { user, ...(ctx.via !== undefined ? { via: ctx.via } : {}) },
      })
      return { revision: meta.revision, blobRef: meta.blobRef, createdAt: meta.createdAt }
    },
  ),
  defineTool(
    'sandbox.open',
    'Open your operator sandbox, a persistent, credential-free environment provisioned from the repository, and return at once. Provisioning or resuming continues in the background; poll sandbox.status until it reports ready. Other sandbox tools refuse with code "sandbox-not-ready" until then. Idempotent: opening a ready or in-flight environment changes nothing.',
    sandboxOpenInput,
    '{state, environmentId, provider, baseSha?, failure?}: state is provisioning, resuming, ready, or failed; baseSha is the recorded base head once ready; failure ({stage, message}) explains a failed attempt.',
    async (raw, ctx) => {
      const input = raw as z.infer<typeof sandboxOpenInput>
      return (await sandboxOf(ctx)).open(attributed(ctx), input)
    },
  ),
  defineTool(
    'sandbox.status',
    "Report your operator sandbox's lifecycle state: absent, provisioning, resuming, ready, stopped, or failed, plus the checkout head and the base head recorded at provisioning (or the last refresh or reset). Its only write records a finished background attempt's outcome, exactly once. Safe to poll; it never resumes a stopped environment or keeps an idle one alive.",
    sandboxStatusInput,
    "{state, environmentId, provider, headSha?, baseSha?, failure?, lastEvidenceAt?}: the lifecycle state, the checkout head when ready, the recorded base head, a failed attempt's {stage, message}, and the latest journaled evidence time.",
    async (raw, ctx) => {
      const input = raw as z.infer<typeof sandboxStatusInput>
      return (await sandboxOf(ctx)).status(attributed(ctx), input)
    },
  ),
  defineTool(
    'sandbox.close',
    'Close your operator sandbox: stop the environment and its detached commands and release provider capacity, keeping the checkout and any uncommitted work. A later sandbox.open resumes it. Cancels an in-flight provision. Closing an environment that does not exist succeeds and does nothing.',
    sandboxCloseInput,
    '{outcome, environmentId}: outcome is "closed", or "noop" when there was nothing to close.',
    async (raw, ctx) => {
      const input = raw as z.infer<typeof sandboxCloseInput>
      return (await sandboxOf(ctx)).close(attributed(ctx), input)
    },
  ),
  defineTool(
    'sandbox.refresh',
    'Fast-forward your operator sandbox\'s clean checkout to the current base-branch head and record that head as the publication base. Not destructive: a checkout with uncommitted changes refuses with code "sandbox-refresh-dirty", and one whose commits diverge from the base refuses with code "sandbox-refresh-diverged"; a refusal changes nothing. The environment must be open and ready first (sandbox.open, then sandbox.status); otherwise the call refuses with code "sandbox-not-ready" naming the state.',
    sandboxRefreshInput,
    '{outcome, headSha, baseSha, previousHeadSha}: outcome is "refreshed" (fast-forwarded) or "current" (the checkout already contains the base head).',
    async (raw, ctx) => {
      const input = raw as z.infer<typeof sandboxRefreshInput>
      return (await sandboxOf(ctx)).refresh(attributed(ctx), input)
    },
  ),
  defineTool(
    'sandbox.exec',
    'Run one shell command inside your operator sandbox, a persistent, credential-free environment provisioned from the repository. The environment must be open and ready first (sandbox.open, then sandbox.status); otherwise the call refuses with code "sandbox-not-ready" naming the state. The command waits at most 300 seconds; on expiry it is killed and the tool fails with code "sandbox-exec-timeout". Stdout and stderr are each truncated at 65,536 bytes with a "[truncated by autobuild: output exceeded 65536 bytes]" marker. The environment holds no store, forge, or model credentials — the typed tools remain the only route to build state.',
    sandboxExecInput,
    '{exitCode, stdout, stderr}: the command’s exit status and truncated output streams.',
    async (raw, ctx) => {
      const input = raw as z.infer<typeof sandboxExecInput>
      return (await sandboxOf(ctx)).exec(attributed(ctx), input)
    },
  ),
  defineTool(
    'sandbox.start',
    'Launch one shell command detached inside your operator sandbox and return immediately. Pair with sandbox.wait to observe it. Calls against one environment are serialized; a detached command is tracked only by the serving process. The environment must be open and ready first (sandbox.open, then sandbox.status); otherwise the call refuses with code "sandbox-not-ready" naming the state.',
    sandboxStartInput,
    '{commandId}: the id to pass to sandbox.wait.',
    async (raw, ctx) => {
      const input = raw as z.infer<typeof sandboxStartInput>
      return (await sandboxOf(ctx)).start(attributed(ctx), input)
    },
  ),
  defineTool(
    'sandbox.wait',
    'Wait, bounded (0–300 seconds), on a command started with sandbox.start. Returns state "running" (poll again) or "exited" with the exit code and output so far. Remote providers report command output only after exit, so a running command shows no output there.',
    sandboxWaitInput,
    '{state, exitCode?, stdout?, stderr?}: the command state; once exited, its exit code and truncated output streams; while running, the streamed output so far when the provider reports it (Vercel reports output only after exit).',
    async (raw, ctx) => {
      const input = raw as z.infer<typeof sandboxWaitInput>
      return (await sandboxOf(ctx)).wait(attributed(ctx), input)
    },
  ),
  defineTool(
    'sandbox.read_file',
    'Read one file from your operator sandbox, rooted at the checkout. Absolute paths and ".." escapes are refused. The environment must be open and ready first (sandbox.open, then sandbox.status); otherwise the call refuses with code "sandbox-not-ready" naming the state.',
    sandboxReadFileInput,
    '{encoding, content}: the file bytes — "utf8" when they decode as UTF-8, else "base64".',
    async (raw, ctx) => {
      const input = raw as z.infer<typeof sandboxReadFileInput>
      const bytes = await (await sandboxOf(ctx)).readFile(attributed(ctx), input)
      const decoded = new TextDecoder('utf-8').decode(bytes)
      if (!decoded.includes('\uFFFD')) {
        return { encoding: 'utf8', content: decoded }
      }
      return { encoding: 'base64', content: Buffer.from(bytes).toString('base64') }
    },
  ),
  defineTool(
    'sandbox.write_file',
    'Write one file inside your operator sandbox, rooted at the checkout (parent directories are created). Absolute paths and ".." escapes are refused; content is bounded at 1 MiB after decoding. The environment must be open and ready first (sandbox.open, then sandbox.status); otherwise the call refuses with code "sandbox-not-ready" naming the state.',
    sandboxWriteFileInput,
    '{path}: the written path, confirming the durable write.',
    async (raw, ctx) => {
      const input = raw as z.infer<typeof sandboxWriteFileInput>
      await (await sandboxOf(ctx)).writeFile(attributed(ctx), input)
      return { path: input.path }
    },
  ),
  defineTool(
    'sandbox.reset',
    'Destructively reset your operator sandbox: discard every change, purge the environment and its snapshots, and re-provision fresh from the current base branch head. Returns at once while the fresh provision continues in the background; poll sandbox.status until it reports ready. Use when the environment is wedged or its checkout is dirty beyond repair; sandbox.refresh updates a clean checkout without discarding anything.',
    sandboxResetInput,
    '{state, environmentId, provider, baseSha?, failure?}: the sandbox.open result for the fresh provision, normally state "provisioning".',
    async (raw, ctx) => {
      const input = raw as z.infer<typeof sandboxResetInput>
      return (await sandboxOf(ctx)).reset(attributed(ctx), input)
    },
  ),
  defineTool(
    'sandbox.publish',
    "Publish your operator sandbox's work as a pull request: push the checkout's current head commit (or an explicit commit) to your operator's dedicated branch and open or update a PR against the base branch. Refuses when the checkout has uncommitted changes (tracked or untracked; the sandbox's own provisioning marker is excluded), when the commit is not a descendant of the base head recorded at provision, refresh, or reset time, or when the base branch head itself would be published. The sandbox itself never pushes and holds no credential — the push and PR creation are kernel plumbing; a publication is a durable repository-journal fact. PR only: the base branch is never pushed to. The environment must be open and ready first (sandbox.open, then sandbox.status); otherwise the call refuses with code \"sandbox-not-ready\" naming the state.",
    sandboxPublishInput,
    '{branch, sha, pr: {number, url, headSha}}: the publication branch, the published commit, and the opened or updated pull request.',
    async (raw, ctx) => {
      const input = raw as z.infer<typeof sandboxPublishInput>
      return (await sandboxOf(ctx)).publish(attributed(ctx), {
        repo: input.repo,
        title: input.title,
        ...(input.body !== undefined ? { body: input.body } : {}),
        ...(input.commit !== undefined ? { commit: input.commit } : {}),
        ...(ctx.via !== undefined ? { via: ctx.via } : {}),
      })
    },
  ),
  defineTool(
    'context.list',
    'Call first: the repository’s agent context — its skills (name, description, files) and its agent instructions files (AGENTS.md / CLAUDE.md, with scopes and imports), captured from the base branch, and which to load before operating and before ticket work. A repository with no captured context lists the canonical skills bundled with this Autobuild and reports agent instructions absent.',
    contextListInput,
    '{repo, source: "captured"|"canonical", commit, baseBranch?, version?, notice?, skills: [{name, description, paths, entry, files}], instructions: [{path, aliases, scope, imports}], imports: [{path, importedBy}], load: {beforeOperating, beforeTicketWork}}: load entries are paths for context.read.',
    async (raw, ctx) => {
      const input = raw as z.infer<typeof contextListInput>
      return contextIndex(await contextViewFor(ctx, input.repo), input.repo)
    },
  ),
  defineTool(
    'context.read',
    'Read one skill file or agent instructions file from the repository’s agent context, by a path from context.list or a relative link with `from`. A SKILL.md (and any skill file that mentions `ab` commands) returns with a generated preamble that maps each `ab` command it mentions to the tool that performs it, or says it has no tool; an agent instructions file returns with a preamble framing it as the repository’s own file, which takes precedence over Autobuild skills.',
    contextReadInput,
    '{path, kind: "skill"|"skill-file"|"instructions"|"import", skill?, scope?, source, commit, text | contentBase64, links: [{href, path}]}: text is the preamble, a "---" line, then the exact file; links are the relative links in the file that resolve to other context files.',
    async (raw, ctx) => {
      const input = raw as z.infer<typeof contextReadInput>
      const outcome = readContextFile(await contextViewFor(ctx, input.repo), input)
      if (outcome.kind === 'not-found')
        throw new RouteRefusalError({ kind: 'not-found', error: outcome.message })
      return outcome.result
    },
  ),
]

// ── The registry constructor ─────────────────────────────────────────────────

export interface RegistryOptions {
  store: BuildStore
  tickets?: OperatorTicketBackend
  /** The operator-sandbox backend; when absent (and `sandboxResolution` is
   * absent) the sandbox tools are neither advertised nor callable (the
   * compatibility case). When present but `canPublish` is false, only
   * `sandbox.publish` is filtered. */
  sandbox?: OperatorSandboxService
  /** The hosted mode: a declared sandbox capability with no backend yet. The
   * sandbox tools are served per `operatorToolTable(sandboxResolution)`, and
   * each call's backend arrives through `ToolContext.sandboxFor`. When both
   * this and `sandbox` are given, `sandbox` wins. */
  sandboxResolution?: { canPublish: boolean }
  clock?: Clock
  /** Constrain every call to this repository identity (the `ab mcp --repo` flag). */
  allowedRepo?: string
  /** The canonical skill loader for the context tools; tests inject one. */
  canonicalSkills?: () => Promise<CanonicalSkillBundle>
}

export interface OperatorToolRegistry {
  /** The closed table, in definition order. */
  readonly entries: readonly ToolEntry[]
  /** Validate, enforce registry rules, then run the tool's handler. Throws
   * `RegistryError` (never a raw service error) on every refusal path. */
  call(name: string, input: unknown, ctx?: Partial<ToolContext>): Promise<unknown>
}

/** Map a service error to the registry's operator-API-shaped failure body —
 * the same kind mapping as the catch block in the hosted package's
 * operator-server.ts. */
function mapDomainError(error: unknown): RegistryError {
  if (error instanceof RegistryError) return error
  if (error instanceof RouteRefusalError) {
    return new RegistryError('domain', error.message, {
      kind: error.refusal.kind,
      error: error.refusal.error,
    })
  }
  if (error instanceof TicketRevisionConflict)
    return new RegistryError('domain', error.message, { kind: 'conflict', error: error.message })
  if (error instanceof TicketRevisionUnsupported)
    return new RegistryError('domain', error.message, { kind: 'refusal', error: error.message })
  if (error instanceof TicketIssueLinksUnsupported)
    return new RegistryError('domain', error.message, {
      kind: 'refusal',
      error: error.message,
      code: 'issue-links-unsupported',
    })
  if (error instanceof TicketPriorityUnsupported)
    return new RegistryError('domain', error.message, {
      kind: 'refusal',
      error: error.message,
      code: 'priority-unsupported',
    })
  if (error instanceof TicketAssigneesUnsupported)
    return new RegistryError('domain', error.message, {
      kind: 'refusal',
      error: error.message,
      code: 'assignees-unsupported',
    })
  if (error instanceof TicketAssetValidationError)
    return new RegistryError('domain', error.message, {
      kind: 'validation',
      error: error.message,
      code: 'ticket-asset-invalid',
    })
  if (error instanceof TicketSearchUnsupported)
    return new RegistryError('domain', error.message, {
      kind: 'refusal',
      error: error.message,
      code: 'search-unsupported',
    })
  if (error instanceof TicketCompletionRangeTooBroad)
    return new RegistryError('domain', error.message, {
      kind: 'refusal',
      error: error.message,
      code: 'completion-range-too-broad',
    })
  if (error instanceof TicketSearchCursorInvalid)
    return new RegistryError('domain', error.message, {
      kind: 'refusal',
      error: error.message,
      code: 'search-cursor-invalid',
    })
  if (error instanceof TicketOperationError) {
    return new RegistryError('domain', error.message, {
      kind: error.code === 'not-found' ? 'not-found' : 'refusal',
      error: error.message,
      code: error.code,
    })
  }
  if (error instanceof BuildControlError || error instanceof OperatorControlError) {
    return new RegistryError('domain', error.message, {
      kind: 'refusal',
      error: error.message,
      code: error.code,
    })
  }
  if (error instanceof BulkWalkError) {
    return new RegistryError('domain', error.message, {
      kind: 'refusal',
      error: error.message,
      code: 'bulk-partial',
      progress: error.progress,
    })
  }
  if (error instanceof SandboxUnavailableError) {
    return new RegistryError('domain', error.message, {
      kind: 'refusal',
      error: error.message,
      code: `sandbox-${error.reason}`,
    })
  }
  if (error instanceof SandboxOperationError) {
    return new RegistryError('domain', error.message, {
      kind: 'refusal',
      error: error.message,
      code: `sandbox-${error.stage}`,
      ...(error.state !== undefined ? { state: error.state } : {}),
    })
  }
  if (error instanceof BuildFeedValidationError)
    return new RegistryError('domain', error.message, {
      kind: 'validation',
      error: error.message,
      code: 'invalid-page',
    })
  if (error instanceof BuildFeedUnsupportedError)
    return new RegistryError('domain', error.message, {
      kind: 'conflict',
      error: error.message,
      code: 'store-unsupported',
    })
  if (error instanceof OperatorQueryError) {
    return new RegistryError('domain', error.message, {
      kind: error.code === 'not-found' ? 'not-found' : 'conflict',
      error: error.message,
      code: error.code,
    })
  }
  return new RegistryError(
    'domain',
    'operator tool is unavailable',
    {
      kind: 'internal',
      error: 'operator tool is unavailable',
    },
    { cause: error },
  )
}

const sandboxToolNames: ReadonlySet<string> = new Set(
  Object.keys(OPERATOR_TOOL_ANNOTATIONS).filter((name) => name.startsWith('sandbox.')),
)

/** The served table for a sandbox capability — the one filter rule both
 * advertisement and dispatch use. Without a capability every sandbox tool is
 * filtered; with one that cannot publish (no forge or no provider publication
 * capability), only `sandbox.publish` is filtered. */
export function operatorToolTable(sandbox?: { canPublish: boolean }): readonly ToolEntry[] {
  if (sandbox === undefined) return TOOLS.filter((tool) => !sandboxToolNames.has(tool.name))
  if (sandbox.canPublish === false) return TOOLS.filter((tool) => tool.name !== 'sandbox.publish')
  return TOOLS
}

/** Bind the closed table to an opened store (and optional ticket and sandbox
 * backends). The returned registry is the in-process binding; every other
 * binding is generated from `entries`. Advertisement and dispatch share ONE
 * table: a filtered tool is neither advertised nor served. */
export function buildRegistry(options: RegistryOptions): OperatorToolRegistry {
  // Filtered tools are absent from `entries` AND from `call()` dispatch.
  const table = operatorToolTable(options.sandbox ?? options.sandboxResolution)
  return {
    entries: table,
    async call(name, input, partial = {}) {
      const entry = table.find((tool) => tool.name === name)
      if (entry === undefined) {
        throw new RegistryError('unknown-tool', `unknown tool "${name}"`, {
          kind: 'not-found',
          error: `unknown tool "${name}"`,
        })
      }
      // The repository argument's name is a contract every binding states the
      // same way, before any other validation.
      if (hasRepositoryArgument(input)) {
        const error = `invalid input for tool "${name}": ${REPOSITORY_ARGUMENT_MESSAGE}`
        throw new RegistryError('validation', error, {
          kind: 'validation',
          error,
          code: 'repo-argument',
        })
      }
      const parsed = entry.inputSchema.safeParse(input)
      if (!parsed.success) {
        throw new RegistryError(
          'validation',
          `invalid input for tool "${name}": ${parsed.error.message}`,
          {
            kind: 'validation',
            error: `invalid input for tool "${name}": ${parsed.error.message}`,
          },
        )
      }
      const value = parsed.data as { repo?: unknown }
      const allowedRepo = options.allowedRepo
      if (allowedRepo !== undefined && value.repo !== allowedRepo) {
        const error = `tool "${name}" targets repository "${String(value.repo)}" but this binding serves "${allowedRepo}"`
        throw new RegistryError('repo-mismatch', error, { kind: 'validation', error })
      }
      const identity = partial.identity
      if (entry.approval === 'default' && (identity === undefined || identity.trim() === '')) {
        throw new RegistryError(
          'no-identity',
          `tool "${name}" mutates durable state and requires an attributed operator identity`,
          {
            kind: 'auth',
            error: `tool "${name}" mutates durable state and requires an attributed operator identity`,
          },
        )
      }
      const tickets = partial.tickets ?? options.tickets
      const sandbox = partial.sandbox ?? options.sandbox
      const canonicalSkills = partial.canonicalSkills ?? options.canonicalSkills
      const ctx: ToolContext = {
        store: partial.store ?? options.store,
        ...(tickets !== undefined ? { tickets } : {}),
        ...(sandbox !== undefined ? { sandbox } : {}),
        ...(partial.sandboxFor !== undefined ? { sandboxFor: partial.sandboxFor } : {}),
        ...(canonicalSkills !== undefined ? { canonicalSkills } : {}),
        clock: partial.clock ?? options.clock ?? systemClock,
        ...(identity !== undefined ? { identity } : {}),
        ...(partial.via !== undefined ? { via: partial.via } : {}),
      }
      try {
        return await entry.handler(parsed.data as never, ctx)
      } catch (error) {
        throw mapDomainError(error)
      }
    },
  }
}
