/** Provider-neutral vocabulary for the steps of workspace recovery, so a
 * recorded failure says which one broke: resuming a stopped environment,
 * fencing its execution, preserving its commits, or cleaning it up.
 *
 * The step travels inside the existing `infrastructure.failed` error text and
 * escalation question; no event schema carries it. Messages avoid the words
 * the infrastructure classifier reads as provider limits, and timeout
 * messages say "timeout" so they classify as one. */

export type WorkspaceRecoveryStep = 'resume' | 'fence' | 'preserve' | 'cleanup'

const STEPS: readonly WorkspaceRecoveryStep[] = ['resume', 'fence', 'preserve', 'cleanup']

function detailOf(error: unknown): string {
  if (error instanceof Error) return error.message
  if (typeof error === 'object' && error !== null) {
    const message = (error as { message?: unknown }).message
    if (typeof message === 'string') return message
  }
  return String(error)
}

/** A recovery operation failed at a named step. */
export class WorkspaceRecoveryStepError extends Error {
  readonly step: WorkspaceRecoveryStep

  constructor(step: WorkspaceRecoveryStep, failure: unknown) {
    super(
      `workspace recovery step "${step}" failed: ${detailOf(failure)}`,
      failure instanceof Error ? { cause: failure } : undefined,
    )
    this.name = 'WorkspaceRecoveryStepError'
    this.step = step
  }
}

/** A recovery step stopped because the invocation deadline left too little
 * time for it. Nothing failed: the caller keeps the workspace, records
 * nothing, and the next invocation retries. */
export class WorkspaceRecoveryDeferred extends Error {
  readonly step: WorkspaceRecoveryStep

  constructor(
    step: WorkspaceRecoveryStep,
    detail: { remainingMs: number; requiredMs?: number },
    options?: { cause?: unknown },
  ) {
    super(
      detail.requiredMs === undefined
        ? `workspace recovery step "${step}" stopped at the invocation deadline (timeout); ${Math.max(0, Math.round(detail.remainingMs))} ms remained; retrying next invocation`
        : `workspace recovery step "${step}" deferred: ${Math.max(0, Math.round(detail.remainingMs))} ms remain before the invocation deadline but it needs ${detail.requiredMs} ms; retrying next invocation`,
      options,
    )
    this.name = 'WorkspaceRecoveryDeferred'
    this.step = step
  }
}

const CHAIN_BOUND = 16

function* causeChain(error: unknown): Generator<unknown> {
  const seen = new Set<unknown>()
  let current = error
  for (let depth = 0; depth < CHAIN_BOUND && current !== undefined && current !== null; depth++) {
    if (seen.has(current)) return
    seen.add(current)
    yield current
    current = typeof current === 'object' ? (current as { cause?: unknown }).cause : undefined
  }
}

function stepOf(value: unknown): WorkspaceRecoveryStep | undefined {
  if (value instanceof WorkspaceRecoveryStepError || value instanceof WorkspaceRecoveryDeferred)
    return value.step
  if (typeof value !== 'object' || value === null) return undefined
  const step = (value as { step?: unknown }).step
  return value instanceof Error && STEPS.includes(step as WorkspaceRecoveryStep)
    ? (step as WorkspaceRecoveryStep)
    : undefined
}

/** The first recovery step named anywhere in the error's cause chain. */
export function recoveryStepOf(error: unknown): WorkspaceRecoveryStep | undefined {
  for (const value of causeChain(error)) {
    const step = stepOf(value)
    if (step !== undefined) return step
  }
  return undefined
}

/** True when the cause chain holds a deadline deferral. */
export function isRecoveryDeferred(error: unknown): boolean {
  for (const value of causeChain(error)) if (value instanceof WorkspaceRecoveryDeferred) return true
  return false
}

/** Name the step an error happened in, unless its chain already names one
 * (an inner `resume` failure stays `resume`). */
export function attributeRecoveryStep(step: WorkspaceRecoveryStep, error: unknown): unknown {
  return recoveryStepOf(error) === undefined ? new WorkspaceRecoveryStepError(step, error) : error
}
