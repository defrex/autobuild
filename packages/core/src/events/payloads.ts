import { selectedAccountSchema } from '../config/accounts'
import { runtimeIdentitySchema } from './runtime'
import { viaSchema } from './envelope'
import { nativeSessionHandleSchema } from './native-session'
/**
 * The event vocabulary (SPEC §15.3), frozen as schemas — this closes open
 * thread §18.1. It is simultaneously the store schema, the kernel's I/O, the
 * UI API, and the resume format, so payloads are strict objects: unknown keys
 * are deposit errors, and schema errors are agent feedback (D6), not build
 * failures.
 *
 * Conventions (SPEC §15.2): closed vocabularies live in type names
 * (`plan.completed`); open ones live in payloads (`verify.completed {step}`).
 * Events carry facts and refs `{kind, rev}` — never derived state, never
 * blobs, never code (D3: code travels through the Forge; events carry SHAs).
 */
import { z } from 'zod'
import { landingRuleSchema } from '../config/landing'
import { pathSelectorSchema } from '../config/path-selectors'
import {
  objectiveEpsilonSchema,
  objectiveMetricSchema,
  objectiveSchema,
  revisableChangesSchema,
} from '../objective'
import { refineUniqueIssues } from '../ports/tickets/issue-links'
import {
  HEAD_PATHS_ARTIFACT,
  HEAD_PATHS_PREVIEW,
  HEAD_PATHS_SOURCES,
  LANDING_MATCHED_PATHS_PREVIEW,
} from './head-paths-limits'
import {
  artifactRefSchema,
  buildOutcomeSchema,
  commitRangeSchema,
  prAttachmentFilenameSchema,
  prImageHostSchema,
  escalationResolutionSchema,
  escalationSourceSchema,
  escalationTargetSchema,
  feedbackSchema,
  findingSchema,
  hostedPrAttachmentAssetSchema,
  mediaTypeSchema,
  observationKindSchema,
  phaseSchema,
  policyEscalationCauseSchema,
  reviewVerdictKindSchema,
  ticketRefSchema,
  workspaceBaseSchema,
  type ArtifactRef,
  type VerifyOutcome,
} from '../ontology'

/** Most tickets one wait may name. */
export const WAIT_TICKET_LIMIT = 20
/** Ticket ids an agent declares a wait on: 1..20 trimmed, nonblank, unique. */
export const waitTicketIdsSchema = z
  .array(z.string().trim().min(1))
  .min(1)
  .max(WAIT_TICKET_LIMIT)
  .superRefine((ids, ctx) => {
    const seen = new Set<string>()
    for (const [index, id] of ids.entries()) {
      if (seen.has(id))
        ctx.addIssue({ code: 'custom', path: [index], message: `duplicate ticket id "${id}"` })
      seen.add(id)
    }
  })
export const waitRefusalCauseSchema = z.enum([
  'unknown-ticket',
  'own-ticket',
  'completed',
  'no-source-ticket',
  'publication-lost',
])
export type WaitRefusalCause = z.infer<typeof waitRefusalCauseSchema>
export const waitEndCauseSchema = z.enum(['operator', 'automatic'])
export type WaitEndCause = z.infer<typeof waitEndCauseSchema>
/** How a reduced ticket wait ended: a `wait.ended` cause, or `unresolvable`
 * when the dispatcher raised `policy/wait-unresolvable` because a waited
 * ticket was rejected or deleted. Reduced-only: no event payload carries it. */
export type ReducedWaitEndCause = WaitEndCause | 'unresolvable'

export const gitOid = z.string().regex(/^(?:[0-9a-f]{40}|[0-9a-f]{64})$/)
const targetLineageSchema = z
  .array(
    z.strictObject({
      node: z.string().min(1),
      from: gitOid,
      receipts: z
        .array(
          z.strictObject({
            id: z.string().min(1),
            previous: gitOid,
            head: gitOid,
          }),
        )
        .min(1)
        .max(64),
    }),
  )
  .max(2)

export const reconcileTransactionSchema = z.strictObject({
  id: z.string().min(1),
  attempt: z.number().int().positive(),
  restackId: z.string().min(1).optional(),
  branch: z.string().min(1),
  oldHead: gitOid,
  oldBase: gitOid,
  targetBase: gitOid,
  changeSha: gitOid,
  workspaceHead: gitOid,
  localBranchHead: gitOid,
})
export const leafRestackSchema = reconcileTransactionSchema.omit({ attempt: true }).extend({
  trigger: z.enum(['verify-entry', 'awaiting-landing', 'wait-resume']),
  cycle: z.number().int().nonnegative(),
  observation: z.number().int().positive(),
  message: z.string().min(1),
})
/** Frozen clean-restack verify policy (`[verify].afterCleanRestack` and its
 * step overrides) resolved when a root-targeting leaf's awaiting-landing
 * restack intent was built. Present only when at least one step is enabled;
 * its completion opens a fresh verify cycle that re-runs the enabled steps. */
export const cleanRestackPolicySchema = z
  .strictObject({
    steps: z
      .array(
        z.strictObject({
          step: z.string().min(1),
          enabled: z.boolean(),
          source: z.string().min(1),
        }),
      )
      .min(1),
  })
  .superRefine((policy, ctx) => {
    if (new Set(policy.steps.map((s) => s.step)).size !== policy.steps.length)
      ctx.addIssue({ code: 'custom', message: 'duplicate policy step' })
    for (const s of policy.steps)
      if (
        s.source !== 'verify.afterCleanRestack' &&
        s.source !== `verify.${s.step}.afterCleanRestack`
      )
        ctx.addIssue({ code: 'custom', message: 'invalid policy source' })
    if (!policy.steps.some((s) => s.enabled))
      ctx.addIssue({ code: 'custom', message: 'a clean-restack policy enables at least one step' })
  })
export type CleanRestackPolicy = z.infer<typeof cleanRestackPolicySchema>

/** A leaf restack intent and the facts recorded from it. Only an
 * awaiting-landing intent may carry a frozen clean-restack policy. */
const leafRestackIntentShape = leafRestackSchema.extend({
  headSha: gitOid,
  cleanRestackPolicy: cleanRestackPolicySchema.optional(),
})
function refineCleanRestackPolicy(
  value: { trigger: string; cleanRestackPolicy?: CleanRestackPolicy },
  ctx: z.core.$RefinementCtx,
): void {
  if (value.cleanRestackPolicy !== undefined && value.trigger !== 'awaiting-landing')
    ctx.addIssue({
      code: 'custom',
      path: ['cleanRestackPolicy'],
      message: 'a clean-restack policy belongs only to an awaiting-landing restack',
    })
}
const leafRestackIntentSchema = leafRestackIntentShape.superRefine(refineCleanRestackPolicy)

const archiveEntry = z.strictObject({
  ref: z.string().startsWith('refs/autobuild/archive/'),
  sha: gitOid,
})

export const landingCandidateSchema = z.strictObject({
  head: z.string().min(1),
  parent: z.string().min(1),
  cycle: z.string().min(1),
})
/** A bounded path summary: the exact count plus the sorted, unique first
 * `max` paths. The complete set lives in the `head-paths` artifact. */
function pathPreview(max: number) {
  return z
    .strictObject({
      total: z.number().int().nonnegative(),
      preview: z.array(z.string().min(1)).max(max),
    })
    .superRefine(({ total, preview }, ctx) => {
      if (preview.length !== Math.min(total, max))
        ctx.addIssue({
          code: 'custom',
          path: ['preview'],
          message: `preview must hold exactly min(total, ${max}) paths`,
        })
      for (let index = 1; index < preview.length; index++)
        if (!(preview[index - 1]! < preview[index]!)) {
          ctx.addIssue({
            code: 'custom',
            path: ['preview', index],
            message: 'preview paths must be sorted and unique',
          })
          break
        }
    })
}

const landingRuleRef = z.strictObject({
  index: z.number().int().nonnegative(),
  snapshot: landingRuleSchema,
})
const landingDecision = z.strictObject({
  candidate: landingCandidateSchema,
  from: z.enum(['leaf', 'node']),
  into: z.discriminatedUnion('kind', [
    z.strictObject({ kind: z.literal('root') }),
    z.strictObject({ kind: z.literal('node'), ticket: z.string().min(1) }),
  ]),
  labels: z.array(z.string()),
  mode: z.enum(['auto', 'consent']),
  rule: z.union([landingRuleRef, z.strictObject({ default: z.literal(true) })]),
  /** Path-predicate rules only: the changed paths the rule's selectors
   * matched, sorted, the first `LANDING_MATCHED_PATHS_PREVIEW` plus a total. */
  paths: pathPreview(LANDING_MATCHED_PATHS_PREVIEW).optional(),
})
/** A landing decision the dispatcher could not make yet: evaluation reached a
 * path-predicate rule and the candidate head's changed paths are not
 * recorded. `policy` is the evaluated `[[merge]]` rules' identity, so an
 * edited policy re-evaluates once. Never treated as an empty change. */
const landingDeferred = z.strictObject({
  candidate: landingCandidateSchema,
  reason: z.enum(['paths-unrecorded']),
  rule: landingRuleRef,
  policy: z.string().min(1),
})
/** Consent given under a path-predicate rule, revoked because a reconcile's
 * own edits touched files those predicates match. `paths` holds the matched
 * resolution paths: sorted, the first `LANDING_MATCHED_PATHS_PREVIEW` plus a
 * total. */
const landingConsentRevoked = z.strictObject({
  commandSeq: z.number().int().positive(),
  source: z.enum(['reconcile', 'node-rewrite']),
  rule: landingRuleRef,
  previousHead: z.string().min(1),
  head: z.string().min(1),
  consentedHead: z.string().min(1).optional(),
  paths: pathPreview(LANDING_MATCHED_PATHS_PREVIEW),
})
const nodeParent = z.strictObject({
  target: z.strictObject({ ticket: ticketRefSchema, build: z.string().min(1) }).nullable(),
  branch: z.string().min(1),
})
const parentChange = z.strictObject({
  id: z.string().min(1),
  old: nodeParent,
  next: nodeParent,
  revision: z.string(),
})

const headPathsPreview = pathPreview(HEAD_PATHS_PREVIEW)
const headPathsRecorded = z
  .strictObject({
    source: z.enum(HEAD_PATHS_SOURCES),
    // Plain commit names, like the node and integration heads they describe.
    head: z.string().min(1),
    destination: z.string().min(1),
    mergeBase: z.string().min(1),
    total: z.number().int().nonnegative(),
    preview: z.array(z.string().min(1)).max(HEAD_PATHS_PREVIEW),
    /** Reconcile-produced heads only: the paths the resolution itself edited. */
    resolution: headPathsPreview.optional(),
    artifact: z.strictObject({
      kind: z.literal(HEAD_PATHS_ARTIFACT),
      rev: z.number().int().nonnegative(),
    }),
  })
  .superRefine((payload, ctx) => {
    const summary = headPathsPreview.safeParse({
      total: payload.total,
      preview: payload.preview,
    })
    for (const issue of summary.error?.issues ?? [])
      ctx.addIssue({
        code: 'custom',
        path: issue.path,
        message: issue.message,
      })
  })

const empty = z.strictObject({})
const reasonOnly = z.strictObject({ reason: z.string().optional() })
/** Bound on an operator's free-text control reason (abort, hold), after trimming. */
export const CONTROL_REASON_LIMIT = 2000
/** Bound on an operator's reopen feedback, in trimmed characters. */
export const REOPEN_FEEDBACK_LIMIT = 20_000
/** Where an abort hands the build's ticket back. Triage is the default. */
export const abortDestinationSchema = z.enum(['triage', 'ready'])
export type AbortDestination = z.infer<typeof abortDestinationSchema>
/** Why a dispatcher returned a claimed or ready ticket other than as completion. */
export const handbackCauseSchema = z.enum([
  'abort',
  'spec-bounce',
  'preparation-failed',
  'pr-closed',
  'discard',
])
export type HandbackCause = z.infer<typeof handbackCauseSchema>
/** What a hand-back report carries beyond its identity: the lifecycle role the
 * ticket landed in, the role asked for when it differs, the operator's reason
 * and the spec-standard parts that forced a fallback. */
