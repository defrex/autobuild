import {
  initialReadDeferrals,
  foldReadDeferrals,
  type ReadDeferralsAcc,
  type ReadDeferral,
} from './read-deferrals'
import { leafRestackReducer, type LeafRestackState } from './leaf-restack-state'
/**
 * The engine's raw-log index (see `LogIndex`): the projections `reduceBuild`
 * does not carry. Extracted from `engine.ts` as an incremental reducer.
 *
 * The restart boundary (`restartSeq`, the seq of the LAST `spec.revised` in
 * array order) is only known once the whole log has been read, and a later
 * `spec.revised` retroactively demotes events already folded as post-restart.
 * The accumulator therefore has two parts: running state that never depends on
 * the boundary (folded as the loop always did), and an in-array-order candidate
 * list of compact records for every event the post-restart projections read.
 * `finish` replays the candidates against the final `restartSeq`, so any array
 * order — including shuffled — reproduces the whole-array result exactly.
 */
import type { AbEvent } from '../events/catalog'
import {
  normalizeVerifyCompletion,
  type CleanRestackPolicy,
  type EventPayload,
  type VerifySkipCause,
} from '../events/payloads'
import {
  verifyPhase,
  type ArtifactRef,
  type Feedback,
  type Finding,
  type ReviewVerdictKind,
  type VerifyOutcome,
} from '../ontology'
import { defineReducer } from './incremental'
import { cleanWaitResumeCompletion, waitResumeReverifies } from './ticket-wait'

// ── Raw-log index ────────────────────────────────────────────────────────────
//
// Every field here is a projection the reducer does not carry (or carries
// without the seq the engine routes on). Loop and verify progress counts only
// events with seq > restartSeq (§6.3 immutability: every reviewer approves
// conformance to ONE spec revision — a drifting spec silently converts
// approvals into approvals-of-something-else, so approvals of an old spec do
// not carry across `spec.revised`).

export interface VerdictRecord {
  seq: number
  round: number
  verdict: ReviewVerdictKind
  findings: Finding[]
  reason?: string
}

export interface PlanCompletionRecord {
  seq: number
  artifact: ArtifactRef
  verifySteps?: string[]
}

export interface RoundRecord {
  startedSeq?: number
  completedSeq?: number
  /** Plan only. Kept separately so approval snapshots this exact completion. */
  planCompletion?: PlanCompletionRecord
  verdict?: VerdictRecord
}

export interface LoopIndex {
  /**
   * Max round in any of this loop's events over the FULL log. Round numbers
   * continue monotonically across spec restarts (next round = max round ever
   * seen + 1) so the log stays unambiguous: "plan round 1" must name exactly
   * one producer run, not one per spec revision.
   */
  maxRoundEver: number
  /** Max round with post-restart events; 0 when the loop is untouched. */
  maxRound: number
  /** Post-restart per-round event records (latest occurrence wins). */
  rounds: Map<number, RoundRecord>
  /** Latest post-restart revise verdict — the findings-feedback source. */
  latestRevise?: VerdictRecord
  /** seq of the latest post-restart approve verdict (verify cycle boundary). */
  latestApproveSeq: number
  /** Plan only: the completion present when the latest approve verdict landed.
   * A later orphan or superseded completion cannot replace this snapshot. */
  approvedPlan?: PlanCompletionRecord
  /** Findings per round (index round-1), post-restart — stalledChains input.
   * The reducer's reviewFindings spans restarts; this one must not. */
  findingsByRound: Finding[][]
}

export interface VerifyStartRecord {
  seq: number
  attempt: number
  baseSha?: string
  headSha?: string
  restackId?: string
}

export interface VerifyRecord {
  baseSha?: string
  headSha?: string
  restackId?: string
  seq: number
  step: string
  attempt: number
  outcome: VerifyOutcome
  report?: ArtifactRef
  skipCause?: VerifySkipCause
  reason?: string
}

export interface GuidanceDelivery {
  escalation: string
  /** seq of the matching `session.started` that made the carrier actionable. */
  seq: number
}

