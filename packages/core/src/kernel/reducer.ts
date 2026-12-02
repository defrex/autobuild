import type { SelectedAccount } from '../config/accounts'
import { foldHeadPaths, type HeadPathsSummary } from './head-paths-state'
import {
  advanceVerifyStage,
  escalationCarried,
  initialVerifyStageState,
  verifyMemberKey,
  runningVerifyMembers,
  type VerifyStageState,
} from './verify-stage-state'
import { advancePollingActivity } from './node-polling'
import { integrationFailed } from './integration-state'
import {
  advanceCompatibility,
  initialCompatibility,
  projectEvents,
  type CompatibilityState,
} from '../events/compatibility'
import type { IssueLink, NativeSessionHandle } from '../ports/types'
import { advanceLanding, type LandingState } from './landing-state'
import { advanceIntegration, type IntegrationState } from './integration-state'
import { advanceNodeRestack, type NodeRestackState } from './node-restack-state'
import { advanceOptimization, foldsIntoOptimization, type OptimizationState } from './optimization'
import { advanceLandingMeasurement, type LandingMeasurementState } from './landing-measurement'
import { advancePanel, isPanelEvent, type PanelRunState } from './panel'
import { mergeNodeIssueLinks, type NodeIssueLink } from './node-issue-links'
import { reconcileRewriteHead } from './reconcile-head'
import { cleanWaitResumeCompletion, waitResumeReverifies } from './ticket-wait'
/**
 * The state reducer (SPEC §15.5, §3.4): state is a reduction of events — any
 * snapshot is a cache, never the source of truth, and resumability falls out.
 * `reduceBuild` is pure, total (any prefix of a valid log reduces), and O(n).
 *
 * This projection is the single read model: the engine picks the next phase
 * from it, the operator UI's build list is exactly this reduction over every
 * build (§15.5), and the dispatcher's janitor reads `pr`/`prState` (§15.7).
 */
import type { Actor, Via } from '../events/envelope'
import type { AbEvent } from '../events/catalog'
import {
  normalizeVerifyCompletion,
  type EventPayload,
  type PinnedAsset,
  type ReducedWaitEndCause,
  type VerifySkipCause,
  type WaitRefusalCause,
} from '../events/payloads'
import type {
  ArtifactRef,
  BuildOutcome,
  BuildStatus,
  CommitRange,
  EscalationResolution,
  EscalationSource,
  EscalationTarget,
  Finding,
  Phase,
  PolicyEscalationCause,
  TicketRef,
  VerifyOutcome,
} from '../ontology'
import { verifyPhase } from '../ontology'
import { defineReducer, type IncrementalReducer } from './incremental'

/** An `escalation.raised` without a matching `escalation.answered` — the
 * definition of `blocked` (§15.5). Matched by id, so answers may arrive in
 * any order. */
/** A frozen issue link with its effective intent. `downgrade` records the
 * agent fact that turned `closes` into `refs`. */
export interface BuildIssueLink {
  issue: number
  intent: 'closes' | 'refs'
  downgrade?: { reason: string; seq: number }
}

export interface NodeIssueLinksState {
  builds: string[]
  links: NodeIssueLink[]
  published?: { pr: number; issueLinks: IssueLink[]; seq: number }
}

/** A build's frozen role profile (SPEC §9). */
export interface BuildProfile {
  name: string
  configured: boolean
}

export interface OpenEscalation {
  id: string
  phase: EscalationTarget
  round?: number
  source: EscalationSource
  /** Raising agent identity, for occurrence-scoped cancellation. */
  session?: string
  /** Policy guard identity. Absent only on historical policy raises. */
  policyCause?: PolicyEscalationCause
  deferral?: 'own-build-read'
  /** Raised by `build.janitor-escalated`. Its routing is inert (`setup`
   * target, no cause); the janitor's recovery closes it unanswered. */
  janitor?: true
  /** Opened by `wait.entered`: this escalation is a ticket wait, and
   * answering it ends the wait (SPEC §11 "Ticket waits"). Also carried by
   * the `policy/wait-unresolvable` raise that ended a wait, so its answer
   * routes and resumes like the wait's own. */
  wait?: { id: string }
  question: string
  refs?: string[]
  /** seq of the `escalation.raised` event — what `spec.revised` cites (§15.3). */
  seq: number
}

/** Answered escalations keep their resolution because the engine routes on it
 * (§15.6-B, §6.3): `guidance` feeds the next producer round as authoritative
 * feedback, `dismiss-finding` marks the chain human-resolved for the next
 * reviewer, `revise-spec` restarts the build from plan, `abort` ends it, and
 * bare `retry` re-arms the applicable policy-exhausted budget without
 * inventing guidance. */
export interface AnsweredEscalation extends OpenEscalation {
  answer: string
  resolution: EscalationResolution
  /** Exact replacement spec revision authorized by a `revise-spec` answer. */
  artifact?: ArtifactRef
  /** Ticket assets sampled with a revise-from-ticket authorization. */
  assets?: PinnedAsset[]
  /** Absolute review budget accepted with a review-round-limit answer. */
  reviewRoundCeiling?: number
  /** seq of the `escalation.answered` event. */
  answeredSeq: number
}

/** One phase occurrence. Loop phases carry `round` (§15.3); verify and
 * reconcile carry `attempt`; finalize carries neither. */
export interface PhaseContext {
  phase: Phase
  round?: number
  attempt?: number
  /** seq of the `*.started` event (currentPhase) or the terminal event
   * (lastCompletedPhase) — the resume anchor (§15.6-C). */
  seq: number
}

/** An accepted operator command the kernel has not yet acknowledged with its
 * fact event (D2, §15.2.7). Most come from `*-requested`; an escalation answer
 * with the abort resolution is the equivalent accepted abort intent. A dead
 * runner receives these on resume. Commands are ordered events (§15.2.7): a
 * request supersedes any earlier pending request of the OPPOSING kind (pause
 * vs resume) — the operator's latest command wins, and a countermanded request
 * is never delivered. */
export interface PendingCommand {
  command: 'pause' | 'resume' | 'abort'
  /** seq of the event that accepted the command. */
  seq: number
  reason?: string
  actor: Actor
}

/** A `session.started` without its `session.ended`. Historical orphan-only
 * logs remain open and readable; a recovering runner explicitly ends every
 * session open at its resume boundary before announcing attachment (§15.6-C). */
export interface OpenSession {
  /** Absent means the harness has not reported an identity. */
  nativeHandle?: NativeSessionHandle
  continuation?: EventPayload<'session.started'>['continuation']
  budgetMs?: number
  account?: SelectedAccount
  args?: string[]
  startedAt: string
  nativeResumeFallback?: boolean
  resumed?: boolean
  suspensionCause?: EventPayload<'session.suspended'>['cause']
  suspendedActiveMs?: number
  /** The ended execution a dispatcher-settled suspension names; its
   * continuation is a runner loss. */
  suspendedExecution?: EventPayload<'session.suspended'>['execution']
  session: string
  role: string
  runner: string
  model?: string
  phase: Phase
  round?: number
  /** Live-view stream id (SPEC §9); absent on historical events. */
  stream?: string
  /** Effective first message the bracket sent; absent on historical events. */
  prompt?: string
  /** seq of the `session.started` event. */
  seq: number
}

export interface LogicalSessionTotals {
  activeMs: number
  usage?: { inputTokens: number; outputTokens: number; turns: number }
  transcripts: ArtifactRef[]
}

/** One `verify.completed` fact. Results accumulate across attempts; membership
 * in the current cycle is solely
 * `results.filter(r => r.seq > verify.cycleSince)`. `maxAttemptSeen` is only
 * the aggregate attempt high-water and cannot identify the current cycle in
 * the window between a verify failure and the next `verify.started`. */
export interface VerifyResult {
  baseSha?: string
  headSha?: string
  restackId?: string
  step: string
  attempt: number
  outcome: VerifyOutcome
  report?: ArtifactRef
  /** Optional classification on kernel policy skips; historical skips omit it. */
  skipCause?: VerifySkipCause
  /** Present exactly when `outcome === "skipped"`. */
  reason?: string
  /** seq of the `verify.completed` event — what `cycleSince` is compared to. */
  seq: number
}

/** PR lifecycle (§15.7): 'open' once `finalize.completed` records the PR;
 * then per `pr.*` janitor events. 'conflicted' holds until a
 * `reconcile.completed` appears after the `pr.conflicted`, which returns the
 * PR to 'open' while verify re-runs in full. */
export type PrLifecycle = 'open' | 'merged' | 'closed' | 'conflicted'
/** A recorded forge CI failure and the seq that recorded it. */
export type CiFailureRecord = EventPayload<'pr.checks-failed'> & { seq: number }

/** Durable desired state for GitHub native auto-merge plus the latest forge
 * application fact. The command seq correlates the two sides of the
 * non-transactional forge/event boundary: consumers treat the command as
 * settled only when both `enabled` and `commandSeq` match. */
export interface AutoMergeProjection {
  explicitCommandSeq?: number
  /** Latest human command. False with no commandSeq means the default: off. */
  requested: boolean
  commandSeq?: number
  /** The repository seq of the `dispatcher.auto-merge-default-set` fact the
   * latest answering command (claim-time seed or fan-out) sampled, when one
   * did. A per-build command with no `defaultSeq` preserves the previous
   * value, so the default fan-out can tell an override from staleness. */
  defaultSeq?: number
  /** Latest recorded external application. It may acknowledge an older
   * command; such a stale fact never changes `requested`/`commandSeq`. */
  applied?: { enabled: boolean; commandSeq: number }
}

export type ObservationRecord = EventPayload<'observation.recorded'>

export interface DrainExecution {
  correlations?: string[]
  relaunch?: EventPayload<'execution.relaunch-requested'>
  authorization?: EventPayload<'execution.drain-authorized'>
  correlation: string
  ended?: true
  suspended?: true
}

/** The latest ticket-wait request (`wait.requested`) and its dispatcher
 * outcome (SPEC §11 "Ticket waits", §15.3). `outcome` is absent while the
 * dispatcher has not yet validated it. */
export interface WaitRequestState {
  id: string
  session: string
  phase: Phase
  round: number
  tickets: string[]
  reason: string
  seq: number
  /** An implement declaration's commits to publish before the wait is
   * entered. `published` once pushed: by the CLI (local) or by the
   * dispatcher's `wait.published` (remote); `requestSeq` is the remote
   * `publication.requested` seq and `lost` marks its `publication.lost`. */
  publication?: {
    branch: string
    base: string
    sha: string
    published: boolean
    requestSeq?: number
    lost?: true
  }
  outcome?:
    | { kind: 'entered'; seq: number }
    | {
        kind: 'refused'
        cause: WaitRefusalCause
        tickets: string[]
        message: string
        seq: number
      }
}

/** The latest entered ticket wait (`wait.entered`). Retained after it ends
 * so the resumed session can be told what it waited on. */