export const handbackReport = {
  role: abortDestinationSchema,
  requested: abortDestinationSchema.optional(),
  reason: z.string().min(1).max(2000).optional(),
  missing: z.array(z.string().min(1)).min(1).optional(),
}
/** Fan-out provenance shared by the auto-merge command facts: the repository
 * seq of the `dispatcher.auto-merge-default-set` fact that caused the command,
 * when one did. Per-build commands omit it. `{}` stays valid, so existing
 * producers and logs replay unchanged. */
const autoMergeCommand = z.strictObject({
  integrationConsent: z.literal(true).optional(),
  defaultSeq: z.number().int().positive().optional(),
})
/** A fan-out reconciliation marker: the repository seq of the newest
 * `dispatcher.auto-merge-default-set` fact a build has observed when that fact
 * already matched the build's requested state. It advances the build's
 * provenance without appending a duplicate request/cancel command, so a later
 * per-build toggle stands until a strictly newer default fact arrives
 * (f_28b3fba1). Dispatcher-authored: it records a reconciliation, not a
 * human command. */
const autoMergeDefaultObserved = z.strictObject({
  defaultSeq: z.number().int().positive(),
})
const round = z.number().int().positive()
/** A forge issue number, shared by every issue-link fact. */
const issueNumber = z.number().int().positive().max(Number.MAX_SAFE_INTEGER)
/** One `[[generated]]` command and the conflicted files it owns. */
const regenerationCommand = z.strictObject({
  command: z.string().min(1),
  files: z.array(z.string().min(1)).min(1),
})

/** A replay's deterministic regeneration: which conflicted files, which
 * declared commands, and whether the kernel resolved it (`head` is the
 * retained replay commit), failed (falls back to reconcile with `reason`),
 * or skipped it because some conflicted path is undeclared. */
const regenerationShape = {
  files: z.array(z.string().min(1)).min(1),
  commands: z.array(regenerationCommand),
  outcome: z.enum(['resolved', 'failed', 'skipped']),
  head: gitOid.optional(),
  reason: z.string().min(1).max(4000).optional(),
}

function refineRegeneration(
  value: { outcome: 'resolved' | 'failed' | 'skipped'; head?: string; reason?: string },
  ctx: z.RefinementCtx,
): void {
  if ((value.outcome === 'resolved') !== (value.head !== undefined))
    ctx.addIssue({
      code: 'custom',
      path: ['head'],
      message: 'head is recorded exactly when regeneration resolved',
    })
  if ((value.outcome === 'resolved') === (value.reason !== undefined))
    ctx.addIssue({
      code: 'custom',
      path: ['reason'],
      message: 'reason is recorded exactly when regeneration did not resolve',
    })
}

const attempt = z.number().int().positive()
const executionOutcome = z.enum(['completed', 'stopped', 'lost', 'relaunch'])
const dispatchStage = z.enum(['create', 'workspace', 'spec', 'comment', 'branch', 'launch'])
const infrastructureOperation = z.enum([
  'provision',
  'start',
  'wait',
  'stop',
  'delete',
  'reconcile',
])
const infrastructureCause = z.enum([
  'missing',
  'session-expired',
  'timeout',
  'provider-limit',
  'provider-error',
  'unknown-outcome',
])

export const agentFailureCauseSchema = z.enum([
  'availability',
  'exhaustion',
  'credentials',
  'configuration',
])

/** One configured execution target that failed within a single phase attempt. */
export const providerAttemptSchema = z.strictObject({
  account: selectedAccountSchema.optional(),
  index: z.number().int().nonnegative(),
  session: z.string().min(1),
  runner: z.string().min(1),
  model: z.string().optional(),
  error: z.string().min(1),
  cause: agentFailureCauseSchema.optional(),
})

export const providerAttemptsSchema = z
  .array(providerAttemptSchema)
  .min(1)
  .superRefine((attempts, ctx) => {
    attempts.forEach((attempt, index) => {
      if (attempt.index !== index) {
        ctx.addIssue({
          code: 'custom',
          path: [index, 'index'],
          message: `provider attempt index must be ${index} at this ordered position`,
        })
      }
    })
  })

export const providerSubstitutionSchema = z
  .strictObject({
    failed: providerAttemptSchema,
    selectedIndex: z.number().int().positive(),
  })
  .superRefine((value, ctx) => {
    if (value.selectedIndex !== value.failed.index + 1) {
      ctx.addIssue({
        code: 'custom',
        path: ['selectedIndex'],
        message: 'selectedIndex must name the configured entry immediately after failed.index',
      })
    }
  })

const verifyStepSelectionSchema = z
  .array(
    z
      .string()
      .min(1, 'verify step names must be nonempty')
      .refine((step) => step.trim().length > 0, 'verify step names must not be blank'),
  )
  .superRefine((steps, ctx) => {
    const seen = new Set<string>()
    steps.forEach((step, index) => {
      if (seen.has(step)) {
        ctx.addIssue({
          code: 'custom',
          path: [index],
          message: `duplicate verify step ${JSON.stringify(step)}`,
        })
      }
      seen.add(step)
    })
  })

const verifyCompletionBase = {
  baseSha: gitOid.optional(),
  headSha: gitOid.optional(),
  restackId: z.string().min(1).optional(),
  step: z.string().min(1),
  attempt,
}

/**
 * `verify.completed` is a durable protocol. The boolean branch remains
 * readable for historical logs; every current writer uses the canonical,
 * three-outcome branch. Keeping the branches strict prevents a producer from
 * smuggling a skip through `pass: true` or recording contradictory facts.
 */
const verifyCompletedPayloadSchema = z.union([
  z.strictObject({
    ...verifyCompletionBase,
    pass: z.boolean(),
    report: artifactRefSchema.optional(),
  }),
  z.discriminatedUnion('outcome', [
    z.strictObject({
      ...verifyCompletionBase,
      outcome: z.literal('pass'),
      report: artifactRefSchema.optional(),
    }),
    z.strictObject({
      ...verifyCompletionBase,
      outcome: z.literal('fail'),
      report: artifactRefSchema.optional(),
    }),
    z.strictObject({
      ...verifyCompletionBase,
      outcome: z.literal('skipped'),
      skipCause: z.enum(['post-reconcile-policy', 'clean-restack-policy']).optional(),
      reason: z.string().trim().min(1, 'a skipped verification requires a non-blank reason'),
    }),
  ]),
])

/** A pushed head is a success checkpoint, never a claim attached to failure. */
const finalizeStepCompletedPayloadSchema = z.discriminatedUnion('ok', [
  z.strictObject({
    step: z.string().min(1),
    ok: z.literal(true),
    note: z.string().optional(),
    headSha: z.string().trim().min(1, 'a finalize publication head must be non-blank').optional(),
  }),
  z.strictObject({
    step: z.string().min(1),
    ok: z.literal(false),
    note: z.string().optional(),
  }),
])

/** One ticket asset revision a build froze (SPEC §6.3): the identity and
 * shape of what `listTicketAssets` returned at the pinning moment. */
export const pinnedAssetSchema = z.strictObject({
  snapshot: z
    .strictObject({
      kind: z.string().regex(/^ticket-snapshot-[a-f0-9-]+$/),
      revision: z.number().int().nonnegative(),
    })
    .optional(),
  kind: z.string().min(1),
  name: z.string().min(1),
  revision: z.number().int().nonnegative(),
  layout: z.enum(['file', 'tree']),
  size: z.number().int().nonnegative(),
  fileCount: z.number().int().nonnegative(),
  dirCount: z.number().int().nonnegative(),
})

export type PinnedAsset = z.infer<typeof pinnedAssetSchema>

/** Shared by `plan-review.verdict` and `code-review.verdict` (symmetric by design). */
const reviewVerdictPayload = z.strictObject({
  round,
  verdict: reviewVerdictKindSchema,
  findings: z.array(findingSchema),
  artifact: artifactRefSchema,
  /** Present when `verdict` is `escalate`. */
  reason: z.string().optional(),
})

const objectiveRevision = z.number().int().min(1)
const sha = z.string().min(1)
/** A positive delta is an improvement in the objective's direction:
 * minimize `baseline − candidate`, maximize `candidate − baseline`, panel
 * `winRate − 0.5` (SPEC §15.5). */
const delta = z.number()
export const attemptOutcomeSchema = z.enum([
  'accepted',
  'no-improvement',
  'declined',
  'stopped',
  'aborted',
  'merged-unmeasured',
])
export type AttemptOutcome = z.infer<typeof attemptOutcomeSchema>
/** How an operator settles an attempt that merged without a landing
 * measurement of its merged head (SPEC §15.7). `release-unmeasured` releases
 * its slot and records the measurement as absent; it never advances a value. */
export const unmeasuredSettlementPolicySchema = z.enum(['release-unmeasured'])
export type UnmeasuredSettlementPolicy = z.infer<typeof unmeasuredSettlementPolicySchema>
/** Why a merged attempt's head has no valid landing measurement: none was
 * recorded, the recorded one measured another candidate, the latest request
 * belonged to another node, or the merged head itself was never recorded. */
export const unmeasuredMergeReasonSchema = z.enum([
  'absent',
  'stale-head',
  'unrelated',
  'unresolvable',
])
export type UnmeasuredMergeReason = z.infer<typeof unmeasuredMergeReasonSchema>
export const optimizationStopCauseSchema = z.enum([
  'threshold',
  'plateau',
  'budget',
  'exhausted',
  'operator',
])
export type OptimizationStopCause = z.infer<typeof optimizationStopCauseSchema>
export const optimizationStopModeSchema = z.enum(['abort', 'drain'])

/** The optimization-node facts (RFC 0005 §11.1, SPEC §15.3).
 * `attempt.measurement-requested`, `attempt.sampled` and `attempt.measured`
 * live on the attempt's log; every other fact, including `attempt.settled`,
 * lives on the node's log. */
