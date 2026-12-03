import { selectedAccountSchema } from '../config/accounts'
import { nativeSessionHandleSchema } from './native-session'
import { runtimeIdentitySchema } from './runtime'
import { stampCompatibility, type CompatibilityMetadata, repositoryEventPolicy } from './policy'
import { readinessFailureKeys } from '../ports/forge/readiness'
/**
 * Repository-scoped event catalog. These events deliberately do not enter the
 * build event union: repository controls and harvest runs are not synthetic
 * builds or new phases in the fixed build grammar.
 */
import { z } from 'zod'
import { CREATION_KEY } from '../kernel/build-creation'
import {
  artifactRefSchema,
  findingSchema,
  reviewVerdictKindSchema,
  ticketRefSchema,
} from '../ontology'
import {
  harvestBlockerProvenanceSchema,
  harvestDispositionSchema,
  harvestPendingProposalSchema,
  harvestStepSchema,
  harvestTriggerSchema,
  occurrenceKeySchema,
} from '../harvest/schema'
import {
  actorSchema,
  VIA_ACTOR_RULE,
  viaOnNonHumanActor,
  type Actor,
  type ActorKind,
} from './envelope'
import { EventValidationError } from './validation-error'
import { handbackCauseSchema, handbackReport, providerAttemptSchema } from './payloads'

const round = z.number().int().positive()
const attempt = z.number().int().positive()
/** Provider-native identity of the environment one harvest run executed in. */
const harvestEnvironmentSchema = z.strictObject({
  provider: z.string().min(1),
  environmentId: z.string().min(1),
  sessionId: z.string().min(1).optional(),
})
const empty = z.strictObject({})
const setting = z.strictObject({ enabled: z.boolean() })
const dispatchRun = z.string().min(1)
/** A durable repository setting written by a dispatcher's startup launch
 * flags. `run` optionally names the dispatcher invocation that performed the
 * write (the operator intent stays `human`); optional so historical journals
 * replay unchanged. */
const dispatcherSetting = z.strictObject({ enabled: z.boolean(), run: dispatchRun.optional() })
const boundedDiagnostics = z.array(z.string().min(1)).max(1_000)
export { forgeRequestCountsSchema } from '../ports/forge-telemetry'
import { forgeRequestCountsSchema } from '../ports/forge-telemetry'
/** The stages of one legacy bounded dispatcher pass (replay only; retired by #1495). */
export const PASS_STAGE_NAMES = [
  'deferred',
  'settlement',
  'continuations',
  'preparations',
  'janitor',
  'recovery',
  'sweep',
  'admission',
  'intake',
] as const
/** The per-item loops and single-call helpers a legacy pass stage grouped (replay only). */
export const PASS_STAGE_PART_NAMES = [
  'deferred',
  'executions',
  'harvest',
  'sandboxes',
  'preparations',
  'janitor',
  'handbacks',
  'dispatches',
  'resume',
  'waits',
  'sweep',
  'nodes',
  'starts',
  'tickets',
  'parked',
  'harvest-trigger',
  'context',
  'continuations',
] as const
/** Legacy owed-loop keys (replay only; retired by #1495). */
export const OWED_PASS_PARTS = [
  'executions',
  'sweep',
  'harvest',
  'sandboxes',
  'handbacks',
  'dispatches',
  'resume',
] as const
/** The priority-ordered places of one bounded dispatcher pass (#1495). */
export const PASS_PLACE_NAMES = [
  'store-settlement',
  'continuations',
  'settlement',
  'waits',
  'woken',
  'due',
  'early-starts',
  'floor-continuations',
  'admission',
  'intake',
] as const
/** Why a place in a bounded dispatcher pass stopped starting new items (#1495). */
export const PASS_PLACE_STOPS = ['limit', 'floor', 'deadline'] as const
const passCount = z.number().int().nonnegative()
const passStopSchema = z.enum(['share', 'deadline'])
const passPlaceStopSchema = z.enum(PASS_PLACE_STOPS)
const passCarriedSchema = z.array(z.string().min(1)).max(8)
const buildLevelSchema = z.enum(['urgent', 'high', 'normal', 'low'])
/** Most parked admissions one durable stage/place record names (#1435). */
export const MAX_STAGE_ADMISSIONS = 1000
/** Most deferred build entries one place-pending list carries. */
export const MAX_DEFERRED_WORK = 64
const passPlaceRecordSchema = z.strictObject({
  place: z.enum(PASS_PLACE_NAMES),
  ms: passCount,
  started: passCount,
  finished: passCount,
  carried: passCount,
  stopped: passPlaceStopSchema.optional(),
  /** Tickets whose preparation this place carried to the next pass (#1431). */
  carriedTickets: passCarriedSchema.optional(),
  /** Parked admissions this place decided (#1435): each build once, with its
   * level and latest outcome. */
  admissions: z
    .array(
      z.strictObject({
        slug: z.string().min(1),
        level: buildLevelSchema,
        outcome: z.enum(['admitted', 'deferred', 'carried']),
      }),
    )
    .max(MAX_STAGE_ADMISSIONS)
    .optional(),
  /** Admissions beyond the ones stored; the dispatch log named them all. */
  admissionsOmitted: passCount.optional(),
})
const passStageRecordSchema = z.strictObject({
  stage: z.enum(PASS_STAGE_NAMES),
  ms: passCount,
  items: passCount,
  total: passCount.optional(),
  stopped: passStopSchema.optional(),
  /** Tickets whose preparation the stage carried to the next pass (#1431). */
  carried: passCarriedSchema.optional(),
  /** Parked admissions this stage decided (#1435): each build once, with its
   * level and latest outcome, and the part that decided it. */
  admissions: z
    .array(
      z.strictObject({
        slug: z.string().min(1),
        level: buildLevelSchema,
        outcome: z.enum(['admitted', 'deferred', 'carried']),
        part: z.enum(PASS_STAGE_PART_NAMES).optional(),
      }),
    )
    .max(MAX_STAGE_ADMISSIONS)
    .optional(),
  /** Admissions beyond the ones stored; the dispatch log named them all. */
  admissionsOmitted: passCount.optional(),
  /** Running builds whose next run this stage launched, and those the pass
   * carried to the next one (#1491). Display only. */
  continuations: z.strictObject({ launched: passCount, carried: passCount }).optional(),
  parts: z
    .array(
      z.strictObject({
        part: z.enum(PASS_STAGE_PART_NAMES),
        items: passCount,
        total: passCount.optional(),
        stopped: passStopSchema.optional(),
        /** Tickets whose preparation this part carried to the next pass. */
        carried: passCarriedSchema.optional(),
      }),
    )
    .max(8)
    .optional(),
})
/** The named operations of one janitor visit (#1481), in rough visit order. */
export const JANITOR_OPERATION_NAMES = [
  'build read',
  'receipt recovery',
  'optimization',
  'attempt rejection',
  'session settlement',
  'native auto-merge cancellation',
  'integration landing audit',
  'workspace release',
  'attachment reclaim',
  'control command',
  'ticket target observation',
  'target observation',
  'target distance',
  'node integration preparation',
  'node cascade',
  'node integration',
  'empty node poll',
  'node poll checkpoint',
  'cleanup',
  'PR check',
  'publication settlement',
  'merge settlement',
  'episode settlement',
] as const
export type JanitorOperationName = (typeof JANITOR_OPERATION_NAMES)[number]
/** The port calls a janitor operation is charged for (#1481). */
export const JANITOR_CALL_KINDS = ['forge', 'store', 'git', 'provider', 'tracker'] as const
export type JanitorCallKind = (typeof JANITOR_CALL_KINDS)[number]
/** Calls by kind; a kind with no calls is omitted. */
const janitorCallsSchema = z.strictObject({
  forge: passCount.optional(),
  store: passCount.optional(),
  git: passCount.optional(),
  provider: passCount.optional(),
  tracker: passCount.optional(),
})
export type JanitorCalls = z.infer<typeof janitorCallsSchema>
const janitorOperationTotalSchema = z.strictObject({
  op: z.enum(JANITOR_OPERATION_NAMES),
  ms: passCount,
  /** Visits (builds) that ran the operation this pass. */
  visits: passCount,
  /** Visits where the operation found a change and wrote. */
  changed: passCount,
  calls: janitorCallsSchema,
})
/** One pass's janitor visits aggregated per operation (#1481). */
export const janitorPassSchema = z.strictObject({
  visits: passCount,
  ms: passCount,
  failed: passCount.optional(),
  operations: z.array(janitorOperationTotalSchema).max(JANITOR_OPERATION_NAMES.length),
})
export type JanitorPassRecord = z.infer<typeof janitorPassSchema>
/** Most visits one `dispatcher-janitor-visits` deposit carries. */
export const MAX_JANITOR_VISITS_PER_DEPOSIT = 32
/** One build's janitor visit in one pass, per operation (#1481). */
export const janitorVisitSampleSchema = z.strictObject({
  slug: z.string().min(1),
  at: z.iso.datetime(),
  ms: passCount,
  failed: z.literal(true).optional(),
  operations: z
    .array(
      z.strictObject({
        op: z.enum(JANITOR_OPERATION_NAMES),
        ms: passCount,
        calls: janitorCallsSchema,
        changed: z.literal(true).optional(),
      }),
    )
    .max(JANITOR_OPERATION_NAMES.length),
})
export type JanitorVisitSample = z.infer<typeof janitorVisitSampleSchema>
/** The content of one `dispatcher-janitor-visits` repository artifact. */
export const janitorVisitsArtifactSchema = z.strictObject({
  at: z.iso.datetime(),
  bounded: z.boolean(),
  visits: z.array(janitorVisitSampleSchema).max(MAX_JANITOR_VISITS_PER_DEPOSIT),
})
export type JanitorVisitsArtifact = z.infer<typeof janitorVisitsArtifactSchema>
const tickCountersSchema = z.strictObject({
  forgeRequests: forgeRequestCountsSchema.optional(),
  /** Legacy per-stage time and items of a bounded pass (#1409); replay only. */
  stages: z.array(passStageRecordSchema).max(16).optional(),
  /** Per-place time and started/finished/carried counts of a bounded pass
   * (#1495); display only. Optional so historical tick facts replay. */
  places: z.array(passPlaceRecordSchema).max(16).optional(),
  /** Per-operation janitor breakdown (#1481); display only. Optional so
   * historical tick facts replay. */
  janitor: janitorPassSchema.optional(),
  merged: z.number().int().nonnegative(),
  closed: z.number().int().nonnegative(),
  conflicted: z.number().int().nonnegative(),
  abandoned: z.number().int().nonnegative(),
  discarded: z.number().int().nonnegative(),
  janitorFailed: z.number().int().nonnegative(),
  recovered: z.number().int().nonnegative(),
  dispatchFailed: z.number().int().nonnegative(),
  resumed: z.number().int().nonnegative(),
  swept: z.number().int().nonnegative(),
  dispatched: z.number().int().nonnegative(),
  authored: z.number().int().nonnegative(),
  bounced: z.number().int().nonnegative(),
  claimRaces: z.number().int().nonnegative(),
  invalidTickets: z.number().int().nonnegative(),
  /** Added in plugin/API-era 1.4; optional so historical tick facts replay. */
  creationWithheld: z.number().int().nonnegative().optional(),
  dependencyBlocked: z.number().int().nonnegative(),
  dependencyCheckFailed: z.number().int().nonnegative().optional(),
  /** Foreign executions settled from durable facts plus provider liveness.
   * Added with durable supervision; optional so historical tick facts replay. */
  settled: z.number().int().nonnegative().optional(),
  /** Builds whose remote workspace provisioning was (re-)kicked as background
   * work this tick. Added with durable supervision; optional so historical
   * tick facts replay. */
  provisioning: z.number().int().nonnegative().optional(),
  /** Builds whose provisioning start was deferred because the bounded
   * invocation's remaining budget was shorter than the provider's
   * provisioning estimate. Optional so historical tick facts replay. */
  provisioningDeferred: z.number().int().nonnegative().optional(),
  /** Builds whose stopped-sandbox recovery (or a launch waiting on one) the
   * invocation budget deferred, or whose launch the work deadline cut after
   * its execution lease was claimed. Optional so historical tick facts
   * replay. */
  recoveryDeferred: z.number().int().nonnegative().optional(),
  /** Ticket preparations a bounded invocation carried to the next one: an
   * admission the work deadline left no time to prepare, or a preparation
   * the deadline cut. Never handed back. Optional so historical tick facts
   * replay. */
  preparationsCarried: z.number().int().nonnegative().optional(),
  /** Operator sandboxes idly stopped this tick. Added with the operator
   * sandbox; optional so historical tick facts replay. */
  sandboxIdleStops: z.number().int().nonnegative().optional(),
  /** Contained idle-settlement failures this tick; retried next tick. */
  sandboxSettleFailures: z.number().int().nonnegative().optional(),
  /** Historical embedded-runner counter, retained for strict event replay. */
  orchestratorSandboxFailures: z.number().int().nonnegative().optional(),
  harvestStarted: z.number().int().nonnegative(),
  harvestResumed: z.number().int().nonnegative(),
  harvestCompleted: z.number().int().nonnegative(),
  harvestEscalated: z.number().int().nonnegative(),
  harvestFailed: z.number().int().nonnegative(),
})
const restartRequiredConfigPathSchema = z.enum([
  'forge',
  'plugins',
  'store',
  'workspace.provider',
  'workspace.config',
  'tickets.source',
  'tickets.teamKey',
  'tickets.claimedState',
  'tickets.createState',
  'tickets.dir',
  'orchestrator',
])
const restartRequiredConfigPathsSchema = z
  .array(restartRequiredConfigPathSchema)
  .superRefine((paths, ctx) => {
    const seen = new Set<string>()
    paths.forEach((path, index) => {
      if (seen.has(path)) {
        ctx.addIssue({ code: 'custom', path: [index], message: `duplicate config path ${path}` })
      }
      seen.add(path)
    })
  })

