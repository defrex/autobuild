import { describe, expect, test } from 'bun:test'
import type { AbEvent, EventWrite } from '../events/catalog'
import { validateEventWrite } from '../events/catalog'
import { DISPATCHER, KERNEL } from '../events/envelope'
import type { Decision } from './engine'
import { reduceBuild } from './reducer'
import { endedExecutionSessionSettlement, settlementTerminalChecks } from './session-settlement'

const handle = {
  version: 1 as const,
  runner: 'pi',
  nativeId: 'native',
  host: 'host',
  workspacePath: '/repo',
}

function log(writes: EventWrite[]): AbEvent[] {
  return writes.map(
    (write, index) =>
      ({
        ...write,
        build: 'b',
        seq: index + 1,
        ts: new Date(Date.UTC(2026, 11, 2, 0, 0, index)).toISOString(),
      }) as AbEvent,
  )
}

const started = (session: string, phase: string, round: number) =>
  validateEventWrite({
    actor: KERNEL,
    type: 'session.started',
    payload: { session, role: phase.replace(':', '-'), runner: 'pi', phase, round },
  })
const recorded = (session: string, phase: string, round: number) =>
  validateEventWrite({
    actor: KERNEL,
    type: 'session.native-handle-recorded',
    payload: { session, phase, round, handle },
  })
const execution = (ended: boolean) => [
  validateEventWrite({
    actor: DISPATCHER,
    type: 'execution.started',
    payload: { provider: 'fake', workspaceRef: 'ws', instance: 'runner-1' },
  }),
  ...(ended
    ? [
        validateEventWrite({
          actor: DISPATCHER,
          type: 'execution.ended',
          payload: { instance: 'runner-1', workspaceRef: 'ws', outcome: 'completed', exitCode: 1 },
        }),
      ]
    : []),
]
const sessionsOf = (settlement: ReturnType<typeof endedExecutionSessionSettlement>) => ({
  suspend: settlement.suspend.map((s) => s.session),
  end: settlement.end.map((s) => s.session),
})

const awaitingPr: Decision = { kind: 'wait', reason: 'awaiting-pr' }
const implement2 = { kind: 'run-phase', phase: 'implement', round: 2 } as Decision

describe('endedExecutionSessionSettlement', () => {
  test('nothing settles while an execution is open or before any is recorded', () => {
    const open = [started('s', 'implement', 2), recorded('s', 'implement', 2)]
    for (const writes of [open, [...execution(false), ...open]])
      expect(
        sessionsOf(endedExecutionSessionSettlement(reduceBuild(log(writes)), implement2)),
      ).toEqual({ suspend: [], end: [] })
  })

  test('the next occurrence with a handle is suspended; finished and handle-less sessions end', () => {
    const state = reduceBuild(
      log([
        ...execution(false),
        started('verify', 'verify:acceptance', 1),
        recorded('verify', 'verify:acceptance', 1),
        started('current', 'implement', 2),
        recorded('current', 'implement', 2),
        started('bare', 'implement', 2),
        started('paused', 'plan', 1),
        validateEventWrite({
          actor: KERNEL,
          type: 'session.suspended',
          payload: {
            session: 'paused',
            phase: 'plan',
            round: 1,
            cause: 'pause',
            activeMs: 1,
            transcript: { kind: 'transcript', rev: 0 },
          },
        }),
        ...execution(true).slice(1),
      ]),
    )
    expect(sessionsOf(endedExecutionSessionSettlement(state, implement2))).toEqual({
      suspend: ['current'],
      end: ['verify', 'bare'],
    })
    // At the merge decision every open session is finished.
    expect(sessionsOf(endedExecutionSessionSettlement(state, awaitingPr))).toEqual({
      suspend: [],
      end: ['verify', 'current', 'bare'],
    })
    // A stage member the engine runs next keeps its native continuation.
    const stage = {
      kind: 'run-verify-stage',
      members: [{ kind: 'run-agent-verify', step: 'acceptance', attempt: 1 }],
    } as unknown as Decision
    expect(sessionsOf(endedExecutionSessionSettlement(state, stage))).toEqual({
      suspend: ['verify'],
      end: ['current', 'bare'],
    })
  })
  test('a hold defers to the durable terminal check, never past a completed phase', () => {
    const writes = [
      ...execution(false),
      started('current', 'implement', 2),
      recorded('current', 'implement', 2),
      ...execution(true).slice(1),
    ]
    const held = reduceBuild(log(writes))
    // The waiting engine cannot settle it: the caller checks its terminal.
    expect(settlementTerminalChecks(held, awaitingPr).map((s) => s.session)).toEqual(['current'])
    expect(
      sessionsOf(endedExecutionSessionSettlement(held, awaitingPr, new Set(['current']))),
    ).toEqual({ suspend: ['current'], end: [] })
    // A completion after the session started would make the suspension inert.
    const completed = reduceBuild(
      log([
        ...writes,
        validateEventWrite({
          actor: { kind: 'agent', role: 'implement', session: 'other' },
          type: 'implement.completed',
          payload: {
            round: 2,
            commits: { base: 'a'.repeat(40), head: 'b'.repeat(40) },
            artifact: { kind: 'implement-notes', rev: 0 },
          },
        }),
      ]),
    )
    expect(settlementTerminalChecks(completed, awaitingPr)).toEqual([])
    expect(
      sessionsOf(endedExecutionSessionSettlement(completed, implement2, new Set(['current']))),
    ).toEqual({ suspend: [], end: ['current'] })
  })
})
