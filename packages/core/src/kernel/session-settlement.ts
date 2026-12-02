/** Which open sessions belong to the engine's next step, and how the
 * dispatcher settles the sessions an ended execution left open. Pure: the
 * runner and the dispatcher pass reduced state and the engine decision. */
import { verifyPhase } from '../ontology'
import type { Decision } from './engine'
import type { BuildState, OpenSession } from './reducer'

/** Whether `session` is the occurrence `decision` runs next, so a runner may
 * continue it natively. */
export function recoveryMatches(decision: Decision, session: OpenSession): boolean {
  if (decision.kind === 'run-verify-stage')
    return decision.members.some((member) =>
      recoveryMatches(member.kind === 'evaluate-verify' ? member.action : member, session),
    )
  return decision.kind === 'run-phase'
    ? session.phase === decision.phase && session.round === decision.round
    : decision.kind === 'run-agent-verify'
      ? session.phase === verifyPhase(decision.step) && session.round === decision.attempt
      : decision.kind === 'run-finalize-step'
        ? session.phase === 'finalize' && session.role === decision.step
        : false
}

/** Sessions open only inside executions, so once an execution has been
 * recorded and none is open, every open session belongs to an ended one and
 * no runner owns it. The dispatcher settles each without launching a runner:
 *
 * - `suspend`: the occurrence the engine runs next, with a recorded native
 *   handle. Suspending keeps it the native continuation candidate; the next
 *   runner resumes it as a runner loss.
 * - `end`: everything else — a step that already has its outcome, a
 *   superseded round or attempt, or a session with no handle. These are ended
 *   `reclaimed`.
 *
 * Builds with no recorded execution keep the orphan-relaunch path, and
 * already-suspended sessions are left alone. */
export function endedExecutionSessionSettlement(
  state: BuildState,
  decision: Decision,
): { suspend: OpenSession[]; end: OpenSession[] } {
  const settlement = { suspend: [] as OpenSession[], end: [] as OpenSession[] }
  if (state.openExecution !== undefined || state.executions.length === 0) return settlement
  for (const session of state.sessions.open)
    (session.nativeHandle !== undefined && recoveryMatches(decision, session)
      ? settlement.suspend
      : settlement.end
    ).push(session)
  return settlement
}