const upgradeTargetSchema = z.strictObject({
  mode: z.enum(['pinned', 'installed', 'source']),
  key: z.string().min(1),
  source: z.string().min(1),
  version: z.string().optional(),
  base: z.string().optional(),
  sha: z.string().optional(),
})
const upgradeIdentitySchema = z.strictObject({
  correlation: z.string().min(1),
  run: dispatchRun,
  lineage: z.string().min(1),
  from: runtimeIdentitySchema,
  target: upgradeTargetSchema,
})
const handoffSchema = upgradeIdentitySchema.extend({
  to: runtimeIdentitySchema,
  root: z.string().min(1),
  cacheId: z.string().min(1),
})

export const harvestEventPayloadSchemas = {
  // Repository-wide operator control. Requests are human commands; paused /
  // resumed are kernel acknowledgements made only at workflow boundaries.
  'harvest.pause-requested': empty,
  'harvest.resume-requested': empty,
  'harvest.paused': empty,
  'harvest.resumed': empty,
  /** Durable selection of one outer automatic recovery. The acknowledgement
   * is the same harvest.resumed fact used by a human request. */
  'harvest.recovery-requested': z.strictObject({
    run: z.string().min(1),
    attempt,
    limit: z.number().int().positive(),
  }),
  /** Atomic give-up boundary: commit the safe partial ledger, release only
   * pending observations, and raise a durable human-attention barrier. */
  'harvest.recovery-exhausted': z.strictObject({
    run: z.string().min(1),
    step: harvestStepSchema,
    round: round.optional(),
    error: z.string().min(1),
    attempts: z.number().int().positive(),
    limit: z.number().int().positive(),
    releasedObservations: z.array(occurrenceKeySchema),
    committedDispositions: z.array(harvestDispositionSchema),
    pendingProposals: z.array(harvestPendingProposalSchema),
  }),
  'harvest.started': z.strictObject({
    run: z.string().min(1),
    observations: z.array(occurrenceKeySchema).min(1),
    scan: artifactRefSchema,
    /** Optional only so historical repository journals replay without migration. */
    trigger: harvestTriggerSchema.optional(),
    /** Where this run's sessions executed. Present on hosted harvest runs;
     * absent on locally run ones. Optional only so historical journals replay
     * without migration. */
    environment: harvestEnvironmentSchema.optional(),
  }),
  /** Dispatcher-authored durable identity of one hosted harvest execution:
   * the disposable environment the provider provisioned and the detached
   * command supervising the guest runner. Written as soon as the launch
   * succeeds so a later process can re-observe the execution without
   * process memory. */
  'harvest.execution.authorized': z.strictObject({
    execution: z.string().min(1),
    run: z.string().min(1),
    launch: z.enum(['started', 'resumed']),
    leaseHolder: z.string().min(1),
  }),
  'harvest.execution.ended': z.strictObject({
    execution: z.string().min(1),
    run: z.string().min(1),
  }),
  'harvest.execution.started': z.strictObject({
    execution: z.string().min(1),
    provider: z.string().min(1),
    environmentId: z.string().min(1),
    sessionId: z.string().min(1).optional(),
    commandId: z.string().min(1).optional(),
  }),
  /** Dispatcher-authored close of one hosted harvest execution. Absence of a
   * matching released fact keeps the execution open for durable settlement;
   * the snapshot purge outcome proves absence from the provider. */
  'harvest.execution.released': z.strictObject({
    execution: z.string().min(1),
    environmentId: z.string().min(1),
    snapshots: z.strictObject({
      outcome: z.enum(['confirmed', 'unknown']),
      deleted: z.number().int().nonnegative().optional(),
      error: z.string().min(1).optional(),
    }),
  }),
  'harvest.step.started': z.strictObject({
    run: z.string().min(1),
    step: harvestStepSchema,
    round: round.optional(),
  }),
  'harvest.step.completed': z.strictObject({
    run: z.string().min(1),
    step: harvestStepSchema,
    outcome: z.enum(['completed', 'approve', 'revise', 'escalate', 'failed']),
    round: round.optional(),
    artifact: artifactRefSchema.optional(),
    detail: z.string().optional(),
  }),
  'harvest.session.native-handle-recorded': z.strictObject({
    run: z.string().min(1),
    session: z.string().min(1),
    handle: nativeSessionHandleSchema,
  }),
  'harvest.session.suspended': z.strictObject({
    run: z.string().min(1),
    session: z.string().min(1),
    cause: z.enum(['shutdown', 'cutover']),
    transcript: artifactRefSchema,
    usage: z
      .strictObject({
        inputTokens: z.number().int().nonnegative(),
        outputTokens: z.number().int().nonnegative(),
        turns: z.number().int().nonnegative(),
      })
      .optional(),
  }),
  'harvest.session.resumed': z.strictObject({
    run: z.string().min(1),
    session: z.string().min(1),
    predecessor: z.string().min(1),
    root: z.string().min(1),
    handle: nativeSessionHandleSchema,
  }),
  'harvest.session.resume-fallback': z.strictObject({
    run: z.string().min(1),
    session: z.string().min(1),
    reason: z.enum([
      'missing-handle',
      'changed-route',
      'unsupported',
      'wrong-runner',
      'wrong-host',
      'wrong-workspace',
      'missing-state',
    ]),
    message: z.string().min(1),
  }),
  'harvest.session.started': z.strictObject({
    continuation: z
      .strictObject({
        predecessor: z.string().min(1),
        root: z.string().min(1),
        handle: nativeSessionHandleSchema.optional(),
        cause: z.enum(['shutdown', 'cutover', 'runner-loss']),
      })
      .optional(),
    run: z.string().min(1),
    session: z.string().min(1),
    role: z.enum(['harvest', 'harvest-review']),
    runner: z.string().min(1),
    model: z.string().optional(),
    /** Optional only so historical repository journals replay without migration. */
    args: z.array(z.string()).optional(),
    account: selectedAccountSchema.optional(),
    step: z.enum(['synthesize', 'review']),
    round,
    /** Stream id this session's live view writes to (SPEC §9, session
     * streams). Optional only so historical journals replay unchanged. */
    stream: z.string().min(1).optional(),
    // Native continuation can try a configured alternate before index zero.
    substitution: z
      .strictObject({
        failed: providerAttemptSchema,
        selectedIndex: z.number().int().nonnegative(),
      })
      .refine((value) => value.selectedIndex !== value.failed.index, {
        message: 'substitution must select a different configured target',
      })
      .optional(),
  }),
  'harvest.session.ended': z.strictObject({
    run: z.string().min(1),
    session: z.string().min(1),
    transcript: artifactRefSchema,
    usage: z.strictObject({
      inputTokens: z.number().int().nonnegative(),
      outputTokens: z.number().int().nonnegative(),
      turns: z.number().int().nonnegative(),
    }),
  }),
  'harvest.proposals.submitted': z.strictObject({
    run: z.string().min(1),
    round,
    artifact: artifactRefSchema,
  }),
  'harvest.review.verdict': z.strictObject({
    run: z.string().min(1),
    round,
    verdict: reviewVerdictKindSchema,
    findings: z.array(findingSchema),
    artifact: artifactRefSchema,
    reason: z.string().optional(),
  }),
  'harvest.proposal.id-reserved': z.strictObject({
    run: z.string().min(1),
    proposalKey: z.string().min(1),
    id: z.uuidv4(),
  }),
  'harvest.proposal.filed': z.strictObject({
    run: z.string().min(1),
    proposalKey: z.string().min(1),
    ticket: ticketRefSchema,
    blockers: harvestBlockerProvenanceSchema.optional(),
  }),
  /** The authoritative committed ledger facts for a successful run. */
  'harvest.completed': z.strictObject({
    run: z.string().min(1),
    dispositions: z.array(harvestDispositionSchema).min(1),
    report: artifactRefSchema,
  }),
  /** Terminal and deliberately consumes the claimed snapshot, preventing an
   * agent/stall/policy escalation from becoming a watch-tick hot loop. */
  'harvest.escalated': z.strictObject({
    run: z.string().min(1),
    source: z.enum(['agent', 'stall', 'policy']),
    reason: z.string().min(1),
    round: round.optional(),
    observations: z.array(occurrenceKeySchema).min(1),
  }),
  /** Infrastructure failure. A non-retrying failure stops the run at a
   * durable boundary for bounded automatic or explicit recovery. */
  'harvest.failed': z.strictObject({
    run: z.string().min(1),
    step: harvestStepSchema,
    round: round.optional(),
    attempt,
    error: z.string().min(1),
    willRetry: z.boolean(),
    providerAttempts: z
      .array(providerAttemptSchema)
      .min(1)
      .refine(
        (attempts) => new Set(attempts.map((attempt) => attempt.index)).size === attempts.length,
        { message: 'provider attempts must name distinct configured targets' },
      )
      .optional(),
  }),
} as const

