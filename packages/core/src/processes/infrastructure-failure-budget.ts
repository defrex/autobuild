import { readBuildFacts, type CurrentBuildFacts } from '../store/reduced-reads'
import type { AbEvent } from '../events/catalog'
import { DISPATCHER } from '../events/envelope'
import type { EventPayload } from '../events/payloads'
import type { IdSource } from '../ids'
import { defineReducer } from '../kernel/incremental'
import type { BuildStore } from '../store/types'
import { recoveryStepOf } from '../ports/workspace/recovery-step'

export type InfrastructureOperation = EventPayload<'infrastructure.failed'>['operation']
export type InfrastructureCause = EventPayload<'infrastructure.failed'>['cause']

export interface InfrastructureFailureInput {
  slug: string
  events: readonly AbEvent[] | CurrentBuildFacts
  maxAttempts: number
  provider: string
  workspaceRef: string
  instance: string
  environmentId?: string
  sessionId?: string
  operation: InfrastructureOperation
  error: unknown
  cleanupPending: boolean
}

export interface InfrastructureFailureDependencies {
  store: Pick<BuildStore, 'append' | 'getReducerValue'>
  ids: IdSource
}

/** Infrastructure retries are re-armed only by a confirmed execution boundary
 * or a retry answer to this policy's own previously-raised exhaustion escalation. */
export const infrastructureFailureResetReducer = defineReducer<
  { escalations: string[]; resetSeq: number },
  AbEvent,
  number
>({
  identity: 'infrastructureFailureReset',
  initial: () => ({ escalations: [], resetSeq: 0 }),
  fold(acc, events) {
    for (const event of events) {
      if (
        event.type === 'escalation.raised' &&
        event.payload.policyCause === 'infrastructure-failure-limit'
      ) {
        if (!acc.escalations.includes(event.payload.id)) acc.escalations.push(event.payload.id)
      } else if (
        event.type === 'execution.ended' ||
        (event.type === 'escalation.answered' &&
          event.payload.resolution === 'retry' &&
          acc.escalations.includes(event.payload.id))
      ) {
        acc.resetSeq = event.seq
      }
    }
  },
  finish: (acc) => acc.resetSeq,
})

export function infrastructureFailureResetSeq(events: readonly AbEvent[]): number {
  return infrastructureFailureResetReducer.reduce(events)
}

export function normalizeInfrastructureError(error: unknown): string {
  const seen = new Set<unknown>()
  const collect = (value: unknown): string[] => {
    if ((typeof value === 'object' && value !== null) || typeof value === 'function') {
      if (seen.has(value)) return []
      seen.add(value)
    }
    if (value instanceof AggregateError) {
      return [value.message, ...value.errors.flatMap(collect), ...collect(value.cause)].filter(
        (part) => part.trim().length > 0,
      )
    }
    if (value instanceof Error) {
      return [value.message, ...collect(value.cause)].filter((part) => part.trim().length > 0)
    }
    if (value === undefined) return []
    const text = String(value).trim()
    return text === '' ? [] : [text]
  }
  // A wrapper usually quotes its cause; a cause already said is not repeated.
  const messages: string[] = []
  for (const part of collect(error).map((entry) => entry.trim()))
    if (!messages.some((kept) => kept.includes(part))) messages.push(part)
  return messages.join('; ') || 'provider operation failed without an error message'
}

/** One deterministic provider-failure taxonomy shared by every dispatch path. */
export function classifyInfrastructureFailure(
  message: string,
  cleanupPending: boolean,
): InfrastructureCause {
  const lower = message.toLowerCase()
  if (/limit|quota|cpu|duration/.test(lower)) return 'provider-limit'
  if (/timeout|abort/.test(lower)) return 'timeout'
  if (/no longer exists|not found|missing/.test(lower)) return 'missing'
  return cleanupPending ? 'unknown-outcome' : 'provider-error'
}

/** Append one durable infrastructure failure and, when its epoch is exhausted,
 * the epoch's single policy escalation. Returned events let snapshot-based
 * callers immediately include these writes in the rest of their tick. */
export async function recordInfrastructureFailure(
  deps: InfrastructureFailureDependencies,
  input: InfrastructureFailureInput,
): Promise<AbEvent[]> {
  const lastReset = Array.isArray(input.events)
    ? infrastructureFailureResetSeq(input.events)
    : (input.events as CurrentBuildFacts).infrastructureReset
  const attempt = Array.isArray(input.events)
    ? input.events.filter(
        (event) => event.type === 'infrastructure.failed' && event.seq > lastReset,
      ).length + 1
    : (input.events as CurrentBuildFacts).infrastructureCount + 1
  const message = normalizeInfrastructureError(input.error)
  const step = recoveryStepOf(input.error)
  const failure = await deps.store.append(input.slug, {
    actor: DISPATCHER,
    type: 'infrastructure.failed',
    payload: {
      provider: input.provider,
      workspaceRef: input.workspaceRef,
      instance: input.instance,
      ...(input.environmentId !== undefined ? { environmentId: input.environmentId } : {}),
      ...(input.sessionId !== undefined ? { sessionId: input.sessionId } : {}),
      operation: input.operation,
      cause: classifyInfrastructureFailure(message, input.cleanupPending),
      attempt,
      retryable: true,
      cleanupPending: input.cleanupPending,
      error: message,
    },
  })
  const appended: AbEvent[] = [failure]

  if (attempt < input.maxAttempts) return appended

  const current = (await readBuildFacts(deps.store, input.slug)).value
  if (current.infrastructureRaisedSeq <= lastReset) {
    appended.push(
      await deps.store.append(input.slug, {
        actor: DISPATCHER,
        type: 'escalation.raised',
        payload: {
          id: deps.ids('esc'),
          phase: 'setup',
          source: 'policy',
          policyCause: 'infrastructure-failure-limit',
          question: `maxInfrastructureAttempts (${input.maxAttempts}) exhausted during ${input.operation}${step === undefined ? '' : ` at step ${step}`}; provider cleanup/recovery must succeed before retry: ${message}`,
          refs: [input.workspaceRef],
        },
      }),
    )
  }

  return appended
}
