import type { WorkspaceProvisionProgress } from '../ports/types'

/** The literal recorded when teardown abandons a provision that reported no
 * progress. */
const ABANDONED = 'provisioning abandoned at dispatcher teardown'
const ADOPTS = 'the next supervisor adopts the open marker'

/** One readable label for a provider's progress report. */
export function describeProvisionProgress(progress: WorkspaceProvisionProgress): string {
  return progress.step === undefined ? progress.stage : `${progress.stage} ${progress.step}`
}

/** The `dispatch.failed` message for a provision teardown abandoned: the
 * stage it was in and how long that stage had run, when the provider reported
 * one (#1400). */
export function provisioningAbandonmentMessage(
  progress: { label: string; since: number } | undefined,
  at: number,
): string {
  if (progress === undefined) return `${ABANDONED}; ${ADOPTS}`
  const seconds = Math.max(0, Math.round((at - progress.since) / 1000))
  return `${ABANDONED} during ${progress.label} after ${seconds}s; ${ADOPTS}`
}