export interface ReconcileStartRecord {
  restackId?: string
  seq: number
  attempt: number
  baseSha: string
}

export interface ReconcileCompletionRecord extends ReconcileStartRecord {
  completedSeq: number
}

export interface ReconcileProgressRecord {
  seq: number
  conflictSeq: number
  attempt: number
  baseSha: string
}

export interface LogIndex {
  readDeferrals: ReadDeferral[]
  restack: LeafRestackState
  /** Latest post-restart policy fact; authoritative only for its originating
   * reconcile completion, never for a newer review or reconcile cycle. */
  reconcilePolicy?: {
    cycle?: number
    reconcileSeq: number
    steps: { step: string; enabled: boolean; source: string }[]
  }
  /** seq of the latest `spec.revised`, else 0 — the restart boundary (§6.3). */
  restartSeq: number
  /** The code half's boundary: the later of `restartSeq` and the latest
   * `build.reopened` (§15.7). A reopen restarts the code loop, verify,
   * reconcile and finalize records while the plan stays approved. */
  codeRestartSeq: number
  plan: LoopIndex
  code: LoopIndex
  /** Post-restart `verify.completed` facts with seq, for the same sequence-based
   * cycle boundary query exposed by the reducer (§15.6-A). */
  verifyCompleted: VerifyRecord[]
  /** Post-restart `verify.started` facts — a crashed step re-runs at the SAME
   * attempt (§15.6-C), so the current cycle's attempt must be readable from
   * its start events even before any completion lands. */
  verifyStarted: VerifyStartRecord[]
  /**
   * Max verify attempt in any `verify.started`/`verify.completed` over the
   * FULL log. Attempt numbers continue monotonically across spec restarts and
   * reconcile cycles — the same rationale as LoopIndex.maxRoundEver: the log
   * stays unambiguous ("verify attempt 2" names exactly one cycle) and D5
   * failure keys (verify:<step>, round = attempt) never collide across cycles.
   * This high-water allocates attempt numbers; current-cycle membership is
   * independently sequence-based.
   */
  maxVerifyAttemptEver: number
  /** seq of the latest post-restart `reconcile.completed` — cycle boundary
   * input: reconciliation changed code, verify re-runs in full (§15.7). */
  verifyConfigBoundary: number
  lastReconcileCompletedSeq: number
  /** seq of the latest post-restart clean wait-resume `restack.completed`
   * for a wait declared in verify:* or finalize, else 0 — a verify cycle
   * boundary: the restacked base re-verifies from the first step (SPEC §11
   * "Ticket waits"). Deliberately not a replay boundary. */
  waitResumeVerifyBoundary: number
  /** That completion's restack cycle (its `restack.gates` key), else 0. */
  waitResumeVerifyCycle: number
  /** seq of the latest post-restart leaf `restack.completed` that carries a
   * frozen `cleanRestackPolicy`, else 0 — a verify cycle boundary: the
   * cleanly restacked head re-runs the opted-in steps before landing (SPEC
   * §16 "Clean-restack verification policy"). Deliberately not a replay
   * boundary. */
  cleanRestackVerifyBoundary: number
  /** That completion's restack cycle (its `restack.gates` key), else 0. */
  cleanRestackVerifyCycle: number
  /** That completion's frozen policy; the engine applies it only while the
   * boundary is the newest code boundary. */
  cleanRestackPolicy?: CleanRestackPolicy
  /** seq of the latest post-restart `implement.completed` — a verify failure
   * with an implement round after it was already routed (§15.6-A). */
  lastImplementCompletedSeq: number
  /** Post-restart `finalize.completed` seen (the reducer only projects pr). */
  finalizeCompleted: boolean
  /** Post-restart `finalize.step-completed` steps, ok true OR false —
   * post-steps are failure-tolerant (§5), so any completion counts. */
  finalizeStepsDone: Set<string>
  /** The finalize post-step started after this scope's `finalize.completed`
   * and not yet completed: the occurrence that owns any local commit made
   * inside it. A post-step does not set the build's current phase. */
  openFinalizeStep?: { step: string; seq: number }
  /** Latest `pr.conflicted` (full log — the epilogue is restart-orthogonal);
   * only its seq is needed for policy/dedupe. Its baseSha is detection-time
   * evidence, not the reconcile merge target (§15.7). */
  lastConflict?: { seq: number }
  /** A `reconcile.started` after lastConflict without its completion — a
   * crashed reconcile re-runs the SAME attempt from its start (§15.6-C). */
  conflictReconcileStarted?: { attempt: number }
  /** Most recent completed reconcile, paired with the latest same-occurrence
   * start so crash retries use the base that actually completed. */
  lastReconcileCompleted?: ReconcileCompletionRecord
  /** The reconcile occurrence started and neither completed nor superseded,
   * and whether its resolution already recorded a publish intent. */
  openReconcile?: ReconcileStartRecord & { intended: boolean }
  /** Explicit authoritative observation for the current repeat conflict. */
  lastConflictProgressCheck?: ReconcileProgressRecord
  /** Distinct completed attempts observed still conflicted at the same base.
   * A later attempt start supplies the observation for pre-event logs. */
  reconcileNoProgressCount: number
  /** Guidance carriers that reached a matching durable session launch.
   * Plan, implement, and agent-verify starts may cite feedback (§15.3), but a
   * citation alone remains recoverable across the pre-launch crash boundary.
   * Only a later `session.started` for the same phase and round/attempt marks
   * that answer delivered (§15.6-B). */
  guidanceDeliveries: GuidanceDelivery[]
}

