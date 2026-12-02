import { randomIds, type IdSource } from '../ids'
/**
 * Settlement of foreign build executions from durable facts plus provider
 * liveness (AUT-301). Today's completion handling hangs off the in-memory
 * `handle.completion` promise of the process that launched the runner; when
 * that process dies, nothing writes `execution.ended`, releases the lease, or
 * settles publication. These helpers let any dispatcher tick re-derive the
 * same decisions from the event log and one bounded provider observation —
 * mirroring the engine, which is already a pure function over the log.
 *
 * Conservatism rule: an observation that cannot be resolved (provider error)
 * is treated as `running`. Supervision decisions reap or settle only on
 * provider proof, never on an unknown.
 */
import { DISPATCHER, KERNEL } from '../events/envelope'
import type { AbEvent, EventWrite } from '../events/catalog'
import type {
  BuildExecution,
  BuildExecutionIdentity,
  ExecutionObservation,
} from '../ports/workspace/build-execution'
import {
  isRecoveryDeferred,
  recoveryStepOf,
  type WorkspaceRecoveryStep,
} from '../ports/workspace/recovery-step'
import { readBuildFacts } from '../store/reduced-reads'
import { defineReducer } from '../kernel/incremental'
import type { BuildStore } from '../store/types'

/** A done or aborted build resumes nothing, so the sessions an exited
 * execution left open are ended `reclaimed` (SPEC §15.6-C). Callers run this
 * once the provider proves the execution exited and before they record
 * `execution.ended`: a crash in between leaves the execution open, so the
 * build stays visited and the next settlement repeats this. One reduced read
 * per call, and a CAS write per leftover session. */
export async function endTerminalBuildSessions(
  store: Pick<BuildStore, 'appendIfCurrent'> & Parameters<typeof readBuildFacts>[0],
  slug: string,
  instance: string,
): Promise<void> {
  for (;;) {
    const facts = await readBuildFacts(store, slug)
    const { state } = facts.value
    if (state.status !== 'done' && state.status !== 'aborted') return
    const session = state.sessions.open[0]
    if (session === undefined) return
    await store.appendIfCurrent(slug, facts.cursor, {
      actor: KERNEL,
      type: 'session.ended',
      payload: {
        session: session.session,
        outcome: 'reclaimed',
        reclaimedBy: { instance, resumedFromSeq: state.lastSeq },
      },
    })
  }
}

export interface OpenExecution {
  instance: string
  workspaceRef: string
  provider: string
  environmentId?: string
  sessionId?: string
  commandId?: string
}

/** The latest `execution.started` not followed by an instance-matched
 * `execution.ended`, or null when no execution is open. */
export const openExecutionReducer = defineReducer<
  { open: OpenExecution | null },
  AbEvent,
  OpenExecution | null
>({
  identity: 'openExecution',
  initial: () => ({ open: null }),
  fold(acc, events) {
    for (const event of events) {
      if (event.type === 'execution.started') {
        const payload = event.payload
        acc.open = {
          instance: payload.instance,
          workspaceRef: payload.workspaceRef,
          provider: payload.provider,
          ...(payload.environmentId !== undefined ? { environmentId: payload.environmentId } : {}),
          ...(payload.sessionId !== undefined ? { sessionId: payload.sessionId } : {}),
          ...(payload.commandId !== undefined ? { commandId: payload.commandId } : {}),
        }
      } else if (event.type === 'execution.ended' && acc.open !== null) {
        if (event.payload.instance === acc.open.instance) acc.open = null
      }
    }
  },
  finish: (acc) => (acc.open === null ? null : { ...acc.open }),
})

export function openExecution(events: AbEvent[]): OpenExecution | null {
  return openExecutionReducer.reduce(events)
}

export type ExecutionOutcome = 'open' | 'completed' | 'stopped' | 'lost' | 'relaunch' | 'none'

/** The lifecycle state of the latest recorded execution: `open` (no matching
 * end yet), `completed`/`stopped`/`lost`/`relaunch` (its recorded end), or `none`. */
export const lastExecutionOutcomeReducer = defineReducer<
  { state: ExecutionOutcome; instance: string | null },
  AbEvent,
  ExecutionOutcome
>({
  identity: 'lastExecutionOutcome',
  initial: () => ({ state: 'none', instance: null }),
  fold(acc, events) {
    for (const event of events) {
      if (event.type === 'execution.started') {
        acc.state = 'open'
        acc.instance = event.payload.instance
      } else if (
        event.type === 'execution.ended' &&
        acc.state === 'open' &&
        acc.instance === event.payload.instance
      ) {
        acc.state = event.payload.outcome
      }
    }
  },
  finish: (acc) => acc.state,
})

export function lastExecutionOutcome(events: AbEvent[]): ExecutionOutcome {
  return lastExecutionOutcomeReducer.reduce(events)
}

