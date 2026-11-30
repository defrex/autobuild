import { verifyStages, type VerifyConfig } from '../config/schema'
import type { CleanRestackPolicy } from '../events/payloads'
import type { LogIndex, VerifyRecord } from './log-index'
import type { VerifyStageState } from './verify-stage-state'
import { acceptedRewriteBoundary } from './leaf-restack-base'

/** Pure barrier selection shared by leaf and integration verification. */
export function activeVerifyStage(
  config: VerifyConfig,
  results: readonly VerifyRecord[],
  state: VerifyStageState,
  cycle: number,
) {
  const stages = verifyStages(config)
  for (const stage of stages) {
    const outcomes = stage.map((step) =>
      results.find((result) => result.seq > cycle && result.step === step),
    )
    if (outcomes.every((result) => result?.outcome === 'pass' || result?.outcome === 'skipped'))
      continue
    const cancellations = Object.values(state.cancellations).filter(
      (item) => item.seq > cycle && stage.includes(item.step),
    )
    const unfinished = stage.filter(
      (step, index) => !outcomes[index] && !cancellations.some((item) => item.step === step),
    )
    const failures = outcomes.filter((result): result is VerifyRecord => result?.outcome === 'fail')
    const cause = [...failures]
      .filter((result) => config.stepConfigs[result.step]?.failFast === true)
      .sort((a, b) => a.seq - b.seq)[0]
    return {
      stage: [...stage],
      failures,
      cancellations,
      unfinished,
      cause,
      settled: unfinished.length === 0,
    }
  }
  return undefined
}

/** A leaf's verify cycle boundary inputs (§15.6-A): the latest code-review
 * approval, reconcile completion, configuration boundary, clean wait-resume
 * restack after a verify:* or finalize wait (SPEC §11 "Ticket waits"), clean
 * awaiting-landing restack that froze an opted-in clean-restack policy (SPEC
 * §16), or an accepted rewritten target's replay boundary. Results at or
 * before it describe an older change or base. The engine's stage selection
 * and its `cycleBoundary` both read it; a node's wait-resume and clean-restack
 * inputs are always 0, since nodes declare no waits and never freeze one. */
export function leafVerifyCycleInputs(
  log: Pick<
    LogIndex,
    | 'code'
    | 'lastReconcileCompletedSeq'
    | 'verifyConfigBoundary'
    | 'waitResumeVerifyBoundary'
    | 'cleanRestackVerifyBoundary'
    | 'restack'
  >,
): number {
  return Math.max(
    log.code.latestApproveSeq,
    log.lastReconcileCompletedSeq,
    log.verifyConfigBoundary,
    log.waitResumeVerifyBoundary,
    log.cleanRestackVerifyBoundary,
    acceptedRewriteBoundary(log) ?? 0,
  )
}

/** The restack a leaf's current verify cycle runs on, which its verify facts
 * cite: the clean wait-resume or clean-restack-policy completion that opened
 * the cycle (whichever is newer), else the replay boundary's verify-entry or
 * reconcile-linked completion. Undefined before any restack completed. */
export function leafVerifiedRestack(
  log: Pick<
    LogIndex,
    | 'code'
    | 'lastReconcileCompletedSeq'
    | 'waitResumeVerifyBoundary'
    | 'waitResumeVerifyCycle'
    | 'cleanRestackVerifyBoundary'
    | 'cleanRestackVerifyCycle'
    | 'restack'
  >,
) {
  const replay = Math.max(
    log.code.latestApproveSeq,
    log.lastReconcileCompletedSeq,
    acceptedRewriteBoundary(log) ?? 0,
  )
  if (
    log.cleanRestackVerifyBoundary > replay &&
    log.cleanRestackVerifyBoundary > log.waitResumeVerifyBoundary
  )
    return log.restack.gates[String(log.cleanRestackVerifyCycle)]
  return log.waitResumeVerifyBoundary > replay
    ? log.restack.gates[String(log.waitResumeVerifyCycle)]
    : log.restack.gates[String(replay)]
}

/** The frozen clean-restack policy governing the current verify cycle: only
 * while its completion is newer than every other code boundary (approval,
 * reconcile, accepted rewrite, wait resume). A later boundary restores
 * ordinary verification. */
export function cleanRestackPolicyInForce(
  log: Pick<
    LogIndex,
    | 'code'
    | 'lastReconcileCompletedSeq'
    | 'waitResumeVerifyBoundary'
    | 'cleanRestackVerifyBoundary'
    | 'cleanRestackPolicy'
    | 'restack'
  >,
): CleanRestackPolicy | undefined {
  if (log.cleanRestackPolicy === undefined) return undefined
  return log.cleanRestackVerifyBoundary >
    Math.max(
      log.code.latestApproveSeq,
      log.lastReconcileCompletedSeq,
      acceptedRewriteBoundary(log) ?? 0,
      log.waitResumeVerifyBoundary,
    )
    ? log.cleanRestackPolicy
    : undefined
}