export interface TicketWaitState {
  id: string
  escalation: string
  session: string
  phase: Phase
  round: number
  tickets: TicketRef[]
  reason: string
  enteredSeq: number
  /** Envelope ts of `wait.entered`. */
  enteredAt: string
  /** The first end: an answer to the wait's escalation (`operator`),
   * `wait.ended` with its cause, or the dispatcher's
   * `policy/wait-unresolvable` raise (`unresolvable`). */
  ended?: { cause: ReducedWaitEndCause; seq: number; message: string }
  /** seq of the first `session.started`, `spec.revised`, wait-resume
   * `restack.prepared` or `restack.advanced` after `ended`: the build has
   * left the wait and holds a slot again. */
  resumedSeq?: number
}

export interface AttemptMeasurementState {
  request?: EventPayload<'attempt.measurement-requested'> & { seq: number }
  /** The latest `attempt.sampled`: the runner's samples awaiting the
   * dispatcher's decision. */
  sampled?: EventPayload<'attempt.sampled'> & { seq: number }
  measured?: { request: string; seq: number }
  /** A request whose samples the dispatcher refused to decide (a
   * `measurement-failed` escalation after sampling). It waits for a fresh
   * request. */
  refused?: string
  /** The node head the child last observed (`target.moved`) after `request`.
   * A new request clears it. When it differs from the request's baseline,
   * the request is superseded and is never sampled. */
  observedHead?: string
}

/** The latest operator reopen of a settled leaf (SPEC §15.7). `spec`
 * mirrors the event: `assets` is present only when the reopen re-pinned
 * them. `specPublishedSeq` is the seq of the kernel `spec.revised` that
 * published that spec; it stays absent while publication is pending. */
export interface ReopenState {
  seq: number
  ts: string
  user: string
  via?: Via
  feedback?: string
  spec?: { artifact: ArtifactRef; assets?: PinnedAsset[] }
  specPublishedSeq?: number
}

export interface BuildState {
  drainingExecutions?: Record<string, DrainExecution>
  compatibility: CompatibilityState
  compatibilityDeferredBoundary?: number
  kind?: 'work' | 'node'
  target?: EventPayload<'build.created'>['target']
  baseBranch?: string
  mergedSha?: string
  nodeOpening?: EventPayload<'node.opening'>
  nodeOpened?: EventPayload<'node.opened'>
  nodeRestack?: NodeRestackState
  /** An optimization node's bounded digest (SPEC §15.5). Present exactly
   * when the node's objective was accepted. */
  optimization?: OptimizationState
  /** An optimization attempt's latest measurement request and latest
   * `attempt.measured` (SPEC §15.5). Bounded: older ones are history. */
  attemptMeasurement?: AttemptMeasurementState
  /** A child of an optimization node: its latest landing measurement request
   * and result (SPEC §15.7). Absent until the first request. */
  landingMeasurement?: LandingMeasurementState
  /** The latest judge panel run on this build (SPEC §15.5). Bounded by its
   * judge count; earlier runs are history. */
  panel?: PanelRunState
  integration?: IntegrationState
  pollingActivity?: Record<string, string>
  nodePolling?: EventPayload<'node.poll-checked'> & { checkedAt: string }
  nodeComparison?: EventPayload<'node.compared'>
  /** A node's issue-link union (SPEC "Forge issue links"). `builds` is the
   * sorted set of child slugs whose `node.issue-links-recorded` folded in,
   * the durable evidence that keeps a crash retry from recording twice;
   * `links` is the running union; `published` is the last confirmed PR body
   * readback. Absent until the first fact. */
  nodeIssueLinks?: NodeIssueLinksState
  /** The bounded summaries of the newest recorded candidate-head path facts
   * (`head.paths-recorded`), first per head, newest last. Previews only: the
   * complete sets are the `head-paths` artifact (`readHeadPaths`). Absent
   * until the first fact; read through `candidateHeadPaths`. */
  headPaths?: HeadPathsSummary[]

  /**
   * §15.5: 'queued' until `runner.attached`, 'running' after;
   * 'blocked' ≡ open escalation; 'paused' ≡ `build.paused` without a later
   * `build.resumed`; 'done' after `build.completed`; 'aborted' after
   * `build.aborted`. Precedence: aborted/done (terminal, latest wins) >
   * paused > blocked > running > queued.
   *
   * Paused + blocked overlap: both can hold at once (an escalation is open
   * when the operator pauses). Paused wins — it is the operator's explicit
   * instruction — but the escalation stays in `openEscalations`, so resuming
   * a still-blocked build reports 'blocked' again. No information is lost.
   */
  status: BuildStatus
  /** The status this build would have without its janitor escalation; present
   * only while one is open. The janitor reads it so its own escalation never
   * gates the work that would recover it. */
  statusWithoutJanitorEscalation?: BuildStatus
  /** From `build.completed` — present only once status is 'done'. */
  outcome?: BuildOutcome
  /** currentPhase if one is started-but-not-completed, else the latest
   * completed phase. A started-without-terminal phase is exactly what
   * §15.6-C re-runs from its start. */
  phase?: Phase
  /** The current loop round: the round carried by the most recent
   * plan/plan-review/implement/code-review event. Verify, finalize, and
   * reconcile events do not reset it (verify attempt 2 still belongs to the
   * loop round that produced the code — §15.6-A). 0 before `plan.started`. */
  round: number
  /** Started, not completed — set by `*.started`, cleared by the phase's
   * terminal event (§8.4). `escalation.raised` and `phase.failed` do NOT
   * clear it: the phase still needs re-running (§15.6-B/C). */
  currentPhase?: PhaseContext
  lastCompletedPhase?: PhaseContext
  /** In raise order. Non-empty ≡ blocked (§15.5). The first
   * `build.aborted` closes every entry open then, without answering it. */
  openEscalations: OpenEscalation[]
  /** In answer order, with resolutions for engine routing (§15.6-B). */
  answeredEscalations: AnsweredEscalation[]
  /** The latest ticket-wait request; see `WaitRequestState`. */
  waitRequest?: WaitRequestState
  /** An optimization attempt's implementer declined (`implement.declined`);
   * the engine waits and the dispatcher settles the attempt and completes
   * the build unmerged. */
  declined?: { round: number; reason: string; seq: number }
  /** The latest entered ticket wait; see `TicketWaitState`. */
  wait?: TicketWaitState
  /** Human-selected absolute caps for the current spec's independent loops. */
  reviewRoundCeilings: { plan?: number; code?: number }
  /** The latest `build.reopened`; see `ReopenState` and kernel/reopen.ts. */
  reopen?: ReopenState
  /** From `finalize.completed` (§15.3) — the kernel opened the PR (D7). */
  pr?: { number: number; url: string; headSha: string }
  prState?: PrLifecycle
  /** The latest recorded forge CI failure (`pr.checks-failed`) until a
   * `pr.checks-cleared`. A fact projection: whether it still describes the
   * PR is `currentCiFailure` in `kernel/forge-checks`. */
  ciFailure?: CiFailureRecord
  /** Readiness provenance, landing-bound consent and native application receipts. */
  targetRewrite?: Extract<AbEvent, { type: 'target.rewritten' }>
  /** seq of the first `target.rewritten` of the open episode: the run of
   * rewrites with the same branch and rejected baseline. */
  targetRewriteSince?: number
  /** The open janitor failure episode. `build.janitor-recovered` and the
   * first `build.aborted` end it. */
  janitor?: {
    firstFailureAt: string
    attempt: number
    message: string
    nextAttemptAt: string
    attention?: true
    /** Id of this episode's escalation, once raised. */
    escalation?: string
    /** The escalation was answered: attempt again without waiting out backoff. */
    retryRequested?: true
  }
  landing?: LandingState
  /** Historical auto-merge controls retained for replay compatibility. */
  autoMerge: AutoMergeProjection
  /** seq of the latest `finalize.completed`, else 0 — "has finalize run for
   * the CURRENT spec". `prState` cannot answer that: it is the full-log PR
   * fact and must stay so, because the janitor (dispatcher.ts:342,:367,:396)
   * and the deliberately restart-orthogonal epilogue (engine.ts:161-162,:402)
   * read it. Compare this against `restartSince`, exactly as engine.ts:707-708
   * post-filters its own `finalizeCompleted`. */
  finalizeCompletedSeq: number
  /** Largest settlement key the dispatcher observed at the engine's leaf
   * `wait awaiting-pr` decision (`pipeline.settled`); capacity evidence only,
   * never a pipeline decision input. */
  pipelineSettled?: number
  /** seq of the latest admission into a slot: the build's `build.created` or
   * the dispatcher's `slot.admitted` (SPEC §12 "What holds a slot"). Runner
   * allocation never admits. Capacity evidence only. Omitted for an empty
   * log, and by an older server. */
  slotAdmittedSeq?: number
  /** seq of the latest fact that released the slot or ended an outside wait
   * whose runner must be admitted again: `pipeline.settled`, an answer that
   * closes an open escalation while the build is not carried
   * (`escalationCarried`), such a `wait.ended`, and `build.paused` (SPEC §12
   * "What holds a slot"). Capacity evidence only. Omitted until one lands,
   * and by an older server. */
  slotReleasedSeq?: number
  /** The node runner need the latest `slot.admitted` named (SPEC §12 "What
   * holds a slot"): a node holds its slot while that need remains. Cleared by
   * an admission that names none; `build.created` sets none. Capacity
   * evidence only. */
  slotAdmittedNeed?: string
  /** Full-log `finalize.step-completed` facts, in event order (§5).
   * Post-steps are failure-tolerant, so a completion counts whether `ok` is
   * true or false. Current-spec membership is determined by
   * `finalizeSteps.filter(f => f.seq > restartBoundary)`, matching
   * engine.ts's post-restart `finalizeStepsDone` scope (engine.ts:710-712). */
  finalizeSteps: { step: string; ok: boolean; seq: number }[]
  lastEvent?: AbEvent
  /** 0 for an empty log; `runner.attached {resumedFromSeq}` cites this. */
  lastSeq: number
  /** Ticket assets the build froze: set by `build.created`, replaced by a
   * `spec.revised` that carries `assets` (§6.3). Empty for historical logs. */
  pinnedAssets: PinnedAsset[]
  /** Forge issue links frozen by `build.created`, with any downgrade applied
   * before the seal. Spec revisions never resample them. Empty for
   * historical logs. */
  issueLinks: BuildIssueLink[]
  /** seq of the fact that closed the downgrade window: `issue-links.sealed`,
   * `publication.requested {operation: 'finalize'}` or `finalize.completed`. */
  issueLinksSealedSeq?: number
  /** The role profile `build.created` froze at claim. `configured` is the
   * latest `session.started` observation of whether the session's config
   * still defined it; true until a session says otherwise. Absent for builds
   * without a profile and historical logs. */
  profile?: BuildProfile
  /** Slot-admission priority as its two-level fields carry it: frozen at
   * claim by `build.created`, changed by `build.priority-set`. Absent reads as
   * normal. Never read directly: `buildPriority` combines it with
   * `priorityLevel`. */
  priority?: 'urgent' | 'normal'
  /** A high or low level (#1354), which refines `priority`; absent for
   * urgent and normal builds and in every older log. */
  priorityLevel?: 'high' | 'low'
  /** Latest spec artifact rev — `spec.imported`/`spec.authored` set it,
   * `spec.revised` bumps it (§6.3: rev N+1 restarts leaves from plan and nodes from collection). */
  specRev?: number
  /** seq of the latest `spec.revised`, else 0 — the restart boundary (§6.3).
   * Rev N+1 restarts leaves from plan and nodes from collection; earlier
   * approvals and results describe the previous spec revision. Mirrors
   * engine.ts's `restartSeq` (engine.ts:126). */
  restartSince: number
  /** `approved` ≡ the latest `plan-review.verdict` is 'approve' (§10);
   * `artifactRev` is the latest deposited plan rev.
   *
   * `approval` is the `plan-review.verdict` approve that currently STANDS —
   * its event seq and round. Set only on an approve; cleared by any other
   * verdict, so `approval !== undefined` ⇔ `approved`. A consumer asking "is
   * the plan loop settled?" must check this against `restartSince` and
   * `plan.round`, not `approved` alone — `approved` spans the full log and
   * survives a restart, which re-runs the whole loop (engine.ts:466). */
  plan: {
    round: number
    approved: boolean
    artifactRev?: number
    approval?: { seq: number; round: number }
  }
  /** Round tracks the latest implementation start/completion; artifact identifies
   * its latest completion. Commits tracks the current contribution, including
   * successful leaf replays. */
  implement: {
    round: number
    commits?: CommitRange
    artifactRev?: number
    /** A leaf's contribution base moved by a restack before any implement
     * round completed (a wait-resume restack or fast-forward). */
    contributionBase?: string
  }
  /** ≡ the latest `code-review.verdict` is 'approve'. */
  codeReviewApproved: boolean
  /** The `code-review.verdict` approve that currently stands — its event seq
   * and round. Same discipline as `plan.approval`: check it against
   * `restartSince` and `implement.round`, AND against the verify cycle, which
   * a failure reopens (§15.6-A) before any new implement round lands. */
  codeReviewApproval?: { seq: number; round: number }
  /** Findings per round, in round order (index round-1); rounds that never
   * produced a verdict are empty. Stall detection walks `persists` chains
   * across these (§15.4); reviewers get all prior rounds as context (§8.3). */
  reviewFindings: { planReview: Finding[][]; codeReview: Finding[][] }
  /** `maxAttemptSeen` is the highest verify attempt seen across the full log;
   * it is a high-water mark, not a current-cycle identifier. `results`
   * accumulate across attempts (filter by `cycleSince` for the current cycle
   * — see VerifyResult); `currentStep` is a `verify.started` without its
   * `verify.completed`.
   *
   * `cycleSince` is the seq after which results describe the CURRENT code
   * (§15.6-A): max(restartSince, latest code-review approve, latest
   * `reconcile.completed`, config capture/supersession, a leaf's clean
   * wait-resume `restack.completed` after a verify:* or finalize wait). Results
   * at or before it describe code or a base that no longer exists — implement,
   * reconcile or the resumed restack changed it, and a new cycle re-runs from
   * the FIRST step. 0 before any boundary lands. This is the same filter
   * engine.ts:275-276 applies over its post-restart index. */
  verifyStage: VerifyStageState
  verify: {
    maxAttemptSeen: number
    results: VerifyResult[]
    currentStep?: string
    running?: string[]
    configPin?: import('../events/payloads').EventPayload<'verify.config-captured'> & {
      seq: number
    }
    cycleSince: number
  }
  /** Highest `reconcile.started.attempt` — the kernel's own occurrence
   * counter, so a re-run of the same attempt after sandbox death does not
   * double-count. Progress-budget accounting is projected separately from
   * authoritative repeat-conflict evidence (§15.7). */
  reconcileAttempts: number
  /** `observation.recorded` payloads in order — harvest input (§12). */
  observations: ObservationRecord[]
  /** Every setup failure remains historical evidence. `setupFailure` is the
   * latest one not superseded by a later successful runner attachment. */
  setupFailures: Array<EventPayload<'runner.setup-failed'> & { seq: number }>
  setupFailure?: EventPayload<'runner.setup-failed'> & { seq: number }
  /** Pre-run dispatch attempts, retained as durable operator diagnostics. */
  dispatchFailures: Array<EventPayload<'dispatch.failed'> & { seq: number }>
  /** Provider identities and failures are durable even after recovery clears the current error. */
  executions: Array<EventPayload<'execution.started'> & { seq: number }>
  /** The latest execution, while no instance-matched `execution.ended` follows it. */
  openExecution?: EventPayload<'execution.started'> & { seq: number }
  infrastructureFailures: Array<EventPayload<'infrastructure.failed'> & { seq: number }>
  infrastructureFailure?: EventPayload<'infrastructure.failed'> & {
    seq: number
  }
  cleanupAttempts: Array<EventPayload<'infrastructure.cleanup-attempted'> & { seq: number }>
  /** Outstanding human discard intent. It is settled only by terminal completion. */
  discardRequest?: { seq: number; actor: Actor }
  /** Unacknowledged runner-owned operator commands in request order (D2). */
  pendingCommands: PendingCommand[]
  sessions: {
    open: OpenSession[]
    nativeHandles: Record<string, NativeSessionHandle>
    suspended: OpenSession[]
    totals: Record<string, LogicalSessionTotals>
  }
  /** `phase.failed` tally per phase (verify steps key as `verify:<step>`) —
   * retry policy input (§8.4). */
  failures: Record<string, number>
}

