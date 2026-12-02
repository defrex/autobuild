/**
 * The ontology (SPEC §4): one name, used everywhere; every noun lives in
 * exactly one layer. Schemas are the source of truth — the `ab` CLI and the
 * store validate deposits against them (D6), and the TypeScript types are
 * inferred.
 *
 * Reserved-word discipline: **build** names the whole pipeline execution and
 * nothing else; the coding phase is **implement**.
 */
import { z } from 'zod'

// ── Phases (SPEC §5) ─────────────────────────────────────────────────────────

export const CORE_PHASES = [
  'plan',
  'plan-review',
  'implement',
  'code-review',
  'finalize',
  'reconcile',
  'propose',
] as const
export type CorePhase = (typeof CORE_PHASES)[number]

/** Verify steps are config-defined — an open set (SPEC §15.2.1). */
export type VerifyPhase = `verify:${string}`
export type Phase = CorePhase | VerifyPhase

export function isCorePhase(value: string): value is CorePhase {
  return (CORE_PHASES as readonly string[]).includes(value)
}

export function isVerifyPhase(value: string): value is VerifyPhase {
  return value.startsWith('verify:') && value.length > 'verify:'.length
}

export function isPhase(value: string): value is Phase {
  return isCorePhase(value) || isVerifyPhase(value)
}

/** `verify:acceptance` → `acceptance` */
export function verifyStep(phase: VerifyPhase): string {
  return phase.slice('verify:'.length)
}

export function verifyPhase(step: string): VerifyPhase {
  return `verify:${step}`
}

export const phaseSchema = z.custom<Phase>((value) => typeof value === 'string' && isPhase(value), {
  message: 'not a phase: expected a core phase or "verify:<step>"',
})

// ── Findings (SPEC §15.4) ────────────────────────────────────────────────────

export const severitySchema = z.enum(['blocking', 'important', 'minor'])
export type Severity = z.infer<typeof severitySchema>

export const findingSchema = z.strictObject({
  /** Kernel-assigned at deposit, stable for the build (e.g. `f_3a91`). */
  id: z.string().min(1),
  severity: severitySchema,
  file: z.string().optional(),
  lines: z.array(z.number().int()).optional(),
  summary: z.string().min(1),
  detail: z.string().optional(),
  /** Reviewer-marked: ids of earlier findings this one continues (stall input). */
  persists: z.array(z.string()).default([]),
})
export type Finding = z.infer<typeof findingSchema>

/** What an agent submits — ids are stamped at deposit, never self-assigned. */
export const findingDraftSchema = findingSchema.omit({ id: true })
export type FindingDraft = z.infer<typeof findingDraftSchema>

// ── Verdicts (SPEC §4, §10) ──────────────────────────────────────────────────

/** Review-phase vocabulary (`plan-review`, `code-review`). */
export const reviewVerdictKindSchema = z.enum(['approve', 'revise', 'escalate'])
export type ReviewVerdictKind = z.infer<typeof reviewVerdictKindSchema>

/** Durable outcome of any `verify.completed` fact. */
export const verifyOutcomeSchema = z.enum(['pass', 'fail', 'skipped'])
export type VerifyOutcome = z.infer<typeof verifyOutcomeSchema>

/** Agent-verify CLI vocabulary (`verify:*` steps of kind "agent"). */
export const verifyVerdictKindSchema = z.enum(['pass', 'fail', 'skip'])
export type VerifyVerdictKind = z.infer<typeof verifyVerdictKindSchema>

/** Structured outcome of a review, as consumed by `converge` (SPEC §10). */
export type Verdict =
  | { verdict: 'approve' }
  | { verdict: 'revise'; findings: Finding[] }
  | { verdict: 'escalate'; reason: string }

// ── Observations (SPEC §4, §12) ──────────────────────────────────────────────

export const observationKindSchema = z.enum(['followup', 'refactor', 'latent-bug'])
export type ObservationKind = z.infer<typeof observationKindSchema>

// ── Escalations (SPEC §11, §15.3) ────────────────────────────────────────────

export const escalationSourceSchema = z.enum(['agent', 'stall', 'policy'])
export type EscalationSource = z.infer<typeof escalationSourceSchema>

/** Closed identity for every policy-authored escalation condition. `round`
 * scopes an occurrence; it does not identify which policy guard raised it. */