type ReviewVerdictPayload = EventPayload<'plan-review.verdict'>

type LoopName = 'plan' | 'code'

/** A post-restart candidate: the fields the replay reads, in array order. */
export type LogIndexCandidate =
  | { kind: 'round-start'; loop: LoopName; seq: number; round: number }
  | {
      kind: 'plan-completed'
      seq: number
      round: number
      artifact: ArtifactRef
      verifySteps?: string[]
    }
  | { kind: 'round-touch'; loop: LoopName; seq: number; round: number }
  | { kind: 'round-completed'; loop: LoopName; seq: number; round: number }
  | {
      kind: 'verdict'
      loop: LoopName
      seq: number
      round: number
      verdict: ReviewVerdictKind
      findings: Finding[]
      reason?: string
    }
  | { kind: 'implement-completed'; seq: number }
  | ({ kind: 'verify-started' } & VerifyStartRecord)
  | { kind: 'reconcile-policy'; seq: number; policy: NonNullable<LogIndex['reconcilePolicy']> }
  | { kind: 'verify-completed'; record: VerifyRecord }
  | { kind: 'finalize-completed'; seq: number }
  | { kind: 'finalize-step'; seq: number; step: string }
  | { kind: 'finalize-step-started'; seq: number; step: string }
  | { kind: 'reconcile-completed'; seq: number }
  | { kind: 'config-superseded'; seq: number }
  | { kind: 'wait-resume-restacked'; seq: number; cycle: number }
  | { kind: 'clean-restack-restacked'; seq: number; cycle: number; policy: CleanRestackPolicy }

export interface LogIndexAcc {
  readDeferrals: ReadDeferralsAcc
  restack: LeafRestackState
  /** Full-log running state. */
  restartSeq: number
  /** seq of the latest `build.reopened`, else 0. */
  reopenSeq: number
  maxRoundEver: { plan: number; code: number }
  maxVerifyAttemptEver: number
  pendingGuidanceStarts: Record<string, { escalation: string; seq: number }>
  guidanceDeliveries: GuidanceDelivery[]
  lastConflict?: { seq: number }
  conflictSeqs: number[]
  conflictReconcileStarted?: { attempt: number }
  activeReconcileStart?: ReconcileStartRecord
  activeReconcileIntended?: boolean
  reconcileStarts: ReconcileStartRecord[]
  reconcileCompletions: ReconcileCompletionRecord[]
  reconcileProgressChecks: ReconcileProgressRecord[]
  /** The latest agent wait request, settled once refused or entered; the
   * same guards the build reducer applies to `wait.requested`. */
  waitRequest?: { id: string; phase: string; settled?: boolean }
  /** The declaring phase of the latest entered wait. */
  waitPhase?: string
  /** Post-restart candidates, replayed in `finish` against the final restart. */
  candidates: LogIndexCandidate[]
}

