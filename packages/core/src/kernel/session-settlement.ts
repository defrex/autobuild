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
 * - `suspend`: an unfinished occurrence with a recorded native handle — the
 *   one the engine runs next, or one the caller found unfinished
 *   (`unfinished`) while a pause, escalation or other hold keeps the engine
 *   waiting. Suspending keeps it the native continuation candidate; the next
 *   runner resumes it as a runner loss.
 * - `end`: everything else — a step that already has its outcome, a
 *   superseded round or attempt, or a session with no handle. These are ended
 *   `reclaimed`.
 *
 * A done or aborted build, or one with an abort pending, resumes nothing, so
 * every session it left open is ended. A session whose phase has completed since it started is never
 * suspended: the reducer ignores that suspension. Builds with no recorded
 * execution keep the orphan-relaunch path, and already-suspended sessions are
 * left alone. `decision` is absent only for a terminal build. */
export function endedExecutionSessionSettlement(
  state: BuildState,
  decision: Decision | undefined,
  unfinished: ReadonlySet<string> = new Set(),
): { suspend: OpenSession[]; end: OpenSession[] } {
  const settlement = { suspend: [] as OpenSession[], end: [] as OpenSession[] }
  if (state.openExecution !== undefined || state.executions.length === 0) return settlement
  for (const session of state.sessions.open)
    (resumable(state, session) &&
    ((decision !== undefined && recoveryMatches(decision, session)) ||
      unfinished.has(session.session))
      ? settlement.suspend
      : settlement.end
    ).push(session)
  return settlement
}

/** Open sessions of an ended execution whose resumability the engine
 * decision does not settle: the caller checks each occurrence's durable
 * terminal and passes the unfinished ones back as `unfinished`. */
export function settlementTerminalChecks(
  state: BuildState,
  decision: Decision | undefined,
): OpenSession[] {
  if (state.openExecution !== undefined || state.executions.length === 0) return []
  return state.sessions.open.filter(
    (session) =>
      resumable(state, session) && (decision === undefined || !recoveryMatches(decision, session)),
  )
}

function resumable(state: BuildState, session: OpenSession): boolean {
  const completed = state.lastCompletedPhase
  return (
    state.status !== 'done' &&
    state.status !== 'aborted' &&
    !state.pendingCommands.some((command) => command.command === 'abort') &&
    session.nativeHandle !== undefined &&
    !(completed?.phase === session.phase && completed.seq > session.seq)
  )
}