const optimizationPayloadSchemas = {
  'optimization.objective-accepted': z.strictObject({
    objective: objectiveSchema,
    revision: objectiveRevision,
    /** The commit whose harness paths measurements are pinned to. */
    harnessPin: sha,
    /** The spec revision the objective was parsed from. */
    specRev: z.number().int().nonnegative(),
  }),
  'optimization.objective-revised': z.strictObject({
    changes: revisableChangesSchema,
    revision: z.number().int().min(2),
  }),
  'optimization.baseline-measured': z.strictObject({
    revision: objectiveRevision,
    head: sha,
    harnessPin: sha,
    samples: z.number().int().min(1),
    /** A panel records the self-comparison win rate here. */
    median: z.number(),
    /** A panel records the win rate's distance from 0.5 here. */
    spread: z.number().nonnegative(),
    /** The raw per-sample values, deposited with this fact. */
    report: artifactRefSchema.optional(),
  }),
  /** Advisory: the starting measurement's noise spread exceeds the ε in
   * effect. The node stays open. */
  'optimization.noise-exceeded': z.strictObject({
    revision: objectiveRevision,
    head: sha,
    harnessPin: sha,
    median: z.number(),
    spread: z.number().nonnegative(),
    epsilon: objectiveEpsilonSchema,
    /** ε in metric units: absolute, or relative × |median|. Zero for a
     * relative ε over a zero median. */
    effectiveEpsilon: z.number().nonnegative(),
  }),
  'optimization.proposal-requested': z.strictObject({
    id: z.string().min(1),
    head: sha,
    room: z.number().int().nonnegative(),
    budgetUsed: z.strictObject({
      attempts: z.number().int().nonnegative(),
      hours: z.number().nonnegative(),
    }),
  }),
  /** The dispatcher found the node's proposer blocked by a non-optimization
   * condition. Records the fact only; the digest selects the node again once
   * a fact that can clear the blocker lands. */
  'optimization.proposal-deferred': z.strictObject({
    reason: z.enum([
      'paused',
      'blocked',
      'command',
      'restack',
      'integration',
      'landing',
      'compatibility',
    ]),
  }),
  /** An undeposited request became ineligible before any runner was
   * admitted for it. Clears the request; never counts as an empty proposal. */
  'optimization.proposal-withdrawn': z.strictObject({
    request: z.string().min(1),
    reason: z.enum(['stopped', 'budget', 'concurrency']),
  }),
  'optimization.attempts-proposed': z
    .strictObject({
      request: z.string().min(1),
      proposals: z.array(
        z.strictObject({
          id: z.string().min(1),
          ticket: ticketRefSchema,
          title: z.string().min(1),
          strategy: z.string().min(1),
        }),
      ),
      reason: z.string().min(1).optional(),
    })
    .refine(
      (proposed) => proposed.proposals.length > 0 || proposed.reason !== undefined,
      'an empty proposal requires a reason',
    ),
  'attempt.measurement-requested': z
    .strictObject({
      id: z.string().min(1),
      node: z.string().min(1),
      candidate: sha,
      baseline: sha,
      harnessPin: sha,
      revision: objectiveRevision,
      /** The metric the node's ruler measures with, a command or a judge
       * panel, so the attempt's runner can sample without reading the node. */
      metric: objectiveMetricSchema.optional(),
      /** The objective purpose a panel's judges read; present with a panel
       * metric. */
      purpose: z.string().min(1).optional(),
    })
    .refine(
      (request) => request.metric?.kind !== 'panel' || request.purpose !== undefined,
      'a panel metric requires its purpose',
    ),
  /** The attempt runner's samples for one request: a command's paired
   * medians, or a judge panel's win rate with `samples` as the judge count.
   * The decision is not a sampled fact: the dispatcher records it as
   * `attempt.measured` against the node's ε and spread after sampling. */
  'attempt.sampled': z
    .strictObject({
      request: z.string().min(1),
      candidate: sha,
      baseline: sha,
      harnessPin: sha,
      revision: objectiveRevision,
      samples: z.number().int().min(1),
      medians: z.strictObject({ candidate: z.number(), baseline: z.number() }).optional(),
      winRate: z.number().min(0).max(1).optional(),
      /** The raw per-sample values or the panel's judgments, deposited with
       * this fact. */
      report: artifactRefSchema,
    })
    .refine(
      (sampled) => (sampled.medians === undefined) !== (sampled.winRate === undefined),
      'exactly one of medians or winRate',
    ),
  'attempt.measured': z
    .strictObject({
      request: z.string().min(1),
      candidate: sha,
      baseline: sha,
      harnessPin: sha,
      revision: objectiveRevision,
      samples: z.number().int().min(1),
      medians: z.strictObject({ candidate: z.number(), baseline: z.number() }).optional(),
      winRate: z.number().min(0).max(1).optional(),
      delta,
      decision: z.enum(['improved', 'no-improvement', 'non-regressing', 'regressed']),
      /** The node's starting noise spread under the request's ruler, reported
       * beside the delta. */
      spread: z.number().nonnegative().optional(),
      /** The raw per-sample values, deposited with this fact. */
      report: artifactRefSchema.optional(),
    })
    .refine(
      (measured) => (measured.medians === undefined) !== (measured.winRate === undefined),
      'exactly one of medians or winRate',
    ),
  'optimization.progress-measured': z.strictObject({
    revision: objectiveRevision,
    head: sha,
    start: sha,
    winRate: z.number().min(0).max(1),
    judges: z.number().int().min(1),
  }),
  'attempt.settled': z
    .strictObject({
      attempt: z.strictObject({
        proposal: z.string().min(1),
        ticket: ticketRefSchema,
        build: z.string().min(1).optional(),
        /** A declined or no-improvement attempt's published build branch:
         * the remote branch the node's sweep must delete (SPEC §15.7). */
        branch: z.string().min(1).optional(),
      }),
      outcome: attemptOutcomeSchema,
      measurement: z
        .strictObject({
          revision: objectiveRevision,
          baseline: z.number(),
          candidate: z.number(),
          delta,
        })
        .optional(),
      /** `merged-unmeasured` only: the operator's settlement policy. */
      policy: unmeasuredSettlementPolicySchema.optional(),
      /** `merged-unmeasured` only: the merged head, when it was recorded. */
      mergedSha: sha.optional(),
      note: z.string().max(4000).optional(),
      /** The node head an `accepted` attempt landed as; progress panels
       * measure it. */
      head: sha.optional(),
    })
    .refine(
      (settled) =>
        (settled.outcome !== 'accepted' && settled.outcome !== 'no-improvement') ||
        settled.measurement !== undefined,
      'an accepted or no-improvement settlement requires its measurement',
    )
    .refine(
      (settled) => settled.outcome === 'accepted' || settled.head === undefined,
      'only an accepted settlement records the head it landed as',
    )
    .refine(
      (settled) =>
        settled.outcome === 'merged-unmeasured'
          ? settled.policy !== undefined && settled.measurement === undefined
          : settled.policy === undefined && settled.mergedSha === undefined,
      'a merged-unmeasured settlement requires a policy and no measurement; policy and mergedSha belong to it alone',
    )
    .refine(
      (settled) =>
        settled.attempt.branch === undefined ||
        settled.outcome === 'declined' ||
        settled.outcome === 'no-improvement',
      'only a declined or no-improvement settlement carries a branch to clean up',
    ),
  /** An attempt merged without a valid landing measurement of its merged
   * head. It stays in flight, holding its slot, until an operator settles it
   * `merged-unmeasured` (SPEC §15.7). `sha` is absent only for
   * `unresolvable`, when the child recorded no merged head. */
  'attempt.merged-unmeasured': z
    .strictObject({
      proposal: z.string().min(1),
      ticket: ticketRefSchema,
      build: z.string().min(1),
      sha: sha.optional(),
      reason: unmeasuredMergeReasonSchema,
      /** `stale-head`: the candidate the recorded measurement measured. */
      measuredCandidate: sha.optional(),
    })
    .refine(
      (marked) => (marked.sha === undefined) === (marked.reason === 'unresolvable'),
      'only an unresolvable merge omits its merged head',
    ),
  'optimization.stopped': z.strictObject({
    cause: optimizationStopCauseSchema,
    mode: optimizationStopModeSchema,
  }),
  /** The dispatcher accounted attempt execution facts into the node's
   * active-hours clock (SPEC §13.1.1). `facts` are copied from attempt builds'
   * `executionIntervals` values, sorted by `at`; `accounted` is each build's
   * highest fact number the node has now seen; `watermark` bounds every later
   * fact from below. `settles` closes the clock of a stopped node for good. */
  'optimization.activity-recorded': z
    .strictObject({
      facts: z
        .array(
          z.strictObject({
            build: z.string().min(1),
            n: z.number().int().min(1),
            instance: z.string().min(1),
            kind: z.enum(['started', 'ended']),
            at: z.iso.datetime(),
          }),
        )
        .max(200),
      accounted: z.record(z.string().min(1), z.number().int().nonnegative()),
      released: z.array(z.string().min(1)).optional(),
      watermark: z.iso.datetime(),
      /** The dispatcher's first batch for this node: its clock tracks the
       * builds of attempts that settle from here on. */
      starts: z.literal(true).optional(),
      settles: z.literal(true).optional(),
    })
    // `watermark` bounds compaction: every attempt fact stamped before it is
    // in this batch or an earlier one. Facts may follow it.
    .refine(
      (batch) =>
        batch.facts.every((fact, index) => index === 0 || batch.facts[index - 1]!.at <= fact.at),
      'facts are sorted by at',
    )
    .refine(
      (batch) =>
        batch.facts.length > 0 ||
        Object.keys(batch.accounted).length > 0 ||
        (batch.released?.length ?? 0) > 0 ||
        batch.starts === true ||
        batch.settles === true,
      'an activity batch records facts, accounted counts, releases, a start or a settlement',
    ),
  /** A settled, non-accepted attempt's ticket was moved to the rejected role
   * (SPEC §13). Removes the node digest's pending rejection. */
  'attempt.ticket-rejected': z.strictObject({
    proposal: z.string().min(1),
    ticket: ticketRefSchema,
    state: z.string().min(1),
  }),
  /** A settled attempt's published build branch was deleted from the forge,
   * or was already absent. Clears the pending rejection's cleanup obligation. */
  'attempt.branch-deleted': z.strictObject({
    proposal: z.string().min(1),
    build: z.string().min(1),
    branch: z.string().min(1),
  }),
  /** Deleting a settled attempt's build branch failed or was refused by a
   * guard. The obligation stays pending and is retried; the settlement is
   * unchanged. Recorded only when the error differs from the last one. */
  'attempt.branch-cleanup-failed': z.strictObject({
    proposal: z.string().min(1),
    /** Absent only when the settlement named no attempt build. */
    build: z.string().min(1).optional(),
    branch: z.string().min(1),
    error: z.string().min(1).max(2000),
  }),
} as const

const panelOrderSchema = z.enum(['candidate-first', 'baseline-first'])
const panelPreferenceSchema = z.enum(['A', 'B', 'tie'])
const panelJudge = z.number().int().min(1)
const nonblank = z
  .string()
  .min(1)
  .refine((text) => text.trim() !== '', 'must not be blank')

/** One judge panel run on the host build's log (SPEC §13.1.1, §15.3). The
 * A/B order is recorded only in kernel facts; the judge's own fact,
 * `panel.preferred`, carries none. */
const panelPayloadSchemas = {
  'panel.started': z.strictObject({
    panel: z.string().min(1),
    candidate: sha,
    baseline: sha,
    harnessPin: sha,
    purpose: z.string().min(1),
    rubric: z.string().min(1),
    harness: z.array(pathSelectorSchema).min(1),
    judges: z.number().int().min(1).max(20),
  }),
  'panel.judge-started': z.strictObject({
    panel: z.string().min(1),
    judge: panelJudge,
    session: z.string().min(1),
    order: panelOrderSchema,
    runner: z.string().min(1),
    model: z.string().min(1).optional(),
    account: selectedAccountSchema.optional(),
    /** The session's build-scoped stream (`session:<id>`), when one opened. */
    stream: z.string().min(1).optional(),
    /** Present when an earlier target of the judge role's chain failed with
     * an alternate-eligible failure and this target replaces it. */
    substitution: providerSubstitutionSchema.optional(),
  }),
  /** The judge's typed terminal, written through its write-only credential. */
  'panel.preferred': z.strictObject({
    panel: z.string().min(1),
    judge: panelJudge,
    session: z.string().min(1),
    preference: panelPreferenceSchema,
    reason: nonblank,
  }),
  /** The durable judgment: index, order, preference and reason together. */
  'panel.judged': z.strictObject({
    panel: z.string().min(1),
    judge: panelJudge,
    session: z.string().min(1),
    order: panelOrderSchema,
    preference: panelPreferenceSchema,
    reason: nonblank,
  }),
  'panel.judge-ended': z.strictObject({
    panel: z.string().min(1),
    judge: panelJudge,
    session: z.string().min(1),
    outcome: z.enum(['completed', 'no-terminal', 'failed', 'expired', 'interrupted', 'reclaimed']),
    error: z.string().optional(),
    transcript: artifactRefSchema.optional(),
  }),
} as const