function observationIdentity(open: {
  instance: string
  workspaceRef: string
  provider: string
  environmentId?: string
  sessionId?: string
  commandId?: string
}): BuildExecutionIdentity {
  return {
    provider: open.provider,
    workspaceRef: open.workspaceRef,
    instance: open.instance,
    ...(open.environmentId !== undefined ? { environmentId: open.environmentId } : {}),
    ...(open.sessionId !== undefined ? { sessionId: open.sessionId } : {}),
    ...(open.commandId !== undefined ? { commandId: open.commandId } : {}),
  }
}

/** Durable settlement outcome for one foreign open execution. `settled` means
 * a recorded completion was written and publication was settled; `lost` means
 * the provider proved the execution gone without an exit code (publication is
 * deliberately left to the existing abandonment flow); `running` means the
 * guest is alive or unknowable. Independent host attention may still be recorded. */
export type ExecutionSettlement = 'running' | 'settled' | 'lost'

export interface ExecutionSettlementDeps {
  store: BuildStore
  ids?: IdSource
  /** The observing provider's executor. Settlement requires the `observe`
   * capability; without it the caller supervises as before. */
  execution: BuildExecution
  /** Trusted publication settlement, invoked only after a recorded completion. */
  settlePublication?: (slug: string) => Promise<void>
  /** Told when the invocation budget deferred the observation (a `running`
   * observation marked `deferred`, or a thrown recovery deferral). Settlement
   * still returns `running`: a deferral is never exit or loss. */
  onDeferred?: (slug: string, step: WorkspaceRecoveryStep, detail: string) => Promise<void> | void
}

/** Release the open execution's exact lease, but only while that instance
 * still holds it — a renewed runner lease under a different instance is never
 * touched. */
async function releaseSettledLease(
  store: BuildStore,
  slug: string,
  instance: string,
): Promise<void> {
  const record = await store.getBuild(slug)
  if (record?.lease !== undefined && record.lease.holder === instance) {
    await store.releaseLease(slug, instance)
  }
}

/**
 * Observe one foreign open execution and settle it from the observation.
 * Observation errors are contained and read as `running` (conservative: never
 * reap on an unknown); the next tick retries.
 */
export function settleExecution(
  deps: ExecutionSettlementDeps,
  slug: string,
  events: AbEvent[],
): Promise<ExecutionSettlement> {
  return settleOpenExecution(deps, slug, openExecution(events))
}

/** `settleExecution` over an already-derived open execution, for callers that
 * hold the projection (a reducer snapshot advanced to the log tail) and so
 * never need the event array. A `running` result or an observation error
 * touches no event rows unless the provider also reports actionable attention.
 * An observation the invocation budget deferred reaches `deps.onDeferred`
 * with its step and still reads as `running`. */
export async function settleOpenExecution(
  deps: ExecutionSettlementDeps,
  slug: string,
  open: OpenExecution | null,
): Promise<ExecutionSettlement> {
  if (open === null) return 'settled'
  if (open.commandId === undefined || deps.execution.observe === undefined) return 'running'
  let observation: ExecutionObservation
  try {
    observation = await deps.execution.observe(observationIdentity(open))
  } catch (error) {
    if (isRecoveryDeferred(error))
      await deps.onDeferred?.(
        slug,
        recoveryStepOf(error) ?? 'resume',
        error instanceof Error ? error.message : String(error),
      )
    return 'running'
  }
  if (observation.attention) {
    const state = (await readBuildFacts(deps.store, slug)).value.state
    if (!state.openEscalations.some((entry) => entry.question === observation.attention))
      await deps.store.append(slug, {
        actor: KERNEL,
        type: 'escalation.raised',
        payload: {
          id: (deps.ids ?? randomIds())('esc'),
          phase: state.phase ?? 'setup',
          ...(state.round > 0 ? { round: state.round } : {}),
          source: 'policy',
          policyCause: 'non-retryable-phase-failure',
          question: observation.attention,
        },
      })
  }
  if (observation.state === 'running') {
    if (observation.deferred)
      await deps.onDeferred?.(slug, observation.deferred.step, observation.deferred.detail)
    return 'running'
  }

  const request = (await readBuildFacts(deps.store, slug)).value.state.drainingExecutions?.[
    open.instance
  ]?.relaunch
  await endTerminalBuildSessions(deps.store, slug, open.instance)
  const ended: EventWrite<'execution.ended'> =
    observation.state === 'ended'
      ? {
          actor: DISPATCHER,
          type: 'execution.ended',
          payload: {
            instance: open.instance,
            workspaceRef: open.workspaceRef,
            outcome: observation.exitCode === 0 && request ? 'relaunch' : 'completed',
            exitCode: observation.exitCode ?? null,
          },
        }
      : {
          actor: DISPATCHER,
          type: 'execution.ended',
          payload: {
            instance: open.instance,
            workspaceRef: open.workspaceRef,
            outcome: 'lost',
          },
        }
  await deps.store.append(slug, ended)
  await releaseSettledLease(deps.store, slug, open.instance)
  if (observation.state === 'ended') {
    await deps.settlePublication?.(slug)
    return 'settled'
  }
  return 'lost'
}