/** Operator sandbox lifecycle facts (AUT-340, #1223). `provisioning` opens a
 * background provision or resume attempt that `provisioned`/`resumed` or
 * `provision-failed` settles; provision/resume/activity bracket one
 * environment's usable window and rate-limited activity; `refreshed` moves its
 * recorded base head; stopped/closed/released/reset close it. Derived state lives in the pure reducer
 * `processes/sandbox-state.ts`, mirroring harvest execution settlement. */
export const orchestratorSandboxEventPayloadSchemas = {
  /** First use of one operator's environment for this repository, or a
   * post-reset reprovision. Carries the full environment identity, plus the
   * base branch head the fresh provision selected — the publication
   * precondition's reference point (a publish must be a descendant of it).
   * Optional so historical journals replay unchanged. */
  'orchestrator.sandbox.provisioned': z.strictObject({
    operator: z.string().min(1),
    environmentId: z.string().min(1),
    provider: z.string().min(1),
    sessionId: z.string().min(1).optional(),
    workspacePath: z.string().min(1),
    baseSha: z
      .string()
      .regex(/^[0-9a-f]{40,64}$/i)
      .optional(),
  }),
  /** A stopped environment resumed for a later tool call. */
  'orchestrator.sandbox.resumed': z.strictObject({
    operator: z.string().min(1),
    environmentId: z.string().min(1),
    provider: z.string().min(1),
    sessionId: z.string().min(1).optional(),
  }),
  /** Rate-limited activity evidence (at most one per 60 s per environment),
   * the last-evidence input to the dispatcher's idle settlement. */
  'orchestrator.sandbox.activity': z.strictObject({
    operator: z.string().min(1),
    environmentId: z.string().min(1),
  }),
  /** Dispatcher-authored idle stop: the session ended, the snapshot kept. */
  'orchestrator.sandbox.stopped': z.strictObject({
    operator: z.string().min(1),
    environmentId: z.string().min(1),
    reason: z.literal('idle'),
  }),
  /** Full teardown + snapshot purge. Operator-driven (reset, session archive)
   * or dispatcher-authored (closing an orphan's trail whose environment was
   * already absent at idle settlement, or closing the trail of an idle
   * environment whose journaled provider no longer matches the wired provider
   * — both unconfirmed, with the reason recorded in `snapshots.error`). */
  'orchestrator.sandbox.released': z.strictObject({
    operator: z.string().min(1),
    environmentId: z.string().min(1),
    snapshots: z.strictObject({
      outcome: z.enum(['confirmed', 'unknown']),
      deleted: z.number().int().nonnegative().optional(),
      error: z.string().min(1).optional(),
    }),
  }),
  /** Destructive reset marker. The following released/provisioned facts
   * carry the evidence. */
  'orchestrator.sandbox.reset': z.strictObject({
    operator: z.string().min(1),
    environmentId: z.string().min(1),
  }),
  /** One PR-only publication from an operator sandbox: the operator, the
   * delegated orchestrator session when one triggered the tool, the
   * deterministic branch the commit was pushed to, the published commit, and
   * the opened-or-adopted PR. Written after both the push and the forge call
   * succeed; the push-before-fact discipline makes a retry complete the
   * journal rather than re-push. */
  'orchestrator.sandbox.published': z.strictObject({
    operator: z.string().min(1),
    environmentId: z.string().min(1),
    branch: z.string().min(1),
    sha: z.string().regex(/^[0-9a-f]{40,64}$/i),
    session: z.string().min(1).optional(),
    pr: z.strictObject({
      number: z.number().int().positive(),
      url: z.string().min(1),
      headSha: z.string().min(1),
    }),
  }),
  /** `sandbox.open` began provisioning (`kind: 'provision'`) or resuming
   * (`kind: 'resume'`) in the background of the serving process. The
   * environment refuses other tools until `provisioned`/`resumed` or
   * `provision-failed` closes the attempt. */
  'orchestrator.sandbox.provisioning': z.strictObject({
    operator: z.string().min(1),
    environmentId: z.string().min(1),
    provider: z.string().min(1),
    kind: z.enum(['provision', 'resume']),
  }),
  /** A background provision or resume failed. `stage` names where;
   * `message` is the provider's text, redacted of credential values by the
   * service. */
  'orchestrator.sandbox.provision-failed': z.strictObject({
    operator: z.string().min(1),
    environmentId: z.string().min(1),
    stage: z.enum(['checkout', 'setup', 'environment', 'resume', 'provision']),
    message: z.string().min(1),
  }),
  /** Operator-requested close: the environment stopped and its provider
   * capacity released, the checkout kept for a later `sandbox.open`. */
  'orchestrator.sandbox.closed': z.strictObject({
    operator: z.string().min(1),
    environmentId: z.string().min(1),
  }),
  /** A clean checkout fast-forwarded to the current base head. `baseSha`
   * replaces the publication precondition's reference point. */
  'orchestrator.sandbox.refreshed': z.strictObject({
    operator: z.string().min(1),
    environmentId: z.string().min(1),
    baseSha: z.string().regex(/^[0-9a-f]{40,64}$/i),
    headSha: z.string().regex(/^[0-9a-f]{40,64}$/i),
    previousHeadSha: z
      .string()
      .regex(/^[0-9a-f]{40,64}$/i)
      .optional(),
  }),
  /** A refused or failed publication attempt. `stage` names where it stopped
   * (the precondition checks, the push, or the forge PR call); `message` is
   * the provider's or forge's text, redacted of credential values by the
   * service. */
  'orchestrator.sandbox.publish-failed': z.strictObject({
    operator: z.string().min(1),
    environmentId: z.string().min(1),
    stage: z.enum(['checks', 'push', 'pr']),
    message: z.string().min(1),
  }),
} as const

/** The deferred-work carries (`dispatcher.pass-state`'s `deferred`, and the
 * legacy `dispatcher.work-deferred` payload): the builds whose deadline-gated
 * work (a provision, a runner launch the work deadline cut, or a stopped-sandbox
 * recovery step) a bounded invocation deferred for budget. The next tick
 * serves these builds first, re-deriving every decision from fresh build
 * state; it is never authority. An empty list clears it. `instance` names a
 * deadline-cut execution whose exact-holder lease teardown could not
 * settle: the next tick fences it first (step `fence`) or only releases it
 * (step `launch`), and only while that instance still holds the lease.
 * `tickets` names carried ticket-preparation attempts (#1431): an admission
 * intake journaled but did not start because the preparation would not fit
 * before the work deadline, or a preparation the deadline cut. The next
 * tick resumes each attempt first from its durable boundaries; absent when
 * none is carried. `parked` names parked leaves whose slot admission a
 * bounded pass deferred and whose retry did not run (#1435), with the
 * occupancy that pass measured: the next bounded pass decides them first,
 * from that occupancy plus the builds changed since its position, against
 * the latest durable claim demand. Absent when none is carried. `starts`
 * names pending start requests (by request seq, in read order) a bounded
 * pass could not evaluate (#1460): the next bounded pass reads them first
 * within their tier. Absent when none is carried. */