export { discardInFlight } from './discard-in-flight'

/** The reducer's carried accumulator: everything `reduceBuild` folds, before
 * the final status derivation. Plain JSON-shaped data (the escalation and
 * session maps are insertion-ordered entry arrays) so it survives a round
 * trip through `JSON.stringify` — the foundation for incremental advancement
 * and cached state. */
export interface BuildAcc {
  endedExecutionInstances: Record<string, true>
  drainingExecutions: Record<string, DrainExecution>
  compatibility: CompatibilityState
  compatibilityDeferredBoundary: number
  kind?: 'work' | 'node'
  target?: EventPayload<'build.created'>['target']
  baseBranch?: string
  mergedSha?: string
  nodeOpening?: EventPayload<'node.opening'>
  nodeOpened?: EventPayload<'node.opened'>
  nodeRestack?: NodeRestackState
  optimization?: OptimizationState
  /** An optimization attempt's latest measurement request and latest
   * `attempt.measured` (SPEC §15.5). Bounded: older ones are history. */
  attemptMeasurement?: AttemptMeasurementState
  landingMeasurement?: LandingMeasurementState
  panel?: PanelRunState
  integration?: IntegrationState
  pollingActivity?: Record<string, string>
  nodePolling?: EventPayload<'node.poll-checked'> & { checkedAt: string }
  nodeComparison?: EventPayload<'node.compared'>
  /** A node's issue-link union (SPEC "Forge issue links"). `builds` is the
   * sorted set of child slugs whose `node.issue-links-recorded` folded in,
   * the durable evidence that keeps a crash retry from recording twice;
   * `links` is the running union; `published` is the last confirmed PR body
   * readback. Absent until the first fact. */
  nodeIssueLinks?: NodeIssueLinksState
  headPaths?: HeadPathsSummary[]

  attached: boolean
  pausedFlag: boolean
  terminal?: 'done' | 'aborted'
  outcome?: BuildOutcome
  round: number
  currentPhase?: PhaseContext
  lastCompletedPhase?: PhaseContext
  openEscalations: OpenEscalation[]
  answeredEscalations: AnsweredEscalation[]
  waitRequest?: WaitRequestState
  declined?: BuildState['declined']
  /** Each `publication.requested {operation: 'wait'}` by wait id, awaiting
   * the `wait.requested` that follows it. The dispatcher may settle the
   * request before the declaration lands, so an early `wait.published` sha
   * or `publication.lost` is held here and folded into the declaration. */
  waitPublicationRequests?: Record<string, { seq: number; publishedSha?: string; lost?: true }>
  wait?: TicketWaitState
  /** seq of the latest `reconcile.completed`: a wait-resume
   * `restack.completed` citing another cycle replayed cleanly. */
  lastReconcileCompletedSeq?: number
  /** An accepted rewritten target whose unpublished local commits await
   * their owner's publishing completion, which opens the verify cycle. */
  acceptedRewriteOwner?: NonNullable<
    import('../events/payloads').EventPayload<'target.rewrite-recovered'>['pendingLocal']
  >['owner'] & { acceptedSeq: number }
  reviewRoundCeilings: BuildState['reviewRoundCeilings']
  reopen?: ReopenState
  pr: BuildState['pr']
  prState?: PrLifecycle
  ciFailure?: CiFailureRecord
  targetRewrite?: Extract<AbEvent, { type: 'target.rewritten' }>
  /** seq of the first `target.rewritten` of the open episode: the run of
   * rewrites with the same branch and rejected baseline. */
  targetRewriteSince?: number
  /** The open janitor failure episode. `build.janitor-recovered` and the
   * first `build.aborted` end it. */
  janitor?: {
    firstFailureAt: string
    attempt: number
    message: string
    nextAttemptAt: string
    attention?: true
    /** Id of this episode's escalation, once raised. */
    escalation?: string
    /** The escalation was answered: attempt again without waiting out backoff. */
    retryRequested?: true
  }
  landing?: LandingState
  autoMerge: AutoMergeProjection
  specRev?: number
  restartSince: number
  pinnedAssets: PinnedAsset[]
  issueLinks: BuildIssueLink[]
  issueLinksSealedSeq?: number
  profile?: BuildProfile
  priority?: 'urgent' | 'normal'
  priorityLevel?: 'high' | 'low'
  finalizeCompletedSeq: number
  pipelineSettled?: number
  slotAdmittedSeq?: number
  slotReleasedSeq?: number
  slotAdmittedNeed?: string
  finalizeSteps: BuildState['finalizeSteps']
  plan: BuildState['plan']
  implement: BuildState['implement']
  codeReviewApproved: boolean
  codeReviewApproval: BuildState['codeReviewApproval']
  planReviewFindings: Finding[][]
  codeReviewFindings: Finding[][]
  verifyStage: VerifyStageState
  verify: BuildState['verify']
  reconcileAttempts: number
  observations: ObservationRecord[]
  setupFailures: BuildState['setupFailures']
  setupFailure: BuildState['setupFailure']
  dispatchFailures: BuildState['dispatchFailures']
  executions: BuildState['executions']
  infrastructureFailures: BuildState['infrastructureFailures']
  infrastructureFailure: BuildState['infrastructureFailure']
  cleanupAttempts: BuildState['cleanupAttempts']
  discardRequest: BuildState['discardRequest']
  pending: Record<PendingCommand['command'], PendingCommand[]>
  nativeHandles: Record<string, NativeSessionHandle>
  sessionTotals: Record<string, LogicalSessionTotals>
  suspendedSessions: OpenSession[]
  openSessions: OpenSession[]
  failures: Record<string, number>
  lastEvent?: AbEvent
}