function initialLogIndexAcc(): LogIndexAcc {
  return {
    readDeferrals: initialReadDeferrals(),
    restack: { gates: {} },
    restartSeq: 0,
    reopenSeq: 0,
    maxRoundEver: { plan: 0, code: 0 },
    maxVerifyAttemptEver: 0,
    pendingGuidanceStarts: {},
    guidanceDeliveries: [],
    conflictSeqs: [],
    reconcileStarts: [],
    reconcileCompletions: [],
    reconcileProgressChecks: [],
    candidates: [],
  }
}

function emptyLoop(): LoopIndex {
  return {
    maxRoundEver: 0,
    maxRound: 0,
    rounds: new Map(),
    latestApproveSeq: 0,
    findingsByRound: [],
  }
}

function foldLogIndex(acc: LogIndexAcc, events: readonly AbEvent[]): void {
  foldReadDeferrals(acc.readDeferrals, events)
  acc.restack = leafRestackReducer.advance(acc.restack, events)
  const noteRound = (loop: LoopName, round: number): void => {
    if (round > acc.maxRoundEver[loop]) acc.maxRoundEver[loop] = round
  }
  const noteGuidanceStart = (key: string, feedback: Feedback | undefined, seq: number): void => {
    // A newer start is the authoritative carrier for this exact occurrence.
    // In particular, a guidance-free retry must not let its later session
    // consume an older citation that never launched.
    if (feedback !== undefined && 'guidance' in feedback) {
      acc.pendingGuidanceStarts[key] = {
        escalation: feedback.guidance.escalation,
        seq,
      }
    } else {
      delete acc.pendingGuidanceStarts[key]
    }
  }

  for (const event of events) {
    switch (event.type) {
      case 'spec.revised':
        acc.restartSeq = event.seq
        break
      case 'build.reopened':
        acc.reopenSeq = Math.max(acc.reopenSeq, event.seq)
        break
      case 'plan.started':
        noteGuidanceStart(`plan@${event.payload.round}`, event.payload.feedback, event.seq)
        noteRound('plan', event.payload.round)
        acc.candidates.push({
          kind: 'round-start',
          loop: 'plan',
          seq: event.seq,
          round: event.payload.round,
        })
        break
      case 'plan.completed':
        noteRound('plan', event.payload.round)
        acc.candidates.push({
          kind: 'plan-completed',
          seq: event.seq,
          round: event.payload.round,
          artifact: event.payload.artifact,
          ...(event.payload.verifySteps !== undefined
            ? { verifySteps: [...event.payload.verifySteps] }
            : {}),
        })
        break
      case 'plan-review.started':
        noteRound('plan', event.payload.round)
        acc.candidates.push({
          kind: 'round-touch',
          loop: 'plan',
          seq: event.seq,
          round: event.payload.round,
        })
        break
      case 'plan-review.verdict':
        noteRound('plan', event.payload.round)
        acc.candidates.push(verdictCandidate('plan', event.payload, event.seq))
        break

      case 'implement.started':
        noteGuidanceStart(`implement@${event.payload.round}`, event.payload.feedback, event.seq)
        noteRound('code', event.payload.round)
        acc.candidates.push({
          kind: 'round-start',
          loop: 'code',
          seq: event.seq,
          round: event.payload.round,
        })
        break
      case 'implement.completed':
        noteRound('code', event.payload.round)
        acc.candidates.push({
          kind: 'round-completed',
          loop: 'code',
          seq: event.seq,
          round: event.payload.round,
        })
        acc.candidates.push({ kind: 'implement-completed', seq: event.seq })
        break
      case 'code-review.started':
        noteRound('code', event.payload.round)
        acc.candidates.push({
          kind: 'round-touch',
          loop: 'code',
          seq: event.seq,
          round: event.payload.round,
        })
        break
      case 'code-review.verdict':
        noteRound('code', event.payload.round)
        acc.candidates.push(verdictCandidate('code', event.payload, event.seq))
        break

      case 'verify.config-captured':
      case 'verify.config-superseded':
        acc.candidates.push({ kind: 'config-superseded', seq: event.seq })
        break
      case 'verify.started':
        noteGuidanceStart(
          `${verifyPhase(event.payload.step)}@${event.payload.attempt}`,
          event.payload.feedback,
          event.seq,
        )
        acc.maxVerifyAttemptEver = Math.max(acc.maxVerifyAttemptEver, event.payload.attempt)
        acc.candidates.push({
          kind: 'verify-started',
          ...(event.payload.baseSha === undefined ? {} : { baseSha: event.payload.baseSha }),
          ...(event.payload.headSha === undefined ? {} : { headSha: event.payload.headSha }),
          ...(event.payload.restackId === undefined ? {} : { restackId: event.payload.restackId }),
          seq: event.seq,
          attempt: event.payload.attempt,
        })
        break
      case 'session.started': {
        if (event.payload.round === undefined) break
        const key = `${event.payload.phase}@${event.payload.round}`
        const carrier = acc.pendingGuidanceStarts[key]
        if (carrier !== undefined && carrier.seq < event.seq) {
          acc.guidanceDeliveries.push({
            escalation: carrier.escalation,
            seq: event.seq,
          })
          delete acc.pendingGuidanceStarts[key]
        }
        break
      }
      case 'verify.reconcile-policy-captured':
        acc.candidates.push({ kind: 'reconcile-policy', seq: event.seq, policy: event.payload })
        break
      case 'verify.completed': {
        const result = normalizeVerifyCompletion(event.payload)
        acc.maxVerifyAttemptEver = Math.max(acc.maxVerifyAttemptEver, result.attempt)
        acc.candidates.push({
          kind: 'verify-completed',
          record: {
            seq: event.seq,
            ...(result.baseSha === undefined ? {} : { baseSha: result.baseSha }),
            ...(result.headSha === undefined ? {} : { headSha: result.headSha }),
            ...(result.restackId === undefined ? {} : { restackId: result.restackId }),
            step: result.step,
            attempt: result.attempt,
            outcome: result.outcome,
            ...(result.report !== undefined ? { report: result.report } : {}),
            ...(result.reason !== undefined ? { reason: result.reason } : {}),
            ...(result.skipCause !== undefined ? { skipCause: result.skipCause } : {}),
          },
        })
        break
      }

      case 'finalize.completed':
        acc.candidates.push({ kind: 'finalize-completed', seq: event.seq })
        break
      case 'finalize.step-completed':
        acc.candidates.push({
          kind: 'finalize-step',
          seq: event.seq,
          step: event.payload.step,
        })
        break
      case 'finalize.step-started':
        acc.candidates.push({
          kind: 'finalize-step-started',
          seq: event.seq,
          step: event.payload.step,
        })
        break

      case 'pr.conflicted':
        acc.lastConflict = { seq: event.seq }
        acc.conflictSeqs.push(event.seq)
        delete acc.conflictReconcileStarted
        break
      case 'reconcile.progress-checked':
        acc.reconcileProgressChecks.push({ seq: event.seq, ...event.payload })
        break
      case 'reconcile.started': {
        const start = { seq: event.seq, ...event.payload }
        acc.reconcileStarts.push(start)
        acc.activeReconcileStart = start
        delete acc.activeReconcileIntended
        if (acc.lastConflict !== undefined && event.seq > acc.lastConflict.seq) {
          acc.conflictReconcileStarted = { attempt: event.payload.attempt }
        }
        break
      }
      case 'reconcile.completed':
        acc.candidates.push({ kind: 'reconcile-completed', seq: event.seq })
        if (acc.activeReconcileStart !== undefined) {
          acc.reconcileCompletions.push({
            ...acc.activeReconcileStart,
            completedSeq: event.seq,
          })
          delete acc.activeReconcileStart
        }
        delete acc.activeReconcileIntended
        delete acc.conflictReconcileStarted
        break
      case 'wait.requested':
        if (event.actor.kind !== 'agent') break
        acc.waitRequest = { id: event.payload.id, phase: event.payload.phase }
        break
      case 'wait.refused':
        if (acc.waitRequest?.id === event.payload.id) acc.waitRequest.settled = true
        break
      case 'wait.entered':
        if (acc.waitRequest?.id !== event.payload.id || acc.waitRequest.settled) break
        acc.waitRequest.settled = true
        acc.waitPhase = acc.waitRequest.phase
        break
      case 'restack.completed':
        if (event.payload.trigger === 'wait-resume' && waitResumeReverifies(acc.waitPhase))
          acc.candidates.push({
            kind: 'wait-resume-restacked',
            seq: event.seq,
            cycle: event.payload.cycle,
          })
        if (event.payload.cleanRestackPolicy !== undefined)
          acc.candidates.push({
            kind: 'clean-restack-restacked',
            seq: event.seq,
            cycle: event.payload.cycle,
            policy: event.payload.cleanRestackPolicy,
          })
        break
      case 'reconcile.publish-intended':
        if (acc.activeReconcileStart?.attempt === event.payload.attempt)
          acc.activeReconcileIntended = true
        break
      case 'reconcile.superseded':
        // An abandoned occurrence completes nothing; the next attempt starts fresh.
        if (acc.activeReconcileStart?.attempt === event.payload.attempt) {
          delete acc.activeReconcileStart
          delete acc.activeReconcileIntended
        }
        delete acc.conflictReconcileStarted
        break

      default:
        break
    }
  }
}