export const deferredWorkSchema = z.strictObject({
  builds: z
    .array(
      z.strictObject({
        slug: z.string().min(1),
        step: z.enum(['provision', 'launch', 'resume', 'fence', 'preserve', 'cleanup']),
        instance: z.string().min(1).optional(),
      }),
    )
    .max(64),
  tickets: z
    .array(z.strictObject({ ticket: ticketRefSchema, attempt: z.string().min(1) }))
    .max(8)
    .optional(),
  parked: z
    .strictObject({
      /** Leaves whose parked admission a bounded pass deferred and did not retry. */
      slugs: z.array(z.string().min(1)).min(1).max(64),
      /** The occupancy the deferring pass measured; absent means none is usable. */
      witness: z
        .strictObject({
          /** Repository change position taken before that measurement. */
          position: z.string().min(1),
          /** Builds holding a slot then. */
          holders: z.array(z.string().min(1)).max(256),
          /** Builds requesting a slot then, with their level. */
          waiters: z
            .array(z.strictObject({ slug: z.string().min(1), level: buildLevelSchema }))
            .max(64),
          /** Open nodes whose slot state can change without an event on
           * the node (`nodeSlotTimeDependent`); the next pass re-reads them. */
          volatile: z.array(z.string().min(1)).max(64),
        })
        .optional(),
    })
    .optional(),
  /** Pending start requests a bounded pass could not evaluate; the next
   * bounded pass reads them first within their tier (#1460). */
  starts: z.array(z.number().int().positive()).min(1).max(8).optional(),
})
/** Where each rotated loop of a bounded pass continues on the next pass: the
 * key of the last item it started. Never authority; every visit re-derives
 * its decision from fresh state. All keys are retired: kept so historical
 * facts still replay, never used for live scheduling. */
export const passCursorsSchema = z.strictObject({
  executions: z.string().min(1).optional(),
  harvest: z.string().min(1).optional(),
  sandboxes: z.string().min(1).optional(),
  janitor: z.string().min(1).optional(),
  handbacks: z.string().min(1).optional(),
  dispatches: z.string().min(1).optional(),
  resume: z.string().min(1).optional(),
  sweep: z.string().min(1).optional(),
})
/** Most janitor visits one `dispatcher.pass-state` names as pending, and
 * as retried; an overflow becomes an owed sweep, never a dropped visit (#1493). */
export const MAX_PASS_STATE_PENDING = 10_000
const owedSlugsSchema = z.array(z.string().min(1)).min(1).max(MAX_PASS_STATE_PENDING)
/** A canonical unsigned decimal change position (see `store/build-feed`). */
const changePositionSchema = z.string().regex(/^(0|[1-9][0-9]*)$/)