function initialBuildAcc(): BuildAcc {
  return {
    endedExecutionInstances: {},
    drainingExecutions: {},
    compatibility: initialCompatibility(),
    compatibilityDeferredBoundary: 0,
    attached: false,
    pausedFlag: false,
    round: 0,
    openEscalations: [],
    answeredEscalations: [],
    reviewRoundCeilings: {},
    pr: undefined,
    landing: {},
    autoMerge: { requested: false },
    restartSince: 0,
    pinnedAssets: [],
    issueLinks: [],
    finalizeCompletedSeq: 0,
    finalizeSteps: [],
    plan: { round: 0, approved: false },
    implement: { round: 0 },
    codeReviewApproved: false,
    codeReviewApproval: undefined,
    planReviewFindings: [],
    codeReviewFindings: [],
    verifyStage: initialVerifyStageState(),
    verify: { maxAttemptSeen: 0, results: [], cycleSince: 0 },
    reconcileAttempts: 0,
    observations: [],
    setupFailures: [],
    setupFailure: undefined,
    dispatchFailures: [],
    executions: [],
    infrastructureFailures: [],
    infrastructureFailure: undefined,
    cleanupAttempts: [],
    discardRequest: undefined,
    pending: { pause: [], resume: [], abort: [] },
    nativeHandles: {},
    sessionTotals: {},
    suspendedSessions: [],
    openSessions: [],
    failures: {},
  }
}