function verdictCandidate(
  loop: LoopName,
  payload: ReviewVerdictPayload,
  seq: number,
): LogIndexCandidate {
  return {
    kind: 'verdict',
    loop,
    seq,
    round: payload.round,
    verdict: payload.verdict,
    findings: payload.findings,
    ...(payload.reason !== undefined ? { reason: payload.reason } : {}),
  }
}

/** Whether a candidate belongs to the code half of the pipeline, which a
 * reopen restarts. Plan-loop records keep the spec restart boundary alone. */
function codeCandidate(candidate: LogIndexCandidate): boolean {
  switch (candidate.kind) {
    case 'round-start':
    case 'round-touch':
    case 'round-completed':
    case 'verdict':
      return candidate.loop === 'code'
    case 'plan-completed':
      return false
    default:
      return true
  }
}

function finishLogIndex(acc: LogIndexAcc): LogIndex {
  const { restartSeq } = acc
  const codeRestartSeq = Math.max(restartSeq, acc.reopenSeq)
  const plan = emptyLoop()
  const code = emptyLoop()
  plan.maxRoundEver = acc.maxRoundEver.plan
  code.maxRoundEver = acc.maxRoundEver.code
  const loops = { plan, code }
  const verifyCompleted: VerifyRecord[] = []
  const verifyStarted: VerifyStartRecord[] = []
  const finalizeStepsDone = new Set<string>()
  let reconcilePolicy: LogIndex['reconcilePolicy']
  let verifyConfigBoundary = 0
  let lastReconcileCompletedSeq = 0
  let waitResumeVerifyBoundary = 0
  let waitResumeVerifyCycle = 0
  let cleanRestackVerifyBoundary = 0
  let cleanRestackVerifyCycle = 0
  let cleanRestackPolicy: CleanRestackPolicy | undefined
  let lastImplementCompletedSeq = 0
  let finalizeCompleted = false
  let openFinalizeStep: LogIndex['openFinalizeStep']

  const roundRecord = (loop: LoopIndex, r: number): RoundRecord => {
    if (r > loop.maxRound) loop.maxRound = r
    let record = loop.rounds.get(r)
    if (record === undefined) {
      record = {}
      loop.rounds.set(r, record)
    }
    return record
  }

  // Replay only what is post-restart under the FINAL boundary, in array order.
  // The code half also drops what a later reopen restarted.
  for (const candidate of acc.candidates) {
    const seq = candidate.kind === 'verify-completed' ? candidate.record.seq : candidate.seq
    if (seq <= restartSeq) continue
    if (seq <= codeRestartSeq && codeCandidate(candidate)) continue
    switch (candidate.kind) {
      case 'round-start':
        roundRecord(loops[candidate.loop], candidate.round).startedSeq = candidate.seq
        break
      case 'plan-completed': {
        const record = roundRecord(plan, candidate.round)
        record.completedSeq = candidate.seq
        record.planCompletion = {
          seq: candidate.seq,
          artifact: candidate.artifact,
          ...(candidate.verifySteps !== undefined
            ? { verifySteps: [...candidate.verifySteps] }
            : {}),
        }
        break
      }
      case 'round-touch':
        roundRecord(loops[candidate.loop], candidate.round)
        break
      case 'round-completed':
        roundRecord(loops[candidate.loop], candidate.round).completedSeq = candidate.seq
        break
      case 'verdict': {
        const loop = loops[candidate.loop]
        const record = roundRecord(loop, candidate.round)
        const verdict: VerdictRecord = {
          seq: candidate.seq,
          round: candidate.round,
          verdict: candidate.verdict,
          findings: candidate.findings,
          reason: candidate.reason,
        }
        record.verdict = verdict
        if (candidate.verdict === 'revise') loop.latestRevise = verdict
        if (candidate.verdict === 'approve') {
          loop.latestApproveSeq = candidate.seq
          // Snapshot at verdict time. A plan.completed appended later — even
          // for this round — was never reviewed and therefore has no authority.
          if (loop === plan) loop.approvedPlan = record.planCompletion
        }
        // Findings per round, reducer-style padding (rounds without verdicts
        // stay empty — including every pre-restart round, which is the point).
        while (loop.findingsByRound.length < candidate.round) loop.findingsByRound.push([])
        loop.findingsByRound[candidate.round - 1] = candidate.findings
        break
      }
      case 'implement-completed':
        lastImplementCompletedSeq = candidate.seq
        break
      case 'config-superseded':
        verifyConfigBoundary = Math.max(verifyConfigBoundary, candidate.seq)
        break
      case 'verify-started':
        verifyStarted.push({
          seq: candidate.seq,
          attempt: candidate.attempt,
          ...(candidate.baseSha === undefined ? {} : { baseSha: candidate.baseSha }),
          ...(candidate.headSha === undefined ? {} : { headSha: candidate.headSha }),
          ...(candidate.restackId === undefined ? {} : { restackId: candidate.restackId }),
        })
        break
      case 'reconcile-policy':
        reconcilePolicy = candidate.policy
        break
      case 'verify-completed':
        verifyCompleted.push({ ...candidate.record })
        break
      case 'finalize-completed':
        finalizeCompleted = true
        openFinalizeStep = undefined
        break
      case 'finalize-step':
        finalizeStepsDone.add(candidate.step)
        if (openFinalizeStep?.step === candidate.step) openFinalizeStep = undefined
        break
      case 'finalize-step-started':
        if (finalizeCompleted) openFinalizeStep = { step: candidate.step, seq: candidate.seq }
        break
      case 'reconcile-completed':
        lastReconcileCompletedSeq = candidate.seq
        break
      case 'wait-resume-restacked':
        if (
          candidate.seq > waitResumeVerifyBoundary &&
          cleanWaitResumeCompletion(
            { trigger: 'wait-resume', ...candidate },
            lastReconcileCompletedSeq,
          )
        ) {
          waitResumeVerifyBoundary = candidate.seq
          waitResumeVerifyCycle = candidate.cycle
        }
        break
      case 'clean-restack-restacked':
        if (candidate.seq > cleanRestackVerifyBoundary) {
          cleanRestackVerifyBoundary = candidate.seq
          cleanRestackVerifyCycle = candidate.cycle
          cleanRestackPolicy = candidate.policy
        }
        break
    }
  }

  const { lastConflict, reconcileStarts, reconcileProgressChecks } = acc
  const conflictSeqs = new Set(acc.conflictSeqs)

  // One completed occurrence per monotonic attempt. A later duplicate
  // completion is safer to pair with its own latest start than with an older
  // aggregate high-water, and malformed unmatched completions classify nothing.
  const completedByAttempt = new Map<number, ReconcileCompletionRecord>()
  for (const completion of acc.reconcileCompletions) {
    completedByAttempt.set(completion.attempt, completion)
  }
  const completed = [...completedByAttempt.values()].sort(
    (left, right) => left.completedSeq - right.completedSeq,
  )

  let reconcileNoProgressCount = 0
  for (const completion of completed) {
    const nextStart = reconcileStarts.find(
      (start) => start.seq > completion.completedSeq && start.attempt > completion.attempt,
    )
    const observationLimit = nextStart?.seq ?? Number.POSITIVE_INFINITY
    // Explicit checks win over the historical fallback. Use the latest one
    // that could have routed this next occurrence; duplicate conflict facts do
    // not count one completed reconcile more than once.
    const explicit = reconcileProgressChecks
      .filter(
        (check) =>
          check.attempt === completion.attempt &&
          check.seq > completion.completedSeq &&
          check.seq < observationLimit &&
          check.conflictSeq > completion.completedSeq &&
          check.seq > check.conflictSeq &&
          conflictSeqs.has(check.conflictSeq),
      )
      .at(-1)
    const observedBase = explicit?.baseSha ?? nextStart?.baseSha
    if (observedBase === completion.baseSha) reconcileNoProgressCount += 1
  }

  const lastReconcileCompleted = completed.at(-1)
  const lastConflictProgressCheck =
    lastConflict === undefined || lastReconcileCompleted === undefined
      ? undefined
      : reconcileProgressChecks
          .filter(
            (check) =>
              check.conflictSeq === lastConflict.seq &&
              check.attempt === lastReconcileCompleted.attempt &&
              check.seq > lastConflict.seq,
          )
          .at(-1)

  return {
    readDeferrals: structuredClone(acc.readDeferrals.pending),
    restack: structuredClone(acc.restack),
    restartSeq,
    codeRestartSeq,
    plan,
    code,
    verifyCompleted,
    verifyStarted,
    maxVerifyAttemptEver: acc.maxVerifyAttemptEver,
    reconcilePolicy,
    verifyConfigBoundary,
    lastReconcileCompletedSeq,
    waitResumeVerifyBoundary,
    waitResumeVerifyCycle,
    cleanRestackVerifyBoundary,
    cleanRestackVerifyCycle,
    ...(cleanRestackPolicy === undefined
      ? {}
      : { cleanRestackPolicy: structuredClone(cleanRestackPolicy) }),
    lastImplementCompletedSeq,
    finalizeCompleted,
    finalizeStepsDone,
    ...(openFinalizeStep === undefined ? {} : { openFinalizeStep }),
    lastConflict,
    conflictReconcileStarted: acc.conflictReconcileStarted,
    lastReconcileCompleted,
    ...(acc.activeReconcileStart === undefined
      ? {}
      : {
          openReconcile: {
            ...acc.activeReconcileStart,
            intended: acc.activeReconcileIntended === true,
          },
        }),
    lastConflictProgressCheck,
    reconcileNoProgressCount,
    guidanceDeliveries: [...acc.guidanceDeliveries],
  }
}

export const logIndexReducer = defineReducer<LogIndexAcc, AbEvent, LogIndex>({
  identity: 'logIndex',
  initial: initialLogIndexAcc,
  fold: foldLogIndex,
  finish: finishLogIndex,
})

/** The whole-array form: `finish(fold(initial(), events))`. */
export function indexLog(events: readonly AbEvent[]): LogIndex {
  return logIndexReducer.reduce(events)
}