export const dispatcherStatusEventPayloadSchemas = {
  /** A latest-only scheduling hint written by earlier releases: the
   * deferred-work carries (`deferredWorkSchema`). This release writes them in
   * `dispatcher.pass-state` and reads this type only to seed that fact once. */
  'dispatcher.work-deferred': deferredWorkSchema,
  /** A latest-only scheduling hint written by earlier releases: the rotated
   * loops' positions (`passCursorsSchema`). An empty `cursors` object clears
   * every position. Read only to seed `dispatcher.pass-state` once. */
  'dispatcher.pass-cursors': z.strictObject({ cursors: passCursorsSchema }),
  /** The dispatcher's one latest-only pass-state fact (#1493, RFC 0008 §5.4),
   * replacing `dispatcher.work-deferred` and `dispatcher.pass-cursors`.
   * Advisory, never authority: every visit re-derives its decision from
   * fresh build state. A pass writes it at most once, only when it changed.
   *
   * `watermark` is the wake head the last pass that reached the janitor
   * consumed; `repositoryWakeSeq` the latest repository wake fact it handled;
   * `backstopAt` when it last started a sweep over every work build.
   * `pending` names janitor visits an earlier pass owed and did not start,
   * in serving order, and `retry` the visits it started and did not finish,
   * served after every other selected build so a visit that keeps running
   * into the deadline never starves the rest; `sweep` an owed sweep over every work build whose slug
   * sorts after `after` (absent: all of them), which records a full pass or
   * backstop losslessly in constant size. `safetyPolls` holds the next forge
   * safety poll of builds polled on an interval and, as `seq`, the build's
   * `lastSeq` at the start of its latest finished janitor visit: where the
   * unannounced-change check reads from (#1509). `deferred` carries the
   * deferred-work payload unchanged. `cursors` accepts historical positions
   * but canonical state emits an empty object. `owed` names, per loop of
   * `OWED_PASS_PARTS`, the candidates a bounded pass listed and did not
   * reach, which the next bounded pass serves first (#1510). */
  'dispatcher.pass-state': z.strictObject({
    watermark: changePositionSchema.optional(),
    repositoryWakeSeq: z.number().int().nonnegative().optional(),
    backstopAt: z.iso.datetime().optional(),
    /** When open ticket waits were last checked against the ticket source on
     * the ticket-scan cadence (#1495). Absent when no build has an open wait. */
    waitsCheckedAt: z.iso.datetime().optional(),
    pending: z.array(z.string().min(1)).max(MAX_PASS_STATE_PENDING),
    retry: z.array(z.string().min(1)).min(1).max(MAX_PASS_STATE_PENDING).optional(),
    sweep: z.strictObject({ after: z.string().min(1).optional() }).optional(),
    safetyPolls: z
      .array(
        z.strictObject({
          slug: z.string().min(1),
          at: z.iso.datetime(),
          seq: z.number().int().nonnegative().optional(),
        }),
      )
      .max(MAX_PASS_STATE_PENDING)
      .optional(),
    /** Per-place pending work cut by a place limit or the work deadline (#1495),
     * served first in its place on the next bounded pass. */
    placePending: z
      .strictObject({
        storeSettlement: z
          .array(
            z.strictObject({
              slug: z.string().min(1),
              instance: z.string().min(1).optional(),
            }),
          )
          .min(1)
          .max(MAX_DEFERRED_WORK)
          .optional(),
        continuations: z
          .array(
            z.strictObject({
              slug: z.string().min(1),
              step: z
                .enum(['provision', 'launch', 'resume', 'fence', 'preserve', 'cleanup'])
                .optional(),
              instance: z.string().min(1).optional(),
            }),
          )
          .min(1)
          .max(MAX_DEFERRED_WORK)
          .optional(),
        settlement: z
          .array(
            z.strictObject({
              kind: z.enum(['execution', 'harvest', 'sandbox', 'handback']),
              id: z.string().min(1),
              step: z.enum(['resume', 'fence', 'preserve', 'cleanup']).optional(),
            }),
          )
          .min(1)
          .max(MAX_PASS_STATE_PENDING)
          .optional(),
        waits: z.array(z.string().min(1)).min(1).max(MAX_PASS_STATE_PENDING).optional(),
        woken: z.array(z.string().min(1)).min(1).max(MAX_PASS_STATE_PENDING).optional(),
      })
      .optional(),
    /** Carried ticket-preparation attempts (#1431), resumed in the floor. */
    tickets: z
      .array(z.strictObject({ ticket: ticketRefSchema, attempt: z.string().min(1) }))
      .min(1)
      .max(8)
      .optional(),
    /** Carried parked admissions (#1435), decided in the floor. */
    parked: deferredWorkSchema.shape.parked,
    /** Carried start requests (#1460), read first within their tier. */
    starts: deferredWorkSchema.shape.starts,
    /** Legacy deferred-work container (replay only; retired by #1495). */
    deferred: deferredWorkSchema.optional(),
    /** Legacy pass cursors (replay only; retired by #1495). */
    cursors: passCursorsSchema.omit({ janitor: true }).optional(),
    /** Legacy per-loop owed suffixes (replay only; retired by #1495). */
    owed: z
      .strictObject({
        executions: owedSlugsSchema.optional(),
        sweep: owedSlugsSchema.optional(),
        harvest: owedSlugsSchema.optional(),
        sandboxes: owedSlugsSchema.optional(),
        handbacks: owedSlugsSchema.optional(),
        dispatches: owedSlugsSchema.optional(),
        resume: owedSlugsSchema.optional(),
      })
      .optional(),
    /** Hosted ticket-identity coverage (#1520): the source and recorded
     * migration count it was earned under, and `covered` once one drained
     * janitor sweep projected every open hosted build's identity. */
    identity: z
      .strictObject({
        source: z.string().trim().min(1),
        migrations: z.number().int().nonnegative(),
        covered: z.literal(true).optional(),
      })
      .optional(),
  }),
  /** The dispatcher claimed today's webhook ping (SPEC §8.10). Appended
   * before any forge call, so a ping follows only a durable reservation; the
   * envelope `ts` is the reservation time. Latest-only and advisory. */
  'dispatcher.webhook-ping-reserved': z.strictObject({ forge: z.string().min(1) }),
  /** Completed ticket-source measurement, independent of dispatcher runs. */
  'dispatcher.ticket-scan-completed': z.strictObject({
    startedAt: z.iso.datetime(),
    readinessFingerprint: z.string().min(1),
    criteriaFingerprint: z.string().min(1),
    mode: z.enum(['admission', 'observation']),
    queued: z.number().int().nonnegative(),
    invalidTickets: z.number().int().nonnegative(),
    ticketDiagnostics: boundedDiagnostics,
    dependencyBlocked: z.number().int().nonnegative(),
    dependencyDiagnostics: boundedDiagnostics,
    creationWithheld: z.number().int().nonnegative(),
    creationDiagnostics: boundedDiagnostics,
    /** Urgent non-node ready tickets that passed every intake gate except
     * capacity in this admission scan; omitted when none. */
    urgentWaiting: z.number().int().positive().optional(),
    /** High non-node ready tickets that passed every intake gate except
     * capacity, counted only while lower-level work waits; omitted when none. */
    highWaiting: z.number().int().positive().optional(),
    /** Normal non-node ready tickets that passed every intake gate except
     * capacity, counted only while low work waits; omitted when none. */
    normalWaiting: z.number().int().positive().optional(),
  }),
  /** A terminal frontend follows exactly one run. The referenced artifact is
   * the composed Config the kernel is actually using, never an on-disk guess. */
  'dispatcher.upgrade-target-resolved': z.strictObject({
    run: dispatchRun,
    lineage: z.string().min(1),
    target: upgradeTargetSchema,
  }),
  'dispatcher.target-prepared': handoffSchema,
  'dispatcher.yield-requested': handoffSchema.extend({
    successor: dispatchRun,
    mode: z.enum(['drain', 'cutover']),
    evidence: z.string().min(1),
  }),
  'dispatcher.terminal-released': handoffSchema,
  'dispatcher.takeover': handoffSchema.extend({ successor: dispatchRun }),
  'dispatcher.drain-settled': handoffSchema.extend({
    slug: z.string().min(1),
    instance: z.string().min(1),
    outcome: z.enum(['drained', 'suspended', 'unknown']),
  }),
  'dispatcher.drain-deadline': handoffSchema.extend({ deadline: z.iso.datetime() }),
  'account.credentials-unavailable': selectedAccountSchema.extend({
    source: z.enum(['environment', 'project-secrets']),
    remedy: z.string().min(1).max(4096),
  }),
  'account.credentials-recovered': z.strictObject({ name: z.string().min(1) }),
  'dispatcher.upgrade-detected': upgradeIdentitySchema,
  'dispatcher.upgrade-failed': upgradeIdentitySchema.extend({ reason: z.string().min(1) }),
  'dispatcher.runtime-rolled-back': z.strictObject({
    correlation: dispatchRun,
    run: dispatchRun,
    lineage: dispatchRun,
    predecessor: dispatchRun,
    successor: dispatchRun,
    handoff: dispatchRun,
    takeoverAt: z.iso.datetime(),
    failures: z.literal(3),
    failed: runtimeIdentitySchema,
    restored: runtimeIdentitySchema,
    failedRoot: z.string().min(1),
    restoredRoot: z.string().min(1),
    target: upgradeTargetSchema,
    reason: z.string().min(1),
  }),
  'dispatcher.rollback-hold-cleared': z.strictObject({
    correlation: dispatchRun,
    run: dispatchRun,
    lineage: dispatchRun,
    target: upgradeTargetSchema,
  }),
  'dispatcher.handoff-started': handoffSchema.extend({
    remoteBuilds: z
      .array(
        z.strictObject({
          slug: z.string().min(1),
          instance: z.string().min(1),
          runtime: runtimeIdentitySchema.optional(),
        }),
      )
      .optional(),
    successor: dispatchRun.optional(),
    mode: z.enum(['drain', 'cutover']).optional(),
    startedAt: z.iso.datetime().optional(),
    deadline: z.iso.datetime().optional(),
    builds: z
      .array(z.strictObject({ slug: z.string().min(1), instance: z.string().min(1) }))
      .optional(),
  }),
  'dispatcher.handoff-completed': handoffSchema.extend({
    successor: dispatchRun,
    mode: z.enum(['drain', 'cutover']).optional(),
    startedAt: z.iso.datetime().optional(),
    endedAt: z.iso.datetime().optional(),
    drained: z.number().int().nonnegative().optional(),
    suspended: z.number().int().nonnegative().optional(),
  }),
  'dispatcher.runtime-recorded': z.strictObject({
    run: dispatchRun,
    startedSeq: z.number().int().positive(),
    runtime: runtimeIdentitySchema,
  }),
  'dispatcher.run-started': z.strictObject({
    run: dispatchRun,
    lineage: dispatchRun.optional(),
    pid: z.number().int().positive(),
    host: z.string().trim().min(1).optional(),
    effectiveConfig: artifactRefSchema,
    /** Startup configuration warnings: role keys, plus forge capability gaps
     * such as missing cross-store branch protection. */
    roleWarnings: boundedDiagnostics,
  }),
  'dispatcher.stop-requested': z.strictObject({ run: dispatchRun, signal: z.string().min(1) }),
  'dispatcher.run-stopped': z.strictObject({
    run: dispatchRun,
    outcome: z.enum(['normal', 'abnormal', 'forced']),
    exitCode: z.number().int().nullable().optional(),
    signal: z.string().min(1).optional(),
    error: z.string().min(1).optional(),
    /** Optional clean-stop reason. Supersession is a normal exit (exit 0)
     * with this reason — never a new outcome value — so historical consumers
     * keep reading a clean stop. */
    reason: z.enum(['superseded']).optional(),
  }),
  /** Durable record that this invocation found the repository held by another
   * supervisor and performed no claims, launches, or publications. */
  'dispatcher.tick-yielded': z.strictObject({
    run: dispatchRun.optional(),
    holder: z.string().min(1),
  }),
  'dispatcher.forge-readiness-failed': z.strictObject({
    run: dispatchRun,
    forge: z.string().min(1),
    rootBranch: z.string().min(1),
    check: z.enum(readinessFailureKeys),
    detail: z.string().min(1),
    remediation: z.string().min(1),
  }),
  'dispatcher.config-rejected': z.strictObject({ run: dispatchRun, error: z.string().min(1) }),
  'dispatcher.config-publication-failed': z.strictObject({
    run: dispatchRun,
    error: z.string().min(1),
  }),
  /** Recorded boundaries of meaningful turns. The repository tick observation
   * protects active work from forced stop while these facts are buffered. */
  'dispatcher.tick-started': z.strictObject({
    run: dispatchRun,
    startedAt: z.iso.datetime().optional(),
  }),
  'dispatcher.tick-completed': z.strictObject({
    run: dispatchRun,
    queued: z.number().int().nonnegative(),
    /** Replay-only compatibility for journals written while the isolated
     * dispatcher child transported a display sample in its tick fact. */
    observations: z.number().int().nonnegative().optional(),
    /** Display-only standing count of the configured triage state, sampled
     * only for interactive dashboards; absent means unknown. */
    triage: z.number().int().nonnegative().optional(),
    counters: tickCountersSchema,
    blockedDiagnostics: boundedDiagnostics.optional(),
    janitorDiagnostics: boundedDiagnostics,
    ticketDiagnostics: boundedDiagnostics,
    creationDiagnostics: boundedDiagnostics.optional(),
    dependencyDiagnostics: boundedDiagnostics,
  }),
  'dispatcher.tick-failed': z.strictObject({ run: dispatchRun, error: z.string().min(1) }),
  'dispatcher.runner-settled': z.strictObject({
    run: dispatchRun,
    slug: z.string().min(1),
    outcome: z.enum(['parked', 'lease-held', 'launch-failed', 'failed', 'relaunch']),
    status: z.string().min(1).optional(),
    error: z.string().min(1).optional(),
  }),
  /** A clean remote guest exit whose only cause is an unsettled PR-summary
   * request; routine, never a warning. */
  'dispatcher.summary-handoff': z.strictObject({
    run: dispatchRun,
    slug: z.string().min(1),
    status: z.string().min(1).optional(),
  }),
  'dispatcher.harvest-runner-failed': z.strictObject({
    run: dispatchRun,
    error: z.string().min(1),
  }),
  /** Newer published release discovered by the private kernel. Keeping this
   * run-correlated makes the release courtesy available to Store-only UIs. */
  'dispatcher.upgrade-available': z.strictObject({
    run: dispatchRun,
    version: z.string().min(1),
  }),
  /** Durable acknowledgement text for controls whose exact bulk result is not
   * otherwise one event. It is presentation-neutral operator evidence. */
  'dispatcher.operator-reported': z.strictObject({
    run: dispatchRun,
    level: z.enum(['info', 'warning']),
    message: z.string().min(1),
  }),
} as const

export const dispatcherSettingEventPayloadSchemas = {
  /** Accepted main-checkout config revision. The exact TOML is deposited in
   * the repository artifact stream atomically with this fact. Historical
   * events omit run/effectiveConfig and remain replayable. */
  'dispatcher.config-reloaded': z.strictObject({
    artifact: artifactRefSchema,
    restartRequired: restartRequiredConfigPathsSchema,
    effectiveChanged: z.boolean(),
    run: dispatchRun.optional(),
    effectiveConfig: artifactRefSchema.optional(),
    /** Same startup warnings as `dispatcher.run-started`, re-derived on reload. */
    roleWarnings: boundedDiagnostics.optional(),
  }),
  /** Current repository-wide intake gate sampled by every dispatcher tick. */
  'dispatcher.intake-set': dispatcherSetting,
  /** Repository-wide quiescence flag: pause-all sets it, resume-all clears it,
   * and while it is set no dispatcher tick attaches a runner to a queued build.
   * Deliberately independent of intake — intake governs new ticket intake, and
   * an operator who only turns intake off is declining new work, not disowning
   * work the repository has already accepted. */
  'dispatcher.pause-set': setting,
  /** Claim-time auto-merge default sampled by every dispatcher tick. */
  'dispatcher.auto-merge-default-set': dispatcherSetting,
} as const

const ticketSourceCondition = {
  source: z.string().min(1),
  operation: z.enum(['ready-scan', 'dependency-check']),
  message: z.string().min(1),
}
export const ticketSourceHealthEventPayloadSchemas = {
  /** An existing listing-limit episode also encountered a limited dependency
   * read. Strengthens recovery evidence without closing or reopening it. */
  'dispatcher.ticket-source-dependency-limited': z.strictObject({ source: z.string().min(1) }),
  'dispatcher.ticket-source-degraded': z.discriminatedUnion('cause', [
    z.strictObject({
      ...ticketSourceCondition,
      cause: z.literal('rate-limited'),
      resetAt: z.iso.datetime(),
    }),
    z.strictObject({ ...ticketSourceCondition, cause: z.literal('ready-scan-failed') }),
  ]),
  'dispatcher.ticket-source-recovered': z.strictObject({
    source: z.string().min(1),
    cause: z.enum(['rate-limited', 'ready-scan-failed']),
    operation: z.enum(['ready-scan', 'dependency-check']),
  }),
} as const