export const policyEscalationCauseSchema = z.enum([
  'review-round-limit',
  'verify-failure-limit',
  'reconcile-no-progress',
  'dispatch-failure-limit',
  'execution-no-progress',
  'setup-failure-limit',
  'infrastructure-failure-limit',
  'publication-retry-limit',
  'phase-attempt-limit',
  'non-retryable-phase-failure',
  'wait-unresolvable',
  'measurement-failed',
  'target-rewritten',
  'dirty-worktree',
])
export type PolicyEscalationCause = z.infer<typeof policyEscalationCauseSchema>

/** Setup and an optimization measurement may block a build through the
 * escalation protocol without becoming pipeline phases. Keeping these targets
 * separate preserves the fixed phase grammar while allowing the ordinary
 * answer/retry machinery to re-arm them. */
export type EscalationTarget = Phase | 'setup' | 'measurement'
export const escalationTargetSchema = z.custom<EscalationTarget>(
  (value) =>
    value === 'setup' || value === 'measurement' || (typeof value === 'string' && isPhase(value)),
  {
    message:
      'not an escalation target: expected "setup", "measurement", a core phase, or "verify:<step>"',
  },
)

export const escalationResolutionSchema = z.enum([
  'guidance',
  'dismiss-finding',
  'revise-spec',
  'abort',
  /** Bare re-attempt with no phase guidance: human UI, or policy-only startup. */
  'retry',
  /** Accept a rewritten target for a leaf's `policy/target-rewritten`
   * escalation: waive the rejected base and restack the build's own commits
   * onto the current target. Re-arms no budget and is never guidance. */
  'accept-target',
])
export type EscalationResolution = z.infer<typeof escalationResolutionSchema>

// ── Tickets ──────────────────────────────────────────────────────────────────

export const ticketRefSchema = z.strictObject({
  source: z.string().min(1),
  id: z.string().min(1),
  url: z.string().optional(),
  title: z.string().optional(),
})
export type TicketRef = z.infer<typeof ticketRefSchema>

// ── Artifacts ────────────────────────────────────────────────────────────────

/**
 * Revisions are 0-based per kind: the first deposit of a kind is rev 0
 * (normative in SPEC §6.3 — the spec is "kind `spec`, revision 0"), and every
 * later deposit of the same kind is max+1.
 */
export const artifactRefSchema = z.strictObject({
  kind: z.string().min(1),
  rev: z.number().int().nonnegative(),
})
export type ArtifactRef = z.infer<typeof artifactRefSchema>

/** Closed set of core kinds; verify reports are per-step (open set). */
export const CORE_ARTIFACT_KINDS = [
  'spec',
  'plan',
  'plan-review',
  'implement-notes',
  'code-review',
  'pr-description',
  'reconcile-notes',
  'attempts',
  'transcript',
] as const
export type CoreArtifactKind = (typeof CORE_ARTIFACT_KINDS)[number]

// ── Proposals (SPEC §13.1.1) ────────────────────────────────────────────────

const singleLine = (max: number) =>
  z
    .string()
    .min(1)
    .max(max)
    .refine((value) => !/[\r\n]/.test(value), 'must be a single line')

/** One attempt an optimization node's proposer deposits: one strategy, filed
 * by the dispatcher as a ready ticket targeting the node. The id is the
 * proposer's stable name for the strategy and never reused within the node. */
export const proposalSchema = z.strictObject({
  id: z
    .string()
    .regex(/^[a-z0-9][a-z0-9-]{0,63}$/, 'kebab-case: lowercase letters, digits and hyphens'),
  title: singleLine(200),
  strategy: singleLine(300),
  body: z.string().min(1),
})
export type Proposal = z.infer<typeof proposalSchema>

/** The `attempts` artifact `ab propose` deposits. An empty list carries the
 * proposer's reason. */
export const proposalsDocumentSchema = z
  .strictObject({
    proposals: z.array(proposalSchema),
    reason: z.string().min(1).max(4000).optional(),
  })
  .refine(
    (document) => document.proposals.length > 0 || document.reason !== undefined,
    'an empty proposal requires a reason',
  )
export type ProposalsDocument = z.infer<typeof proposalsDocumentSchema>

/** `acceptance` → `verify-report:acceptance` */
export function verifyReportKind(step: string): string {
  return `verify-report:${step}`
}

// ── Pull-request attachments ─────────────────────────────────────────────────