/** Fold `events` into `acc` in place. */
function foldBuild(acc: BuildAcc, events: readonly AbEvent[]): void {
  advanceCompatibility(acc.compatibility, events)
  events = projectEvents(events)
  // The open execution as of each event, for the answer fold's carry: read
  // before the pre-pass below marks this batch's ended instances.
  const latestExecution = acc.executions.at(-1)
  let liveExecution =
    latestExecution && !acc.endedExecutionInstances[latestExecution.instance]
      ? latestExecution
      : undefined
  for (const event of events) {
    if (event.type === 'build.compatibility-deferred')
      acc.compatibilityDeferredBoundary = event.payload.boundary
    if (event.type === 'execution.drain-authorized') {
      const previous = acc.drainingExecutions[event.payload.instance]
      if (
        previous?.correlation === event.payload.correlation ||
        previous?.correlations?.includes(event.payload.correlation)
      )
        continue
      acc.drainingExecutions[event.payload.instance] = {
        ...previous,
        correlations: [
          ...(previous?.correlations ?? []),
          ...(previous ? [previous.correlation] : []),
        ],
        correlation: event.payload.correlation,
        ...(acc.endedExecutionInstances[event.payload.instance]
          ? { ended: true as const }
          : { authorization: event.payload }),
      }
    }
    if (event.type === 'execution.relaunch-requested') {
      const entry = acc.drainingExecutions[event.payload.instance]
      if (entry?.authorization?.correlation === event.payload.correlation && !entry.ended)
        entry.relaunch = event.payload
    }
    if (event.type === 'session.suspended' && event.payload.cause === 'shutdown')
      for (const entry of Object.values(acc.drainingExecutions))
        if (entry.authorization && !entry.ended) entry.suspended = true
    if (event.type === 'execution.ended') acc.endedExecutionInstances[event.payload.instance] = true
    if (event.type === 'execution.ended' && acc.drainingExecutions[event.payload.instance]) {
      const entry = acc.drainingExecutions[event.payload.instance]!
      entry.ended = true
      delete entry.authorization
    }
    if (event.type === 'execution.drain-settled') {
      const entry = acc.drainingExecutions[event.payload.instance]
      if (entry?.correlation === event.payload.correlation) delete entry.authorization
    }
  }
  let attached = acc.attached
  let pausedFlag = acc.pausedFlag
  let terminal = acc.terminal
  let outcome = acc.outcome
  let round = acc.round
  let currentPhase = acc.currentPhase
  let lastCompletedPhase = acc.lastCompletedPhase
  const openEscalations = new Map(acc.openEscalations.map((e) => [e.id, e]))
  const answeredEscalations = acc.answeredEscalations
  const reviewRoundCeilings = acc.reviewRoundCeilings
  let pr = acc.pr
  let prState = acc.prState
  const autoMerge = acc.autoMerge
  let specRev = acc.specRev
  let restartSince = acc.restartSince
  let pinnedAssets = acc.pinnedAssets
  let finalizeCompletedSeq = acc.finalizeCompletedSeq
  const finalizeSteps = acc.finalizeSteps
  const plan = acc.plan
  const implement = acc.implement
  let codeReviewApproved = acc.codeReviewApproved
  let codeReviewApproval = acc.codeReviewApproval
  const planReviewFindings = acc.planReviewFindings
  const codeReviewFindings = acc.codeReviewFindings
  const verify = acc.verify
  let reconcileAttempts = acc.reconcileAttempts
  const observations = acc.observations
  const setupFailures = acc.setupFailures
  let setupFailure = acc.setupFailure
  const dispatchFailures = acc.dispatchFailures
  const executions = acc.executions
  const infrastructureFailures = acc.infrastructureFailures
  let infrastructureFailure = acc.infrastructureFailure
  const cleanupAttempts = acc.cleanupAttempts
  let discardRequest = acc.discardRequest
  const pending = acc.pending
  const suspended = new Map(acc.suspendedSessions.map((s) => [s.session, s]))
  const openSessions = new Map(acc.openSessions.map((s) => [s.session, s]))
  const failures = acc.failures
  /** Work Autobuild started still outruns the open escalations, as of the
   * event being folded: an answer then releases nothing (SPEC §12). */
  const carried = () =>
    escalationCarried({
      openEscalations: [...openEscalations.values()],
      verifyStage: acc.verifyStage,
      verifyCycle: verify.cycleSince,
      maxAttemptSeen: verify.maxAttemptSeen,
      executions,
      liveExecution,
      slotAdmittedSeq: acc.slotAdmittedSeq,
      failures: [dispatchFailures, infrastructureFailures, setupFailures],
    })

  const start = (ctx: PhaseContext): void => {
    currentPhase = ctx
  }
  /** Terminal event for `phase` (§8.4): record completion, close the current
   * context if it is this phase. A terminal with no matching start still
   * records — the reducer is total over any log. */
  const complete = (
    phase: Phase,
    seq: number,
    ctx?: { round?: number; attempt?: number },
  ): void => {
    lastCompletedPhase = { phase, seq, ...ctx }
    if (currentPhase?.phase === phase) currentPhase = undefined
  }
  const setFindings = (per: Finding[][], r: number, findings: Finding[]): void => {
    while (per.length < r) per.push([])
    per[r - 1] = findings
  }

  let lastEvent = acc.lastEvent
  for (const event of events) {
    acc.pollingActivity ??= {}
    advancePollingActivity(acc.pollingActivity, event)
    acc.landing ??= {}
    if (event.type === 'build.janitor-attempt-failed')
      acc.janitor = {
        ...event.payload,
        ...(acc.janitor?.attention ? { attention: true as const } : {}),
        ...(acc.janitor?.escalation ? { escalation: acc.janitor.escalation } : {}),
      }
    if (event.type === 'build.janitor-failing' && acc.janitor) acc.janitor.attention = true
    if (event.type === 'build.janitor-escalated' && acc.janitor)
      acc.janitor.escalation = event.payload.id
    if (event.type === 'build.janitor-recovered') {
      delete acc.janitor
      for (const escalation of [...openEscalations.values()])
        if (escalation.janitor) openEscalations.delete(escalation.id)
    }
    if (event.type === 'target.rewritten') {
      // An episode is a run of rewrites with the same branch and rejected
      // baseline: its first fact's seq identifies it for attention.
      const open = acc.targetRewrite?.payload
      if (
        open === undefined ||
        acc.targetRewriteSince === undefined ||
        open.branch !== event.payload.branch ||
        open.previousSha !== event.payload.previousSha
      )
        acc.targetRewriteSince = event.seq
      acc.targetRewrite = event
    }
    if (
      event.type === 'target.moved' ||
      event.type === 'target.rewrite-cleared' ||
      event.type === 'target.rewrite-recovered' ||
      event.type === 'node.parent-accepted'
    ) {
      delete acc.targetRewrite
      delete acc.targetRewriteSince
    }
    // An accepted rewritten target opens a leaf verify cycle, like a completed
    // reconcile, at the engine's `acceptedRewriteBoundary`: the accept itself,
    // or its pending local owner's first completion after it.
    if (
      acc.kind !== 'node' &&
      event.type === 'target.rewrite-recovered' &&
      event.payload.recovery === 'accepted'
    ) {
      delete acc.acceptedRewriteOwner
      if (event.payload.pendingLocal === undefined)
        verify.cycleSince = Math.max(verify.cycleSince, event.seq)
      else
        acc.acceptedRewriteOwner = { ...event.payload.pendingLocal.owner, acceptedSeq: event.seq }
    }
    const owner = acc.acceptedRewriteOwner
    if (
      owner !== undefined &&
      event.seq > owner.acceptedSeq &&
      (owner.kind === 'phase'
        ? (event.type === 'implement.completed' && owner.phase === 'implement') ||
          (event.type === 'finalize.completed' && owner.phase === 'finalize') ||
          (event.type === 'reconcile.completed' && owner.phase === 'reconcile')
        : event.type === 'finalize.step-completed' && event.payload.step === owner.step)
    ) {
      verify.cycleSince = Math.max(verify.cycleSince, event.seq)
      delete acc.acceptedRewriteOwner
    }
    advanceLanding(acc.landing, event)
    if (event.type.startsWith('integration.')) {
      acc.integration ??= {}
      advanceIntegration(acc.integration, event)
    }
    if (
      event.type.startsWith('node.') ||
      (acc.kind === 'node' && event.type.startsWith('target.'))
    ) {
      acc.nodeRestack ??= { items: [] }
      advanceNodeRestack(acc.nodeRestack, [event])
    }
    if (foldsIntoOptimization(event))
      acc.optimization = advanceOptimization(acc.optimization, [event])
    if (event.type === 'attempt.measurement-requested') {
      const { observedHead: _observedHead, ...measurement } = acc.attemptMeasurement ?? {}
      acc.attemptMeasurement = {
        ...measurement,
        request: { ...structuredClone(event.payload), seq: event.seq },
      }
    }
    if (
      event.type === 'target.moved' &&
      acc.kind !== 'node' &&
      acc.attemptMeasurement?.request !== undefined
    )
      acc.attemptMeasurement = { ...acc.attemptMeasurement, observedHead: event.payload.sha }
    if (event.type === 'attempt.sampled')
      acc.attemptMeasurement = {
        ...acc.attemptMeasurement,
        sampled: { ...structuredClone(event.payload), seq: event.seq },
      }
    if (event.type === 'attempt.measured')
      acc.attemptMeasurement = {
        ...acc.attemptMeasurement,
        measured: { request: event.payload.request, seq: event.seq },
      }
    if (
      event.type === 'escalation.raised' &&
      event.payload.policyCause === 'measurement-failed' &&
      acc.attemptMeasurement?.request !== undefined &&
      acc.attemptMeasurement.sampled?.request === acc.attemptMeasurement.request.id
    )
      acc.attemptMeasurement = {
        ...acc.attemptMeasurement,
        refused: acc.attemptMeasurement.request.id,
      }
    if (event.type === 'attempt.measurement-requested' || event.type === 'attempt.measured')
      acc.landingMeasurement = advanceLandingMeasurement(acc.landingMeasurement, event)
    if (isPanelEvent(event)) acc.panel = advancePanel(acc.panel, event)
    advanceVerifyStage(acc.verifyStage, event)
    if (event.type === 'verify.cancelled') {
      for (const escalation of [...openEscalations.values(), ...answeredEscalations]) {
        const session = escalation.session
        const key = session === undefined ? undefined : acc.verifyStage.owners[session]
        const cancellation = key === undefined ? undefined : acc.verifyStage.cancellations[key]
        if (!cancellation) continue
        if (
          'answeredSeq' in escalation &&
          'resolution' in escalation &&
          escalation.resolution === 'abort'
        )
          pending.abort = pending.abort.filter((command) => command.seq !== escalation.answeredSeq)
        openEscalations.delete(escalation.id)
        const index = answeredEscalations.findIndex((e) => e.id === escalation.id)
        if (index >= 0) answeredEscalations.splice(index, 1)
        if (!acc.verifyStage.superseded.some((e) => e.escalation.id === escalation.id))
          acc.verifyStage.superseded.push({ escalation, cancellation })
      }
    }
    switch (event.type) {
      // Facts the projection does not need (workspace liveness is the
      // dispatcher's concern; finalize post-steps are failure-tolerant §5).
      case 'node.parent-accepted':
        if (acc.kind === 'node') {
          acc.target = event.payload.next.target ?? undefined
          acc.baseBranch = event.payload.next.branch
          delete acc.nodeComparison
          if (acc.integration) {
            delete acc.integration.cycle
            delete acc.integration.observation
          }
        }
        break
      case 'node.opening':
        acc.nodeOpening = event.payload
        break
      case 'node.opened':
        acc.nodeOpened = event.payload
        break
      case 'node.poll-checked':
        acc.nodePolling = { ...event.payload, checkedAt: event.ts }
        break
      case 'node.compared':
        acc.nodeComparison = event.payload
        break
      case 'head.paths-recorded':
        acc.headPaths = foldHeadPaths(acc.headPaths, event.payload, event.seq)
        break
      case 'node.issue-links-recorded': {
        // Idempotent by construction: a repeated fact for a recorded build
        // re-merges the same links and leaves `builds` unchanged.
        const current = acc.nodeIssueLinks ?? { builds: [], links: [] }
        acc.nodeIssueLinks = {
          ...current,
          builds: current.builds.includes(event.payload.build)
            ? current.builds
            : [...current.builds, event.payload.build].sort(),
          links: mergeNodeIssueLinks(current.links, event.payload.issueLinks),
        }
        break
      }
      case 'node.issue-links-published':
        acc.nodeIssueLinks = {
          ...(acc.nodeIssueLinks ?? { builds: [], links: [] }),
          published: {
            pr: event.payload.pr,
            issueLinks: event.payload.issueLinks.map(({ issue, intent }) => ({
              issue,
              intent,
            })),
            seq: event.seq,
          },
        }
        break
      case 'node.rewritten':
        if (acc.nodeComparison)
          acc.nodeComparison = {
            ...acc.nodeComparison,
            headSha: event.payload.head,
          }
        if (pr) pr = { ...pr, headSha: event.payload.head }
        break
      case 'pr.opened':
        pr = event.payload.pr
        prState = 'open'
        break
      case 'build.created':
        acc.slotAdmittedSeq = event.seq
        acc.kind = event.payload.kind
        acc.target = event.payload.target
        acc.baseBranch = event.payload.baseBranch
        pinnedAssets = event.payload.assets ?? []
        acc.issueLinks = (event.payload.issueLinks ?? []).map((link) => ({
          ...link,
        }))
        if (event.payload.profile !== undefined)
          acc.profile = { name: event.payload.profile, configured: true }
        if (event.payload.priority !== undefined) acc.priority = event.payload.priority
        if (event.payload.level !== undefined) acc.priorityLevel = event.payload.level
        break
      case 'build.priority-set':
        acc.priority = event.payload.priority
        if (event.payload.level !== undefined) acc.priorityLevel = event.payload.level
        else delete acc.priorityLevel
        break
      case 'issue-link.downgraded': {
        // One-way and only before the seal: a later, a repeated or an
        // unknown downgrade is inert, so PR composition never changes.
        const { issue, reason } = event.payload
        if (acc.issueLinksSealedSeq !== undefined) break
        acc.issueLinks = acc.issueLinks.map((link) =>
          link.issue === issue && link.intent === 'closes'
            ? { issue, intent: 'refs', downgrade: { reason, seq: event.seq } }
            : link,
        )
        break
      }
      case 'issue-links.sealed':
        acc.issueLinksSealedSeq ??= event.seq
        break
      case 'workspace.provisioned':
      case 'workspace.cleanup-required':
      case 'workspace.fenced':
      case 'workspace.commits-preserved':
      case 'workspace.commits-retained':
      case 'workspace.commits-lost':
      case 'workspace.released':
      case 'pr-summary.requested':
      case 'pr-summary.attempted':
      case 'pr-summary.result':
      case 'pr-summary.settled':
      case 'finalize.step-started':
        break
      case 'publication.requested':
        if (event.payload.operation === 'finalize') acc.issueLinksSealedSeq ??= event.seq
        if (event.payload.operation === 'wait')
          acc.waitPublicationRequests = {
            ...acc.waitPublicationRequests,
            [event.payload.id]: { seq: event.seq },
          }
        break
      case 'publication.lost': {
        if (event.payload.operation !== 'wait') break
        if (acc.waitRequest?.publication?.requestSeq === event.payload.request) {
          acc.waitRequest.publication.lost = true
          break
        }
        const pending = Object.entries(acc.waitPublicationRequests ?? {}).find(
          ([, request]) => request.seq === event.payload.request,
        )
        if (pending !== undefined)
          acc.waitPublicationRequests = {
            ...acc.waitPublicationRequests,
            [pending[0]]: { ...pending[1], lost: true },
          }
        break
      }
      case 'wait.published': {
        if (acc.waitRequest?.id === event.payload.id) {
          if (acc.waitRequest.publication?.sha === event.payload.sha)
            acc.waitRequest.publication.published = true
          break
        }
        const pending = acc.waitPublicationRequests?.[event.payload.id]
        if (pending !== undefined)
          acc.waitPublicationRequests = {
            ...acc.waitPublicationRequests,
            [event.payload.id]: { ...pending, publishedSha: event.payload.sha },
          }
        break
      }
      // Inert loss fact (AUT-328): the dispatcher released a workspace with a
      // pending publication. Recovery runs through the existing
      // abandoned-publication flow (abandonedPublicationPending), which re-runs
      // the phase — the reducer needs no state from it.
      case 'publication.retry-scheduled':
      case 'publication.retry-exhausted':
      case 'publication.candidate-retired':
      case 'history.retained':
      case 'node.history-retained':
      case 'dispatch.comment-posted':
      case 'pr-attachment.designated':
      case 'pr-attachment.hosted':
      case 'pr-attachment.reclaimed':
      case 'pr-attachment.reclaim-failed':
        break

      case 'build.completed':
        terminal = 'done' // terminal, latest wins (§15.5) — in-order overwrite
        outcome = event.payload.outcome
        break
      case 'runner.attached':
        attached = true
        // On a recovery attempt attachment is delayed until setup succeeds,
        // so this fact is also the durable proof that the condition cleared.
        setupFailure = undefined
        break
      case 'runner.setup-failed': {
        const failure = { ...event.payload, seq: event.seq }
        setupFailures.push(failure)
        setupFailure = failure
        break
      }
      case 'dispatch.failed':
        dispatchFailures.push({ ...event.payload, seq: event.seq })
        break
      case 'execution.started':
        executions.push({ ...event.payload, seq: event.seq })
        liveExecution = executions.at(-1)
        infrastructureFailure = undefined
        break
      case 'execution.ended':
        if (liveExecution?.instance === event.payload.instance) liveExecution = undefined
        infrastructureFailure = undefined
        break
      case 'infrastructure.failed': {
        const failure = { ...event.payload, seq: event.seq }
        infrastructureFailures.push(failure)
        infrastructureFailure = failure
        break
      }
      case 'infrastructure.cleanup-attempted':
        cleanupAttempts.push({ ...event.payload, seq: event.seq })
        if (
          event.payload.outcome !== 'unknown' &&
          infrastructureFailure?.workspaceRef === event.payload.workspaceRef
        ) {
          infrastructureFailure = undefined
        }
        break

      // Operator commands (D2): requests queue until the kernel's fact event
      // acknowledges them; one ack clears every earlier request of its kind.
      // Commands are ORDERED events (§15.2.7), so a request also expires every
      // earlier pending request of the opposing kind: a pause countermands a
      // still-pending resume and vice versa. Otherwise a stale retained
      // request would later be acknowledged against the operator's newest
      // command — an old resume un-pausing a later pause.
      case 'build.pause-requested':
        pending.resume = []
        pending.pause.push({
          command: 'pause',
          seq: event.seq,
          reason: event.payload.reason,
          actor: event.actor,
        })
        break
      case 'build.resume-requested':
        pending.pause = []
        pending.resume.push({
          command: 'resume',
          seq: event.seq,
          reason: event.payload.reason,
          actor: event.actor,
        })
        break
      case 'build.abort-requested':
        pending.abort.push({
          command: 'abort',
          seq: event.seq,
          reason: event.payload.reason,
          actor: event.actor,
        })
        break
      case 'build.discard-requested':
        discardRequest = { seq: event.seq, actor: event.actor }
        break
      case 'build.auto-merge-requested':
        if (event.payload.integrationConsent === true) autoMerge.explicitCommandSeq = event.seq
        autoMerge.requested = true
        autoMerge.commandSeq = event.seq
        // A fan-out (or seeded) command carries the default fact it answers; a
        // bare per-build command must preserve the previous provenance.
        if (event.payload.defaultSeq !== undefined) autoMerge.defaultSeq = event.payload.defaultSeq
        break
      case 'build.auto-merge-cancelled':
        autoMerge.requested = false
        autoMerge.commandSeq = event.seq
        if (event.payload.defaultSeq !== undefined) autoMerge.defaultSeq = event.payload.defaultSeq
        break
      case 'build.auto-merge-default-observed':
        // A no-op fan-out still advances the build's provenance. Without it, a
        // matching default fact would stay strictly ahead of a bare per-build
        // command and be re-applied on the next tick, reverting the operator's
        // explicit choice (f_28b3fba1).
        if (event.payload.defaultSeq > (autoMerge.defaultSeq ?? 0)) {
          autoMerge.defaultSeq = event.payload.defaultSeq
        }
        break
      case 'build.paused':
        acc.slotReleasedSeq = event.seq
        pausedFlag = true
        pending.pause = []
        break
      case 'build.resumed':
        pausedFlag = false
        pending.resume = []
        break
      case 'build.aborted':
        // §15.5: the first `build.aborted` accepts the abort. It closes every
        // escalation open at that moment, janitor ones included, without an
        // answer, and ends the janitor failure episode, so a cleanup failure
        // after it escalates under a new id. A repeated abort fact, or one
        // after completion, closes nothing.
        if (terminal === undefined) {
          openEscalations.clear()
          delete acc.janitor
        }
        terminal = 'aborted'
        pending.abort = []
        break

      case 'spec.imported':
      case 'spec.authored':
        specRev = event.payload.artifact.rev
        break
      case 'spec.revised':
        specRev = event.payload.artifact.rev
        if (event.payload.assets !== undefined) pinnedAssets = event.payload.assets
        // §6.3: rev N+1 restarts leaves from plan and nodes from collection. The restart boundary
        // invalidates every approval and result at or before it, so it is also
        // a verify cycle boundary. Finalize post-steps remain in full-log
        // history; consumers use this boundary to select the current spec,
        // matching engine.ts:710-712.
        restartSince = event.seq
        verify.cycleSince = Math.max(verify.cycleSince, event.seq)
        if (acc.wait?.ended && acc.wait.resumedSeq === undefined) acc.wait.resumedSeq = event.seq
        delete reviewRoundCeilings.plan
        delete reviewRoundCeilings.code
        // The kernel's publication of a reopen's spec: the restart it opens
        // is that reopen's restart (kernel/reopen.ts).
        if (
          'operator' in event.payload &&
          acc.reopen?.spec !== undefined &&
          acc.reopen.specPublishedSeq === undefined &&
          event.payload.artifact.rev === acc.reopen.spec.artifact.rev
        )
          acc.reopen.specPublishedSeq = event.seq
        break

      case 'build.reopened': {
        // A later reopen replaces the earlier one. The reopen opens a new
        // code loop (log-index `codeRestartSeq`), so it is a verify cycle
        // boundary, and the loop's human round cap no longer applies.
        const spec = event.payload.spec
        acc.reopen = {
          seq: event.seq,
          ts: event.ts,
          user: event.actor.kind === 'human' ? event.actor.user : 'unknown',
          ...(event.actor.kind === 'human' && event.actor.via !== undefined
            ? { via: event.actor.via }
            : {}),
          ...(event.payload.feedback !== undefined ? { feedback: event.payload.feedback } : {}),
          ...(spec !== undefined
            ? {
                spec: {
                  artifact: { ...spec.artifact },
                  ...(spec.assets !== undefined
                    ? { assets: spec.assets.map((asset) => ({ ...asset })) }
                    : {}),
                },
              }
            : {}),
        }
        verify.cycleSince = Math.max(verify.cycleSince, event.seq)
        delete reviewRoundCeilings.code
        if (spec !== undefined) delete reviewRoundCeilings.plan
        break
      }

      case 'session.started': {
        if (acc.wait?.ended && acc.wait.resumedSeq === undefined) acc.wait.resumedSeq = event.seq
        if (event.payload.profile !== undefined && event.payload.profile.name === acc.profile?.name)
          acc.profile = {
            ...acc.profile,
            configured: event.payload.profile.configured,
          }
        const root = event.payload.continuation?.root ?? event.payload.session
        acc.sessionTotals[root] ??= { activeMs: 0, transcripts: [] }
        const totals = acc.sessionTotals[root]
        totals.activeMs = Math.max(totals.activeMs, event.payload.continuation?.activeMs ?? 0)
        if (event.payload.continuation)
          acc.nativeHandles[event.payload.session] = event.payload.continuation.handle
        if (event.payload.continuation) {
          suspended.delete(event.payload.continuation.predecessor)
          openSessions.delete(event.payload.continuation.predecessor)
        }
        openSessions.set(event.payload.session, {
          continuation: event.payload.continuation,
          budgetMs: event.payload.budgetMs,
          args: event.payload.args,
          account: event.payload.account,
          startedAt: event.ts,
          nativeHandle: event.payload.continuation?.handle,
          session: event.payload.session,
          role: event.payload.role,
          runner: event.payload.runner,
          model: event.payload.model,
          phase: event.payload.phase,
          round: event.payload.round,
          stream: event.payload.stream,
          prompt: event.payload.prompt,
          seq: event.seq,
        })
        break
      }
      case 'session.native-handle-recorded': {
        const { session, phase, round, handle } = event.payload
        const open = openSessions.get(session)
        if (
          open !== undefined &&
          open.phase === phase &&
          open.round === round &&
          open.nativeHandle === undefined
        ) {
          openSessions.set(session, { ...open, nativeHandle: handle })
          acc.nativeHandles[session] = handle
        }
        break
      }
      case 'session.suspended': {
        const open = openSessions.get(event.payload.session)
        if (
          open &&
          open.phase === event.payload.phase &&
          open.round === event.payload.round &&
          !(lastCompletedPhase?.phase === open.phase && lastCompletedPhase.seq > open.seq)
        ) {
          const totals = acc.sessionTotals[open.continuation?.root ?? open.session]!
          totals.activeMs += event.payload.activeMs
          totals.transcripts.push(event.payload.transcript)
          if (event.payload.usage) {
            totals.usage ??= { inputTokens: 0, outputTokens: 0, turns: 0 }
            totals.usage.inputTokens += event.payload.usage.inputTokens
            totals.usage.outputTokens += event.payload.usage.outputTokens
            totals.usage.turns += event.payload.usage.turns
          }
          suspended.set(open.session, {
            ...open,
            nativeHandle: event.payload.handle ?? open.nativeHandle,
            suspensionCause: event.payload.cause,
            suspendedActiveMs: event.payload.activeMs,
            ...(event.payload.execution !== undefined
              ? { suspendedExecution: event.payload.execution }
              : {}),
          })
          openSessions.delete(open.session)
        }
        break
      }
      case 'session.resume-fallback': {
        if (event.payload.stale) break
        suspended.delete(event.payload.session)
        const open = openSessions.get(event.payload.session)
        if (open) {
          const { nativeHandle: _handle, resumed: _resumed, ...fresh } = open
          openSessions.set(open.session, {
            ...fresh,
            nativeResumeFallback: true,
          })
        }
        break
      }
      case 'session.resumed': {
        const open = openSessions.get(event.payload.session)
        if (
          !event.payload.stale &&
          !open?.nativeResumeFallback &&
          open?.continuation &&
          open.continuation.predecessor === event.payload.predecessor &&
          open.continuation.root === event.payload.root &&
          JSON.stringify(open.nativeHandle) === JSON.stringify(event.payload.handle)
        )
          openSessions.set(open.session, { ...open, resumed: true })
        break
      }
      case 'session.ended': {
        const open = openSessions.get(event.payload.session)
        if (open && 'transcript' in event.payload) {
          const totals = acc.sessionTotals[open.continuation?.root ?? open.session]!
          totals.activeMs +=
            event.payload.activeMs ?? Math.max(0, Date.parse(event.ts) - Date.parse(open.startedAt))
          totals.transcripts.push(event.payload.transcript)
          totals.usage ??= { inputTokens: 0, outputTokens: 0, turns: 0 }
          totals.usage.inputTokens += event.payload.usage.inputTokens
          totals.usage.outputTokens += event.payload.usage.outputTokens
          totals.usage.turns += event.payload.usage.turns
        }
        suspended.delete(event.payload.session)
        openSessions.delete(event.payload.session)
        break
      }

      case 'plan.started':
        round = event.payload.round
        plan.round = round
        start({ phase: 'plan', round, seq: event.seq })
        break
      case 'plan.completed':
        round = event.payload.round
        plan.round = round
        plan.artifactRev = event.payload.artifact.rev
        complete('plan', event.seq, { round })
        break
      case 'plan-review.started':
        round = event.payload.round
        start({ phase: 'plan-review', round, seq: event.seq })
        break
      case 'plan-review.verdict':
        round = event.payload.round
        plan.approved = event.payload.verdict === 'approve'
        // Only an approve stands; any other verdict clears it, so
        // `approval !== undefined` ⇔ `approved`.
        if (plan.approved) plan.approval = { seq: event.seq, round }
        else delete plan.approval
        setFindings(planReviewFindings, round, event.payload.findings)
        complete('plan-review', event.seq, { round })
        break
      case 'implement.started':
        round = event.payload.round
        implement.round = round
        start({ phase: 'implement', round, seq: event.seq })
        break
      case 'implement.completed':
        round = event.payload.round
        implement.round = round
        implement.commits = event.payload.commits
        implement.artifactRev = event.payload.artifact.rev
        complete('implement', event.seq, { round })
        break
      case 'implement.declined':
        round = event.payload.round
        implement.round = round
        acc.declined = { round, reason: event.payload.reason, seq: event.seq }
        complete('implement', event.seq, { round })
        break
      case 'code-review.started':
        round = event.payload.round
        start({ phase: 'code-review', round, seq: event.seq })
        break
      case 'code-review.verdict':
        round = event.payload.round
        codeReviewApproved = event.payload.verdict === 'approve'
        codeReviewApproval = codeReviewApproved ? { seq: event.seq, round } : undefined
        // §15.6-A: an approve means the code is settled and verifiable, so it
        // opens a new verify cycle. This tracker is deliberately SEPARATE from
        // `codeReviewApproval` — a later revise clears the approval but must
        // NOT move the cycle boundary backwards (mirrors engine.ts:637, which
        // never resets `latestApproveSeq`).
        if (codeReviewApproved) verify.cycleSince = Math.max(verify.cycleSince, event.seq)
        setFindings(codeReviewFindings, round, event.payload.findings)
        complete('code-review', event.seq, { round })
        break

      case 'verify.config-captured':
        verify.configPin = { ...event.payload, seq: event.seq }
        verify.cycleSince = Math.max(verify.cycleSince, event.seq)
        break
      case 'verify.config-superseded':
      case 'integration.prepared':
        verify.cycleSince = Math.max(verify.cycleSince, event.seq)
        break
      case 'verify.cancelled':
        if (
          acc.verifyStage.cancellations[verifyMemberKey(event.payload.step, event.payload.attempt)]
            ?.seq === event.seq
        )
          complete(verifyPhase(event.payload.step), event.seq, {
            attempt: event.payload.attempt,
          })
        break
      case 'verify.stage-failed':
        break
      case 'verify.started':
        verify.maxAttemptSeen = Math.max(verify.maxAttemptSeen, event.payload.attempt)
        verify.currentStep = event.payload.step
        start({
          phase: verifyPhase(event.payload.step),
          attempt: event.payload.attempt,
          seq: event.seq,
        })
        break
      case 'verify.completed': {
        const result = normalizeVerifyCompletion(event.payload)
        if (acc.verifyStage.cancellations[verifyMemberKey(result.step, result.attempt)]) break
        verify.maxAttemptSeen = Math.max(verify.maxAttemptSeen, result.attempt)
        verify.results.push({
          ...(result.baseSha === undefined ? {} : { baseSha: result.baseSha }),
          ...(result.headSha === undefined ? {} : { headSha: result.headSha }),
          ...(result.restackId === undefined ? {} : { restackId: result.restackId }),
          step: result.step,
          attempt: result.attempt,
          outcome: result.outcome,
          report: result.report,
          ...(result.reason !== undefined ? { reason: result.reason } : {}),
          ...(result.skipCause !== undefined ? { skipCause: result.skipCause } : {}),
          seq: event.seq,
        })
        if (verify.currentStep === result.step) {
          verify.currentStep = undefined
        }
        complete(verifyPhase(result.step), event.seq, {
          attempt: result.attempt,
        })
        break
      }

      case 'finalize.started':
        start({ phase: 'finalize', seq: event.seq })
        break
      case 'finalize.completed':
        acc.issueLinksSealedSeq ??= event.seq
        pr = event.payload.pr
        prState = 'open'
        finalizeCompletedSeq = event.seq
        complete('finalize', event.seq)
        break
      case 'pipeline.settled':
        acc.pipelineSettled = Math.max(acc.pipelineSettled ?? 0, event.payload.cycle)
        acc.slotReleasedSeq = event.seq
        break
      case 'slot.admitted':
        acc.slotAdmittedSeq = event.seq
        if (event.payload.need !== undefined) acc.slotAdmittedNeed = event.payload.need
        else delete acc.slotAdmittedNeed
        break
      case 'finalize.step-completed':
        // §5: post-steps are independent and failure-tolerant — a completion
        // counts whether `ok` is true or false. Retain full-log history with
        // occurrence identity; readers scope it with `seq > restartBoundary`.
        finalizeSteps.push({
          step: event.payload.step,
          ok: event.payload.ok,
          seq: event.seq,
        })
        break

      case 'pr.auto-merge-enabled':
        autoMerge.applied = {
          enabled: true,
          commandSeq: event.payload.commandSeq,
        }
        break
      case 'pr.auto-merge-disabled':
        autoMerge.applied = {
          enabled: false,
          commandSeq: event.payload.commandSeq,
        }
        break
      case 'pr.merged':
        acc.mergedSha = event.payload.sha
        prState = 'merged'
        break
      case 'pr.closed':
        prState = 'closed'
        break
      case 'pr.conflicted':
        prState = 'conflicted'
        break
      case 'pr.checks-failed':
        acc.ciFailure = { ...structuredClone(event.payload), seq: event.seq }
        break
      case 'pr.checks-cleared':
        delete acc.ciFailure
        break
      case 'propose.started':
        start({ phase: 'propose', round: event.payload.round, seq: event.seq })
        break
      case 'propose.completed':
        complete('propose', event.seq, { round: event.payload.round })
        break
      case 'reconcile.started':
        reconcileAttempts = Math.max(reconcileAttempts, event.payload.attempt)
        start({
          phase: 'reconcile',
          attempt: event.payload.attempt,
          seq: event.seq,
        })
        break
      case 'restack.rewritten':
      case 'restack.completed':
        if (acc.kind !== 'node' && implement.commits)
          implement.commits = {
            base: event.payload.targetBase,
            head: event.payload.headSha,
          }
        else if (acc.kind !== 'node') implement.contributionBase = event.payload.targetBase
        if (event.type === 'restack.completed' && prState === 'conflicted') prState = 'open'
        // SPEC §11 "Ticket waits": a clean replay after a verify:* or finalize
        // wait moved the base, so the old cycle's evidence no longer applies.
        // The engine's `leafVerifyCycleInputs` folds the same boundary.
        if (
          event.type === 'restack.completed' &&
          acc.kind !== 'node' &&
          waitResumeReverifies(acc.wait?.phase) &&
          cleanWaitResumeCompletion(event.payload, acc.lastReconcileCompletedSeq ?? 0)
        )
          verify.cycleSince = Math.max(verify.cycleSince, event.seq)
        // SPEC §16 "Clean-restack verification policy": a root-targeting
        // leaf's clean awaiting-landing completion that froze an opted-in
        // policy opens a fresh cycle on the restacked head. The engine's
        // `leafVerifyCycleInputs` folds the same boundary.
        if (
          event.type === 'restack.completed' &&
          acc.kind !== 'node' &&
          event.payload.cleanRestackPolicy !== undefined
        )
          verify.cycleSince = Math.max(verify.cycleSince, event.seq)
        if (pr !== undefined)
          pr = {
            ...pr,
            headSha:
              event.type === 'restack.rewritten'
                ? (event.payload.observedHead ?? event.payload.headSha)
                : event.payload.headSha,
          }
        break
      case 'target.rewrite-recovered':
        // A no-work reprovision reset the branch onto the target snapshot.
        if (acc.kind !== 'node' && event.payload.recovery === 'reprovisioned')
          implement.contributionBase = event.payload.sha
        break
      case 'restack.advanced':
        if (acc.kind !== 'node') implement.contributionBase = event.payload.to
        if (acc.wait?.ended && acc.wait.resumedSeq === undefined) acc.wait.resumedSeq = event.seq
        break
      case 'restack.prepared':
        // A wait-resume restack is the resumed build's first step; it holds a
        // slot from here even when no session follows.
        if (
          event.payload.trigger === 'wait-resume' &&
          acc.wait?.ended &&
          acc.wait.resumedSeq === undefined
        )
          acc.wait.resumedSeq = event.seq
        break
      case 'reconcile.superseded':
        // The abandoned occurrence completed nothing; prState is unchanged.
        if (
          currentPhase?.phase === 'reconcile' &&
          (currentPhase.attempt === undefined || currentPhase.attempt === event.payload.attempt)
        )
          currentPhase = undefined
        break
      case 'reconcile.rewritten':
        if (acc.kind !== 'node' && implement.commits)
          implement.commits = {
            base: event.payload.targetBase,
            head: event.payload.headSha,
          }
        else if (acc.kind !== 'node') implement.contributionBase = event.payload.targetBase
        if (pr !== undefined) pr = { ...pr, headSha: reconcileRewriteHead(event.payload) }
        break
      case 'reconcile.completed': {
        if (acc.kind !== 'node' && 'headSha' in event.payload && pr !== undefined)
          pr = { ...pr, headSha: event.payload.headSha }
        // The terminal payload has no attempt, so preserve it from the
        // matching in-flight occurrence before complete() clears that context.
        // An unmatched completion remains a bare context rather than borrowing
        // the aggregate reconcileAttempts high-water.
        const attempt = currentPhase?.phase === 'reconcile' ? currentPhase.attempt : undefined
        // §15.7: conflicted until a reconcile.completed appears after the
        // pr.conflicted — the PR is open again while verify:* re-runs.
        if (prState === 'conflicted') prState = 'open'
        // Reconciliation changed the code, so verify re-runs in full — a new
        // cycle (§15.7, engine.ts:275).
        verify.cycleSince = Math.max(verify.cycleSince, event.seq)
        acc.lastReconcileCompletedSeq = event.seq
        complete('reconcile', event.seq, attempt !== undefined ? { attempt } : undefined)
        break
      }

      case 'observation.recorded':
        observations.push(event.payload)
        break
      case 'phase.deferral-escalated':
        openEscalations.set(event.payload.id, {
          id: event.payload.id,
          phase: event.payload.phase,
          round: event.payload.round,
          source: 'policy',
          deferral: 'own-build-read',
          question: event.payload.question,
          refs: event.payload.refs,
          seq: event.seq,
        })
        break
      case 'wait.requested':
        if (event.actor.kind !== 'agent') break
        acc.waitRequest = {
          id: event.payload.id,
          session: event.actor.session,
          phase: event.payload.phase,
          round: event.payload.round,
          tickets: [...event.payload.tickets],
          reason: event.payload.reason,
          seq: event.seq,
        }
        if (event.payload.publication !== undefined) {
          const { settlement, ...publication } = event.payload.publication
          const request =
            settlement === 'requested' ? acc.waitPublicationRequests?.[event.payload.id] : undefined
          acc.waitRequest.publication = {
            ...publication,
            published: settlement === 'published' || request?.publishedSha === publication.sha,
            ...(request !== undefined ? { requestSeq: request.seq } : {}),
            ...(request?.lost ? { lost: true as const } : {}),
          }
        }
        delete acc.waitPublicationRequests
        break
      case 'wait.refused':
        if (acc.waitRequest?.id !== event.payload.id || acc.waitRequest.outcome) break
        acc.waitRequest.outcome = {
          kind: 'refused',
          cause: event.payload.cause,
          tickets: [...event.payload.tickets],
          message: event.payload.message,
          seq: event.seq,
        }
        break
      case 'wait.entered': {
        const request = acc.waitRequest
        if (request?.id !== event.payload.id || request.outcome) break
        request.outcome = { kind: 'entered', seq: event.seq }
        acc.wait = {
          id: request.id,
          escalation: event.payload.escalation,
          session: request.session,
          phase: request.phase,
          round: request.round,
          tickets: event.payload.tickets.map((ticket) => ({ ...ticket })),
          reason: event.payload.reason,
          enteredSeq: event.seq,
          enteredAt: event.ts,
        }
        openEscalations.set(event.payload.escalation, {
          id: event.payload.escalation,
          phase: request.phase,
          round: request.round,
          source: 'agent',
          session: request.session,
          wait: { id: request.id },
          question: event.payload.question,
          refs: event.payload.tickets.map((ticket) => ticket.id),
          seq: event.seq,
        })
        break
      }
      case 'wait.ended': {
        const wait = acc.wait
        if (wait?.id !== event.payload.id || wait.ended) break
        wait.ended = { cause: event.payload.cause, seq: event.seq, message: event.payload.message }
        if (!carried()) acc.slotReleasedSeq = event.seq
        const open = openEscalations.get(wait.escalation)
        if (open) {
          openEscalations.delete(open.id)
          answeredEscalations.push({
            ...open,
            answer: event.payload.message,
            resolution: 'guidance',
            answeredSeq: event.seq,
          })
        }
        break
      }
      case 'build.janitor-escalated':
        if (!openEscalations.has(event.payload.id))
          openEscalations.set(event.payload.id, {
            id: event.payload.id,
            phase: 'setup',
            source: 'policy',
            janitor: true,
            question: event.payload.question,
            seq: event.seq,
          })
        break
      case 'escalation.raised': {
        const escalation: OpenEscalation = {
          id: event.payload.id,
          phase: event.payload.phase,
          round: event.payload.round,
          source: event.payload.source,
          ...(event.actor.kind === 'agent' ? { session: event.actor.session } : {}),
          ...(event.payload.policyCause !== undefined
            ? { policyCause: event.payload.policyCause }
            : {}),
          question: event.payload.question,
          refs: event.payload.refs,
          seq: event.seq,
        }
        // A waited ticket can never complete: the raise ends the open wait
        // (closing its escalation as answered, like `wait.ended`) and carries
        // the wait marker, so its answer resumes the declaring phase.
        const wait = acc.wait
        const waitEscalation = wait === undefined ? undefined : openEscalations.get(wait.escalation)
        if (
          event.payload.source === 'policy' &&
          event.payload.policyCause === 'wait-unresolvable' &&
          wait !== undefined &&
          wait.ended === undefined &&
          waitEscalation !== undefined
        ) {
          wait.ended = { cause: 'unresolvable', seq: event.seq, message: event.payload.question }
          openEscalations.delete(waitEscalation.id)
          answeredEscalations.push({
            ...waitEscalation,
            answer: event.payload.question,
            resolution: 'guidance',
            answeredSeq: event.seq,
          })
          escalation.wait = { id: wait.id }
        }
        const key =
          escalation.session === undefined ? undefined : acc.verifyStage.owners[escalation.session]
        const cancellation = key === undefined ? undefined : acc.verifyStage.cancellations[key]
        if (cancellation) acc.verifyStage.superseded.push({ escalation, cancellation })
        else openEscalations.set(escalation.id, escalation)
        break
      }
      case 'escalation.answered': {
        // Matched by id — answers may arrive out of raise order. An answer
        // with no open raise is ignored (total over any prefix).
        const open = openEscalations.get(event.payload.id)
        if (open) {
          if (!carried()) acc.slotReleasedSeq = event.seq
          openEscalations.delete(event.payload.id)
          answeredEscalations.push({
            ...open,
            answer: event.payload.answer,
            resolution: event.payload.resolution,
            ...(event.payload.artifact !== undefined ? { artifact: event.payload.artifact } : {}),
            ...(event.payload.assets !== undefined ? { assets: event.payload.assets } : {}),
            ...(event.payload.reviewRoundCeiling !== undefined
              ? { reviewRoundCeiling: event.payload.reviewRoundCeiling }
              : {}),
            answeredSeq: event.seq,
          })
          if (open.janitor && acc.janitor?.escalation === open.id) acc.janitor.retryRequested = true
          if (open.wait && acc.wait?.id === open.wait.id && !acc.wait.ended)
            acc.wait.ended = { cause: 'operator', seq: event.seq, message: event.payload.answer }
          if (
            event.payload.reviewRoundCeiling !== undefined &&
            open.source === 'policy' &&
            open.policyCause === 'review-round-limit'
          ) {
            if (open.phase === 'plan-review') {
              reviewRoundCeilings.plan = event.payload.reviewRoundCeiling
            } else if (open.phase === 'code-review') {
              reviewRoundCeilings.code = event.payload.reviewRoundCeiling
            }
          }
          // Abort is accepted through either supported operator surface. Keep
          // the answer as the audit reason and project its event identity as
          // the same pending command an explicit abort request creates; the
          // kernel's one build.aborted fact acknowledges both pathways.
          if (event.payload.resolution === 'abort') {
            pending.abort.push({
              command: 'abort',
              seq: event.seq,
              reason: event.payload.answer,
              actor: event.actor,
            })
          }
        }
        break
      }
      case 'phase.failed':
        failures[event.payload.phase] = (failures[event.payload.phase] ?? 0) + 1
        break
    }
    lastEvent = event
  }

  acc.attached = attached
  acc.pausedFlag = pausedFlag
  acc.terminal = terminal
  acc.outcome = outcome
  acc.round = round
  acc.currentPhase = currentPhase
  acc.lastCompletedPhase = lastCompletedPhase
  const running = runningVerifyMembers(acc.verifyStage, verify.cycleSince)
  if (Object.keys(acc.verifyStage.members).length)
    verify.running = running.map((member) => member.step)
  if (acc.verifyStage.concurrent && running.length) {
    verify.currentStep = running.at(-1)!.step
    if (!currentPhase || currentPhase.phase.startsWith('verify:'))
      currentPhase = {
        phase: verifyPhase(running.at(-1)!.step),
        attempt: running.at(-1)!.attempt,
        seq: running.at(-1)!.seq,
      }
  } else if (acc.verifyStage.concurrent) verify.currentStep = undefined
  acc.currentPhase = currentPhase
  acc.openEscalations = [...openEscalations.values()]
  acc.pr = pr
  acc.prState = prState
  acc.specRev = specRev
  acc.restartSince = restartSince
  acc.pinnedAssets = pinnedAssets
  acc.finalizeCompletedSeq = finalizeCompletedSeq
  acc.codeReviewApproved = codeReviewApproved
  acc.codeReviewApproval = codeReviewApproval
  acc.reconcileAttempts = reconcileAttempts
  acc.setupFailure = setupFailure
  acc.infrastructureFailure = infrastructureFailure
  acc.discardRequest = discardRequest
  acc.suspendedSessions = [...suspended.values()]
  acc.openSessions = [...openSessions.values()]
  acc.lastEvent = lastEvent
}