const presenceSha = z.string().regex(/^(?:[0-9a-f]{40}|[0-9a-f]{64})$/)
const presenceIdentity = z
  .string()
  .regex(/^(?:build:[a-z0-9][a-z0-9-]*|foreign:[0-9a-f]{40}(?:[0-9a-f]{24})?)$/)
const presenceBuild = z.templateLiteral(['build:', z.string().regex(/^[a-z0-9][a-z0-9-]*$/)])
const sortedUnique = <T extends z.ZodType<string>>(item: T, name: string) =>
  z
    .array(item)
    .refine(
      (ids) => ids.every((id, index) => index === 0 || ids[index - 1]! < id),
      `${name} must be sorted and unique`,
    )

/** Historical v1 full-history witness. Still decoded, no longer written. */
const presenceWitnessSchema = z.strictObject({
  version: z.literal(1),
  commits: sortedUnique(presenceSha, 'commits'),
  identities: sortedUnique(presenceBuild, 'identities'),
})

/** Query-scoped probe: only the proof closure of `questions` is recorded. */
const presenceProbeSchema = z
  .strictObject({
    version: z.literal(1),
    questions: sortedUnique(presenceIdentity, 'questions'),
    commits: sortedUnique(presenceSha, 'commits'),
    reachable: sortedUnique(presenceSha, 'reachable'),
    builds: sortedUnique(presenceBuild, 'builds'),
    trailers: sortedUnique(presenceBuild, 'trailers'),
  })
  .superRefine((probe, ctx) => {
    const commits = new Set(probe.commits)
    if (!probe.reachable.every((sha) => commits.has(sha)))
      ctx.addIssue({ code: 'custom', path: ['reachable'], message: 'reachable must be tested' })
    const builds = new Set<string>(probe.builds)
    if (!probe.trailers.every((id) => builds.has(id)))
      ctx.addIssue({ code: 'custom', path: ['trailers'], message: 'trailers must be tested' })
  })

/** Head-bound admission evidence. New observations carry a query-scoped
 * `probe`, so payload size is bounded by the queried proof closure rather
 * than the destination's history; `witness` is historical v1 evidence.
 * Historical observations remain append-only. */
export const changePresenceEventPayloadSchemas = {
  'change-presence.observed': z
    .strictObject({
      witness: presenceWitnessSchema.optional(),
      probe: presenceProbeSchema.optional(),
      branch: z.string().min(1),
      destination: z.string().min(1),
      head: presenceSha,
      evidence: z.string().min(1),
      identities: sortedUnique(presenceIdentity, 'identities'),
    })
    .superRefine((payload, ctx) => {
      if (!payload.probe) return
      const questions = new Set<string>(payload.probe.questions)
      if (!payload.identities.every((id) => questions.has(id)))
        ctx.addIssue({
          code: 'custom',
          path: ['identities'],
          message: 'identities must be probe questions',
        })
    }),
} as const

export const forgeHealthEventPayloadSchemas = {
  'dispatcher.forge-degraded': z.strictObject({
    forge: z.string().min(1),
    message: z.string().min(1),
    resetAt: z.iso.datetime(),
    firstFailureAt: z.iso.datetime(),
    /** Written while this forge's degradation episode was active, extending
     * its reset; not a new episode. */
    continued: z.literal(true).optional(),
  }),
  'dispatcher.forge-recovered': z.strictObject({
    forge: z.string().min(1),
    reason: z.string().trim().min(1).optional(),
  }),
  /** A rate limit that does not belong to the dispatcher's credential: an
   * unauthenticated request, or a limit seen by a build runner or phase
   * session. Advisory attention; it never pauses repository forge work. */
  'forge.credential-limited': z.strictObject({
    forge: z.string().min(1),
    process: z.string().min(1).max(200),
    credential: z.enum(['unauthenticated', 'process']),
    missingCredential: z.string().min(1).max(1000).optional(),
    message: z.string().min(1).max(2000),
    resetAt: z.iso.datetime(),
  }),
} as const

/** The hosted webhook endpoint verified a forge delivery or ping for this
 * repository (SPEC §8.10). Its envelope `ts` is the delivery's receipt time;
 * delivery health and hook registration read the latest one. Quiet: a ping
 * must never force a dispatch pass. */
export const forgeWebhookEventPayloadSchemas = {
  'forge.webhook-received': z.strictObject({
    forge: z.enum(['github']),
    /** The forge's event name (`X-GitHub-Event`), `ping` included. */
    event: z.string().min(1).max(100),
    /** The forge's delivery id (`X-GitHub-Delivery`). */
    deliveryId: z.string().min(1).max(200),
  }),
} as const

/** The forge changes a safety poll can observe without a matching
 * `forge.signaled` (SPEC §12 "Forge safety poll and webhook delivery health"). */
export const FORGE_CHANGE_KINDS = ['merge', 'pr-check', 'target', 'ticket-target'] as const
const forgeChangeKinds = z.array(z.enum(FORGE_CHANGE_KINDS)).min(1).max(FORGE_CHANGE_KINDS.length)
const unannouncedChangeSchema = z.strictObject({
  slug: z.string().min(1),
  changes: forgeChangeKinds,
  /** The `forge.webhook-unannounced` envelope `ts`. */
  at: z.iso.datetime(),
})

/** Webhook delivery health (SPEC §12, #1509). Dispatcher-written, advisory
 * and quiet: a reader that ignores them only safety-polls every pass. One
 * `forge.webhook-degraded` opens the repository condition and one
 * `forge.webhook-recovered` closes it, so a fresh process sees it without
 * re-reporting it. */
export const forgeWebhookHealthEventPayloadSchemas = {
  /** A safety-poll visit observed forge changes no matching `forge.signaled`
   * announced since the build's previous visit; `changes` lists only those. */
  'forge.webhook-unannounced': z.strictObject({
    forge: z.enum(['github']),
    slug: z.string().min(1),
    changes: forgeChangeKinds,
  }),
  /** The threshold of unannounced changes within its window was reached: the
   * forge safety poll reverts to every pass until delivery is verified again. */
  'forge.webhook-degraded': z.strictObject({
    forge: z.enum(['github']),
    unannounced: z.array(unannouncedChangeSchema).min(1).max(3),
  }),
  /** A delivery received after the degradation's hold verified delivery again. */
  'forge.webhook-recovered': z.strictObject({
    forge: z.enum(['github']),
    deliveryId: z.string().min(1).max(200),
    event: z.string().min(1).max(100),
  }),
} as const

/** The dispatcher could not execute Git for kernel-side node work. One event
 * opens the repository condition and one closes it; node janitors defer while
 * it is active instead of each recording failed attempts. */
export const kernelGitHealthEventPayloadSchemas = {
  'dispatcher.kernel-git-unavailable': z.strictObject({
    executable: z.string().min(1),
    detail: z.string().min(1).max(1_000),
  }),
  'dispatcher.kernel-git-recovered': z.strictObject({
    executable: z.string().min(1),
  }),
} as const

/** Open-PR dispatch backpressure (§12 Intake order). One event engages it
 * and one clears it, recorded only on transitions; the engaged fact is the
 * hysteresis memory that keeps normal intake paused until the open root PR
 * count drains to the resume watermark. */
export const openPrBackpressureEventPayloadSchemas = {
  'dispatcher.open-pr-backpressure-engaged': z.strictObject({
    openPrs: z.number().int().nonnegative(),
    maxOpenPrs: z.number().int().positive(),
    resumeOpenPrs: z.number().int().nonnegative(),
    excludeHeld: z.boolean(),
  }),
  'dispatcher.open-pr-backpressure-cleared': z.strictObject({
    openPrs: z.number().int().nonnegative(),
    /** `drained`: the count reached the resume watermark; `disabled`: the
     * policy no longer configures `maxOpenPrs`. */
    reason: z.enum(['drained', 'disabled']),
  }),
} as const

/** Configured hook delivery health (§16.1 `[hooks]`). Advisory attention only:
 * no reducer consumes these and no decision path reads them. */
const hookName = z.string().regex(/^(?!\.{1,2}$)[A-Za-z0-9._-]+$/)
export const hookEventPayloadSchemas = {
  /** A hook has been failing continuously for the attention threshold; once per episode. */
  'hook.failing': z.strictObject({
    hook: hookName,
    since: z.iso.datetime(),
    attempts: z.number().int().min(1),
    error: z.string().min(1).max(1_000),
    /** The id of the record the hook keeps failing on. */
    record: z.string().min(1),
  }),
  /** The first success after a reported failure episode. */
  'hook.recovered': z.strictObject({
    hook: hookName,
    since: z.iso.datetime(),
    attempts: z.number().int().min(1),
  }),
  /** History the hook could no longer retrieve, or a build announcement it
   * could not resolve; the hook resumed past it. Never silent. */
  'hook.skipped': z.strictObject({
    hook: hookName,
    reason: z.string().min(1).max(1_000),
    ranges: z
      .array(
        z.strictObject({
          stream: z.string().min(1),
          after: z.number().int().min(0),
          through: z.number().int().min(0),
        }),
      )
      .max(1_000),
  }),
} as const

export const ticketMigrationEventPayloadSchemas = {
  'tickets.migration-recorded': z
    .strictObject({
      identity: z.string().min(1),
      from: z.string().regex(/^[a-z][a-z0-9-]*$/),
      to: z.string().regex(/^[a-z][a-z0-9-]*$/),
      mapping: z.record(z.string().min(1), z.string().min(1)),
    })
    .superRefine((value, ctx) => {
      if (
        value.from === value.to &&
        Object.entries(value.mapping).some(([id, next]) => id !== next)
      )
        ctx.addIssue({ code: 'custom', message: 'migration sources must differ' })
      if (new Set(Object.values(value.mapping)).size !== Object.keys(value.mapping).length)
        ctx.addIssue({ code: 'custom', message: 'duplicate destination ticket id' })
    }),
} as const