export const eventPayloadSchemas = {
  'build.compatibility-deferred': z.strictObject({
    boundary: z.number().int().positive(),
    types: z.array(z.string().min(1)).min(1),
    writerVersions: z.array(z.string().min(1)),
    legacyVersionUnavailable: z.boolean(),
    diagnostic: z.string().min(1),
  }),
  // ── Build lifecycle ────────────────────────────────────────────────────────
  'build.created': z.strictObject({
    ticket: ticketRefSchema,
    repo: z.string().min(1),
    baseBranch: z.string().min(1),
    kind: z.enum(['work', 'node']).optional(),
    target: z.strictObject({ ticket: ticketRefSchema, build: z.string().min(1) }).optional(),
    /** Claim-time auto-merge intent retained across dispatch recovery until the
     * ordinary human-authored command fact can be materialized. */
    autoMergeRequestedBy: z.string().min(1).optional(),
    /** Claim-time auto-merge intent provenance: the repository seq of the
     * `dispatcher.auto-merge-default-set` fact the claim sampled. Retained for
     * the same recovery window as `autoMergeRequestedBy`; omitted when the
     * claim sampled no default fact. */
    autoMergeDefaultSeq: z.number().int().positive().optional(),
    /** Frozen at claim time. Historical logs and disabled installs omit it. */
    pr: z
      .strictObject({
        imageHost: prImageHostSchema.optional(),
      })
      .optional(),
    /** Ticket assets frozen at claim time. Omitted when the ticket had none
     * and in historical logs. */
    assets: z.array(pinnedAssetSchema).optional(),
    /** The ticket's forge issue links frozen at claim time; later ticket
     * edits never change them. Omitted when the ticket had none and in
     * historical logs. */
    issueLinks: z
      .array(
        z.strictObject({
          issue: issueNumber,
          intent: z.enum(['closes', 'refs']),
        }),
      )
      .superRefine(refineUniqueIssues)
      .optional(),
    /** The `[profiles.<name>]` the ticket's labels selected, frozen at claim;
     * later relabelling never changes it. Omitted for builds without a
     * profile and in historical logs. */
    profile: z.string().min(1).optional(),
    /** The build's level when urgent, frozen at claim. Omitted otherwise and
     * in historical logs; `build.priority-set` changes it later. */
    priority: z.literal('urgent').optional(),
    /** The build's level when high or low (#1354); omitted otherwise and in
     * historical logs. An older reader drops it and reads normal. */
    level: z.enum(['high', 'low']).optional(),
  }),
  'node.opening': z.strictObject({
    branch: z.string().min(1),
    parent: z.string().min(1),
    sha: z.string().min(1),
  }),
  'node.restack-requested': z
    .strictObject({
      id: z.string().min(1),
      reason: z.enum(['operator', 'presence']),
      branch: z.string().min(1),
      parent: z.string().min(1),
      dependent: ticketRefSchema.optional(),
      identities: z.array(z.string()).optional(),
    })
    .refine(
      (request) =>
        request.reason !== 'presence' ||
        (request.dependent !== undefined &&
          request.identities !== undefined &&
          request.identities.length > 0),
      'presence demand requires a dependent ticket and nonempty identities',
    ),
  'node.restack-satisfied': z.strictObject({
    id: z.string().min(1),
    parent: z.string().min(1),
    outcome: z.enum(['covered', 'destination-changed']),
  }),
  'node.restack-availability-observed': z.strictObject({
    version: z.literal(1),
    fingerprint: z.string().min(1),
    branch: z.string().min(1),
    parentBranch: z.string().min(1),
    head: z.string().min(1),
    parent: z.string().min(1),
    base: z.string().min(1),
    available: z.array(z.string()),
  }),
  'node.parent-distance': z.strictObject({
    base: z.string().min(1),
    parent: z.string().min(1),
    branch: z.string().min(1),
    count: z.number().int().nonnegative().nullable(),
  }),
  'node.parent-requested': parentChange,
  'node.parent-accepted': parentChange,
  'node.parent-pr-retargeted': z.strictObject({
    id: z.string().min(1),
    base: z.string().min(1),
  }),
  'node.parent-completed': z.strictObject({ id: z.string().min(1) }),
  'node.parent-cancelled': z.strictObject({
    id: z.string().min(1),
    reason: z.string(),
  }),
  'node.parent-rejection-cleared': z.strictObject({
    revision: z.string(),
    target: z.string().nullable(),
  }),
  'node.parent-rejected': z.strictObject({
    revision: z.string(),
    target: z.string().nullable(),
    reason: z.string(),
  }),
  'node.opened': z.strictObject({ sha: z.string().min(1) }),
  ...optimizationPayloadSchemas,
  ...panelPayloadSchemas,
  'node.writer-reserved': z.strictObject({
    id: z.string().min(1),
    operation: z.enum(['restack', 'landing']),
    requests: z.array(z.string().min(1)).optional(),
    expected: z.string().min(1),
    parent: z.string().min(1),
    oldBase: z.string().min(1),
    source: z.string().min(1).optional(),
    archive: z.string().min(1),
    changes: z.array(
      z.strictObject({
        sha: z.string().min(1),
        build: z.string().min(1).optional(),
        mainline: z.literal(1).optional(),
      }),
    ),
    upstreamBuilds: z.array(z.string()),
    merges: z.array(
      z.strictObject({
        sha: z.string().min(1),
        parent: z.string().min(1),
        identities: z.array(z.string()),
        build: z.string().optional(),
        missing: z.array(z.string()),
      }),
    ),
  }),
  'node.item-prepared': z.strictObject({
    id: z.string().min(1),
    index: z.number().int().nonnegative(),
    base: z.string().min(1),
  }),
  'node.item-replayed': z.strictObject({
    id: z.string().min(1),
    index: z.number().int().nonnegative(),
    base: z.string().min(1),
    head: z.string().min(1),
    dropped: z.boolean(),
    dropReason: z.enum(['upstream-identity', 'upstream-commit']).optional(),
  }),
  'node.item-conflicted': z.strictObject({
    files: z.array(z.string()).optional(),
    id: z.string().min(1),
    index: z.number().int().nonnegative(),
    base: z.string().min(1),
  }),
  'node.item-regenerated': z
    .strictObject({
      id: z.string().min(1),
      index: z.number().int().nonnegative(),
      base: z.string().min(1),
      ...regenerationShape,
    })
    .superRefine(refineRegeneration),
  'node.publish-intended': z.strictObject({
    id: z.string().min(1),
    head: z.string().min(1),
  }),
  'node.rewritten': z.strictObject({
    id: z.string().min(1),
    previous: z.string().min(1),
    head: z.string().min(1),
  }),
  'node.writer-settled': z.strictObject({
    id: z.string().min(1),
    outcome: z.enum(['completed', 'contended', 'abandoned']),
    actual: z.string().nullable().optional(),
  }),
  'node.contribution-recorded': z.strictObject({
    landing: z.string().regex(/^(?:[0-9a-f]{40}|[0-9a-f]{64})$/),
    head: z.string().min(1),
    base: z.string().min(1),
    identities: z.array(
      z.string().regex(/^(?:build:[a-z0-9][a-z0-9-]*|foreign:[0-9a-f]{40}(?:[0-9a-f]{24})?)$/),
    ),
  }),
  /** A landed child's effective issue links, recorded once per child on its
   * target node: a leaf's links with downgrade provenance, or a nested
   * node's own union. The node's reducer folds them into its union. */
  'node.issue-links-recorded': z.strictObject({
    build: z.string().min(1),
    issueLinks: z
      .array(
        z.strictObject({
          issue: issueNumber,
          intent: z.enum(['closes', 'refs']),
          downgraded: z.literal(true).optional(),
        }),
      )
      .min(1)
      .superRefine(refineUniqueIssues),
  }),
  /** The root node's PR body was confirmed by readback to carry exactly
   * these keyword lines. */
  'node.issue-links-published': z.strictObject({
    pr: z.number().int().positive(),
    issueLinks: z
      .array(
        z.strictObject({
          issue: issueNumber,
          intent: z.enum(['closes', 'refs']),
        }),
      )
      .superRefine(refineUniqueIssues),
  }),
  'node.inventory': z.strictObject({
    head: z.string().min(1),
    base: z.string().min(1).optional(),
    builds: z.array(z.string()),
    contributions: z.array(z.string()).optional(),
    foreign: z.array(z.string()),
  }),
  'integration.abandoned': z.strictObject({
    id: z.string().min(1),
    reason: z.string().min(1),
  }),
  'integration.observed': z.strictObject({
    membershipSource: z.string().optional(),
    openChildren: z.array(z.string()),
    diagnostics: z.array(z.string()),
    contributions: z.array(z.string()),
    children: z
      .array(
        z.strictObject({
          source: z.string(),
          id: z.string(),
          title: z.string().optional(),
          builds: z.array(z.string()).optional(),
          claims: z.array(z.string()).optional(),
        }),
      )
      .optional(),
  }),
  'integration.verification-failed': z.strictObject({
    id: z.string().trim().min(1),
    head: z.string().trim().min(1),
    parent: z.string().trim().min(1),
    steps: z
      .array(z.string().trim().min(1))
      .min(1)
      .refine((steps) => new Set(steps).size === steps.length, 'failed steps must be unique'),
    guidance: z.string().trim().min(1),
  }),
  'integration.prepared': z.strictObject({
    id: z.string().min(1),
    head: z.string().min(1),
    parent: z.string().min(1),
    context: z
      .strictObject({
        kind: z.literal('node-verification-context'),
        rev: z.number().int().nonnegative(),
      })
      .optional(),
    config: z.string().min(1),
  }),
  'integration.landing-intended': z
    .strictObject({
      id: z.string().min(1),
      cycle: z.string().min(1),
      head: z.string().min(1),
      parent: z.string().min(1),
      commandSeq: z.number().int().positive().optional(),
      decisionSeq: z.number().int().positive().optional(),
      fenced: z.boolean(),
      evidence: z.array(z.string()),
    })
    .refine(
      (value) => value.commandSeq !== undefined || value.decisionSeq !== undefined,
      'merge intent requires decisionSeq or legacy commandSeq',
    ),
  'integration.landed': z.strictObject({
    operation: z.string().optional(),
    head: z.string().min(1),
    landed: z.string().min(1),
    provenance: z.enum(['kernel', 'human']),
    verified: z.boolean(),
    fenced: z.boolean(),
  }),
  'integration.audited': z.strictObject({
    operation: z.string().min(1),
    verifiedTree: z.string().min(1),
    landedTree: z.string().min(1),
    identities: z.array(z.string()),
  }),
  'node.poll-checked': z.strictObject({
    activityKey: z.string().min(1),
    unchangedSince: z.iso.datetime(),
    nodeIdleAfterSeconds: z.number().int().positive(),
    nodeIdlePollSeconds: z.number().int().positive(),
  }),
  'node.compared': z.strictObject({
    parentSha: z.string().min(1),
    headSha: z.string().min(1),
    ahead: z.number().int().nonnegative(),
  }),
  'pr.opened': z.strictObject({
    pr: z.strictObject({
      number: z.number().int().positive(),
      url: z.string().min(1),
      headSha: z.string().min(1),
    }),
  }),
  'build.completed': z.strictObject({ outcome: buildOutcomeSchema }),
  'runner.runtime-recorded': z.strictObject({
    instance: z.string().min(1),
    attachedSeq: z.number().int().positive(),
    runtime: runtimeIdentitySchema,
  }),
  'runner.attached': z.strictObject({
    instance: z.string().min(1),
    host: z.string().min(1),
    resumedFromSeq: z.number().int().nonnegative().optional(),
  }),
  /** Pre-phase setup infrastructure failed. `null` explicitly means the
   * command could not produce an exit status (for example, Exec threw). */
  'runner.setup-failed': z.strictObject({
    command: z.string().min(1),
    attempt,
    exitStatus: z.number().int().nullable(),
    output: z.string(),
  }),
  'workspace.provisioned': z.strictObject({
    provider: z.string().min(1),
    ref: z.string().min(1),
    /** Working-copy path in the provider execution environment. Optional only
     * for historical event replay. */
    path: z.string().min(1).optional(),
    /** Dispatcher-reachable path. Remote providers intentionally omit it. */
    localPath: z.string().min(1).optional(),
    /** True when the provider reported a remote publication capability at
     * provision time. Absent ⇒ local (historical journals). AUT-505 removes
     * the legacy fallback that reads absent as the provider name. */
    remote: z.boolean().optional(),
    branch: z.string().min(1),
    base: workspaceBaseSchema,
    /** Preserved branch heads not restored over the branch: already
     * contained, or superseded by a recorded rewrite in the bounded record. */
    restorationSkipped: z
      .array(
        z.strictObject({
          sha: gitOid,
          reason: z.enum(['contained', 'superseded']),
        }),
      )
      .min(1)
      .optional(),
  }),
  'workspace.cleanup-required': z.strictObject({
    provider: z.string().min(1),
    ref: z.string().min(1),
    /** Working-copy path in the provider execution environment. Optional only
     * for historical event replay. */
    path: z.string().min(1).optional(),
    /** Dispatcher-reachable path. Remote providers intentionally omit it. */
    localPath: z.string().min(1).optional(),
    /** True when the provider reported a remote publication capability at
     * provision time. Absent ⇒ local (historical journals). AUT-505 removes
     * the legacy fallback that reads absent as the provider name. */
    remote: z.boolean().optional(),
    branch: z.string().min(1),
    base: workspaceBaseSchema,
  }),
  /** A non-destructive execution fence, scoped to the exact provision and execution. */
  'workspace.fenced': z.strictObject({
    workspace: z.number().int().positive(),
    execution: z.number().int().nonnegative(),
    ref: z.string().min(1),
    outcome: z.enum(['confirmed', 'absent']),
  }),
  'workspace.commits-preserved': z.strictObject({
    workspace: z.number().int().positive(),
    execution: z.number().int().nonnegative(),
    ref: z.string().min(1),
    branch: z.string().min(1),
    phase: z.string().min(1),
    round: z.number().int().nonnegative(),
    heads: z.array(
      z.strictObject({
        sha: z.string().regex(/^[0-9a-f]{40,64}$/i),
        remoteRef: z.string().regex(/^refs\/autobuild\/archive\//),
        role: z.enum(['branch', 'producer']),
        commits: z.array(z.string().regex(/^[0-9a-f]{40,64}$/i)),
      }),
    ),
  }),
  /** `workspace.commits-preserved` for a release where the forge refused an
   * archive ref for at least one head. A head is self-describing: `remoteRef`
   * names its immutable forge archive, `storeBase` says it is kept as a
   * `history-objects-<sha>` BuildStore copy (a thin pack of the objects it
   * reaches that `storeBase` does not), which restoration completes over a
   * present `storeBase`. A separate decisive type, so a runtime that knows
   * only forge-held heads defers instead of fetching a ref never written. */
  'workspace.commits-retained': z
    .strictObject({
      workspace: z.number().int().positive(),
      execution: z.number().int().nonnegative(),
      ref: z.string().min(1),
      branch: z.string().min(1),
      phase: z.string().min(1),
      round: z.number().int().nonnegative(),
      heads: z.array(
        z.union([
          z.strictObject({
            sha: z.string().regex(/^[0-9a-f]{40,64}$/i),
            role: z.enum(['branch', 'producer']),
            commits: z.array(z.string().regex(/^[0-9a-f]{40,64}$/i)),
            remoteRef: z.string().regex(/^refs\/autobuild\/archive\//),
          }),
          z.strictObject({
            sha: z.string().regex(/^[0-9a-f]{40,64}$/i),
            role: z.enum(['branch', 'producer']),
            commits: z.array(z.string().regex(/^[0-9a-f]{40,64}$/i)),
            storeBase: gitOid,
          }),
        ]),
      ),
    })
    .refine((p) => p.heads.some((head) => 'storeBase' in head), {
      message: 'workspace.commits-retained must hold at least one store-kept head',
    }),
  'workspace.commits-lost': z.strictObject({
    workspace: z.number().int().positive(),
    execution: z.number().int().nonnegative(),
    ref: z.string().min(1),
    branch: z.string().min(1),
    phase: z.string().min(1),
    round: z.number().int().nonnegative(),
    shas: z.array(z.string().regex(/^[0-9a-f]{40,64}$/i)),
    inventory: z.literal('additional-shas-unavailable'),
    reason: z.string().min(1),
  }),
  'workspace.released': z.union([
    empty,
    z.strictObject({
      ref: z.string().min(1),
      reason: z.enum(['completion', 'abort', 'pause', 'blocked', 'replacement', 'discard']),
    }),
  ]),
  /** Durable marker that background provisioning of this build's remote
   * workspace has begun. The marker's liveness is the build's execution lease:
   * a holder heartbeats it while provisioning, so a dead provisioner's marker
   * is adopted within one lease TTL. */
  'workspace.provision-started': z.strictObject({
    provider: z.string().min(1),
    branch: z.string().min(1),
    generation: z.number().int().nonnegative(),
  }),
  /** Dispatcher-owned identity and provider lifecycle evidence. These facts do
   * not carry pipeline progress; they make disposable execution observable. */
  'execution.relaunch-requested': z.strictObject({
    instance: z.string().min(1),
    correlation: z.string().min(1),
    from: runtimeIdentitySchema,
    to: runtimeIdentitySchema,
  }),
  'execution.drain-authorized': z.strictObject({
    targetRuntime: runtimeIdentitySchema.optional(),
    correlation: z.string().min(1),
    run: z.string().min(1),
    runtime: runtimeIdentitySchema,
    instance: z.string().min(1),
  }),
  'execution.drain-settled': z.strictObject({
    correlation: z.string().min(1),
    instance: z.string().min(1),
  }),
  'execution.started': z.strictObject({
    provider: z.string().min(1),
    workspaceRef: z.string().min(1),
    instance: z.string().min(1),
    environmentId: z.string().min(1).optional(),
    sessionId: z.string().min(1).optional(),
    /** Provider-native detached command id, recorded at launch so a later
     * process can re-observe the execution without process memory. Optional
     * only so historical journals replay without migration. */
    commandId: z.string().min(1).optional(),
  }),
  /** Confirmed executor completion is the infrastructure retry-epoch boundary. */
  'execution.ended': z.strictObject({
    instance: z.string().min(1),
    workspaceRef: z.string().min(1),
    outcome: executionOutcome,
    exitCode: z.number().int().nullable().optional(),
  }),
  /** Advisory: an optimization node has accounted this build's first `count`
   * execution facts, so its `executionIntervals` value may drop them. */
  'execution.accounted': z.strictObject({ count: z.number().int().min(1) }),
  'infrastructure.failed': z.strictObject({
    provider: z.string().min(1),
    workspaceRef: z.string().min(1),
    instance: z.string().min(1),
    environmentId: z.string().min(1).optional(),
    sessionId: z.string().min(1).optional(),
    operation: infrastructureOperation,
    cause: infrastructureCause,
    attempt,
    retryable: z.boolean(),
    cleanupPending: z.boolean(),
    error: z.string().min(1),
  }),
  'infrastructure.cleanup-attempted': z.strictObject({
    provider: z.string().min(1),
    workspaceRef: z.string().min(1),
    operation: z.enum(['stop', 'delete', 'reconcile']),
    attempt,
    outcome: z.enum(['confirmed', 'absent', 'unknown']),
    error: z.string().min(1).optional(),
    /** Snapshot-purge evidence for environments whose provider leaves automatic
     * snapshots behind. Absence is provable from Store events without querying
     * the provider; emitters without snapshots omit the field. */
    snapshots: z
      .strictObject({
        outcome: z.enum(['confirmed', 'absent', 'unknown']),
        deleted: z.number().int().min(0).optional(),
        error: z.string().min(1).optional(),
      })
      .optional(),
  }),
  /** Optional summary publication identities and durable write budgets. */
  'pr-summary.requested': z.strictObject({
    occurrence: z.number().int().positive(),
    boundary: z.number().int().positive(),
  }),
  'pr-summary.attempted': z.strictObject({
    occurrence: z.number().int().positive(),
    boundary: z.number().int().positive(),
    pr: z.number().int().positive(),
  }),
  'pr-summary.result': z.strictObject({
    attempt: z.number().int().positive(),
    outcome: z.enum(['success', 'failure', 'rate-limited']),
    eligibleAfter: z.string().datetime().optional(),
  }),
  'pr-summary.settled': z.strictObject({
    request: z.number().int().positive(),
    disposition: z.enum(['attempted', 'skipped', 'deferred']),
  }),
  'finalize.step-started': z.strictObject({ step: z.string().min(1) }),
  'publication.retry-scheduled': z.strictObject({
    operation: z.enum(['restack', 'reconcile']),
    rewriteId: z.string().min(1),
    round: round,
    anchor: z.number().int().nonnegative(),
    failure: z.number().int().min(1).max(6),
    error: z.string().min(1),
    retryAt: z.iso.datetime(),
  }),
  'publication.retry-exhausted': z.strictObject({
    operation: z.enum(['restack', 'reconcile']),
    rewriteId: z.string().min(1),
    round: round,
    anchor: z.number().int().nonnegative(),
    failure: z.literal(7),
    error: z.string().min(1),
  }),
  /** Remote phases deposit their output and park before trusted publication.
   * The dispatcher settles the request only after the VM session and execution
   * lease are gone, then appends the ordinary phase completion fact. */
  'publication.requested': z.discriminatedUnion('operation', [
    z.strictObject({
      operation: z.literal('restack'),
      branch: z.string().min(1),
      sha: gitOid,
      rewrite: leafRestackIntentSchema,
    }),
    z.strictObject({
      operation: z.literal('implement'),
      branch: z.string().min(1),
      sha: z.string().regex(/^[0-9a-f]{40,64}$/i),
      round,
      base: z.string().regex(/^[0-9a-f]{40,64}$/i),
      artifact: artifactRefSchema,
    }),
    z.strictObject({
      operation: z.literal('reconcile'),
      rewrite: reconcileTransactionSchema.extend({ conflicted: z.boolean() }).optional(),
      branch: z.string().min(1),
      sha: z.string().regex(/^[0-9a-f]{40,64}$/i),
      artifact: artifactRefSchema,
    }),
    z.strictObject({
      operation: z.literal('finalize'),
      branch: z.string().min(1),
      sha: z.string().regex(/^[0-9a-f]{40,64}$/i),
      description: artifactRefSchema,
    }),
    z.strictObject({
      operation: z.literal('finalize-step'),
      branch: z.string().min(1),
      sha: z.string().regex(/^[0-9a-f]{40,64}$/i),
      step: z.string().min(1),
    }),
    /** An implement session's commits, published before its ticket wait is
     * entered; `wait.published` with the same `id` completes it. */
    z.strictObject({
      operation: z.literal('wait'),
      id: z.string().min(1),
      branch: z.string().min(1),
      sha: gitOid,
      base: gitOid,
    }),
  ]),
  /** Durable loss record: the dispatcher released (or is about to release) the
   * workspace while the referenced `publication.requested` (named by `request`,
   * its seq) could not be completed. Appended by the last-chance release guard
   * (settlePublicationBeforeRelease) BEFORE `workspace.released`, so an
   * operator reading the log alone can distinguish pending (a request with no
   * settling successor), done (the operation's completion fact), and lost
   * (this event). Deliberately no competing status field — this fact plus the
   * request's seq is the whole surface. Recovery continues through the
   * existing abandoned-publication flow, which re-runs the phase. */
  'publication.candidate-retired': z.strictObject({
    request: z.number().int().positive(),
    operation: z.enum(['reconcile', 'restack']),
    id: z.string().min(1),
    sha: gitOid,
    replacementId: z.string().min(1),
  }),
  /** Best-effort retention of history a leaf rewrite displaces when the forge
   * refused an immutable `refs/autobuild/archive/` ref. `store` shas are kept
   * as `history-objects-<sha>` BuildStore copies (a thin pack excluding
   * `base`), `target` shas are reachable from the published target base and
   * need no copy, and `unretained` shas are kept nowhere: the rewrite
   * proceeded anyway. Forge-archived shas stay on the rewrite fact's
   * `archives`. */
  'history.retained': z
    .strictObject({
      operation: z.enum(['restack', 'reconcile']),
      /** Rewrite transaction id. */
      id: z.string().min(1),
      /** Exclusion base of a store copy this rewrite made: the transaction's
       * target base. A copy an earlier write made keeps its own base. */
      base: gitOid,
      store: z.array(gitOid),
      target: z.array(gitOid),
      unretained: z.array(gitOid),
    })
    .refine((p) => p.store.length + p.target.length + p.unretained.length > 0, {
      message: 'history.retained must name at least one commit',
    }),
  /** `history.retained` for node writes: history a node restack, node
   * landing, integration landing or node verify head reserved when the forge
   * refused its immutable archive ref. Same field meanings; `base` is the
   * published head the write builds on. A separate decisive type, so an
   * older runtime defers instead of strictly re-archiving on recovery. */
  'node.history-retained': z
    .strictObject({
      operation: z.enum(['restack', 'landing', 'integration-landing', 'verify']),
      /** Reservation id, or the integration cycle id. */
      id: z.string().min(1),
      /** Exclusion base of a store copy this write made. */
      base: gitOid,
      store: z.array(gitOid),
      target: z.array(gitOid),
      unretained: z.array(gitOid),
    })
    .refine((p) => p.store.length + p.target.length + p.unretained.length > 0, {
      message: 'node.history-retained must name at least one commit',
    }),
  'publication.lost': z.strictObject({
    /** seq of the lost `publication.requested` event. */
    request: z.number().int().positive(),
    operation: z.enum(['implement', 'reconcile', 'restack', 'finalize', 'finalize-step', 'wait']),
    branch: z.string().min(1),
    sha: z.string().regex(/^[0-9a-f]{40,64}$/i),
    reason: z.string().trim().min(1),
  }),
  /** Checkpoints in the dispatcher-owned, retry-safe abort cleanup saga. */
  'abort.remote-branch-deleted': z.strictObject({ branch: z.string().min(1) }),
  'abort.local-branch-deleted': z.strictObject({ branch: z.string().min(1) }),
  'abort.ticket-returned': z.strictObject({
    ticket: ticketRefSchema,
    state: z.string().min(1),
    label: z.string().min(1),
    // Optional so pre-destination checkpoints replay; a legacy checkpoint's
    // role derives from its state.
    role: handbackReport.role.optional(),
    requested: handbackReport.requested,
    reason: handbackReport.reason,
    missing: handbackReport.missing,
  }),
  /** Checkpoint for a non-abort build hand-back (closed PR, discard): the
   * ticket move and comment are committed and never repeated. */
  'build.ticket-returned': z.strictObject({
    ticket: ticketRefSchema,
    state: z.string().min(1),
    cause: z.enum(['pr-closed', 'discard']),
    role: abortDestinationSchema,
  }),
  /** A post-creation dispatch attempt stopped before runner attachment. */
  'dispatch.failed': z.strictObject({
    stage: dispatchStage,
    attempt,
    error: z.string().min(1),
    /** Written only by dispatcher teardown of an in-flight provisioning
     * continuation. It costs no infrastructure attempt and makes the next
     * supervisor finish the same workspace generation. Optional so
     * historical facts replay. */
    abandoned: z.literal('teardown').optional(),
  }),
  /** Durable boundary preventing duplicate ticket notifications on recovery. */
  'dispatch.comment-posted': empty,

  // ── Operator commands (D2: commands are events in the same log) ───────────
  'build.pause-requested': reasonOnly,
  'build.resume-requested': reasonOnly,
  'build.abort-requested': z.strictObject({
    // Absent on historical and operator requests; the first request fixes cause.
    origin: z
      .strictObject({ kind: z.literal('optimization-stop'), node: z.string().min(1) })
      .optional(),
    reason: z.string().optional(),
    to: abortDestinationSchema.optional(),
  }),
  'build.discard-requested': empty,
  'build.janitor-attempt-failed': z.strictObject({
    firstFailureAt: z.iso.datetime(),
    attempt: z.number().int().positive(),
    message: z.string().min(1),
    nextAttemptAt: z.iso.datetime(),
  }),
  'build.janitor-failing': z.strictObject({ message: z.string().min(1) }),
  /** One per janitor failure episode that outlasts the escalation limit. The
   * reducer opens it as a policy escalation and closes it on recovery. */
  'build.janitor-escalated': z.strictObject({
    id: z.string().min(1),
    operation: z.string().min(1),
    message: z.string().min(1),
    attempt: z.number().int().positive(),
    firstFailureAt: z.iso.datetime(),
    question: z.string().min(1),
  }),
  'build.janitor-recovered': empty,
  'landing.application-failed': z.strictObject({
    candidate: landingCandidateSchema,
    decisionSeq: z.number().int().positive(),
    commandSeq: z.number().int().positive().optional(),
    message: z.string().min(1),
    attempt: z.number().int().positive(),
    after: z.iso.datetime(),
  }),
  'landing.decided': landingDecision,
  'landing.deferred': landingDeferred,
  'landing.consent-revoked': landingConsentRevoked,
  'build.hold-requested': z.strictObject({
    /** Why the operator held the merge; absent on historical and reasonless holds. */
    reason: z.string().min(1).max(CONTROL_REASON_LIMIT).optional(),
  }),
  /** An operator changed the build's slot-admission level. `priority` keeps
   * its two-level domain (high and low write `normal`); `level` refines it
   * (#1354), and an older reader drops it and reads normal. */
  'build.priority-set': z.strictObject({
    priority: z.enum(['urgent', 'normal']),
    level: z.enum(['high', 'low']).optional(),
  }),
  'build.land-requested': z.strictObject({
    decisionSeq: z.number().int().positive(),
  }),
  /** An operator sent a settled, unmerged leaf back into execution (SPEC
   * §15.7). Feedback alone re-enters implement; a spec re-enters plan once
   * the kernel publishes it as the next `spec.revised`. */
  'build.reopened': z
    .strictObject({
      feedback: z
        .string()
        .min(1)
        .max(REOPEN_FEEDBACK_LIMIT)
        .refine((text) => text.trim() !== '', 'must not be blank')
        .optional(),
      spec: z
        .strictObject({
          artifact: artifactRefSchema,
          /** Present only for a from-ticket revision, which re-pins assets. */
          assets: z.array(pinnedAssetSchema).optional(),
        })
        .optional(),
    })
    .refine(
      (reopen) => reopen.feedback !== undefined || reopen.spec !== undefined,
      'a reopen requires feedback or a spec',
    ),
  'landing.command-acknowledged': z.strictObject({
    commandSeq: z.number().int().positive(),
  }),
  'landing.native-enable-started': empty,
  /** The landing cannot be armed natively (forge GraphQL is unavailable), so
   * the dispatcher lands it by polling: it squashes on a tick where the
   * forge reports the PR clear at the candidate head. Once per candidate,
   * decision and command. */
  'landing.polling-selected': z.strictObject({
    candidate: landingCandidateSchema,
    decisionSeq: z.number().int().positive(),
    commandSeq: z.number().int().positive().optional(),
    detail: z.string().min(1),
  }),
  /** The landing settled into awaiting a human merge: it cannot be armed
   * natively and the base requires a merge queue, or the forge refused the
   * guarded squash of a PR it had reported clear. No further landing calls
   * for this candidate, decision and command. */
  'landing.human-merge-required': z.strictObject({
    candidate: landingCandidateSchema,
    decisionSeq: z.number().int().positive(),
    commandSeq: z.number().int().positive().optional(),
    cause: z.enum(['merge-queue-rule', 'merge-queue-activity', 'merge-refused']),
    /** Why; for `merge-refused`, the forge's refusal message verbatim. */
    detail: z.string().min(1),
  }),
  'landing.forge-merged': z.strictObject({
    classification: z.enum(['human', 'possible-stale-enable']),
    overrodeHold: z.boolean(),
  }),
  'landing.native-applied': z.strictObject({
    retry: z
      .strictObject({
        attempt: z.number().int().positive(),
        after: z.string().datetime(),
      })
      .optional(),
    enableSeq: z.number().int().positive().optional(),
    enabled: z.boolean(),
    candidate: landingCandidateSchema.optional(),
    decisionSeq: z.number().int().positive().optional(),
    commandSeq: z.number().int().positive().optional(),
    operation: z.string().min(1).optional(),
    publicationHead: z.string().min(1).optional(),
  }),
  'build.auto-merge-requested': autoMergeCommand,
  'build.auto-merge-cancelled': autoMergeCommand,
  'build.auto-merge-default-observed': autoMergeDefaultObserved,
  'build.paused': empty,
  'build.resumed': empty,
  'build.aborted': empty,

  // ── Spec (SPEC §6.3) ───────────────────────────────────────────────────────
  'spec.imported': z.strictObject({
    artifact: artifactRefSchema,
    ticket: ticketRefSchema,
  }),
  'spec.authored': z.strictObject({
    artifact: artifactRefSchema,
    session: z.string().min(1),
  }),
  'spec.revised': z.union([
    z.strictObject({
      artifact: artifactRefSchema,
      escalation: z.number().int().positive(),
      assets: z.array(pinnedAssetSchema).optional(),
    }),
    z.strictObject({
      artifact: artifactRefSchema,
      operator: z.strictObject({
        user: z.string().min(1),
        via: viaSchema.optional(),
      }),
      assets: z.array(pinnedAssetSchema).optional(),
    }),
  ]),

  // ── Sessions (every agent run is bracketed by these) ──────────────────────
  'session.started': z.strictObject({
    /** Write-ahead continuation intent; independent of native acceptance. */
    continuation: z
      .strictObject({
        predecessor: z.string().min(1),
        root: z.string().min(1),
        handle: nativeSessionHandleSchema,
        cause: z.enum(['shutdown', 'pause', 'runner-loss']),
        activeMs: z.number().nonnegative(),
        budgetMs: z.number().positive(),
      })
      .optional(),
    budgetMs: z.number().positive().optional(),
    session: z.string().min(1),
    role: z.string().min(1),
    runner: z.string().min(1),
    model: z.string().optional(),
    /** Optional only so historical events replay without migration. */
    args: z.array(z.string()).optional(),
    account: selectedAccountSchema.optional(),
    phase: phaseSchema,
    round: round.optional(),
    /** Stream id this session's live view writes to (SPEC §9, session
     * streams). Optional only so historical events replay unchanged. */
    stream: z.string().min(1).optional(),
    /** Present only when this target substituted for the preceding failed one. */
    substitution: providerSubstitutionSchema.optional(),
    /** Effective first message this bracket sends the model: the runtime's
     * skill invocation for a fresh start, the continuation message for a live
     * continue, the interruption notice for a native resume. Absent on
     * historical events and when the runtime cannot report it. */
    prompt: z.string().min(1).optional(),
    /** The build's frozen profile and whether this session's configuration
     * still defined it. Present only for builds created with a profile; a
     * `configured: false` session resolved through the repository roles. */
    profile: z.strictObject({ name: z.string().min(1), configured: z.boolean() }).optional(),
  }),
  'session.suspended': z.strictObject({
    session: z.string().min(1),
    phase: phaseSchema,
    round: round.optional(),
    handle: nativeSessionHandleSchema.optional(),
    cause: z.enum(['shutdown', 'pause']),
    activeMs: z.number().nonnegative(),
    transcript: artifactRefSchema,
    usage: z
      .strictObject({
        inputTokens: z.number().int().nonnegative(),
        outputTokens: z.number().int().nonnegative(),
        turns: z.number().int().nonnegative(),
      })
      .optional(),
    /** Present only when the dispatcher suspended a session whose execution
     * had already ended; its continuation is a runner loss. */
    execution: z
      .strictObject({ instance: z.string().min(1), outcome: executionOutcome })
      .optional(),
  }),
  'session.resumed': z.strictObject({
    session: z.string().min(1),
    predecessor: z.string().min(1),
    root: z.string().min(1),
    handle: nativeSessionHandleSchema,
    cause: z.enum(['shutdown', 'pause', 'runner-loss']),
    stale: z.boolean(),
  }),
  'session.resume-fallback': z.strictObject({
    session: z.string().min(1),
    stale: z.boolean().optional(),
    reason: z.string().min(1),
  }),
  'session.native-handle-recorded': z.strictObject({
    session: z.string().min(1),
    phase: phaseSchema,
    round: round.optional(),
    handle: nativeSessionHandleSchema,
  }),
  'session.ended': z.union([
    /** Ordinary completion retains the historical transcript-bearing shape. */
    z.strictObject({
      session: z.string().min(1),
      activeMs: z.number().nonnegative().optional(),
      transcript: artifactRefSchema,
      usage: z.strictObject({
        inputTokens: z.number().int().nonnegative(),
        outputTokens: z.number().int().nonnegative(),
        turns: z.number().int().nonnegative(),
      }),
    }),
    /** A recovering runner closes work whose transcript died with its prior
     * instance. Takeover evidence replaces, rather than fabricates, a corpus
     * artifact. */
    z.strictObject({
      session: z.string().min(1),
      outcome: z.literal('reclaimed'),
      reclaimedBy: z.strictObject({
        instance: z.string().min(1),
        resumedFromSeq: z.number().int().nonnegative(),
      }),
    }),
  ]),

  // ── Plan loop / code loop (symmetric by design) ────────────────────────────
  'plan.started': z.strictObject({
    round,
    /** Symmetric with `implement.started` (§15.6-B): guidance answered on a
     * plan-loop escalation must reach the producer even when the runner
     * parked and re-attached with a fresh session. The start is the carrier
     * `ab context` materializes from; a later matching `session.started` is
     * the durable consumption boundary. */
    feedback: feedbackSchema.optional(),
  }),
  'plan.completed': z.strictObject({
    round,
    artifact: artifactRefSchema,
    /** Effective plan-selected verify set in config order. Optional only so
     * historical logs retain their default-all meaning. */
    verifySteps: verifyStepSelectionSchema.optional(),
  }),
  'plan-review.started': z.strictObject({ round }),
  'plan-review.verdict': reviewVerdictPayload,
  'implement.started': z.strictObject({
    round,
    verifyStageFailure: z.number().int().positive().optional(),
    /** Carries routed feedback for this producer occurrence. Guidance remains
     * recoverable until a matching `session.started` records launch. */
    feedback: feedbackSchema.optional(),
  }),
  'implement.completed': z.strictObject({
    round,
    commits: commitRangeSchema,
    artifact: artifactRefSchema,
  }),
  /** An optimization attempt's implementer found no real gain and declined
   * (RFC 0005 §6.2). It ends the build unmerged; the dispatcher settles the
   * attempt `declined` on the node with this reason. */
  'implement.declined': z.strictObject({
    round,
    reason: z.string().trim().min(1).max(4000),
    artifact: artifactRefSchema.optional(),
  }),
  'code-review.started': z.strictObject({ round }),
  'code-review.verdict': reviewVerdictPayload,

  // ── Verify / finalize ──────────────────────────────────────────────────────
  'verify.config-captured': z.strictObject({
    cycle: z.number().int().nonnegative(),
    artifact: artifactRefSchema,
    head: gitOid,
    identity: z.string().min(1),
    source: z.strictObject({
      ref: z.enum(['branch-head', 'worktree-dirty']),
      commit: gitOid.optional(),
    }),
  }),
  'verify.config-superseded': z.strictObject({
    captureSeq: z.number().int().positive(),
    head: gitOid,
    identity: z.string().min(1),
  }),
  'verify.started': z.strictObject({
    baseSha: gitOid.optional(),
    headSha: gitOid.optional(),
    restackId: z.string().min(1).optional(),
    step: z.string().min(1),
    attempt,
    /** An answered escalation raised by this agent verifier returns to the
     * same step. The start citation is the durable delivery carrier; the
     * subsequent matching `session.started` is the exactly-once consumption
     * boundary. Optional for historical logs and guidance-free check/skip
     * starts. */
    feedback: feedbackSchema.optional(),
  }),
  'verify.reconcile-policy-captured': z.strictObject({
    cycle: z.number().int().nonnegative().optional(),
    reconcileSeq: z.number().int().positive(),
    steps: z
      .array(
        z.strictObject({
          step: z.string().min(1),
          enabled: z.boolean(),
          source: z.string().min(1),
        }),
      )
      .superRefine((steps, ctx) => {
        if (new Set(steps.map((s) => s.step)).size !== steps.length)
          ctx.addIssue({ code: 'custom', message: 'duplicate policy step' })
        for (const s of steps)
          if (
            s.source !== 'verify.afterReconcile' &&
            s.source !== `verify.${s.step}.afterReconcile`
          )
            ctx.addIssue({ code: 'custom', message: 'invalid policy source' })
      }),
  }),
  'verify.completed': verifyCompletedPayloadSchema,
  'verify.cancelled': z.strictObject({
    ...verifyCompletionBase,
    cause: z.strictObject({ step: z.string().min(1) }),
  }),
  'verify.stage-failed': z.strictObject({
    attempt,
    cycle: z.number().int().nonnegative(),
    stage: z.array(z.string().min(1)).min(1),
    baseSha: gitOid.optional(),
    headSha: gitOid.optional(),
    restackId: z.string().min(1).optional(),
    failed: z.array(
      z.strictObject({
        step: z.string().min(1),
        report: artifactRefSchema.optional(),
      }),
    ),
    cancelled: z.array(
      z.strictObject({
        step: z.string().min(1),
        cause: z.strictObject({ step: z.string().min(1) }),
      }),
    ),
  }),
  'finalize.started': empty,
  'finalize.completed': z.strictObject({
    pr: z.strictObject({
      number: z.number().int().positive(),
      url: z.string().min(1),
      headSha: z.string().min(1),
    }),
  }),
  'finalize.step-completed': finalizeStepCompletedPayloadSchema,

  // Any agent session may explicitly designate an exact deposited revision.
  // Successful external uploads are recorded immediately so retries can adopt
  // them and terminal cleanup never depends on a workspace or current config.
  'pr-attachment.designated': z.strictObject({
    artifact: artifactRefSchema,
    filename: prAttachmentFilenameSchema,
    mediaType: mediaTypeSchema,
  }),
  'pr-attachment.hosted': z.strictObject({
    /** seq of the correlated pr-attachment.designated fact. */
    designationSeq: z.number().int().positive(),
    asset: hostedPrAttachmentAssetSchema,
  }),
  'pr-attachment.reclaimed': z.strictObject({
    /** seq of the correlated pr-attachment.hosted fact. */
    hostedSeq: z.number().int().positive(),
  }),
  'pr-attachment.reclaim-failed': z.strictObject({
    hostedSeq: z.number().int().positive(),
    attempt,
    error: z.string().min(1),
  }),

  // ── Post-PR (D1: janitor duty of the dispatcher — SPEC §15.7) ─────────────
  'pr.auto-merge-enabled': z.strictObject({
    /** seq of the human auto-merge command this forge mutation applied. */
    commandSeq: z.number().int().positive(),
  }),
  'pr.auto-merge-disabled': z.strictObject({
    /** seq of the human auto-merge command this forge mutation applied. */
    commandSeq: z.number().int().positive(),
  }),
  'pr.merged': z.strictObject({
    sha: z.string().min(1),
    buildTrailerPresent: z.boolean().optional(),
  }),
  'pr.closed': empty,
  'pr.conflicted': z.strictObject({ baseSha: z.string().min(1) }),
  /** Failing forge CI observed at a finished leaf's live PR head. */
  'pr.checks-failed': z.strictObject({
    pr: z.number().int().positive(),
    /** The forge's live PR head the checks were read at. */
    head: z.string().min(1),
    /** The build's recorded `pr.headSha` when the checks were read. */
    buildHead: z.string().min(1),
    /** Display preview of the sorted failing set. */
    checks: z
      .array(
        z.strictObject({
          name: z.string().min(1).max(200),
          source: z.enum(['check-run', 'status']),
          conclusion: z.string().min(1),
          url: z.string().min(1).optional(),
        }),
      )
      .min(1)
      .max(20),
    /** Size of the complete failing set. */
    total: z.number().int().positive(),
    /** SHA-256 hex of the complete failing set; the dedupe identity. */
    digest: z.string().regex(/^[0-9a-f]{64}$/),
  }),
  /** The recorded forge CI failure no longer describes the PR. */
  'pr.checks-cleared': z.strictObject({
    pr: z.number().int().positive(),
    /** The head the cleared failure was recorded at. */
    head: z.string().min(1),
    cause: z.enum(['passing', 'pending', 'head-changed']),
  }),
  'reconcile.progress-checked': z.strictObject({
    /** seq of the repeat pr.conflicted fact this authoritative read answers. */
    conflictSeq: z.number().int().positive(),
    /** Completed reconcile whose merge target is being compared. */
    attempt,
    baseSha: z.string().min(1),
  }),
  'target.distance': z
    .strictObject({
      branch: z.string().min(1),
      sha: gitOid,
      head: gitOid.nullable(),
      count: z.number().int().nonnegative().nullable(),
    })
    .refine((sample) => sample.count === null || sample.head !== null),
  /** A verified forge webhook delivery named this build (SPEC §8.10): its
   * PR, head commit, merge group, branch or ticket changed on the forge. A
   * wake-up only; the visit it causes re-reads forge state, and nothing
   * reads the payload as forge truth. */
  'forge.signaled': z.strictObject({
    forge: z.enum(['github']),
    /** The forge's delivery id (`X-GitHub-Delivery`). */
    deliveryId: z.string().min(1).max(200),
    /** The forge's event name (`X-GitHub-Event`). */
    event: z.string().min(1).max(100),
    action: z.string().min(1).max(100).optional(),
    subject: z.discriminatedUnion('kind', [
      z.strictObject({ kind: z.literal('pull-request'), number: z.number().int().positive() }),
      z.strictObject({ kind: z.literal('commit'), sha: gitOid }),
      z.strictObject({
        kind: z.literal('branch'),
        branch: z.string().min(1),
        sha: gitOid.optional(),
      }),
      z.strictObject({
        kind: z.literal('merge-group'),
        baseBranch: z.string().min(1),
        headSha: gitOid,
      }),
      z.strictObject({
        kind: z.literal('ticket'),
        source: z.string().min(1),
        id: z.string().min(1),
      }),
    ]),
  }),
  /** The dispatcher observed the engine's leaf `wait awaiting-pr` decision:
   * every verify step and finalize post-step is done for this settlement key
   * (max of the verify cycle start and finalize completion seqs). Capacity
   * evidence only; no pipeline decision reads it. */
  'pipeline.settled': z.strictObject({ cycle: z.number().int().positive() }),
  /** The dispatcher's slot gate admitted a build that held no slot
   * (SPEC §12 "What holds a slot"), recorded before any lease claim,
   * provisioning or launch. `request` names the slot request admitted;
   * omitted for an admission without one. `need` names the node runner need
   * admitted (a verification cycle, a measurement, a proposal or an active
   * restack); a node holds its slot while that need remains. Omitted for work
   * builds. Capacity evidence only; no pipeline decision reads it. */
  'slot.admitted': z.strictObject({
    request: z.enum(['verification', 'reconcile', 'resume', 'reopen', 'propose']).optional(),
    need: z.string().min(1).optional(),
  }),
  'target.rewritten': z.strictObject({
    branch: z.string().min(1),
    previousSha: gitOid,
    sha: gitOid,
  }),
  'target.rewrite-cleared': z.strictObject({
    branch: z.string().min(1),
    sha: gitOid,
    lineage: targetLineageSchema.optional(),
  }),
  'target.moved': z.strictObject({
    branch: z.string().min(1),
    sha: gitOid,
    lineage: targetLineageSchema.optional(),
  }),
  /** The kernel proved a leaf parked on a rewritten target had no work of
   * its own at local head `from` and is about to reset its branch to the
   * target snapshot `sha`. A later `target.rewrite-recovered` completes it; a
   * resuming runner completes the reset forward and never re-classifies. */
  'target.rewrite-reprovision-prepared': z.strictObject({
    branch: z.string().min(1),
    previousSha: gitOid,
    base: gitOid,
    from: gitOid,
    sha: gitOid,
  }),
  /** Closes a leaf's rewritten-target episode. `reprovisioned`: the build had
   * no work, so its branch was reset to the target `sha`, which becomes its
   * base in use. `accepted`: an operator answered the episode's
   * `policy/target-rewritten` escalation with `accept-target`; the rejected
   * base in use `base` is waived and the build's own commits restack onto
   * the target at the next replay boundary. `pendingLocal` names unpublished
   * local commits and the open occurrence whose completion publishes them. */
  'target.rewrite-recovered': z
    .strictObject({
      branch: z.string().min(1),
      previousSha: gitOid,
      sha: gitOid,
      base: gitOid,
      recovery: z.enum(['reprovisioned', 'accepted']),
      escalation: z.string().min(1).optional(),
      pendingLocal: z
        .strictObject({
          head: gitOid,
          owner: z.discriminatedUnion('kind', [
            z.strictObject({
              kind: z.literal('phase'),
              phase: z.enum(['implement', 'finalize', 'reconcile']),
            }),
            z.strictObject({
              kind: z.literal('finalize-step'),
              step: z.string().min(1),
              startedSeq: z.number().int().positive(),
            }),
          ]),
        })
        .optional(),
    })
    .superRefine((value, ctx) => {
      if ((value.recovery === 'accepted') !== (value.escalation !== undefined))
        ctx.addIssue({
          code: 'custom',
          message: 'escalation is required exactly when recovery is accepted',
        })
      if (value.pendingLocal !== undefined && value.recovery !== 'accepted')
        ctx.addIssue({ code: 'custom', message: 'pendingLocal is allowed only when accepted' })
    }),
  'restack.prepared': leafRestackSchema,
  'restack.replayed': z.strictObject({
    id: z.string().min(1),
    conflicted: z.boolean(),
    files: z.array(z.string()).optional(),
  }),
  'restack.regenerated': z
    .strictObject({ id: z.string().min(1), ...regenerationShape })
    .superRefine(refineRegeneration),
  'restack.publish-intended': leafRestackIntentSchema,
  'restack.rewritten': leafRestackIntentShape
    .extend({
      archives: z.array(archiveEntry),
      observedHead: gitOid.nullable().optional(),
    })
    .superRefine(refineCleanRestackPolicy),
  'restack.contended': z.strictObject({
    id: z.string().min(1),
    request: z.number().int().positive(),
    actual: gitOid.nullable(),
  }),
  'restack.completed': leafRestackIntentSchema,
  /** A pre-publication wait-resume fast-forward: the local branch had no
   * commits beyond `from` and nothing was published, so it now points at
   * the target snapshot `to`. No remote write happened. */
  'restack.advanced': z.strictObject({
    trigger: z.literal('wait-resume'),
    cycle: z.number().int().nonnegative(),
    observation: z.number().int().positive(),
    branch: z.string().min(1),
    from: gitOid,
    to: gitOid,
  }),
  'reconcile.started': z.strictObject({
    attempt,
    baseSha: z.string().min(1),
    restackId: z.string().min(1).optional(),
  }),
  'reconcile.prepared': reconcileTransactionSchema,
  'reconcile.contended': z.strictObject({
    id: z.string().min(1),
    request: z.number().int().positive(),
    actual: gitOid.nullable(),
  }),
  'reconcile.replayed': z.strictObject({
    id: z.string().min(1),
    conflicted: z.boolean(),
    files: z.array(z.string()).optional(),
  }),
  'reconcile.publish-intended': reconcileTransactionSchema.extend({
    headSha: gitOid,
    conflicted: z.boolean(),
    artifact: artifactRefSchema,
  }),
  'reconcile.rewritten': reconcileTransactionSchema.extend({
    headSha: gitOid,
    /** Later readback when a successful CAS was overtaken before acknowledgement. */
    observedHead: gitOid.nullable().optional(),
    conflicted: z.boolean(),
    archives: z.array(archiveEntry),
  }),
  /** The kernel abandoned an open reconcile occurrence (or frozen automatic
   * restack) with no publish intent. `wait-resume`: its session declared a
   * ticket wait and the target moved before the build resumed; the workspace
   * operation was aborted. `dirty-worktree`: an operator answered a
   * dirty-worktree escalation, so the preparation is abandoned and the
   * dirt kept, on the build branch, for the recovery implement round. Nothing was
   * published; `restackId` names the automatic restack it also closes. */
  'reconcile.superseded': z.strictObject({
    attempt,
    cycle: z.number().int().nonnegative(),
    cause: z.enum(['wait-resume', 'dirty-worktree']),
    restackId: z.string().min(1).optional(),
  }),
  'propose.started': z.strictObject({
    round,
    request: z.string().min(1),
  }),
  'propose.completed': z.strictObject({
    round,
    request: z.string().min(1),
    proposals: z.array(z.string().min(1)),
    artifact: artifactRefSchema,
  }),
  'reconcile.completed': z.union([
    z.strictObject({
      mergeCommit: z.string().min(1),
      artifact: artifactRefSchema,
    }),
    z.strictObject({
      headSha: gitOid,
      rewriteId: z.string().min(1),
      artifact: artifactRefSchema,
    }),
  ]),

  /** The paths a produced candidate head changes against its merge base with
   * the destination, recorded once per head before the write that establishes
   * it. A bounded summary; the complete sets are the `head-paths` artifact. */
  'head.paths-recorded': headPathsRecorded,

  // ── Cross-cutting ──────────────────────────────────────────────────────────
  /** An agent found the build only partly resolves a linked `closes` issue.
   * One-way: no fact can express an upgrade. Inert once links are sealed. */
  'issue-link.downgraded': z.strictObject({
    issue: issueNumber,
    reason: z.string().trim().min(1),
  }),
  /** The kernel fixed the build's issue links before its first PR side
   * effect; later downgrades are inert. */
  'issue-links.sealed': z.strictObject({}),
  'observation.recorded': z.strictObject({
    id: z.string().min(1),
    kind: observationKindSchema,
    summary: z.string().min(1),
    files: z.array(z.string()).optional(),
    refs: z.array(z.string()).optional(),
  }),
  'escalation.raised': z.strictObject({
    id: z.string().min(1),
    phase: escalationTargetSchema,
    round: round.optional(),
    source: escalationSourceSchema,
    /** Optional only so cause-less historical policy facts remain replayable.
     * validateEventWrite requires it on every current policy append. */
    policyCause: policyEscalationCauseSchema.optional(),
    question: z.string().min(1),
    refs: z.array(z.string()).optional(),
  }),
  'escalation.answered': z.strictObject({
    id: z.string().min(1),
    answer: z.string().min(1),
    resolution: escalationResolutionSchema,
    /** Exact replacement spec authorized by a `revise-spec` answer. */
    artifact: artifactRefSchema.optional(),
    /** The ticket's assets sampled with a revise-from-ticket authorization, so a
     * retry re-pins the set that was authorized. Absent otherwise. */
    assets: z.array(pinnedAssetSchema).optional(),
    /** Absolute per-loop/current-spec review budget selected by the operator. */
    reviewRoundCeiling: z.number().int().positive().optional(),
  }),
  /** Infra failure — distinct from verdicts (a verdict is a fact, not a failure). */
  'session.build-read-failed': z.strictObject({
    session: z.string().min(1),
    phase: phaseSchema,
    round,
    operation: z.literal('context'),
    reason: z.literal('own-build-read'),
    diagnostic: z.string().trim().min(1),
  }),
  /** A later own-build read in the same session succeeded after `failureSeq`,
   * the chain's latest classified failure. */
  'session.build-read-recovered': z.strictObject({
    session: z.string().min(1),
    phase: phaseSchema,
    round,
    operation: z.literal('context'),
    reason: z.literal('own-build-read'),
    evidenceSeq: z.number().int().positive(),
    failureSeq: z.number().int().positive(),
  }),
  'phase.deferred': z.strictObject({
    session: z.string().min(1),
    phase: phaseSchema,
    round,
    reason: z.literal('own-build-read'),
    diagnostic: z.string().trim().min(1),
  }),
  'phase.deferral-escalated': z.strictObject({
    session: z.string().min(1),
    phase: phaseSchema,
    round,
    id: z.string().min(1),
    evidenceSeq: z.number().int().positive(),
    question: z.string().min(1),
    refs: z.array(z.string()),
  }),
  /** An agent's terminal declaring that its build waits on other tickets
   * (SPEC §11 "Ticket waits"). Advisory until the dispatcher validates it:
   * `wait.entered` or `wait.refused` with the same `id` answers it. */
  'wait.requested': z.strictObject({
    id: z.string().min(1),
    phase: phaseSchema,
    round,
    tickets: waitTicketIdsSchema,
    reason: z.string().trim().min(1),
    /** An implement session's unpublished commits at declaration. `published`:
     * the CLI already pushed `sha` (local workspace). `requested`: a
     * `publication.requested {operation: 'wait'}` with this id precedes this
     * event, and the dispatcher enters the wait only after `wait.published`. */
    publication: z
      .strictObject({
        branch: z.string().min(1),
        base: gitOid,
        sha: gitOid,
        settlement: z.enum(['published', 'requested']),
      })
      .optional(),
  }),
  /** The dispatcher published a wait's requested commits. */
  'wait.published': z.strictObject({ id: z.string().min(1), sha: gitOid }),
  /** The dispatcher refused a ticket wait. Nothing was written to the ticket
   * and no wait began; the declaring phase re-runs with `message` as its
   * guidance. `tickets` names the offending ids. */
  'wait.refused': z.strictObject({
    id: z.string().min(1),
    cause: waitRefusalCauseSchema,
    tickets: z.array(z.string().min(1)),
    message: z.string().trim().min(1),
  }),
  /** Entering a ticket wait. The source ticket's `blockedBy` already lists
   * every ticket; `escalation` identifies the wait's escalation, which an
   * operator answers to end the wait early. The dispatcher ends it with
   * `wait.ended {cause: automatic}` once every ticket completes, or raises
   * `policy/wait-unresolvable` when one is rejected or deleted. A waiting
   * leaf holds no slot. */
  'wait.entered': z.strictObject({
    id: z.string().min(1),
    escalation: z.string().min(1),
    tickets: z.array(ticketRefSchema).min(1).max(WAIT_TICKET_LIMIT),
    reason: z.string().trim().min(1),
    question: z.string().min(1),
  }),
  /** A ticket wait ended without an operator answer: `automatic`, written by
   * the dispatcher on the first tick after every waited ticket completed;
   * `operator` from an operator surface that ends the wait without
   * answering. An answer to the wait's escalation also ends it. */
  'wait.ended': z.strictObject({
    id: z.string().min(1),
    cause: waitEndCauseSchema,
    message: z.string().trim().min(1),
  }),
  'phase.failed': z.strictObject({
    phase: phaseSchema,
    round: round.optional(),
    attempt,
    error: z.string().min(1),
    willRetry: z.boolean(),
    /** Ordered configured targets tried inside this one phase attempt. */
    providerAttempts: providerAttemptsSchema.optional(),
  }),
} as const

export type EventType = keyof typeof eventPayloadSchemas

export const EVENT_TYPES = Object.keys(eventPayloadSchemas) as EventType[]

export type EventPayload<T extends EventType> = z.infer<(typeof eventPayloadSchemas)[T]>

/** Canonical read shape shared by the reducer, engine, and query surfaces. */
export interface NormalizedVerifyCompletion {
  baseSha?: string
  headSha?: string
  restackId?: string
  step: string
  attempt: number
  outcome: VerifyOutcome
  report?: ArtifactRef
  reason?: string
  skipCause?: VerifySkipCause
}

/** Why a verify step was durably skipped by a frozen policy. */
export type VerifySkipCause = 'post-reconcile-policy' | 'clean-restack-policy'

/**
 * Normalize exactly once at each event-consumer boundary. Legacy booleans keep
 * their historical meaning; `skipped` is never represented as either boolean.
 */
export function normalizeVerifyCompletion(
  payload: EventPayload<'verify.completed'>,
): NormalizedVerifyCompletion {
  if ('pass' in payload) {
    return {
      baseSha: payload.baseSha,
      headSha: payload.headSha,
      restackId: payload.restackId,
      step: payload.step,
      attempt: payload.attempt,
      outcome: payload.pass ? 'pass' : 'fail',
      ...(payload.report !== undefined ? { report: payload.report } : {}),
    }
  }
  if (payload.outcome === 'skipped') {
    return {
      baseSha: payload.baseSha,
      headSha: payload.headSha,
      restackId: payload.restackId,
      step: payload.step,
      attempt: payload.attempt,
      outcome: 'skipped',
      reason: payload.reason,
      ...(payload.skipCause !== undefined ? { skipCause: payload.skipCause } : {}),
    }
  }
  return {
    baseSha: payload.baseSha,
    headSha: payload.headSha,
    restackId: payload.restackId,
    step: payload.step,
    attempt: payload.attempt,
    outcome: payload.outcome,
    ...(payload.report !== undefined ? { report: payload.report } : {}),
  }
}

export function isEventType(value: string): value is EventType {
  return Object.hasOwn(eventPayloadSchemas, value)
}