/** Deliberately narrower than GitHub's full repository-name policy: one
 * non-blank, whitespace-free `owner/repo` pair is enough for deterministic
 * routing without pretending to validate a remote identifier locally. */
export const githubRepositorySchema = z
  .string()
  .regex(
    /^[^/\s]+\/[^/\s]+$/,
    'expected exactly one non-blank GitHub repository pair in "owner/repo" form',
  )
export type GitHubRepository = z.infer<typeof githubRepositorySchema>

/** Optional, frozen destination for review-window image copies. */
export const prImageHostSchema = z.strictObject({
  provider: z.literal('github-release'),
  repository: githubRepositorySchema,
  releaseId: z.number().int().positive(),
})
export type PrImageHostTarget = z.infer<typeof prImageHostSchema>

/** A basename safe to render and pass back to `ab artifact download`. */
export const prAttachmentFilenameSchema = z
  .string()
  .min(1)
  .max(255)
  .refine((value) => value.trim().length > 0, 'attachment filename must be non-blank')
  .refine((value) => value !== '.' && value !== '..', 'attachment filename must name a file')
  .refine(
    (value) => !/[\\/\u0000-\u001f\u007f]/.test(value),
    'attachment filename must be a basename without path separators or control characters',
  )

/** Normalized MIME media type: lowercase type/subtype with no parameters. */
export const mediaTypeSchema = z
  .string()
  .regex(
    /^[a-z0-9!#$&^_.+-]+\/[a-z0-9!#$&^_.+-]+$/,
    'expected a normalized lowercase media type without parameters',
  )

/** One exact BuildStore artifact explicitly designated for PR projection. */
export const prAttachmentSchema = z.strictObject({
  artifact: artifactRefSchema,
  filename: prAttachmentFilenameSchema,
  mediaType: mediaTypeSchema,
})
export type PrAttachment = z.infer<typeof prAttachmentSchema>

/** Durable deletion handle returned after one image attachment is hosted. */
export const hostedPrAttachmentAssetSchema = z.strictObject({
  provider: z.literal('github-release'),
  repository: githubRepositorySchema,
  releaseId: z.number().int().positive(),
  assetId: z.number().int().positive(),
  url: z
    .string()
    .url()
    .refine((url) => url.startsWith('https://'), 'hosted PR attachment URL must use HTTPS'),
})
export type HostedPrAttachmentAsset = z.infer<typeof hostedPrAttachmentAssetSchema>

// ── Builds ───────────────────────────────────────────────────────────────────

export const buildOutcomeSchema = z.enum(['merged', 'closed-unmerged', 'abandoned', 'discarded'])
export type BuildOutcome = z.infer<typeof buildOutcomeSchema>

/** Derived status — a reduction of events, never stored (SPEC §15.5). */
export const BUILD_STATUSES = [
  'queued',
  'running',
  'collecting',
  'paused',
  'blocked',
  'done',
  'aborted',
] as const
export type BuildStatus = (typeof BUILD_STATUSES)[number]

export const commitRangeSchema = z.strictObject({
  base: z.string().min(1),
  head: z.string().min(1),
})
export type CommitRange = z.infer<typeof commitRangeSchema>

/** How a workspace's branch tip was selected at provision time. */
export const workspaceBaseSchema = z.discriminatedUnion('source', [
  z.strictObject({
    source: z.literal('remote'),
    sha: z.string().min(1),
  }),
  z.strictObject({
    source: z.literal('local'),
    sha: z.string().min(1),
    remoteError: z.string().min(1),
  }),
  z.strictObject({
    source: z.literal('existing'),
    sha: z.string().min(1),
  }),
])
export type WorkspaceBase = z.infer<typeof workspaceBaseSchema>

// ── Feedback (phase-occurrence input — SPEC §10, §15.3 started events) ─────

export const feedbackSchema = z.union([
  /** Findings from a revise verdict, by id (payloads carry refs, not blobs). */
  z.strictObject({ findings: z.array(z.string()) }),
  /** A verify failure report routed back into the code loop (SPEC §5). */
  z.strictObject({
    verify: z.strictObject({ step: z.string(), report: artifactRefSchema }),
  }),
  /** A human escalation answer fed to a producer or agent verifier as
   * authoritative feedback (§15.6-B). */
  z.strictObject({
    guidance: z.strictObject({ escalation: z.string(), answer: z.string() }),
  }),
])
export type Feedback = z.infer<typeof feedbackSchema>