/** Durable claim-to-build preparation boundaries, independent of build streams. */
const preparationIdentity = {
  attempt: z.string().min(1),
  ticket: ticketRefSchema,
}
export const ticketPreparationEventPayloadSchemas = {
  /** An admitted ticket's preparation attempt. It may be appended again for
   * the same attempt, without `claimDeferred`, immediately before a carried
   * claim is made: the later event supersedes the earlier one, and from then
   * on recovery treats the claim as possibly applied. */
  'ticket-preparation.intended': z.strictObject({
    ...preparationIdentity,
    readyState: z.string().min(1),
    claimedState: z.string().min(1),
    /** The bounded invocation's work deadline, written only by a bounded
     * pass. Recovery tells a preparation that deadline interrupted (no
     * failure recorded) from a failed one, and resumes it instead of
     * handing it back. */
    workDeadlineAt: z.string().datetime().optional(),
    /** Intake admitted the ticket but made no claim call: the preparation
     * would not fit before the work deadline. The next pass claims it. */
    claimDeferred: z.literal(true).optional(),
    /** The build level admission decided, written beside `workDeadlineAt`:
     * a non-manual start request's own level, otherwise the ticket's claim
     * tier. A carried attempt resumes with it, so its build keeps the level
     * it was admitted at even after its start request settles. */
    level: z.enum(['urgent', 'high', 'normal', 'low']).optional(),
  }),
  'ticket-preparation.claimed': z.strictObject(preparationIdentity),
  'ticket-preparation.creation-selected': z.strictObject({
    ...preparationIdentity,
    slug: z.string().min(1),
    // Additive: present only when the store attested keyed creation, so
    // recovery can point-read the canonical slug this key derives.
    creationKey: z.string().regex(CREATION_KEY).optional(),
  }),
  'ticket-preparation.failed': z.strictObject({
    ...preparationIdentity,
    stage: z.string().min(1),
    claimed: z.boolean(),
    handback: z.string().min(1),
    error: z.string().min(1).max(4000),
  }),
  'ticket-preparation.recovery-failed': z.strictObject({
    ...preparationIdentity,
    claimed: z.boolean().optional(),
    preparationError: z.string().min(1).max(4000).optional(),
    handback: z.string().min(1).optional(),
    error: z.string().min(1).max(4000),
    retryAt: z.string().datetime(),
  }),
  'ticket-preparation.handback-selected': z.strictObject({
    ...preparationIdentity,
    state: z.string().min(1),
    /** Spec-standard parts a bounce found missing, for its hand-back report. */
    missing: handbackReport.missing,
  }),
  'ticket-preparation.resolved': z.strictObject({
    ...preparationIdentity,
    outcome: z.enum(['lost-claim', 'handed-back', 'bounced', 'owned', 'abandoned']),
    reason: z.string().min(1).max(4000).optional(),
    /** Written only for `abandoned`: the claim certainty known at resolution. */
    claimed: z.boolean().optional(),
  }),
}

/** Operator-visible ticket hand-backs. Each identity (`build`, or a
 * preparation `attempt`) reports once; the dispatcher appends the report only
 * after the ticket move is committed, so a watcher may move the ticket on it. */
export const ticketHandbackEventPayloadSchemas = {
  /** A dispatcher returned a claimed or ready ticket, not as completion. */
  'ticket.handed-back': z
    .strictObject({
      /** The ref actually moved (its current id after any migration). */
      ticket: ticketRefSchema,
      build: z.string().min(1).optional(),
      attempt: z.string().min(1).optional(),
      cause: handbackCauseSchema,
      /** The backend state name the ticket was moved to. */
      state: z.string().min(1),
      ...handbackReport,
    })
    .superRefine((value, ctx) => {
      if ((value.build === undefined) === (value.attempt === undefined))
        ctx.addIssue({ code: 'custom', message: 'exactly one of build or attempt is required' })
    }),
  /** Settles a build hand-back identity once the build is complete. */
  'ticket.handback-settled': z.strictObject({ build: z.string().min(1) }),
}

/** Outcomes a dispatcher records when it settles an operator's single-ticket
 * start request. `started` and `already-building` name the build. */
export const ticketStartOutcomeSchema = z.enum([
  'started',
  'already-building',
  'blocked',
  'invalid',
  'missing',
  'not-ready',
  'terminal',
  'claim-refused',
])
export type TicketStartOutcome = z.infer<typeof ticketStartOutcomeSchema>

/** A start request's persisted slot-admission tier (SPEC §12). `manual` is
 * admission-only: a build started by a manual request takes its ticket's
 * level, by any other request the request's. High and low tiers persist as
 * `normal` refined by the event's `level` key (#1354), so an older reader
 * sees a normal start. */
export const ticketStartPrioritySchema = z.enum(['manual', 'urgent', 'normal'])
const startLevel = z.enum(['high', 'low']).optional()
export type TicketStartPriority = z.infer<typeof ticketStartPrioritySchema>

const startRequest = z.number().int().positive()
const nonblank = z.string().trim().min(1)

/** Operator single-ticket start requests (AUT-1293). A request names one
 * canonical ticket and its admission tier; the running dispatcher admits it
 * through the ordinary gates on its next tick with a free slot in that tier,
 * whether or not intake is on, and settles it exactly once. A request for a
 * pending ticket with another priority updates the pending request's tier.
 * `request` is the first requested event's seq. */
export const ticketStartEventPayloadSchemas = {
  'ticket.start-requested': z.strictObject({
    ticket: ticketRefSchema,
    priority: ticketStartPrioritySchema,
    level: startLevel,
  }),
  'ticket.start-cancelled': z.strictObject({ request: startRequest, ticket: ticketRefSchema }),
  'ticket.start-settled': z
    .strictObject({
      request: startRequest,
      ticket: ticketRefSchema,
      priority: ticketStartPrioritySchema,
      level: startLevel,
      outcome: ticketStartOutcomeSchema,
      slug: z.string().min(1).optional(),
      detail: nonblank.max(2000).optional(),
    })
    .superRefine((value, ctx) => {
      const named = value.outcome === 'started' || value.outcome === 'already-building'
      if (named !== (value.slug !== undefined))
        ctx.addIssue({
          code: 'custom',
          message: 'slug is required for started and already-building, and only for them',
        })
    }),
  /** Canonical identities of hosted active builds whose recorded ticket ref
   * may be a legacy alias, resolved once per build. `released` prunes builds
   * the writer saw were no longer non-terminal. A derived cache. */
  'ticket.identity-recorded': z
    .strictObject({
      identities: z
        .array(z.strictObject({ build: nonblank, recorded: nonblank, canonical: nonblank }))
        .max(16),
      released: z.array(nonblank).max(256).optional(),
    })
    .superRefine((value, ctx) => {
      if (value.identities.length === 0 && (value.released?.length ?? 0) === 0)
        ctx.addIssue({ code: 'custom', message: 'identities or released must be nonempty' })
    }),
}

export const dispatchPlacementFactSchema = z.discriminatedUnion('hosted', [
  z.strictObject({
    hosted: z.literal(true),
    origin: z
      .string()
      .url()
      .refine((value) => {
        try {
          const url = new URL(value)
          return (
            ['http:', 'https:'].includes(url.protocol) &&
            url.origin === value &&
            !url.username &&
            !url.password
          )
        } catch {
          return false
        }
      }, 'expected a public http(s) origin'),
  }),
  z.strictObject({ hosted: z.literal(false) }),
])
export type DispatchPlacementFact = z.infer<typeof dispatchPlacementFactSchema>

export const repositoryEventPayloadSchemas = {
  'dispatcher.placement-set': dispatchPlacementFactSchema,
  ...ticketPreparationEventPayloadSchemas,
  ...ticketHandbackEventPayloadSchemas,
  ...ticketStartEventPayloadSchemas,
  ...ticketMigrationEventPayloadSchemas,
  ...forgeHealthEventPayloadSchemas,
  ...forgeWebhookEventPayloadSchemas,
  ...forgeWebhookHealthEventPayloadSchemas,
  ...kernelGitHealthEventPayloadSchemas,
  ...openPrBackpressureEventPayloadSchemas,
  ...hookEventPayloadSchemas,
  ...changePresenceEventPayloadSchemas,
  ...ticketSourceHealthEventPayloadSchemas,
  ...harvestEventPayloadSchemas,
  ...orchestratorSandboxEventPayloadSchemas,
  ...dispatcherStatusEventPayloadSchemas,
  ...dispatcherSettingEventPayloadSchemas,
} as const

export type RepositoryEventType = keyof typeof repositoryEventPayloadSchemas
export const REPOSITORY_EVENT_TYPES = Object.keys(
  repositoryEventPayloadSchemas,
) as RepositoryEventType[]

export type RepositoryEventPayload<T extends RepositoryEventType> = z.infer<
  (typeof repositoryEventPayloadSchemas)[T]
>

export interface RepositoryEventEnvelope<T extends RepositoryEventType = RepositoryEventType> {
  compatibility?: CompatibilityMetadata
  repo: string
  seq: number
  ts: string
  actor: Actor
  type: T
  payload: RepositoryEventPayload<T>
}

export type RepositoryEvent = {
  [T in RepositoryEventType]: RepositoryEventEnvelope<T>
}[RepositoryEventType]

export interface RepositoryEventWrite<T extends RepositoryEventType = RepositoryEventType> {
  compatibility?: CompatibilityMetadata
  actor: Actor
  type: T
  payload: RepositoryEventPayload<T>
}