function finishBuild(acc: BuildAcc): BuildState {
  const {
    terminal,
    pausedFlag,
    attached,
    currentPhase,
    lastCompletedPhase,
    lastEvent,
    discardRequest,
    pending,
  } = acc
  const latestExecution = acc.executions.at(-1)

  // §15.5 precedence: aborted/done (terminal, latest wins) > paused >
  // blocked > running > queued. See BuildState.status for the paused+blocked
  // overlap rule.
  const statusOf = (escalations: readonly OpenEscalation[]): BuildStatus =>
    terminal ??
    (pausedFlag
      ? 'paused'
      : escalations.length > 0 || integrationFailed(acc)
        ? 'blocked'
        : acc.kind === 'node' && acc.nodeOpened !== undefined
          ? 'collecting'
          : attached
            ? 'running'
            : 'queued')
  const status = statusOf(acc.openEscalations)
  const statusWithoutJanitorEscalation = acc.openEscalations.some((e) => e.janitor)
    ? statusOf(acc.openEscalations.filter((e) => !e.janitor))
    : undefined

  const active = currentPhase ?? lastCompletedPhase

  return {
    kind: acc.kind,
    target: acc.target,
    baseBranch: acc.baseBranch,
    nodeOpening: acc.nodeOpening,
    mergedSha: acc.mergedSha,
    nodeOpened: acc.nodeOpened,
    integration: acc.integration,
    pollingActivity: acc.pollingActivity,
    nodePolling: acc.nodePolling,
    nodeComparison: acc.nodeComparison,
    ...(acc.nodeIssueLinks !== undefined ? { nodeIssueLinks: acc.nodeIssueLinks } : {}),
    ...(acc.headPaths !== undefined ? { headPaths: structuredClone(acc.headPaths) } : {}),
    nodeRestack: acc.nodeRestack,
    ...(acc.optimization !== undefined ? { optimization: structuredClone(acc.optimization) } : {}),
    ...(acc.attemptMeasurement !== undefined
      ? { attemptMeasurement: structuredClone(acc.attemptMeasurement) }
      : {}),
    ...(acc.landingMeasurement !== undefined
      ? { landingMeasurement: structuredClone(acc.landingMeasurement) }
      : {}),
    ...(acc.panel !== undefined ? { panel: structuredClone(acc.panel) } : {}),
    status,
    ...(statusWithoutJanitorEscalation !== undefined ? { statusWithoutJanitorEscalation } : {}),
    outcome: acc.outcome,
    phase: active?.phase,
    round: acc.round,
    currentPhase,
    lastCompletedPhase,
    openEscalations: [...acc.openEscalations],
    answeredEscalations: acc.answeredEscalations,
    ...(acc.waitRequest !== undefined ? { waitRequest: acc.waitRequest } : {}),
    ...(acc.declined !== undefined ? { declined: { ...acc.declined } } : {}),
    ...(acc.wait !== undefined ? { wait: acc.wait } : {}),
    reviewRoundCeilings: acc.reviewRoundCeilings,
    ...(acc.reopen !== undefined ? { reopen: structuredClone(acc.reopen) } : {}),
    pr: acc.pr,
    prState: acc.prState,
    ...(acc.ciFailure !== undefined ? { ciFailure: structuredClone(acc.ciFailure) } : {}),
    targetRewrite: acc.targetRewrite,
    ...(acc.targetRewriteSince !== undefined ? { targetRewriteSince: acc.targetRewriteSince } : {}),
    janitor: acc.janitor,
    landing: acc.landing,
    autoMerge: acc.autoMerge,
    finalizeCompletedSeq: acc.finalizeCompletedSeq,
    ...(acc.pipelineSettled !== undefined ? { pipelineSettled: acc.pipelineSettled } : {}),
    ...(acc.slotAdmittedSeq !== undefined ? { slotAdmittedSeq: acc.slotAdmittedSeq } : {}),
    ...(acc.slotReleasedSeq !== undefined ? { slotReleasedSeq: acc.slotReleasedSeq } : {}),
    ...(acc.slotAdmittedNeed !== undefined ? { slotAdmittedNeed: acc.slotAdmittedNeed } : {}),
    finalizeSteps: acc.finalizeSteps,
    lastEvent,
    lastSeq: Math.max(lastEvent?.seq ?? 0, acc.compatibility.lastSeq),
    compatibility: structuredClone(acc.compatibility),
    compatibilityDeferredBoundary: acc.compatibilityDeferredBoundary,
    ...(Object.keys(acc.drainingExecutions).length
      ? { drainingExecutions: structuredClone(acc.drainingExecutions) }
      : {}),
    pinnedAssets: acc.pinnedAssets,
    issueLinks: acc.issueLinks,
    ...(acc.issueLinksSealedSeq !== undefined
      ? { issueLinksSealedSeq: acc.issueLinksSealedSeq }
      : {}),
    ...(acc.profile !== undefined ? { profile: { ...acc.profile } } : {}),
    ...(acc.priority !== undefined ? { priority: acc.priority } : {}),
    ...(acc.priorityLevel !== undefined ? { priorityLevel: acc.priorityLevel } : {}),
    specRev: acc.specRev,
    restartSince: acc.restartSince,
    plan: acc.plan,
    implement: acc.implement,
    codeReviewApproved: acc.codeReviewApproved,
    codeReviewApproval: acc.codeReviewApproval,
    reviewFindings: {
      planReview: acc.planReviewFindings,
      codeReview: acc.codeReviewFindings,
    },
    verifyStage: acc.verifyStage,
    verify: acc.verify,
    reconcileAttempts: acc.reconcileAttempts,
    observations: acc.observations,
    setupFailures: acc.setupFailures,
    setupFailure: acc.setupFailure,
    dispatchFailures: acc.dispatchFailures,
    executions: acc.executions,
    ...(latestExecution && !acc.endedExecutionInstances[latestExecution.instance]
      ? { openExecution: latestExecution }
      : {}),
    infrastructureFailures: acc.infrastructureFailures,
    infrastructureFailure: acc.infrastructureFailure,
    cleanupAttempts: acc.cleanupAttempts,
    ...(terminal === undefined && discardRequest !== undefined ? { discardRequest } : {}),
    pendingCommands: [...pending.pause, ...pending.resume, ...pending.abort].sort(
      (a, b) => a.seq - b.seq,
    ),
    sessions: {
      totals: structuredClone(acc.sessionTotals),
      suspended: [...acc.suspendedSessions],
      open: [...acc.openSessions],
      nativeHandles: { ...acc.nativeHandles },
    },
    failures: acc.failures,
  }
}

/** The incremental form of `reduceBuild`: advance a carried accumulator with
 * only the events newer than it, then derive the state. */
export const buildReducer: IncrementalReducer<BuildAcc, AbEvent, BuildState> = defineReducer({
  identity: 'build',
  rawEvents: true,
  initial: initialBuildAcc,
  fold: foldBuild,
  finish: finishBuild,
})

export function reduceBuild(events: AbEvent[]): BuildState {
  const acc = initialBuildAcc()
  foldBuild(acc, events)
  return finishBuild(acc)
}