export type HarvestEventType = keyof typeof harvestEventPayloadSchemas
export type HarvestEventPayload<T extends HarvestEventType> = RepositoryEventPayload<T>
export type HarvestEventEnvelope<T extends HarvestEventType = HarvestEventType> =
  RepositoryEventEnvelope<T>
export type HarvestEvent = {
  [T in HarvestEventType]: RepositoryEventEnvelope<T>
}[HarvestEventType]
export type HarvestEventWrite<T extends HarvestEventType = HarvestEventType> =
  RepositoryEventWrite<T>

export const HARVEST_EVENT_TYPES = Object.keys(harvestEventPayloadSchemas) as HarvestEventType[]

const allowedActorKinds: Record<RepositoryEventType, readonly ActorKind[]> = {
  'dispatcher.placement-set': ['kernel'],
  'ticket-preparation.intended': ['dispatcher'],
  'ticket-preparation.claimed': ['dispatcher'],
  'ticket-preparation.creation-selected': ['dispatcher'],
  'ticket-preparation.failed': ['dispatcher'],
  'ticket-preparation.recovery-failed': ['dispatcher'],
  'ticket-preparation.handback-selected': ['dispatcher'],
  'ticket-preparation.resolved': ['dispatcher'],
  'ticket.handed-back': ['dispatcher'],
  'ticket.handback-settled': ['dispatcher'],
  'ticket.start-requested': ['human'],
  'ticket.start-cancelled': ['human'],
  'ticket.start-settled': ['dispatcher'],
  'ticket.identity-recorded': ['dispatcher'],

  'tickets.migration-recorded': ['human'],
  'change-presence.observed': ['dispatcher', 'kernel'],
  'harvest.pause-requested': ['human'],
  'harvest.resume-requested': ['human'],
  'harvest.paused': ['kernel'],
  'harvest.resumed': ['kernel'],
  'harvest.recovery-requested': ['kernel'],
  'harvest.recovery-exhausted': ['kernel'],
  'harvest.started': ['dispatcher', 'kernel'],
  'harvest.execution.authorized': ['dispatcher'],
  'harvest.execution.ended': ['dispatcher'],
  'harvest.execution.started': ['dispatcher'],
  'harvest.execution.released': ['dispatcher'],
  'harvest.step.started': ['kernel'],
  'harvest.step.completed': ['kernel'],
  'harvest.session.started': ['kernel'],
  'harvest.session.ended': ['kernel'],
  'harvest.session.native-handle-recorded': ['kernel'],
  'harvest.session.suspended': ['kernel'],
  'harvest.session.resumed': ['kernel'],
  'harvest.session.resume-fallback': ['kernel'],

  'harvest.proposals.submitted': ['agent'],
  'harvest.review.verdict': ['agent'],
  'harvest.proposal.id-reserved': ['kernel'],
  'harvest.proposal.filed': ['kernel'],
  'harvest.completed': ['kernel'],
  'harvest.escalated': ['kernel', 'agent'],
  'harvest.failed': ['kernel'],
  'orchestrator.sandbox.provisioned': ['human'],
  'orchestrator.sandbox.resumed': ['human'],
  'orchestrator.sandbox.activity': ['human'],
  'orchestrator.sandbox.stopped': ['dispatcher'],
  // Operator-driven releases (reset, session archive) are human-authored;
  // the idle settlement's absent path closes an orphan's trail with a
  // dispatcher-authored released fact, exactly as
  // `harvest.execution.released` is dispatcher-authored.
  'orchestrator.sandbox.released': ['human', 'dispatcher'],
  'orchestrator.sandbox.reset': ['human'],
  'orchestrator.sandbox.published': ['human'],
  'orchestrator.sandbox.publish-failed': ['human'],
  'orchestrator.sandbox.provisioning': ['human'],
  'orchestrator.sandbox.provision-failed': ['human'],
  'orchestrator.sandbox.closed': ['human'],
  'orchestrator.sandbox.refreshed': ['human'],
  'dispatcher.upgrade-target-resolved': ['dispatcher'],
  'dispatcher.target-prepared': ['dispatcher'],
  'dispatcher.yield-requested': ['dispatcher'],
  'dispatcher.terminal-released': ['dispatcher'],
  'dispatcher.takeover': ['dispatcher'],
  'dispatcher.drain-settled': ['dispatcher'],
  'dispatcher.drain-deadline': ['dispatcher'],
  'account.credentials-unavailable': ['dispatcher'],
  'account.credentials-recovered': ['dispatcher'],
  'dispatcher.upgrade-detected': ['dispatcher'],
  'dispatcher.upgrade-failed': ['dispatcher'],
  'dispatcher.runtime-rolled-back': ['dispatcher'],
  'dispatcher.rollback-hold-cleared': ['dispatcher'],
  'dispatcher.handoff-started': ['dispatcher'],
  'dispatcher.handoff-completed': ['dispatcher'],
  'dispatcher.runtime-recorded': ['dispatcher'],
  'dispatcher.run-started': ['dispatcher'],
  'dispatcher.stop-requested': ['dispatcher'],
  'dispatcher.run-stopped': ['dispatcher'],
  'dispatcher.tick-yielded': ['dispatcher'],
  'dispatcher.config-rejected': ['dispatcher'],
  'dispatcher.forge-readiness-failed': ['dispatcher'],
  'dispatcher.config-publication-failed': ['dispatcher'],
  'dispatcher.tick-started': ['dispatcher'],
  'dispatcher.tick-completed': ['dispatcher'],
  'dispatcher.ticket-scan-completed': ['dispatcher'],
  'dispatcher.work-deferred': ['dispatcher'],
  'dispatcher.pass-cursors': ['dispatcher'],
  'dispatcher.pass-state': ['dispatcher'],
  'dispatcher.webhook-ping-reserved': ['dispatcher'],
  'dispatcher.ticket-source-dependency-limited': ['dispatcher'],
  'dispatcher.forge-degraded': ['dispatcher', 'kernel'],
  'dispatcher.forge-recovered': ['dispatcher', 'kernel', 'human'],
  'forge.credential-limited': ['dispatcher', 'kernel'],
  'forge.webhook-received': ['ingester'],
  'forge.webhook-unannounced': ['dispatcher'],
  'forge.webhook-degraded': ['dispatcher'],
  'forge.webhook-recovered': ['dispatcher'],
  'dispatcher.kernel-git-unavailable': ['dispatcher'],
  'dispatcher.kernel-git-recovered': ['dispatcher'],
  'dispatcher.open-pr-backpressure-engaged': ['dispatcher'],
  'dispatcher.open-pr-backpressure-cleared': ['dispatcher'],
  'hook.failing': ['dispatcher'],
  'hook.recovered': ['dispatcher'],
  'hook.skipped': ['dispatcher'],
  'dispatcher.ticket-source-degraded': ['dispatcher'],
  'dispatcher.ticket-source-recovered': ['dispatcher'],
  'dispatcher.tick-failed': ['dispatcher'],
  'dispatcher.runner-settled': ['dispatcher'],
  'dispatcher.summary-handoff': ['dispatcher'],
  'dispatcher.harvest-runner-failed': ['dispatcher'],
  'dispatcher.upgrade-available': ['dispatcher'],
  'dispatcher.operator-reported': ['human'],
  'dispatcher.config-reloaded': ['dispatcher'],
  'dispatcher.intake-set': ['human'],
  'dispatcher.pause-set': ['human'],
  'dispatcher.auto-merge-default-set': ['human'],
}

export function isHarvestEventType(value: string): value is HarvestEventType {
  return Object.hasOwn(harvestEventPayloadSchemas, value)
}

export function isHarvestEvent(event: RepositoryEvent): event is HarvestEvent {
  return isHarvestEventType(event.type)
}

export function isRepositoryEventType(value: string): value is RepositoryEventType {
  return Object.hasOwn(repositoryEventPayloadSchemas, value)
}

export function validateRepositoryEventWrite(input: {
  actor: unknown
  type: string
  payload: unknown
  compatibility?: unknown
}): RepositoryEventWrite {
  if (!isRepositoryEventType(input.type)) {
    throw new EventValidationError(
      `unknown repository event type "${input.type}" — known types: ${REPOSITORY_EVENT_TYPES.join(', ')}`,
    )
  }
  if (viaOnNonHumanActor(input.actor)) {
    throw new EventValidationError(VIA_ACTOR_RULE)
  }
  const actorResult = actorSchema.safeParse(input.actor)
  if (!actorResult.success) {
    throw new EventValidationError(
      `invalid actor for "${input.type}": ${actorResult.error.message}`,
      actorResult.error.issues,
    )
  }
  const actor = actorResult.data
  const allowed = allowedActorKinds[input.type]
  if (!allowed.includes(actor.kind)) {
    throw new EventValidationError(
      `actor kind "${actor.kind}" may not emit "${input.type}" (allowed: ${allowed.join(', ')})`,
    )
  }
  const result = repositoryEventPayloadSchemas[input.type].safeParse(input.payload)
  if (!result.success) {
    throw new EventValidationError(
      `invalid payload for "${input.type}": ${result.error.message}`,
      result.error.issues,
    )
  }
  return {
    ...(input.compatibility === undefined
      ? {}
      : {
          compatibility: stampCompatibility(repositoryEventPolicy[input.type], input.compatibility),
        }),
    actor,
    type: input.type,
    payload: result.data,
  } as RepositoryEventWrite
}

/** Producer boundary: validate strictly, then identify the actual writer. */
export function prepareRepositoryEventWrite(
  input: Parameters<typeof validateRepositoryEventWrite>[0],
): RepositoryEventWrite {
  try {
    const validated = validateRepositoryEventWrite(input)
    return {
      ...validated,
      compatibility: stampCompatibility(
        repositoryEventPolicy[validated.type],
        validated.compatibility,
      ),
    }
  } catch (error) {
    if (error instanceof EventValidationError) throw error
    throw new EventValidationError(
      `invalid compatibility metadata: ${error instanceof Error ? error.message : String(error)}`,
    )
  }
}
