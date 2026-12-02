/**
 * Engine transition-table tests (SPEC §5, §8, §10, §15.6, §15.7), fixture-
 * driven off the walkthroughs in §15.6 in the reducer-test style: envelopes
 * built directly, seq by index, ts from a steppingClock, and every fixture
 * write validated through `validateEventWrite` so a fixture that drifts from
 * the vocabulary fails loudly. Decision assertions are deep equalities on
 * whole Decision objects.
 */
import { describe, expect, test } from 'bun:test'
import type { z } from 'zod'
import { parseConfig } from '../config/load'
import { DISPATCHER, KERNEL, humanActor, type Actor } from '../events/envelope'
import {
  validateEventWrite,
  allowedActorKinds,
  type AbEvent,
  type EventWrite,
} from '../events/catalog'
import type { eventPayloadSchemas, EventType } from '../events/payloads'
import type { CorePhase, Feedback, Finding } from '../ontology'
import { steppingClock } from '../testing/fixed'
import {
  decideNext,
  decideNextFromFacts,
  landingRestackDue,
  type Decision,
  type WaitReason,
} from './engine'
import { leafTransaction } from './generators/leaf-restack-log'
import {
  commandObjective,
  OPTIMIZATION_SHA,
  OptimizationLogBuilder,
} from './generators/optimization-log'
import { randomBuildLog } from './generators/build-log'
import { buildReducer, reduceBuild } from './reducer'
import { escalationCarryInput } from './dispatch-capacity'
import { escalationCarried } from './verify-stage-state'
import { checkIncremental } from './incremental-contract'
import { indexLog, logIndexReducer } from './log-index'
import { acceptedRewriteBoundary } from './leaf-restack-base'
import { openPublishingOwner } from './target-rewrite-recovery'
import { activeVerifyStage, leafVerifyCycleInputs } from './verify-stages'

const BUILD = 'auth-rate-limit'

// Policy defaults apply: stallRounds 3, maxVerifyAttempts 3,
// maxReconcileAttempts 3, maxReviewRounds 6 (§16.1).
const CONFIG_TOML = `
[tickets]
source = "file"
readyState = "ready"

[commands]
typecheck = "bun tsc --noEmit"
test = "bun test"

[verify]
steps = ["types", "unit", "e2e"]

[verify.types]
kind = "check"
command = "typecheck"

[verify.unit]
kind = "check"
command = "test"

[verify.e2e]
kind = "agent"
skill = "ab-verify-e2e"

[finalize]
steps = ["release-notes"]

[finalize.release-notes]
kind = "agent"
skill = "ab-release-notes"
`

const config = parseConfig(CONFIG_TOML)

// ── Fixture plumbing (reducer-test style) ────────────────────────────────────

type PayloadInput<T extends EventType> = z.input<(typeof eventPayloadSchemas)[T]>

function defaultActor(type: EventType): Actor {
  const kind = allowedActorKinds[type][0]
  switch (kind) {
    case 'kernel':
      return KERNEL
    case 'dispatcher':
      return { kind: 'dispatcher' }
    case 'human':
      return humanActor('aron')
    case 'agent':
      return { kind: 'agent', role: 'test-role', session: 's_test' }
    default:
      return { kind: 'ingester', source: 'test' }
  }
}

function ev<T extends EventType>(
  type: T,
  payload: PayloadInput<T>,
  actor: Actor = defaultActor(type),
): EventWrite {
  return validateEventWrite({ actor, type, payload })
}

/** seq assigned by index (starting at 1), ts from the stepping clock. */
function toLog(writes: EventWrite[]): AbEvent[] {
  const clock = steppingClock()
  const log = writes.map(
    (write, index) =>
      ({
        build: BUILD,
        seq: index + 1,
        ts: clock().toISOString(),
        actor: write.actor,
        type: write.type,
        payload: write.payload,
      }) as AbEvent,
  )
  // Legacy transition fixtures begin after the entry restack has completed.
  // Fresh entry is covered separately in leaf-restack-state.test.ts.
  const boundary = log.findLast(
    (e) =>
      (e.type === 'code-review.verdict' && e.payload.verdict === 'approve') ||
      e.type === 'reconcile.completed',
  )
  if (
    boundary &&
    !log.some(
      (e) => e.seq > boundary.seq && (e.type === 'verify.started' || e.type === 'verify.completed'),
    )
  ) {
    log.push({
      build: BUILD,
      seq: log.length + 1,
      ts: clock().toISOString(),
      actor: KERNEL,
      type: 'restack.completed',
      payload: {
        ...leafTransaction,
        cycle: boundary.seq,
        headSha: 'e'.repeat(40),
      },
    })
  }
  // Every engine fixture also holds the log index to the incremental contract.
  checkIncremental(logIndexReducer, log, { stepwise: false })
  return log
}

function decide(writes: EventWrite[]): Decision {
  return decideNext(toLog(writes), config)
}

function finding(id: string, persists: string[] = []): Finding {
  return { id, severity: 'blocking', summary: `finding ${id}`, persists }
}

function wait(reason: WaitReason): Decision {
  return { kind: 'wait', reason }
}

function runPhase(phase: CorePhase, round: number, feedback?: Feedback): Decision {
  return feedback === undefined
    ? { kind: 'run-phase', phase, round }
    : { kind: 'run-phase', phase, round, feedback }
}

// ── Fixture segments (§15.6) ─────────────────────────────────────────────────

function prelude(): EventWrite[] {
  return [
    ev('build.created', {
      ticket: { source: 'linear', id: 'ENG-42', title: 'Auth rate limiting' },
      repo: 'defrex/app',
      baseBranch: 'main',
    }),
    ev('workspace.provisioned', {
      provider: 'worktree',
      ref: '/ws/auth-rate-limit',
      branch: 'ab/auth-rate-limit',
      base: { source: 'remote', sha: 'base-sha' },
    }),
    ev('spec.imported', {
      artifact: { kind: 'spec', rev: 0 },
      ticket: { source: 'linear', id: 'ENG-42' },
    }),
    ev('runner.attached', { instance: 'runner-1', host: 'local' }),
  ]
}

function planRound(
  round: number,
  verdict: 'approve' | 'revise' | 'escalate',
  findings: Finding[] = [],
  reason?: string,
): EventWrite[] {
  return [
    ev('plan.started', { round }),
    ev('plan.completed', { round, artifact: { kind: 'plan', rev: round - 1 } }),
    ev('plan-review.started', { round }),
    ev('plan-review.verdict', {
      round,
      verdict,
      findings,
      artifact: { kind: 'plan-review', rev: round - 1 },
      reason,
    }),
  ]
}

function planApproved(): EventWrite[] {
  return planRound(1, 'approve')
}

function selectedPlanRound(
  round: number,
  verdict: 'approve' | 'revise',
  verifySteps: string[],
  rev = round - 1,
): EventWrite[] {
  return [
    ev('plan.started', { round }),
    ev('plan.completed', {
      round,
      artifact: { kind: 'plan', rev },
      verifySteps,
    }),
    ev('plan-review.started', { round }),
    ev('plan-review.verdict', {
      round,
      verdict,
      findings: [],
      artifact: { kind: 'plan-review', rev },
    }),
  ]
}

function implementRound(
  round: number,
  head: string,
  feedback?: PayloadInput<'implement.started'>['feedback'],
): EventWrite[] {
  return [
    ev('implement.started', { round, feedback }),
    ...(feedback !== undefined && 'guidance' in feedback
      ? [
          ev('session.started', {
            session: `s_implement_${round}`,
            role: 'implement',
            runner: 'scripted',
            phase: 'implement',
            round,
          }),
        ]
      : []),
    ev('implement.completed', {
      round,
      commits: { base: 'sha-base', head },
      artifact: { kind: 'implement-notes', rev: round - 1 },
    }),
  ]
}

function codeReview(
  round: number,
  verdict: 'approve' | 'revise' | 'escalate',
  findings: Finding[] = [],
  reason?: string,
): EventWrite[] {
  return [
    ev('code-review.started', { round }),
    ev('code-review.verdict', {
      round,
      verdict,
      findings,
      artifact: { kind: 'code-review', rev: round - 1 },
      reason,
    }),
  ]
}

function verifyRun(
  step: string,
  attempt: number,
  pass: boolean,
  report?: { kind: string; rev: number },
): EventWrite[] {
  return [
    ev('verify.started', { step, attempt }),
    ev('verify.completed', { step, attempt, pass, report }),
  ]
}

function verifySkip(step: string, attempt: number, reason: string): EventWrite[] {
  return [
    ev('verify.started', { step, attempt }),
    ev('verify.completed', { step, attempt, outcome: 'skipped', reason }),
  ]
}

function verifyAllPass(attempt: number): EventWrite[] {
  return [
    ...verifyRun('types', attempt, true),
    ...verifyRun('unit', attempt, true),
    ...verifyRun('e2e', attempt, true),
  ]
}

const PR = {
  number: 7,
  url: 'https://github.com/defrex/app/pull/7',
  headSha: 'sha-r1',
}

function finalized(): EventWrite[] {
  return [
    ev('finalize.started', {}),
    ev('finalize.completed', { pr: PR }),
    ev('finalize.step-completed', { step: 'release-notes', ok: true }),
  ]
}

// ── §15.6 happy path: the prefix-walk property ───────────────────────────────

describe('decideNext: §15.6 happy path — prefix walk', () => {
  const happyPath: EventWrite[] = [
    ...prelude(), // 1-4
    ev('session.started', {
      session: 's_plan_1',
      role: 'plan',
      runner: 'claude',
      phase: 'plan',
      round: 1,
    }), // 5
    ev('plan.started', { round: 1 }), // 6
    ev('plan.completed', { round: 1, artifact: { kind: 'plan', rev: 0 } }), // 7
    ev('session.ended', {
      session: 's_plan_1',
      transcript: { kind: 'transcript', rev: 0 },
      usage: { inputTokens: 900, outputTokens: 400, turns: 6 },
    }), // 8
    ev('plan-review.started', { round: 1 }), // 9
    ev('plan-review.verdict', {
      round: 1,
      verdict: 'approve',
      findings: [],
      artifact: { kind: 'plan-review', rev: 0 },
    }), // 10
    ev('implement.started', { round: 1 }), // 11
    ev('observation.recorded', {
      id: 'o_1',
      kind: 'refactor',
      summary: 'extract limiter config',
      files: ['src/auth.ts'],
    }), // 12
    ev('implement.completed', {
      round: 1,
      commits: { base: 'sha-base', head: 'sha-r1' },
      artifact: { kind: 'implement-notes', rev: 0 },
    }), // 13
    ev('code-review.started', { round: 1 }), // 14
    ev('code-review.verdict', {
      round: 1,
      verdict: 'approve',
      findings: [],
      artifact: { kind: 'code-review', rev: 0 },
    }), // 15
    ...verifyRun('types', 1, true), // 16-17
    ...verifyRun('unit', 1, true), // 18-19
    ...verifyRun('e2e', 1, true), // 20-21
    ev('finalize.started', {}), // 22
    ev('finalize.completed', { pr: PR }), // 23
    ev('finalize.step-completed', { step: 'release-notes', ok: true }), // 24
    ev('pr.merged', { sha: 'sha-squash' }), // 25
    ev('workspace.released', {}), // 26
    ev('build.completed', { outcome: 'merged' }), // 27
  ]

  const checkTypes: Decision = {
    kind: 'run-check',
    step: 'types',
    command: 'bun tsc --noEmit',
    attempt: 1,
  }
  const checkUnit: Decision = {
    kind: 'run-check',
    step: 'unit',
    command: 'bun test',
    attempt: 1,
  }
  const agentE2e: Decision = {
    kind: 'run-agent-verify',
    step: 'e2e',
    skill: 'ab-verify-e2e',
    attempt: 1,
  }

  const expected: Decision[] = [
    wait('awaiting-spec'), // 1 build.created — dispatch owns the import (§6.3)
    wait('awaiting-spec'), // 2 workspace.provisioned
    runPhase('plan', 1), // 3 spec.imported
    runPhase('plan', 1), // 4 runner.attached
    runPhase('plan', 1), // 5 session.started
    runPhase('plan', 1), // 6 plan.started — started-not-completed re-runs (§15.6-C)
    runPhase('plan-review', 1), // 7 plan.completed
    runPhase('plan-review', 1), // 8 session.ended
    runPhase('plan-review', 1), // 9 plan-review.started
    runPhase('implement', 1), // 10 approve → code loop
    runPhase('implement', 1), // 11 implement.started
    runPhase('implement', 1), // 12 observation.recorded
    runPhase('code-review', 1), // 13 implement.completed
    runPhase('code-review', 1), // 14 code-review.started
    { kind: 'restack', trigger: 'verify-entry', cycle: 15 }, // approval gates verify entry
    checkTypes, // 16 verify.started types
    checkUnit, // 17 types passed
    checkUnit, // 18 verify.started unit
    agentE2e, // 19 unit passed
    agentE2e, // 20 verify.started e2e
    runPhase('finalize', 1), // 21 all steps passed
    runPhase('finalize', 1), // 22 finalize.started
    {
      kind: 'run-finalize-step',
      step: 'release-notes',
      action: { kind: 'agent', skill: 'ab-release-notes' },
    }, // 23 finalize.completed
    wait('awaiting-pr'), // 24 post-step done → PR is the janitor's (§15.7)
    wait('awaiting-pr'), // 25 pr.merged — the janitor completes the build
    wait('awaiting-pr'), // 26 workspace.released
    wait('done'), // 27 build.completed
  ]

  test('empty log waits for the spec', () => {
    expect(decideNext([], config)).toEqual(wait('awaiting-spec'))
  })

  test('every prefix decides the §15.6 sequence', () => {
    const log = toLog(happyPath)
    const actual = log.map((_, index) => decideNext(log.slice(0, index + 1), config))
    expect(actual).toEqual(expected)
  })

  test('decideNext is pure: re-deciding any prefix agrees with itself', () => {
    const log = toLog(happyPath)
    for (let i = 0; i <= log.length; i += 1) {
      const prefix = log.slice(0, i)
      expect(decideNext(prefix, config)).toEqual(decideNext(prefix, config))
    }
  })
})

describe('decideNext: recovery starts are evidence, not policy budget', () => {
  test('duplicate starts preserve review, phase retry, verify, and reconcile decisions', () => {
    const reviewLog = [
      ...prelude(),
      ...planRound(1, 'revise', [finding('f_a')]),
      ...planRound(2, 'revise', [finding('f_b')]),
      ...planRound(3, 'revise', [finding('f_c')]),
      ...planRound(4, 'revise', [finding('f_d')]),
      ...planRound(5, 'revise', [finding('f_e')]),
      ...planRound(6, 'revise', [finding('f_f')]),
    ]
    const duplicateStarts = (writes: EventWrite[], selected: Set<string>): EventWrite[] =>
      writes.flatMap((write) => (selected.has(write.type) ? [write, write] : [write]))
    expect(
      decide(duplicateStarts(reviewLog, new Set(['plan.started', 'plan-review.started']))),
    ).toEqual(decide(reviewLog))

    const failedPhase = [
      ...prelude(),
      ev('plan.started', { round: 1 }),
      ev('phase.failed', {
        phase: 'plan',
        round: 1,
        attempt: 1,
        error: 'runner vanished',
        willRetry: true,
      }),
    ]
    expect(decide(duplicateStarts(failedPhase, new Set(['plan.started'])))).toEqual(
      decide(failedPhase),
    )

    const crashedVerify = [
      ...prelude(),
      ...planApproved(),
      ...implementRound(1, 'sha-r1'),
      ...codeReview(1, 'approve'),
      ...verifyRun('types', 1, true),
      ev('verify.started', { step: 'unit', attempt: 1 }),
    ]
    const verifyDecision = decide(crashedVerify)
    expect(decide(duplicateStarts(crashedVerify, new Set(['verify.started'])))).toEqual(
      verifyDecision,
    )
    expect(verifyDecision).toMatchObject({
      kind: 'run-check',
      step: 'unit',
      attempt: 1,
    })

    const crashedReconcile = [
      ...prelude(),
      ...planApproved(),
      ...implementRound(1, 'sha-r1'),
      ...codeReview(1, 'approve'),
      ...verifyAllPass(1),
      ...finalized(),
      ev('pr.conflicted', { baseSha: 'sha-main-2' }),
      ev('reconcile.started', { attempt: 1, baseSha: 'sha-main-2' }),
    ]
    const reconcileDecision = decide(crashedReconcile)
    expect(decide(duplicateStarts(crashedReconcile, new Set(['reconcile.started'])))).toEqual(
      reconcileDecision,
    )
    expect(reconcileDecision).toMatchObject({
      kind: 'run-phase',
      phase: 'reconcile',
      reconcile: { attempt: 1 },
    })
  })
})

// ── Rule 1: terminal states ──────────────────────────────────────────────────

describe('decideNext: rule 1 — terminal states', () => {
  test('build.completed → wait/done', () => {
    expect(decide([...prelude(), ev('build.completed', { outcome: 'merged' })])).toEqual(
      wait('done'),
    )
  })

  test('build.aborted → wait/aborted', () => {
    expect(
      decide([...prelude(), ev('build.abort-requested', {}), ev('build.aborted', {})]),
    ).toEqual(wait('aborted'))
  })

  test('terminal is latest-wins in either order (§15.5)', () => {
    expect(
      decide([
        ...prelude(),
        ev('build.aborted', {}),
        ev('build.completed', { outcome: 'abandoned' }),
      ]),
    ).toEqual(wait('done'))
    expect(
      decide([...prelude(), ev('build.completed', { outcome: 'merged' }), ev('build.aborted', {})]),
    ).toEqual(wait('aborted'))
  })

  test('terminal wins over pending commands and open escalations', () => {
    expect(
      decide([
        ...prelude(),
        ev('escalation.raised', {
          id: 'e_1',
          phase: 'plan',
          source: 'agent',
          question: 'q?',
        }),
        ev('build.completed', { outcome: 'merged' }),
        ev('build.pause-requested', {}),
      ]),
    ).toEqual(wait('done'))
  })
})

describe('decideNext: a declined optimization attempt', () => {
  test('waits for settlement even with code review configured and a pending pause', () => {
    const declined = [
      ...prelude(),
      ...planApproved(),
      ev('implement.started', { round: 1 }),
      ev('implement.declined', { round: 1, reason: 'no measurable gain' }),
    ]
    expect(decide(declined)).toEqual(wait('declined'))
    expect(decide([...declined, ev('build.pause-requested', {})])).toEqual(wait('declined'))
    expect(decide([...declined, ev('build.completed', { outcome: 'closed-unmerged' })])).toEqual(
      wait('done'),
    )
  })
})

// ── Rule 2: operator commands (D2) ───────────────────────────────────────────

describe('decideNext: rule 2 — operator commands (D2)', () => {
  test('unacknowledged pause-request → acknowledge pause', () => {
    expect(decide([...prelude(), ev('build.pause-requested', { reason: 'hold' })])).toEqual({
      kind: 'acknowledge',
      command: 'pause',
    })
  })

  test('paused parks phase decisions (plan is due but waits)', () => {
    expect(decide([...prelude(), ev('build.pause-requested', {}), ev('build.paused', {})])).toEqual(
      wait('paused'),
    )
  })

  test('paused + unacknowledged resume-request → acknowledge resume', () => {
    expect(
      decide([
        ...prelude(),
        ev('build.pause-requested', {}),
        ev('build.paused', {}),
        ev('build.resume-requested', {}),
      ]),
    ).toEqual({ kind: 'acknowledge', command: 'resume' })
  })

  test('after build.resumed the phase decision returns', () => {
    expect(
      decide([
        ...prelude(),
        ev('build.pause-requested', {}),
        ev('build.paused', {}),
        ev('build.resume-requested', {}),
        ev('build.resumed', {}),
      ]),
    ).toEqual(runPhase('plan', 1))
  })

  test('explicit and escalation-based abort intent win over pause and open escalations', () => {
    const explicit = [
      ...prelude(),
      ev('escalation.raised', {
        id: 'e_1',
        phase: 'plan',
        source: 'agent',
        question: 'q?',
      }),
      ev('build.pause-requested', {}),
      ev('build.abort-requested', { reason: 'wrong ticket' }),
    ]
    const answered = [
      ...prelude(),
      ev('build.pause-requested', {}),
      ev('escalation.raised', {
        id: 'e_1',
        phase: 'plan',
        source: 'agent',
        question: 'one?',
      }),
      ev('escalation.raised', {
        id: 'e_2',
        phase: 'plan',
        source: 'agent',
        question: 'two?',
      }),
      ev('escalation.answered', {
        id: 'e_1',
        answer: 'Kill it.',
        resolution: 'abort',
      }),
    ]

    for (const writes of [explicit, answered]) {
      expect(decide(writes)).toEqual({ kind: 'acknowledge', command: 'abort' })
      expect(decide([...writes, ev('build.aborted', {})])).toEqual(wait('aborted'))
    }
  })

  test('abort-request wins while paused', () => {
    expect(decide([...prelude(), ev('build.paused', {}), ev('build.abort-requested', {})])).toEqual(
      { kind: 'acknowledge', command: 'abort' },
    )
  })

  test('a resume-request while not paused is ignored', () => {
    expect(decide([...prelude(), ev('build.resume-requested', {})])).toEqual(runPhase('plan', 1))
  })

  test('a stale resume-request cannot un-pause a LATER pause (commands are ordered, §15.2.7)', () => {
    // Regression: the ignored-while-running resume used to be retained
    // forever, then acknowledged the moment a later pause landed — silently
    // undoing the operator's newest command. The pause-request supersedes it.
    expect(
      decide([
        ...prelude(),
        ev('build.resume-requested', {}), // ignored: not paused — and now countermanded below
        ev('build.pause-requested', {}),
        ev('build.paused', {}),
      ]),
    ).toEqual(wait('paused'))
  })

  test('a stale pause-request cannot re-pause after a LATER resume (mirror case)', () => {
    // Regression: a duplicate pause-request issued while already paused was
    // never acknowledged and survived the resume, re-pausing the build right
    // after the operator resumed it. The resume-request supersedes it.
    expect(
      decide([
        ...prelude(),
        ev('build.pause-requested', {}),
        ev('build.paused', {}), // clears the first pause request
        ev('build.pause-requested', {}), // duplicate while paused — countermanded below
        ev('build.resume-requested', {}),
        ev('build.resumed', {}),
      ]),
    ).toEqual(runPhase('plan', 1))
  })

  test('a pause-request on a blocked build still acknowledges (rule 2 before 3)', () => {
    expect(
      decide([
        ...prelude(),
        ev('escalation.raised', {
          id: 'e_1',
          phase: 'plan',
          source: 'agent',
          question: 'q?',
        }),
        ev('build.pause-requested', {}),
      ]),
    ).toEqual({ kind: 'acknowledge', command: 'pause' })
  })

  test('paused wins over blocked; the escalation is not lost (§15.5)', () => {
    const writes = [
      ...prelude(),
      ev('escalation.raised', {
        id: 'e_1',
        phase: 'plan',
        source: 'agent',
        question: 'q?',
      }),
      ev('build.pause-requested', {}),
      ev('build.paused', {}),
    ]
    expect(decide(writes)).toEqual(wait('paused'))
    expect(decide([...writes, ev('build.resumed', {})])).toEqual(wait('blocked'))
  })
})

// ── Rule 3: escalation gating ────────────────────────────────────────────────

describe('decideNext: rule 3 — escalation gating', () => {
  test('any open escalation → wait/blocked', () => {
    expect(
      decide([
        ...prelude(),
        ev('escalation.raised', {
          id: 'e_1',
          phase: 'plan',
          round: 1,
          source: 'agent',
          question: 'q?',
        }),
      ]),
    ).toEqual(wait('blocked'))
  })

  test('blocked while ANY escalation stays open', () => {
    expect(
      decide([
        ...prelude(),
        ev('escalation.raised', {
          id: 'e_1',
          phase: 'plan',
          source: 'agent',
          question: 'one?',
        }),
        ev('escalation.raised', {
          id: 'e_2',
          phase: 'plan',
          source: 'policy',
          policyCause: 'phase-attempt-limit',
          question: 'two?',
        }),
        ev('escalation.answered', {
          id: 'e_2',
          answer: 'B',
          resolution: 'guidance',
        }),
      ]),
    ).toEqual(wait('blocked'))
  })

  test('human retry re-runs the parked phase without guidance for agent, stall, and policy raises', () => {
    for (const source of ['agent', 'stall', 'policy'] as const) {
      const raised = ev(
        'escalation.raised',
        {
          id: `e_${source}`,
          phase: 'plan',
          round: 1,
          source,
          ...(source === 'policy' ? { policyCause: 'phase-attempt-limit' as const } : {}),
          question: `${source} condition still needs a retry`,
        },
        source === 'agent' ? { kind: 'agent', role: 'plan', session: `s_${source}` } : KERNEL,
      )
      expect(
        decide([
          ...prelude(),
          ev('plan.started', { round: 1 }),
          raised,
          ev('escalation.answered', {
            id: `e_${source}`,
            answer: 'Operator requested a bare retry with no feedback',
            resolution: 'retry',
          }),
        ]),
      ).toEqual(runPhase('plan', 1))
    }
  })

  test('a bare retry that encounters the unresolved condition can escalate and block again', () => {
    const writes = [
      ...prelude(),
      ev('plan.started', { round: 1 }),
      ev('escalation.raised', {
        id: 'e_first',
        phase: 'plan',
        round: 1,
        source: 'agent',
        question: 'Which auth flow?',
      }),
      ev('escalation.answered', {
        id: 'e_first',
        answer: 'Operator requested a bare retry with no feedback',
        resolution: 'retry',
      }),
    ]
    expect(decide(writes)).toEqual(runPhase('plan', 1))
    expect(
      decide([
        ...writes,
        ev('plan.started', { round: 1 }),
        ev('escalation.raised', {
          id: 'e_second',
          phase: 'plan',
          round: 1,
          source: 'agent',
          question: 'Which auth flow?',
        }),
      ]),
    ).toEqual(wait('blocked'))
  })

  test('answered revise-spec → wait/awaiting-spec until spec.revised lands', () => {
    const writes = [
      ...prelude(),
      ev('escalation.raised', {
        id: 'e_1',
        phase: 'plan',
        round: 1,
        source: 'agent',
        question: 'spec wrong?',
      }),
      ev('escalation.answered', {
        id: 'e_1',
        answer: 'Spec updated.',
        resolution: 'revise-spec',
      }),
    ]
    expect(decide(writes)).toEqual(wait('awaiting-spec'))
    expect(
      decide([
        ...writes,
        ev('spec.revised', {
          artifact: { kind: 'spec', rev: 1 },
          escalation: 5,
        }),
      ]),
    ).toEqual(runPhase('plan', 1))
  })
})

// ── Rule 4: the spec gate ────────────────────────────────────────────────────

describe('decideNext: rule 4 — spec gate (§6.3)', () => {
  test('no spec ever → wait/awaiting-spec (dispatch owns the import)', () => {
    expect(
      decide([
        ev('build.created', {
          ticket: { source: 'linear', id: 'ENG-42' },
          repo: 'defrex/app',
          baseBranch: 'main',
        }),
      ]),
    ).toEqual(wait('awaiting-spec'))
  })

  test('spec.authored satisfies the gate like spec.imported', () => {
    expect(
      decide([
        ev('build.created', {
          ticket: { source: 'linear', id: 'ENG-42' },
          repo: 'defrex/app',
          baseBranch: 'main',
        }),
        ev('spec.authored', {
          artifact: { kind: 'spec', rev: 0 },
          session: 's_spec',
        }),
      ]),
    ).toEqual(runPhase('plan', 1))
  })
})

// ── Rule 5: the plan loop ────────────────────────────────────────────────────

describe('decideNext: rule 5 — plan loop', () => {
  test('revise verdict → next plan round with findings feedback', () => {
    expect(decide([...prelude(), ...planRound(1, 'revise', [finding('f_p1')])])).toEqual(
      runPhase('plan', 2, { findings: ['f_p1'] }),
    )
  })

  test('crashed plan round re-runs from its start (§15.6-C)', () => {
    expect(decide([...prelude(), ev('plan.started', { round: 1 })])).toEqual(runPhase('plan', 1))
  })

  test('crashed plan round 2 re-runs with recomputed findings feedback', () => {
    expect(
      decide([
        ...prelude(),
        ...planRound(1, 'revise', [finding('f_p1')]),
        ev('plan.started', { round: 2 }),
      ]),
    ).toEqual(runPhase('plan', 2, { findings: ['f_p1'] }))
  })

  test('plan completed without a verdict → the reviewer is due (crash included)', () => {
    const writes = [
      ...prelude(),
      ev('plan.started', { round: 1 }),
      ev('plan.completed', { round: 1, artifact: { kind: 'plan', rev: 0 } }),
    ]
    expect(decide(writes)).toEqual(runPhase('plan-review', 1))
    expect(decide([...writes, ev('plan-review.started', { round: 1 })])).toEqual(
      runPhase('plan-review', 1),
    )
  })

  test('escalate verdict without escalation.raised → repair the CLI crash gap', () => {
    expect(
      decide([...prelude(), ...planRound(1, 'escalate', [], 'spec assumes a missing endpoint')]),
    ).toEqual({
      kind: 'raise-escalation',
      source: 'agent',
      phase: 'plan-review',
      round: 1,
      question: 'spec assumes a missing endpoint',
    })
  })

  test('an unrelated later policy raise does not suppress agent crash-gap repair', () => {
    const verdict = planRound(1, 'escalate', [], 'spec assumes a missing endpoint')
    expect(
      decide([
        ...prelude(),
        ...verdict,
        ev(
          'escalation.raised',
          {
            id: 'e_setup',
            phase: 'setup',
            source: 'policy',
            policyCause: 'setup-failure-limit',
            question: 'setup exhausted',
          },
          KERNEL,
        ),
        ev('escalation.answered', {
          id: 'e_setup',
          answer: 'retry setup',
          resolution: 'guidance',
        }),
      ]),
    ).toEqual({
      kind: 'raise-escalation',
      source: 'agent',
      phase: 'plan-review',
      round: 1,
      question: 'spec assumes a missing endpoint',
    })
  })

  test('escalate verdict without a reason gets the default question', () => {
    expect(decide([...prelude(), ...planRound(1, 'escalate')])).toEqual({
      kind: 'raise-escalation',
      source: 'agent',
      phase: 'plan-review',
      round: 1,
      question: 'reviewer escalated',
    })
  })

  test('answered guidance on an escalate verdict feeds plan round R+1', () => {
    expect(
      decide([
        ...prelude(),
        ...planRound(1, 'escalate', [], 'unsure about scope'),
        ev('escalation.raised', {
          id: 'e_1',
          phase: 'plan-review',
          round: 1,
          source: 'agent',
          question: 'unsure about scope',
        }),
        ev('escalation.answered', {
          id: 'e_1',
          answer: 'Only the API surface.',
          resolution: 'guidance',
        }),
      ]),
    ).toEqual(
      runPhase('plan', 2, {
        guidance: { escalation: 'e_1', answer: 'Only the API surface.' },
      }),
    )
  })

  test('guidance from a plan-phase escalation feeds the crashed round re-run', () => {
    expect(
      decide([
        ...prelude(),
        ev('plan.started', { round: 1 }),
        ev('escalation.raised', {
          id: 'e_1',
          phase: 'plan',
          round: 1,
          source: 'agent',
          question: 'Which auth flow?',
        }),
        ev('escalation.answered', {
          id: 'e_1',
          answer: 'OAuth only.',
          resolution: 'guidance',
        }),
      ]),
    ).toEqual(
      runPhase('plan', 1, {
        guidance: { escalation: 'e_1', answer: 'OAuth only.' },
      }),
    )
  })

  test('plan-loop guidance remains pending until its exact phase occurrence launches', () => {
    const guidance = { guidance: { escalation: 'e_1', answer: 'OAuth only.' } }
    const cited = [
      ...prelude(),
      ev('plan.started', { round: 1 }),
      ev('escalation.raised', {
        id: 'e_1',
        phase: 'plan',
        round: 1,
        source: 'agent',
        question: 'Which auth flow?',
      }),
      ev('escalation.answered', {
        id: 'e_1',
        answer: 'OAuth only.',
        resolution: 'guidance',
      }),
      ev('plan.started', { round: 1, feedback: guidance }),
      ev('plan.started', { round: 1, feedback: guidance }), // repeated pre-launch recovery
    ]

    expect(decide(cited)).toEqual(runPhase('plan', 1, guidance))
    expect(
      decide([
        ...cited,
        ev('session.started', {
          session: 's_wrong_round',
          role: 'plan',
          runner: 'scripted',
          phase: 'plan',
          round: 2,
        }),
        ev('session.started', {
          session: 's_wrong_phase',
          role: 'implement',
          runner: 'scripted',
          phase: 'implement',
          round: 1,
        }),
      ]),
    ).toEqual(runPhase('plan', 1, guidance))

    const launched = [
      ...cited,
      ev('session.started', {
        session: 's_plan_1',
        role: 'plan',
        runner: 'scripted',
        phase: 'plan',
        round: 1,
      }),
    ]
    expect(decide(launched)).toEqual(runPhase('plan', 1))
    expect(
      decide([
        ...launched,
        ev('plan.completed', { round: 1, artifact: { kind: 'plan', rev: 0 } }),
        ev('plan-review.started', { round: 1 }),
        ev('plan-review.verdict', {
          round: 1,
          verdict: 'revise',
          findings: [finding('f_p1')],
          artifact: { kind: 'plan-review', rev: 0 },
        }),
      ]),
    ).toEqual(runPhase('plan', 2, { findings: ['f_p1'] }))
  })

  test('newer plan guidance durably supersedes older guidance before delivery', () => {
    const beforeDelivery = [
      ...prelude(),
      ...planRound(1, 'revise', [finding('f_p1')]),
      ev('escalation.raised', {
        id: 'e_old',
        phase: 'plan-review',
        round: 1,
        source: 'agent',
        question: 'Keep the compatibility layer?',
      }),
      ev('escalation.answered', {
        id: 'e_old',
        answer: 'Keep it.',
        resolution: 'guidance',
      }),
      ev('escalation.raised', {
        id: 'e_new',
        phase: 'plan',
        round: 2,
        source: 'agent',
        question: 'Keep the compatibility layer after reviewing the constraints?',
      }),
      ev('escalation.answered', {
        id: 'e_new',
        answer: 'Remove it.',
        resolution: 'guidance',
      }),
    ]
    const latestGuidance = {
      guidance: { escalation: 'e_new', answer: 'Remove it.' },
    }

    expect(decide(beforeDelivery)).toEqual(runPhase('plan', 2, latestGuidance))

    const afterNextReview = [
      ...beforeDelivery,
      ev('plan.started', { round: 2, feedback: latestGuidance }),
      ev('session.started', {
        session: 's_plan_2',
        role: 'plan',
        runner: 'scripted',
        phase: 'plan',
        round: 2,
      }),
      ev('plan.completed', { round: 2, artifact: { kind: 'plan', rev: 1 } }),
      ev('plan-review.started', { round: 2 }),
      ev('plan-review.verdict', {
        round: 2,
        verdict: 'revise',
        findings: [finding('f_p2')],
        artifact: { kind: 'plan-review', rev: 1 },
      }),
    ]
    const ordinaryFeedback = runPhase('plan', 3, { findings: ['f_p2'] })
    expect(decide(afterNextReview)).toEqual(ordinaryFeedback)
    expect(decide([...afterNextReview])).toEqual(ordinaryFeedback) // stable on replay

    expect(
      decide([
        ...beforeDelivery,
        ev('plan.started', { round: 2, feedback: latestGuidance }),
        ev('session.started', {
          session: 's_plan_2',
          role: 'plan',
          runner: 'scripted',
          phase: 'plan',
          round: 2,
        }),
        ev('escalation.raised', {
          id: 'e_after',
          phase: 'plan',
          round: 2,
          source: 'agent',
          question: 'What about the replacement?',
        }),
        ev('escalation.answered', {
          id: 'e_after',
          answer: 'Use the native path.',
          resolution: 'guidance',
        }),
      ]),
    ).toEqual(
      runPhase('plan', 2, {
        guidance: { escalation: 'e_after', answer: 'Use the native path.' },
      }),
    )
  })

  test('plan and code guidance destinations remain independent', () => {
    const beforePlanDelivery = [
      ...prelude(),
      ...planRound(1, 'revise', [finding('f_p1')]),
      ev('escalation.raised', {
        id: 'e_plan',
        phase: 'plan-review',
        round: 1,
        source: 'agent',
        question: 'Which plan shape?',
      }),
      ev('escalation.answered', {
        id: 'e_plan',
        answer: 'Use the narrow plan.',
        resolution: 'guidance',
      }),
      ev('escalation.raised', {
        id: 'e_code',
        phase: 'code-review',
        round: 1,
        source: 'agent',
        question: 'Which implementation shape?',
      }),
      ev('escalation.answered', {
        id: 'e_code',
        answer: 'Use the adapter.',
        resolution: 'guidance',
      }),
    ]
    const planGuidance = {
      guidance: { escalation: 'e_plan', answer: 'Use the narrow plan.' },
    }

    // The globally newer code answer does not suppress the plan destination.
    expect(decide(beforePlanDelivery)).toEqual(runPhase('plan', 2, planGuidance))

    // Once plan is approved, its cited answer does not suppress the still-pending
    // code answer either.
    expect(
      decide([
        ...beforePlanDelivery,
        ev('plan.started', { round: 2, feedback: planGuidance }),
        ev('session.started', {
          session: 's_plan_2',
          role: 'plan',
          runner: 'scripted',
          phase: 'plan',
          round: 2,
        }),
        ev('plan.completed', { round: 2, artifact: { kind: 'plan', rev: 1 } }),
        ev('plan-review.started', { round: 2 }),
        ev('plan-review.verdict', {
          round: 2,
          verdict: 'approve',
          findings: [],
          artifact: { kind: 'plan-review', rev: 1 },
        }),
      ]),
    ).toEqual(
      runPhase('implement', 1, {
        guidance: { escalation: 'e_code', answer: 'Use the adapter.' },
      }),
    )
  })

  test('a plan.started that fails to carry the answer does NOT consume it (crash gap)', () => {
    // Regression: the engine used to treat ANY plan.started after the answer
    // as consumption, so an answer arriving while the runner was parked was
    // marked consumed the moment the (blind) next round started and the
    // human's authoritative feedback silently vanished (§15.6-B, §2.2).
    expect(
      decide([
        ...prelude(),
        ev('plan.started', { round: 1 }),
        ev('escalation.raised', {
          id: 'e_1',
          phase: 'plan',
          round: 1,
          source: 'agent',
          question: 'Which auth flow?',
        }),
        ev('escalation.answered', {
          id: 'e_1',
          answer: 'OAuth only.',
          resolution: 'guidance',
        }),
        ev('plan.started', {
          round: 1,
          feedback: { guidance: { escalation: 'e_1', answer: 'OAuth only.' } },
        }),
        ev('plan.started', { round: 1 }), // latest carrier is guidance-free
        ev('session.started', {
          session: 's_plan_1',
          role: 'plan',
          runner: 'scripted',
          phase: 'plan',
          round: 1,
        }),
      ]),
    ).toEqual(
      runPhase('plan', 1, {
        guidance: { escalation: 'e_1', answer: 'OAuth only.' },
      }),
    )
  })

  test('a persistence chain surviving stallRounds → stall escalation with chain refs', () => {
    expect(
      decide([
        ...prelude(),
        ...planRound(1, 'revise', [finding('f_p1')]),
        ...planRound(2, 'revise', [finding('f_p2', ['f_p1'])]),
        ...planRound(3, 'revise', [finding('f_p3', ['f_p2'])]),
      ]),
    ).toEqual({
      kind: 'raise-escalation',
      source: 'stall',
      phase: 'plan-review',
      round: 3,
      question: 'finding chain persisted 3 rounds: f_p1 -> f_p2 -> f_p3',
      refs: ['f_p1', 'f_p2', 'f_p3'],
    })
  })

  test('a different source at the same target does not suppress a due stall escalation', () => {
    const stalled = [
      ...prelude(),
      ...planRound(1, 'revise', [finding('f_p1')]),
      ...planRound(2, 'revise', [finding('f_p2', ['f_p1'])]),
      ...planRound(3, 'revise', [finding('f_p3', ['f_p2'])]),
    ]
    expect(
      decide([
        ...stalled,
        ev(
          'escalation.raised',
          {
            id: 'e_policy',
            phase: 'plan-review',
            source: 'policy',
            policyCause: 'review-round-limit',
            question: 'another policy condition',
          },
          KERNEL,
        ),
        ev('escalation.answered', {
          id: 'e_policy',
          answer: 'continue',
          resolution: 'guidance',
        }),
      ]),
    ).toMatchObject({
      kind: 'raise-escalation',
      source: 'stall',
      phase: 'plan-review',
      round: 3,
    })
  })

  test('maxReviewRounds exhausted (fresh findings each round) → policy escalation', () => {
    const throughFive = [
      ...prelude(),
      ...planRound(1, 'revise', [finding('f_a')]),
      ...planRound(2, 'revise', [finding('f_b')]),
      ...planRound(3, 'revise', [finding('f_c')]),
      ...planRound(4, 'revise', [finding('f_d')]),
      ...planRound(5, 'revise', [finding('f_e')]),
    ]
    expect(decide(throughFive)).toEqual(runPhase('plan', 6, { findings: ['f_e'] }))

    const exhausted = [...throughFive, ...planRound(6, 'revise', [finding('f_f')])]
    const expected: Decision = {
      kind: 'raise-escalation',
      source: 'policy',
      policyCause: 'review-round-limit',
      phase: 'plan-review',
      round: 6,
      question: 'maxReviewRounds (6) exhausted without approval',
    }
    expect(decide(exhausted)).toEqual(expected)
    expect(
      decide([
        ...exhausted,
        ev(
          'escalation.raised',
          {
            id: 'e_setup',
            phase: 'setup',
            source: 'policy',
            policyCause: 'setup-failure-limit',
            question: 'setup exhausted',
          },
          KERNEL,
        ),
        ev('escalation.answered', {
          id: 'e_setup',
          answer: 'environment repaired',
          resolution: 'guidance',
        }),
      ]),
    ).toEqual(expected)
  })

  test('an answered review ceiling widens only this loop and reports the effective absolute cap', () => {
    const exhausted = [
      ...prelude(),
      ...planRound(1, 'revise', [finding('f_a')]),
      ...planRound(2, 'revise', [finding('f_b')]),
      ...planRound(3, 'revise', [finding('f_c')]),
      ...planRound(4, 'revise', [finding('f_d')]),
      ...planRound(5, 'revise', [finding('f_e')]),
      ...planRound(6, 'revise', [finding('f_f')]),
      ev(
        'escalation.raised',
        {
          id: 'e_ceiling',
          phase: 'plan-review',
          round: 6,
          source: 'policy',
          policyCause: 'review-round-limit',
          question: 'maxReviewRounds (6) exhausted without approval',
        },
        KERNEL,
      ),
      ev('escalation.answered', {
        id: 'e_ceiling',
        answer: 'continue',
        resolution: 'retry',
        reviewRoundCeiling: 8,
      }),
    ]
    expect(decide(exhausted)).toEqual(runPhase('plan', 7, { findings: ['f_f'] }))
    const throughSeven = [...exhausted, ...planRound(7, 'revise', [finding('f_g')])]
    expect(decide(throughSeven)).toEqual(runPhase('plan', 8, { findings: ['f_g'] }))
    expect(decide([...throughSeven, ...planRound(8, 'revise', [finding('f_h')])])).toEqual({
      kind: 'raise-escalation',
      source: 'policy',
      policyCause: 'review-round-limit',
      phase: 'plan-review',
      round: 8,
      question: 'maxReviewRounds (8) exhausted without approval',
    })
  })

  test('policy escalation dedupes after raising; answered guidance burns another round', () => {
    const writes = [
      ...prelude(),
      ...planRound(1, 'revise', [finding('f_a')]),
      ...planRound(2, 'revise', [finding('f_b')]),
      ...planRound(3, 'revise', [finding('f_c')]),
      ...planRound(4, 'revise', [finding('f_d')]),
      ...planRound(5, 'revise', [finding('f_e')]),
      ...planRound(6, 'revise', [finding('f_f')]),
      ev(
        'escalation.raised',
        {
          id: 'e_1',
          phase: 'plan-review',
          round: 6,
          source: 'policy',
          policyCause: 'review-round-limit',
          question: 'maxReviewRounds (6) exhausted without approval',
        },
        KERNEL,
      ),
    ]
    expect(decide(writes)).toEqual(wait('blocked'))
    expect(
      decide([
        ...writes,
        ev('escalation.answered', {
          id: 'e_1',
          answer: 'One more round: drop scope X.',
          resolution: 'guidance',
        }),
      ]),
    ).toEqual(
      runPhase('plan', 7, {
        guidance: {
          escalation: 'e_1',
          answer: 'One more round: drop scope X.',
        },
      }),
    )
    expect(
      decide([
        ...writes,
        ev('escalation.answered', {
          id: 'e_1',
          answer: 'One more round: drop scope X.',
          resolution: 'guidance',
        }),
        ...planRound(7, 'revise', [finding('f_g')]),
      ]),
    ).toEqual({
      kind: 'raise-escalation',
      source: 'policy',
      policyCause: 'review-round-limit',
      phase: 'plan-review',
      round: 7,
      question: 'maxReviewRounds (6) exhausted without approval',
    })
  })
})

// ── Rule 6: the code loop (walkthroughs B and C) ─────────────────────────────

describe('decideNext: rule 6 — code loop (walkthroughs B & C)', () => {
  const threeReviseRounds: EventWrite[] = [
    ...prelude(), // 1-4
    ...planApproved(), // 5-8
    ...implementRound(1, 'sha-r1'), // 9-10
    ...codeReview(1, 'revise', [finding('f_1')]), // 11-12
    ...implementRound(2, 'sha-r2', { findings: ['f_1'] }), // 13-14
    ...codeReview(2, 'revise', [finding('f_2', ['f_1'])]), // 15-16
    ...implementRound(3, 'sha-r3', { findings: ['f_2'] }), // 17-18
    ...codeReview(3, 'revise', [finding('f_3', ['f_2'])]), // 19-20
  ]
  const stallRaised = ev(
    'escalation.raised',
    {
      id: 'e_1',
      phase: 'code-review',
      round: 3,
      source: 'stall',
      question: 'finding chain persisted 3 rounds: f_1 -> f_2 -> f_3',
      refs: ['f_1', 'f_2', 'f_3'],
    },
    KERNEL, // stall escalations come from the kernel (§15.4)
  )
  const GUIDANCE = 'The reviewer is right: validate at the boundary.'

  test('revise verdict → implement R+1 with findings feedback', () => {
    expect(
      decide([
        ...prelude(),
        ...planApproved(),
        ...implementRound(1, 'sha-r1'),
        ...codeReview(1, 'revise', [finding('f_1')]),
      ]),
    ).toEqual(runPhase('implement', 2, { findings: ['f_1'] }))
  })

  test('implement completed without a verdict → code-review is due', () => {
    expect(decide([...prelude(), ...planApproved(), ...implementRound(1, 'sha-r1')])).toEqual(
      runPhase('code-review', 1),
    )
  })

  test('walkthrough C: log ending at implement.started r2 re-runs implement r2', () => {
    expect(
      decide([
        ...prelude(),
        ...planApproved(),
        ...implementRound(1, 'sha-r1'),
        ...codeReview(1, 'revise', [finding('f_1')]),
        ev('implement.started', { round: 2, feedback: { findings: ['f_1'] } }),
      ]),
    ).toEqual(runPhase('implement', 2, { findings: ['f_1'] }))
  })

  test('three revise rounds with a persists chain → stall escalation, exactly the chain', () => {
    expect(decide(threeReviseRounds)).toEqual({
      kind: 'raise-escalation',
      source: 'stall',
      phase: 'code-review',
      round: 3,
      question: 'finding chain persisted 3 rounds: f_1 -> f_2 -> f_3',
      refs: ['f_1', 'f_2', 'f_3'],
    })
  })

  test('six fresh code-review rounds exhaust the default policy limit', () => {
    const throughFive = [
      ...prelude(),
      ...planApproved(),
      ...implementRound(1, 'sha-r1'),
      ...codeReview(1, 'revise', [finding('f_a')]),
      ...implementRound(2, 'sha-r2', { findings: ['f_a'] }),
      ...codeReview(2, 'revise', [finding('f_b')]),
      ...implementRound(3, 'sha-r3', { findings: ['f_b'] }),
      ...codeReview(3, 'revise', [finding('f_c')]),
      ...implementRound(4, 'sha-r4', { findings: ['f_c'] }),
      ...codeReview(4, 'revise', [finding('f_d')]),
      ...implementRound(5, 'sha-r5', { findings: ['f_d'] }),
      ...codeReview(5, 'revise', [finding('f_e')]),
    ]
    expect(decide(throughFive)).toEqual(runPhase('implement', 6, { findings: ['f_e'] }))

    expect(
      decide([
        ...throughFive,
        ...implementRound(6, 'sha-r6', { findings: ['f_e'] }),
        ...codeReview(6, 'revise', [finding('f_f')]),
      ]),
    ).toEqual({
      kind: 'raise-escalation',
      source: 'policy',
      policyCause: 'review-round-limit',
      phase: 'code-review',
      round: 6,
      question: 'maxReviewRounds (6) exhausted without approval',
    })
  })

  test('the stall decision is stable on re-decide (raised exactly once)', () => {
    expect(decide(threeReviseRounds)).toEqual(decide(threeReviseRounds))
    // once escalation.raised lands, the open escalation blocks (no re-raise)
    expect(decide([...threeReviseRounds, stallRaised])).toEqual(wait('blocked'))
  })

  test('answered guidance → implement R+1 with guidance feedback', () => {
    expect(
      decide([
        ...threeReviseRounds,
        stallRaised,
        ev('escalation.answered', {
          id: 'e_1',
          answer: GUIDANCE,
          resolution: 'guidance',
        }),
      ]),
    ).toEqual(
      runPhase('implement', 4, {
        guidance: { escalation: 'e_1', answer: GUIDANCE },
      }),
    )
  })

  test('implement guidance is consumed only after the matching session launch', () => {
    const guidance = { guidance: { escalation: 'e_1', answer: GUIDANCE } }
    const cited = [
      ...threeReviseRounds,
      stallRaised,
      ev('escalation.answered', {
        id: 'e_1',
        answer: GUIDANCE,
        resolution: 'guidance',
      }),
      ev('implement.started', { round: 4, feedback: guidance }),
    ]
    expect(decide(cited)).toEqual(runPhase('implement', 4, guidance))
    expect(
      decide([
        ...cited,
        ev('session.started', {
          session: 's_implement_4',
          role: 'implement',
          runner: 'scripted',
          phase: 'implement',
          round: 4,
        }),
      ]),
    ).toEqual(runPhase('implement', 4, { findings: ['f_3'] }))
  })

  test('consumed guidance is not reused: the next revise round gets findings feedback', () => {
    expect(
      decide([
        ...threeReviseRounds,
        stallRaised,
        ev('escalation.answered', {
          id: 'e_1',
          answer: GUIDANCE,
          resolution: 'guidance',
        }),
        ...implementRound(4, 'sha-r4', {
          guidance: { escalation: 'e_1', answer: GUIDANCE },
        }),
        ...codeReview(4, 'revise', [finding('f_4')]), // fresh finding — chain not continued
      ]),
    ).toEqual(runPhase('implement', 5, { findings: ['f_4'] }))
  })

  test('a reviewer continuing the chain after guidance re-escalates at the next revise', () => {
    expect(
      decide([
        ...threeReviseRounds,
        stallRaised,
        ev('escalation.answered', {
          id: 'e_1',
          answer: GUIDANCE,
          resolution: 'guidance',
        }),
        ...implementRound(4, 'sha-r4', {
          guidance: { escalation: 'e_1', answer: GUIDANCE },
        }),
        ...codeReview(4, 'revise', [finding('f_4', ['f_3'])]), // chain lives on
      ]),
    ).toEqual({
      kind: 'raise-escalation',
      source: 'stall',
      phase: 'code-review',
      round: 4,
      question: 'finding chain persisted 4 rounds: f_1 -> f_2 -> f_3 -> f_4',
      refs: ['f_1', 'f_2', 'f_3', 'f_4'],
    })
  })

  test('answered dismiss-finding → the loop continues with the chain suppressed', () => {
    expect(
      decide([
        ...threeReviseRounds,
        stallRaised,
        ev('escalation.answered', {
          id: 'e_1',
          answer: 'Not a real issue.',
          resolution: 'dismiss-finding',
        }),
      ]),
    ).toEqual(runPhase('implement', 4, { findings: ['f_3'] }))
  })

  test('no re-stall on the dismissed chain: the next reviewer round proceeds', () => {
    expect(
      decide([
        ...threeReviseRounds,
        stallRaised,
        ev('escalation.answered', {
          id: 'e_1',
          answer: 'Not a real issue.',
          resolution: 'dismiss-finding',
        }),
        ...implementRound(4, 'sha-r4', { findings: ['f_3'] }),
        ...codeReview(4, 'revise', [finding('f_5')]), // fresh disagreement only
      ]),
    ).toEqual(runPhase('implement', 5, { findings: ['f_5'] }))
  })

  test('a reviewer overriding the dismissal resurrects the chain and re-escalates', () => {
    expect(
      decide([
        ...threeReviseRounds,
        stallRaised,
        ev('escalation.answered', {
          id: 'e_1',
          answer: 'Not a real issue.',
          resolution: 'dismiss-finding',
        }),
        ...implementRound(4, 'sha-r4', { findings: ['f_3'] }),
        ...codeReview(4, 'revise', [finding('f_5', ['f_3'])]), // continues the dismissed tip
      ]),
    ).toEqual({
      kind: 'raise-escalation',
      source: 'stall',
      phase: 'code-review',
      round: 4,
      question: 'finding chain persisted 4 rounds: f_1 -> f_2 -> f_3 -> f_5',
      refs: ['f_1', 'f_2', 'f_3', 'f_5'],
    })
  })

  test('code-review escalate crash gap repairs, then guidance feeds implement R+1', () => {
    const writes = [
      ...prelude(),
      ...planApproved(),
      ...implementRound(1, 'sha-r1'),
      ...codeReview(1, 'escalate', [], 'risky migration'),
    ]
    expect(decide(writes)).toEqual({
      kind: 'raise-escalation',
      source: 'agent',
      phase: 'code-review',
      round: 1,
      question: 'risky migration',
    })
    expect(
      decide([
        ...writes,
        ev('escalation.raised', {
          id: 'e_1',
          phase: 'code-review',
          round: 1,
          source: 'agent',
          question: 'risky migration',
        }),
        ev('escalation.answered', {
          id: 'e_1',
          answer: 'Migration is fine, ship it.',
          resolution: 'guidance',
        }),
      ]),
    ).toEqual(
      runPhase('implement', 2, {
        guidance: { escalation: 'e_1', answer: 'Migration is fine, ship it.' },
      }),
    )
  })
})

// ── Rule 7: verify (walkthrough A) ───────────────────────────────────────────

describe('decideNext: rule 7 — verify (walkthrough A, §15.6-A)', () => {
  const report0 = { kind: 'verify-report:unit', rev: 0 }
  const report1 = { kind: 'verify-report:unit', rev: 1 }
  const report2 = { kind: 'verify-report:unit', rev: 2 }

  const failAtUnit: EventWrite[] = [
    ...prelude(), // 1-4
    ...planApproved(), // 5-8
    ...implementRound(1, 'sha-r1'), // 9-10
    ...codeReview(1, 'approve'), // 11-12
    ...verifyRun('types', 1, true), // 13-14
    ...verifyRun('unit', 1, false, report0), // 15-16
  ]

  test('a failed step routes back into the code loop with the report (§15.6-A)', () => {
    expect(decide(failAtUnit)).toEqual(
      runPhase('implement', 2, { verify: { step: 'unit', report: report0 } }),
    )
  })

  test('a crashed fail-routed implement round re-runs with the same verify feedback', () => {
    expect(
      decide([
        ...failAtUnit,
        ev('implement.started', {
          round: 2,
          feedback: { verify: { step: 'unit', report: report0 } },
        }),
      ]),
    ).toEqual(runPhase('implement', 2, { verify: { step: 'unit', report: report0 } }))
  })

  test('the fixed round goes to code-review, then verify re-runs from the FIRST step at attempt 2', () => {
    const fixed = [
      ...failAtUnit,
      ...implementRound(2, 'sha-r2', {
        verify: { step: 'unit', report: report0 },
      }),
    ]
    expect(decide(fixed)).toEqual(runPhase('code-review', 2))
    expect(decide([...fixed, ...codeReview(2, 'approve')])).toEqual({
      kind: 'run-check',
      step: 'types',
      command: 'bun tsc --noEmit',
      attempt: 2,
    })
  })

  test('a pending fail routes via the code loop — the step is never re-run directly', () => {
    // types passed, unit failed, nothing else: the next decision is implement,
    // not run-check unit.
    expect(decide(failAtUnit)).not.toEqual(
      expect.objectContaining({ kind: 'run-check', step: 'unit' }),
    )
  })

  test('a skip satisfies its step, advances later steps, and permits finalize', () => {
    const approved = [
      ...prelude(),
      ...planApproved(),
      ...implementRound(1, 'sha-r1'),
      ...codeReview(1, 'approve'),
    ]
    const typesSkipped = [...approved, ...verifySkip('types', 1, 'No TypeScript files changed')]
    expect(decide(typesSkipped)).toEqual({
      kind: 'run-check',
      step: 'unit',
      command: 'bun test',
      attempt: 1,
    })

    const throughUnit = [...typesSkipped, ...verifyRun('unit', 1, true)]
    expect(decide(throughUnit)).toEqual({
      kind: 'run-agent-verify',
      step: 'e2e',
      skill: 'ab-verify-e2e',
      attempt: 1,
    })
    expect(
      decide([...throughUnit, ...verifySkip('e2e', 1, 'No browser-facing behavior changed')]),
    ).toEqual(runPhase('finalize', 1))
  })

  test('an answered agent-verifier escalation reruns the same step with authoritative guidance', () => {
    const beforeAnswer = [
      ...prelude(),
      ...planApproved(),
      ...implementRound(1, 'sha-r1'),
      ...codeReview(1, 'approve'),
      ...verifyRun('types', 1, true),
      ...verifyRun('unit', 1, true),
      ev('verify.started', { step: 'e2e', attempt: 1 }),
      ev('escalation.raised', {
        id: 'e_verify',
        phase: 'verify:e2e',
        source: 'agent',
        question: 'Which test account is authoritative?',
      }),
      ev('escalation.answered', {
        id: 'e_verify',
        answer: 'Use the seeded admin account.',
        resolution: 'guidance',
      }),
    ]
    const guidance = {
      guidance: {
        escalation: 'e_verify',
        answer: 'Use the seeded admin account.',
      },
    }

    expect(decide(beforeAnswer)).toEqual({
      kind: 'run-agent-verify',
      step: 'e2e',
      skill: 'ab-verify-e2e',
      attempt: 1,
      feedback: guidance,
    })

    const cited = [
      ...beforeAnswer,
      ev('verify.started', { step: 'e2e', attempt: 1, feedback: guidance }),
      ev('verify.started', { step: 'e2e', attempt: 1, feedback: guidance }),
    ]
    expect(decide(cited)).toEqual({
      kind: 'run-agent-verify',
      step: 'e2e',
      skill: 'ab-verify-e2e',
      attempt: 1,
      feedback: guidance,
    })
    expect(
      decide([
        ...cited,
        ev('session.started', {
          session: 's_other_verifier',
          role: 'smoke',
          runner: 'scripted',
          phase: 'verify:smoke',
          round: 1,
        }),
        ev('session.started', {
          session: 's_other_attempt',
          role: 'e2e',
          runner: 'scripted',
          phase: 'verify:e2e',
          round: 2,
        }),
      ]),
    ).toEqual({
      kind: 'run-agent-verify',
      step: 'e2e',
      skill: 'ab-verify-e2e',
      attempt: 1,
      feedback: guidance,
    })

    const launched = [
      ...cited,
      ev('session.started', {
        session: 's_e2e_1',
        role: 'e2e',
        runner: 'scripted',
        phase: 'verify:e2e',
        round: 1,
      }),
    ]
    expect(decide(launched)).toEqual({
      kind: 'run-agent-verify',
      step: 'e2e',
      skill: 'ab-verify-e2e',
      attempt: 1,
    })

    const e2eReport = { kind: 'verify-report:e2e', rev: 0 }
    expect(
      decide([
        ...launched,
        ev('verify.completed', {
          step: 'e2e',
          attempt: 1,
          outcome: 'fail',
          report: e2eReport,
        }),
      ]),
    ).toEqual(runPhase('implement', 2, { verify: { step: 'e2e', report: e2eReport } }))
  })

  test('a bare retry after an agent-verifier escalation reruns without guidance', () => {
    expect(
      decide([
        ...prelude(),
        ...planApproved(),
        ...implementRound(1, 'sha-r1'),
        ...codeReview(1, 'approve'),
        ...verifyRun('types', 1, true),
        ...verifyRun('unit', 1, true),
        ev('verify.started', { step: 'e2e', attempt: 1 }),
        ev('escalation.raised', {
          id: 'e_verify',
          phase: 'verify:e2e',
          source: 'agent',
          question: 'Retry the environment?',
        }),
        ev('escalation.answered', {
          id: 'e_verify',
          answer: 'Operator requested a bare retry with no feedback',
          resolution: 'retry',
        }),
      ]),
    ).toEqual({
      kind: 'run-agent-verify',
      step: 'e2e',
      skill: 'ab-verify-e2e',
      attempt: 1,
    })
  })

  test('a failure elsewhere in a cycle still wins over a skipped step', () => {
    expect(
      decide([
        ...prelude(),
        ...planApproved(),
        ...implementRound(1, 'sha-r1'),
        ...codeReview(1, 'approve'),
        ...verifySkip('types', 1, 'No TypeScript files changed'),
        ...verifyRun('unit', 1, false, report0),
      ]),
    ).toEqual(runPhase('implement', 2, { verify: { step: 'unit', report: report0 } }))
  })

  test('skips carry attempt identity but do not consume the failure budget', () => {
    const afterTwoFailures = [
      ...failAtUnit,
      ...implementRound(2, 'sha-r2', {
        verify: { step: 'unit', report: report0 },
      }),
      ...codeReview(2, 'approve'),
      ...verifyRun('types', 2, true),
      ...verifyRun('unit', 2, false, report1),
      ...implementRound(3, 'sha-r3', {
        verify: { step: 'unit', report: report1 },
      }),
      ...codeReview(3, 'approve'),
      ...verifySkip('types', 3, 'No TypeScript files changed'),
    ]

    // maxVerifyAttempts is 3. The skip is not a third failure and keeps the
    // current cycle on attempt 3, so unit runs instead of policy escalation.
    expect(decide(afterTwoFailures)).toEqual({
      kind: 'run-check',
      step: 'unit',
      command: 'bun test',
      attempt: 3,
    })
  })

  const exhausted: EventWrite[] = [
    ...failAtUnit, // fail 1 (seq 16)
    ...implementRound(2, 'sha-r2', {
      verify: { step: 'unit', report: report0 },
    }), // 17-18
    ...codeReview(2, 'approve'), // 19-20
    ...verifyRun('types', 2, true), // 21-22
    ...verifyRun('unit', 2, false, report1), // 23-24 — fail 2
    ...implementRound(3, 'sha-r3', {
      verify: { step: 'unit', report: report1 },
    }), // 25-26
    ...codeReview(3, 'approve'), // 27-28
    ...verifyRun('types', 3, true), // 29-30
    ...verifyRun('unit', 3, false, report2), // 31-32 — fail 3 = maxVerifyAttempts
  ]

  test('the second fail routes with attempt counting up', () => {
    const secondFail = exhausted.slice(0, exhausted.length - 8)
    expect(decide(secondFail)).toEqual(
      runPhase('implement', 3, { verify: { step: 'unit', report: report1 } }),
    )
  })

  test('maxVerifyAttempts exhausted → policy escalation, exactly once', () => {
    const expected: Decision = {
      kind: 'raise-escalation',
      source: 'policy',
      policyCause: 'verify-failure-limit',
      phase: 'verify:unit',
      question:
        'maxVerifyAttempts (3) exhausted: 3 failed verify cycles count against the build-wide budget: ' +
        'attempt 1 (verify:unit), attempt 2 (verify:unit), attempt 3 (verify:unit). ' +
        'verify:unit failed in every counted cycle.',
    }
    expect(decide(exhausted)).toEqual(expected)
    expect(decide(exhausted)).toEqual(decide(exhausted)) // stable on re-decide
    expect(
      decide([
        ...exhausted,
        ev(
          'escalation.raised',
          {
            id: 'e_1',
            phase: 'verify:unit',
            source: 'policy',
            policyCause: 'verify-failure-limit',
            question: expected.kind === 'raise-escalation' ? expected.question : '',
          },
          KERNEL,
        ),
      ]),
    ).toEqual(wait('blocked'))
  })

  test('a later answered setup exhaustion does not mask verify crash-gap repair', () => {
    expect(
      decide([
        ...exhausted,
        ev(
          'escalation.raised',
          {
            id: 'e_setup',
            phase: 'setup',
            source: 'policy',
            policyCause: 'setup-failure-limit',
            question: 'setup exhausted',
          },
          KERNEL,
        ),
        ev('escalation.answered', {
          id: 'e_setup',
          answer: 'environment repaired',
          resolution: 'guidance',
        }),
      ]),
    ).toEqual({
      kind: 'raise-escalation',
      source: 'policy',
      policyCause: 'verify-failure-limit',
      phase: 'verify:unit',
      question:
        'maxVerifyAttempts (3) exhausted: 3 failed verify cycles count against the build-wide budget: ' +
        'attempt 1 (verify:unit), attempt 2 (verify:unit), attempt 3 (verify:unit). ' +
        'verify:unit failed in every counted cycle.',
    })
  })

  test('guidance after exhaustion outranks the verify report (feedback priority)', () => {
    expect(
      decide([
        ...exhausted,
        ev(
          'escalation.raised',
          {
            id: 'e_1',
            phase: 'verify:unit',
            source: 'policy',
            policyCause: 'verify-failure-limit',
            question: 'stuck',
          },
          KERNEL,
        ),
        ev('escalation.answered', {
          id: 'e_1',
          answer: 'Skip the flaky asserts.',
          resolution: 'guidance',
        }),
      ]),
    ).toEqual(
      runPhase('implement', 4, {
        guidance: { escalation: 'e_1', answer: 'Skip the flaky asserts.' },
      }),
    )
  })

  test('new failure evidence after an answered exhaustion re-arms that verify target', () => {
    const guidance = {
      guidance: { escalation: 'e_1', answer: 'Fix and retry.' },
    }
    expect(
      decide([
        ...exhausted,
        ev(
          'escalation.raised',
          {
            id: 'e_1',
            phase: 'verify:unit',
            source: 'policy',
            policyCause: 'verify-failure-limit',
            question: 'stuck',
          },
          KERNEL,
        ),
        ev('escalation.answered', {
          id: 'e_1',
          answer: 'Fix and retry.',
          resolution: 'guidance',
        }),
        ...implementRound(4, 'sha-r4', guidance),
        ...codeReview(4, 'approve'),
        ...verifyRun('types', 4, true),
        ...verifyRun('unit', 4, false, { kind: 'verify-report:unit', rev: 3 }),
      ]),
    ).toEqual({
      kind: 'raise-escalation',
      source: 'policy',
      policyCause: 'verify-failure-limit',
      phase: 'verify:unit',
      question:
        'maxVerifyAttempts (3) exhausted: 4 failed verify cycles count against the build-wide budget: ' +
        'attempt 1 (verify:unit), attempt 2 (verify:unit), attempt 3 (verify:unit), attempt 4 (verify:unit). ' +
        'verify:unit failed in every counted cycle.',
    })
  })

  test('newer cross-phase code guidance supersedes older guidance before delivery', () => {
    const beforeDelivery = [
      ...failAtUnit,
      ev('escalation.raised', {
        id: 'e_review',
        phase: 'code-review',
        round: 1,
        source: 'agent',
        question: 'Change the implementation?',
      }),
      ev('escalation.answered', {
        id: 'e_review',
        answer: 'Keep the existing implementation.',
        resolution: 'guidance',
      }),
      ev(
        'escalation.raised',
        {
          id: 'e_verify',
          phase: 'verify:unit',
          source: 'policy',
          policyCause: 'verify-failure-limit',
          question: 'How should the failed verification be handled?',
        },
        KERNEL,
      ),
      ev('escalation.answered', {
        id: 'e_verify',
        answer: 'Fix the failing boundary assertion.',
        resolution: 'guidance',
      }),
    ]
    const latestGuidance = {
      guidance: {
        escalation: 'e_verify',
        answer: 'Fix the failing boundary assertion.',
      },
    }

    expect(decide(beforeDelivery)).toEqual(runPhase('implement', 2, latestGuidance))

    const afterDelivery = [
      ...beforeDelivery,
      ev('implement.started', { round: 2, feedback: latestGuidance }),
      ev('session.started', {
        session: 's_implement_2',
        role: 'implement',
        runner: 'scripted',
        phase: 'implement',
        round: 2,
      }),
    ]
    const verifyFeedback = runPhase('implement', 2, {
      verify: { step: 'unit', report: report0 },
    })
    expect(decide(afterDelivery)).toEqual(verifyFeedback)
    expect(decide([...afterDelivery])).toEqual(verifyFeedback) // stable on replay

    expect(
      decide([
        ...afterDelivery,
        ev('escalation.raised', {
          id: 'e_after',
          phase: 'implement',
          round: 2,
          source: 'agent',
          question: 'Which assertion semantics?',
        }),
        ev('escalation.answered', {
          id: 'e_after',
          answer: 'Assert the public result.',
          resolution: 'guidance',
        }),
      ]),
    ).toEqual(
      runPhase('implement', 2, {
        guidance: {
          escalation: 'e_after',
          answer: 'Assert the public result.',
        },
      }),
    )
  })

  test('a fail without a report still routes to implement, without feedback', () => {
    expect(
      decide([
        ...prelude(),
        ...planApproved(),
        ...implementRound(1, 'sha-r1'),
        ...codeReview(1, 'approve'),
        ...verifyRun('types', 1, false),
      ]),
    ).toEqual(runPhase('implement', 2))
  })

  test('a verify step started but not completed re-runs (crash semantics)', () => {
    expect(
      decide([
        ...prelude(),
        ...planApproved(),
        ...implementRound(1, 'sha-r1'),
        ...codeReview(1, 'approve'),
        ...verifyRun('types', 1, true),
        ev('verify.started', { step: 'unit', attempt: 1 }),
      ]),
    ).toEqual({
      kind: 'run-check',
      step: 'unit',
      command: 'bun test',
      attempt: 1,
    })
  })

  test('no verify steps configured → straight to finalize', () => {
    const bare = parseConfig('[tickets]\nsource = "file"\nreadyState = "ready"\n')
    expect(
      decideNext(
        toLog([
          ...prelude(),
          ...planApproved(),
          ...implementRound(1, 'sha-r1'),
          ...codeReview(1, 'approve'),
        ]),
        bare,
      ),
    ).toEqual(runPhase('finalize', 1))
  })
})

describe('decideNext: conditional verify selection', () => {
  const conditional = parseConfig(`
[tickets]
source = "file"
readyState = "ready"
[commands]
dashboard = "bun test dashboard"
[verify]
steps = ["dashboard"]
[verify.dashboard]
kind = "check"
command = "dashboard"
paths = ["src/cli/dashboard/**", "src/cli/dispatch.ts"]
`)
  const approved = [
    ...prelude(),
    ...planApproved(),
    ...implementRound(1, 'sha-r1'),
    ...codeReview(1, 'approve'),
  ]

  const conditionalDecision: Decision = {
    kind: 'evaluate-verify',
    step: 'dashboard',
    attempt: 1,
    paths: ['src/cli/dashboard/**', 'src/cli/dispatch.ts'],
    action: {
      kind: 'run-check',
      step: 'dashboard',
      command: 'bun test dashboard',
      attempt: 1,
    },
  }

  test('wraps only the first unsatisfied conditional step with its resolved action', () => {
    expect(decideNext(toLog(approved), conditional)).toEqual(conditionalDecision)
    expect(
      decideNext(
        toLog([...approved, ev('verify.started', { step: 'dashboard', attempt: 1 })]),
        conditional,
      ),
    ).toEqual(conditionalDecision)
  })

  test('an existing skip satisfies the current cycle without becoming a pass', () => {
    expect(
      decideNext(
        toLog([
          ...approved,
          ...verifySkip(
            'dashboard',
            1,
            'excluded by [verify.dashboard].paths: no changed path matched ["src/cli/dashboard/**","src/cli/dispatch.ts"]',
          ),
        ]),
        conditional,
      ),
    ).toEqual(runPhase('finalize', 1))
  })

  test('always = true takes precedence over valid selectors and stays on the old action path', () => {
    const mandatory = parseConfig(`
[tickets]
source = "file"
readyState = "ready"
[commands]
dashboard = "bun test dashboard"
[verify]
steps = ["dashboard"]
[verify.dashboard]
kind = "check"
command = "dashboard"
paths = ["src/cli/dashboard/**"]
always = true
`)
    expect(decideNext(toLog(approved), mandatory)).toEqual({
      kind: 'run-check',
      step: 'dashboard',
      command: 'bun test dashboard',
      attempt: 1,
    })
  })

  test('agent verifiers carry their normal execution details inside the conditional decision', () => {
    const agent = parseConfig(`
[tickets]
source = "file"
readyState = "ready"
[verify]
steps = ["browser"]
[verify.browser]
kind = "agent"
skill = "ab-verify-browser"
paths = ["web/**"]
`)
    expect(decideNext(toLog(approved), agent)).toEqual({
      kind: 'evaluate-verify',
      step: 'browser',
      attempt: 1,
      paths: ['web/**'],
      action: {
        kind: 'run-agent-verify',
        step: 'browser',
        skill: 'ab-verify-browser',
        attempt: 1,
      },
    })
  })

  test('reconcile starts a fresh cycle that evaluates a previously skipped rule again', () => {
    const afterReconcile = [
      ...approved,
      ...verifySkip('dashboard', 1, 'excluded before reconcile'),
      ev('finalize.started', {}),
      ev('finalize.completed', { pr: PR }),
      ev('pr.conflicted', { baseSha: 'sha-main-2' }),
      ev('reconcile.started', { attempt: 1, baseSha: 'sha-main-2' }),
      ev('reconcile.completed', {
        mergeCommit: 'sha-merge-1',
        artifact: { kind: 'reconcile-notes', rev: 0 },
      }),
    ]
    afterReconcile.push(
      ev('verify.reconcile-policy-captured', {
        reconcileSeq: afterReconcile.length,
        steps: [{ step: 'dashboard', enabled: true, source: 'verify.afterReconcile' }],
      }),
    )
    expect(decideNext(toLog(afterReconcile), conditional)).toEqual({
      ...conditionalDecision,
      attempt: 2,
      action: { ...conditionalDecision.action, attempt: 2 },
    })
  })
})

describe('decideNext: approved-plan verify selection', () => {
  const selectedConfig = parseConfig(`
[tickets]
source = "file"
readyState = "ready"
[commands]
types = "bun typecheck"
dashboard = "bun test dashboard"
unit = "bun test"
[verify]
steps = ["types", "dashboard", "unit"]
[verify.types]
kind = "check"
command = "types"
always = true
[verify.dashboard]
kind = "check"
command = "dashboard"
paths = ["src/cli/dashboard/**"]
[verify.unit]
kind = "check"
command = "unit"
`)

  const optionalConfig = parseConfig(`
[tickets]
source = "file"
readyState = "ready"
[commands]
dashboard = "bun test dashboard"
unit = "bun test"
[verify]
steps = ["dashboard", "unit"]
[verify.dashboard]
kind = "check"
command = "dashboard"
paths = ["src/cli/dashboard/**"]
[verify.unit]
kind = "check"
command = "unit"
`)

  function approved(verifySteps: string[]): EventWrite[] {
    return [
      ...prelude(),
      ...selectedPlanRound(1, 'approve', verifySteps),
      ...implementRound(1, 'sha-r1'),
      ...codeReview(1, 'approve'),
    ]
  }

  test('a removed selected name runs the renamed optional verifier', () => {
    const log = toLog([...approved(['types', 'web-dashboard']), ...verifyRun('types', 1, true)])
    const drift = decideNext(log, selectedConfig)
    expect(drift.kind).toBe('record-verify-selection-drift')
    if (drift.kind !== 'record-verify-selection-drift') throw new Error('missing drift')
    expect(drift.summary).toContain('web-dashboard')
    const observation = {
      ...log.at(-1)!,
      seq: log.length + 1,
      ...ev('observation.recorded', {
        id: 'obs-drift',
        kind: 'followup',
        summary: drift.summary,
        files: [],
      }),
    } as AbEvent
    expect(decideNext([...log, observation], selectedConfig)).toMatchObject({
      kind: 'evaluate-verify',
      step: 'dashboard',
    })
  })

  test('selected steps execute in config order while an omitted optional step gets a plan-specific skip', () => {
    const throughTypes = [...approved(['unit', 'types']), ...verifyRun('types', 1, true)]
    expect(decideNext(toLog(throughTypes), selectedConfig)).toEqual({
      kind: 'skip-verify',
      step: 'dashboard',
      attempt: 1,
      reason:
        'excluded by approved plan selection (plan@0): verify step "dashboard" was not selected',
    })
    expect(
      decideNext(
        toLog([
          ...throughTypes,
          ...verifySkip(
            'dashboard',
            1,
            'excluded by approved plan selection (plan@0): verify step "dashboard" was not selected',
          ),
        ]),
        selectedConfig,
      ),
    ).toEqual({
      kind: 'run-check',
      step: 'unit',
      command: 'bun test',
      attempt: 1,
    })
  })

  test('mandatory always steps run defensively even if a direct event omitted them', () => {
    expect(decideNext(toLog(approved([])), selectedConfig)).toEqual({
      kind: 'run-check',
      step: 'types',
      command: 'bun typecheck',
      attempt: 1,
    })
  })

  test('selection exclusion precedes paths, while a selected conditional step evaluates paths', () => {
    const typesPass = verifyRun('types', 1, true)
    expect(decideNext(toLog([...approved(['types']), ...typesPass]), selectedConfig)).toMatchObject(
      {
        kind: 'skip-verify',
        step: 'dashboard',
      },
    )
    expect(
      decideNext(toLog([...approved(['types', 'dashboard']), ...typesPass]), selectedConfig),
    ).toEqual({
      kind: 'evaluate-verify',
      step: 'dashboard',
      attempt: 1,
      paths: ['src/cli/dashboard/**'],
      action: {
        kind: 'run-check',
        step: 'dashboard',
        command: 'bun test dashboard',
        attempt: 1,
      },
    })
  })

  test('an explicit empty set skips every optional step at the same attempt', () => {
    const start = approved([])
    expect(decideNext(toLog(start), optionalConfig)).toMatchObject({
      kind: 'skip-verify',
      step: 'dashboard',
      attempt: 1,
    })
    expect(
      decideNext(
        toLog([...start, ...verifySkip('dashboard', 1, 'excluded by approved plan selection')]),
        optionalConfig,
      ),
    ).toMatchObject({ kind: 'skip-verify', step: 'unit', attempt: 1 })
  })

  test('the approved round-2 completion replaces a superseded round-1 selection', () => {
    const log = [
      ...prelude(),
      ...selectedPlanRound(1, 'revise', ['types', 'dashboard']),
      ...selectedPlanRound(2, 'approve', ['types', 'unit']),
      ...implementRound(1, 'sha-r1'),
      ...codeReview(1, 'approve'),
      ...verifyRun('types', 1, true),
    ]
    expect(decideNext(toLog(log), selectedConfig)).toEqual({
      kind: 'skip-verify',
      step: 'dashboard',
      attempt: 1,
      reason:
        'excluded by approved plan selection (plan@1): verify step "dashboard" was not selected',
    })
  })

  test('a plan completion appended after approval cannot replace the reviewed selection', () => {
    const log = [
      ...approved(['types']),
      ev('plan.completed', {
        round: 1,
        artifact: { kind: 'plan', rev: 1 },
        verifySteps: ['types', 'dashboard', 'unit'],
      }),
      ...verifyRun('types', 1, true),
    ]
    expect(decideNext(toLog(log), selectedConfig)).toMatchObject({
      kind: 'skip-verify',
      step: 'dashboard',
      reason: expect.stringContaining('(plan@0)'),
    })
  })

  test('legacy plan completions without selection retain default-all behavior', () => {
    const legacy = [
      ...prelude(),
      ...planApproved(),
      ...implementRound(1, 'sha-r1'),
      ...codeReview(1, 'approve'),
      ...verifyRun('types', 1, true),
    ]
    expect(decideNext(toLog(legacy), selectedConfig)).toMatchObject({
      kind: 'evaluate-verify',
      step: 'dashboard',
    })
  })

  test('a spec restart takes the fresh approved selection', () => {
    const restarted = [
      ...approved(['dashboard']),
      ev('escalation.raised', {
        id: 'e_restart',
        phase: 'implement',
        round: 2,
        source: 'agent',
        question: 'revise the spec',
      }),
      ev('escalation.answered', {
        id: 'e_restart',
        answer: 'updated',
        resolution: 'revise-spec',
      }),
      ev('spec.revised', {
        artifact: { kind: 'spec', rev: 1 },
        escalation: 1,
      }),
      ...selectedPlanRound(2, 'approve', ['unit']),
      ...implementRound(2, 'sha-r2'),
      ...codeReview(2, 'approve'),
    ]
    expect(decideNext(toLog(restarted), optionalConfig)).toMatchObject({
      kind: 'skip-verify',
      step: 'dashboard',
      reason: expect.stringContaining('(plan@1)'),
    })
  })

  test('a reconcile cycle reuses the approved selection and re-skips at a fresh attempt', () => {
    const reason =
      'excluded by approved plan selection (plan@0): verify step "dashboard" was not selected'
    const reconciled = [
      ...approved(['types', 'unit']),
      ...verifyRun('types', 1, true),
      ...verifySkip('dashboard', 1, reason),
      ...verifyRun('unit', 1, true),
      ev('finalize.started', {}),
      ev('finalize.completed', { pr: PR }),
      ev('pr.conflicted', { baseSha: 'sha-main-2' }),
      ev('reconcile.started', { attempt: 1, baseSha: 'sha-main-2' }),
      ev('reconcile.completed', {
        mergeCommit: 'sha-merge-1',
        artifact: { kind: 'reconcile-notes', rev: 0 },
      }),
      ...verifyRun('types', 2, true),
    ]
    expect(decideNext(toLog(reconciled), selectedConfig)).toEqual({
      kind: 'skip-verify',
      step: 'dashboard',
      attempt: 2,
      reason,
    })
  })
})

// ── Rule 8: finalize ─────────────────────────────────────────────────────────

describe('decideNext: rule 8 — finalize', () => {
  const greenBuild: EventWrite[] = [
    ...prelude(),
    ...planApproved(),
    ...implementRound(1, 'sha-r1'),
    ...codeReview(1, 'approve'),
    ...verifyAllPass(1),
  ]

  test('all verify steps passed and no finalize.completed → run finalize', () => {
    expect(decide(greenBuild)).toEqual(runPhase('finalize', 1))
  })

  test('finalize.started without completion re-runs (crash semantics)', () => {
    expect(decide([...greenBuild, ev('finalize.started', {})])).toEqual(runPhase('finalize', 1))
  })

  test('post-steps run in config order after finalize.completed', () => {
    const twoSteps = parseConfig(`
[tickets]
source = "file"
readyState = "ready"

[commands]
notes = "bun run release-notes"

[finalize]
steps = ["release-notes", "screenshots"]

[finalize.release-notes]
kind = "check"
command = "notes"

[finalize.screenshots]
kind = "agent"
skill = "custom-screenshot-skill"
`)
    const done = [
      ...prelude(),
      ...planApproved(),
      ...implementRound(1, 'sha-r1'),
      ...codeReview(1, 'approve'),
      ev('finalize.started', {}),
      ev('finalize.completed', { pr: PR }),
    ]
    expect(decideNext(toLog(done), twoSteps)).toEqual({
      kind: 'run-finalize-step',
      step: 'release-notes',
      action: { kind: 'check', command: 'bun run release-notes' },
    })
    // ok:false still counts — post-steps are failure-tolerant (§5): a failed
    // step files an observation, never re-runs, never kills a green build.
    const firstFailed = [
      ...done,
      ev('finalize.step-completed', {
        step: 'release-notes',
        ok: false,
        note: 'no template',
      }),
    ]
    expect(decideNext(toLog(firstFailed), twoSteps)).toEqual({
      kind: 'run-finalize-step',
      step: 'screenshots',
      action: { kind: 'agent', skill: 'custom-screenshot-skill' },
    })
    expect(
      decideNext(
        toLog([...firstFailed, ev('finalize.step-completed', { step: 'screenshots', ok: true })]),
        twoSteps,
      ),
    ).toEqual(wait('awaiting-pr'))
  })

  test('no post-steps configured → straight to awaiting-pr', () => {
    const bare = parseConfig('[tickets]\nsource = "file"\nreadyState = "ready"\n')
    expect(
      decideNext(
        toLog([
          ...prelude(),
          ...planApproved(),
          ...implementRound(1, 'sha-r1'),
          ...codeReview(1, 'approve'),
          ev('finalize.started', {}),
          ev('finalize.completed', { pr: PR }),
        ]),
        bare,
      ),
    ).toEqual(wait('awaiting-pr'))
  })
})

// ── Rule 9: post-PR epilogue (§15.7) ─────────────────────────────────────────

describe('decideNext: rule 9 — post-PR epilogue (§15.7)', () => {
  const throughFinalize: EventWrite[] = [
    ...prelude(), // 1-4
    ...planApproved(), // 5-8
    ...implementRound(1, 'sha-r1'), // 9-10
    ...codeReview(1, 'approve'), // 11-12
    ...verifyAllPass(1), // 13-18
    ...finalized(), // 19-21
  ]

  function reconcileCycle(attempt: number, baseSha: string): EventWrite[] {
    return [
      ev('pr.conflicted', { baseSha }),
      ev('reconcile.started', { attempt, baseSha }),
      ev('reconcile.completed', {
        mergeCommit: `sha-mc-${attempt}`,
        artifact: { kind: 'reconcile-notes', rev: attempt - 1 },
      }),
      // Each full re-run is a NEW cycle at a fresh attempt number (§15.6-A):
      // the mainline ran attempt 1, reconcile N's re-run is attempt N+1.
      ...verifyAllPass(attempt + 1),
    ]
  }

  function withProgressCheck(
    historyEndingInConflict: EventWrite[],
    completedAttempt: number,
    baseSha: string,
  ): EventWrite[] {
    return [
      ...historyEndingInConflict,
      ev('reconcile.progress-checked', {
        conflictSeq: historyEndingInConflict.length,
        attempt: completedAttempt,
        baseSha,
      }),
    ]
  }

  test('an open PR waits for the janitor', () => {
    expect(decide(throughFinalize)).toEqual(wait('awaiting-pr'))
  })

  const measurementRequest = {
    id: 'm1',
    node: 'opt-node',
    candidate: 'c'.repeat(40),
    baseline: 'a'.repeat(40),
    harnessPin: 'a'.repeat(40),
    revision: 1,
  }

  test('a parked attempt with an unmeasured request runs the measurement', () => {
    const requested = [...throughFinalize, ev('attempt.measurement-requested', measurementRequest)]
    expect(decide(requested)).toEqual({
      kind: 'run-measurement',
      request: measurementRequest,
    })
    // Sampled, the request is the dispatcher's to decide; the runner parks.
    expect(
      decide([
        ...requested,
        ev('attempt.sampled', {
          request: 'm1',
          candidate: 'c'.repeat(40),
          baseline: 'a'.repeat(40),
          harnessPin: 'a'.repeat(40),
          revision: 1,
          samples: 3,
          medians: { baseline: 10, candidate: 8 },
          report: { kind: 'measurement-samples', rev: 0 },
        }),
      ]),
    ).toEqual(wait('awaiting-pr'))
    expect(
      decide([
        ...requested,
        ev('attempt.measured', {
          request: 'm1',
          candidate: 'c'.repeat(40),
          baseline: 'a'.repeat(40),
          harnessPin: 'a'.repeat(40),
          revision: 1,
          samples: 3,
          medians: { baseline: 10, candidate: 8 },
          delta: 2,
          decision: 'improved',
          spread: 0.5,
        }),
      ]),
    ).toEqual(wait('awaiting-pr'))
  })

  // AUT-1226: a sibling landed and the child restacked and re-verified onto
  // the new node head, so the request's baseline is gone. Before supersession
  // was reduced, this decided `run-measurement` for the stale request.
  const nodeHead = 'b'.repeat(40)
  const restackedOnto = (sha: string): EventWrite[] => [
    ev('target.moved', { branch: 'ab/opt-node', sha }),
    ev('restack.completed', {
      ...leafTransaction,
      id: 'restack-moved',
      targetBase: sha,
      headSha: 'f'.repeat(40),
      cycle: 22,
    }),
    ...verifyAllPass(2),
  ]

  test('a request whose baseline the child saw superseded runs no measurement', () => {
    const requested = [...throughFinalize, ev('attempt.measurement-requested', measurementRequest)]
    expect(decide([...requested, ...restackedOnto(nodeHead)])).toEqual(wait('awaiting-pr'))
    // The landing gate's current request clears the supersession.
    const current = { ...measurementRequest, id: 'm2', baseline: nodeHead }
    expect(
      decide([
        ...requested,
        ...restackedOnto(nodeHead),
        ev('attempt.measurement-requested', current),
      ]),
    ).toEqual({ kind: 'run-measurement', request: current })
  })

  test('a request whose baseline is still the observed node head runs', () => {
    expect(
      decide([
        ...throughFinalize,
        ev('attempt.measurement-requested', measurementRequest),
        ...restackedOnto(measurementRequest.baseline),
      ]),
    ).toEqual({ kind: 'run-measurement', request: measurementRequest })
  })

  test('a superseded request waits behind the restack it is due', () => {
    expect(
      decide([
        ...throughFinalize,
        ev('attempt.measurement-requested', measurementRequest),
        ev('target.moved', { branch: 'ab/opt-node', sha: nodeHead }),
      ]),
    ).toMatchObject({ kind: 'restack', trigger: 'awaiting-landing' })
  })

  test('a measurement never preempts reconcile, verification or a blocker', () => {
    const request = ev('attempt.measurement-requested', measurementRequest)
    expect(
      decide([...throughFinalize, request, ev('pr.conflicted', { baseSha: 'sha-main-2' })]),
    ).toMatchObject({ kind: 'run-phase', phase: 'reconcile' })
    const midPipeline = [
      ...prelude(),
      ...planApproved(),
      ...implementRound(1, 'sha-r1'),
      ...codeReview(1, 'approve'),
      request,
    ]
    expect(decide(midPipeline)).toMatchObject({
      kind: 'run-check',
      step: 'types',
    })
    expect(
      decide([
        ...throughFinalize,
        request,
        ev('escalation.raised', {
          id: 'esc-m',
          phase: 'measurement',
          source: 'policy',
          policyCause: 'measurement-failed',
          question: 'exited 1',
        }),
      ]),
    ).toEqual(wait('blocked'))
  })

  test('merged and closed both wait — the janitor completes the build', () => {
    expect(decide([...throughFinalize, ev('pr.merged', { sha: 'sha-squash' })])).toEqual(
      wait('awaiting-pr'),
    )
    expect(decide([...throughFinalize, ev('pr.closed', {})])).toEqual(wait('awaiting-pr'))
  })

  test('pr.conflicted → reconcile attempt 1 without forwarding the detection-time baseSha', () => {
    expect(decide([...throughFinalize, ev('pr.conflicted', { baseSha: 'sha-main-2' })])).toEqual({
      kind: 'run-phase',
      phase: 'reconcile',
      round: 1,
      reconcile: { attempt: 1 },
    })
  })

  test('a crashed reconcile re-runs the SAME attempt (§15.6-C)', () => {
    expect(
      decide([
        ...throughFinalize,
        ev('pr.conflicted', { baseSha: 'sha-main-2' }),
        ev('reconcile.started', { attempt: 1, baseSha: 'sha-main-2' }),
      ]),
    ).toEqual({
      kind: 'run-phase',
      phase: 'reconcile',
      round: 1,
      reconcile: { attempt: 1 },
    })
  })

  test('after reconcile.completed, verify re-runs in full from the first step at a FRESH attempt', () => {
    // Regression: the re-run used to reuse the mainline's attempt number, so
    // attempt-keyed consumers could mix the pre-finalize cycle into the
    // post-reconcile one and D5 failure keys (verify:<step>, round = attempt)
    // collided across the cycles. Attempt numbers are monotonic over the full
    // log, like loop rounds; cycle membership remains sequence-based.
    expect(
      decide([
        ...throughFinalize, // mainline cycle ran at attempt 1
        ev('pr.conflicted', { baseSha: 'sha-main-2' }),
        ev('reconcile.started', { attempt: 1, baseSha: 'sha-main-2' }),
        ev('reconcile.completed', {
          mergeCommit: 'sha-mc-1',
          artifact: { kind: 'reconcile-notes', rev: 0 },
        }),
      ]),
    ).toEqual({
      kind: 'capture-reconcile-policy',
      reconcileSeq: throughFinalize.length + 3,
    })
  })

  test('captured exclusions survive incremental replay, historical starts rerun, and later code review clears policy', () => {
    const reconciled = [
      ...throughFinalize,
      ev('reconcile.completed', {
        mergeCommit: 'merged-policy',
        artifact: { kind: 'reconcile-notes', rev: 0 },
      }),
    ]
    const boundary = reconciled.length
    const captured = [
      ...reconciled,
      ev('verify.reconcile-policy-captured', {
        reconcileSeq: boundary,
        steps: config.verify.steps.map((step) => ({
          step,
          enabled: false,
          source: 'verify.afterReconcile',
        })),
      }),
    ]
    expect(decide(captured)).toMatchObject({
      kind: 'skip-verify',
      step: 'types',
      attempt: 2,
      skipCause: 'post-reconcile-policy',
    })
    const skipped = [
      ...captured,
      ev('verify.started', { step: 'types', attempt: 2 }),
      ev('verify.completed', {
        step: 'types',
        attempt: 2,
        outcome: 'skipped',
        skipCause: 'post-reconcile-policy',
        reason: 'skipped by post-reconcile policy: verify.afterReconcile = false',
      }),
    ]
    const log = toLog(skipped) // validates writes and checks incremental log-index replay
    checkIncremental(buildReducer, log)
    expect(decideNext(log, config)).toMatchObject({
      kind: 'skip-verify',
      step: 'unit',
    })
    expect(reduceBuild(log).verify.results.at(-1)?.skipCause).toBe('post-reconcile-policy')
    expect(
      decide([...reconciled, ev('verify.started', { step: 'types', attempt: 2 })]),
    ).toMatchObject({ kind: 'run-check', step: 'types', attempt: 2 })
    expect(
      decide([...skipped, ...implementRound(2, 'repaired'), ...codeReview(2, 'approve')]),
    ).toMatchObject({ kind: 'run-check', step: 'types', attempt: 3 })
    const disabled = parseConfig(
      CONFIG_TOML.replace('[verify]\n', '[verify]\nafterReconcile = false\n'),
    )
    expect(
      decideNext(
        toLog([
          ...prelude(),
          ...planApproved(),
          ...implementRound(1, 'initial'),
          ...codeReview(1, 'approve'),
        ]),
        disabled,
      ),
    ).toMatchObject({ kind: 'run-check', step: 'types', attempt: 1 })
  })

  test('a verify failure after reconcile re-enters the code loop as usual (§15.7)', () => {
    const report = { kind: 'verify-report:types', rev: 0 }
    expect(
      decide([
        ...throughFinalize,
        ev('pr.conflicted', { baseSha: 'sha-main-2' }),
        ev('reconcile.started', { attempt: 1, baseSha: 'sha-main-2' }),
        ev('reconcile.completed', {
          mergeCommit: 'sha-mc-1',
          artifact: { kind: 'reconcile-notes', rev: 0 },
        }),
        ...verifyRun('types', 2, false, report),
      ]),
    ).toEqual(runPhase('implement', 2, { verify: { step: 'types', report } }))
  })

  test('a green verify re-run returns to awaiting-pr without re-running post-steps', () => {
    expect(decide([...throughFinalize, ...reconcileCycle(1, 'sha-main-2')])).toEqual(
      wait('awaiting-pr'),
    )
  })

  describe('clean-restack verification policy (#1359)', () => {
    const typesOnly = {
      steps: [
        { step: 'types', enabled: true, source: 'verify.types.afterCleanRestack' },
        { step: 'unit', enabled: false, source: 'verify.afterCleanRestack' },
        { step: 'e2e', enabled: false, source: 'verify.e2e.afterCleanRestack' },
      ],
    }
    const cleanRestack = (
      cycle: number,
      cleanRestackPolicy?: typeof typesOnly,
      id = 'restack-landing',
    ): EventWrite[] => [
      ev('target.moved', { branch: 'main', sha: leafTransaction.targetBase }),
      ev('restack.completed', {
        ...leafTransaction,
        id,
        trigger: 'awaiting-landing',
        cycle,
        headSha: 'f'.repeat(40),
        ...(cleanRestackPolicy === undefined ? {} : { cleanRestackPolicy }),
      }),
    ]
    const approveSeq = 12
    const restacked = [...throughFinalize, ...cleanRestack(approveSeq, typesOnly)]
    const skipReason = (source: string) => `skipped by clean-restack policy: ${source} = false`

    test('without a frozen policy a clean restack retains verification', () => {
      const writes = [...throughFinalize, ...cleanRestack(approveSeq)]
      expect(decide(writes)).toEqual(wait('awaiting-pr'))
      expect(reduceBuild(toLog(writes)).verify.cycleSince).toBe(approveSeq)
    })

    test('opted-in steps re-run on the restacked head; the rest record policy skips', () => {
      expect(reduceBuild(toLog(restacked)).verify.cycleSince).toBe(restacked.length)
      expect(decide(restacked)).toMatchObject({ kind: 'run-check', step: 'types', attempt: 2 })
      const passed = [...restacked, ...verifyRun('types', 2, true)]
      expect(decide(passed)).toEqual({
        kind: 'skip-verify',
        step: 'unit',
        attempt: 2,
        skipCause: 'clean-restack-policy',
        reason: skipReason('verify.afterCleanRestack'),
      })
      const unitSkipped = [
        ...passed,
        ev('verify.started', { step: 'unit', attempt: 2 }),
        ev('verify.completed', {
          step: 'unit',
          attempt: 2,
          outcome: 'skipped',
          skipCause: 'clean-restack-policy',
          reason: skipReason('verify.afterCleanRestack'),
        }),
      ]
      expect(decide(unitSkipped)).toMatchObject({
        kind: 'skip-verify',
        step: 'e2e',
        reason: skipReason('verify.e2e.afterCleanRestack'),
      })
      const log = toLog([
        ...unitSkipped,
        ev('verify.started', { step: 'e2e', attempt: 2 }),
        ev('verify.completed', {
          step: 'e2e',
          attempt: 2,
          outcome: 'skipped',
          skipCause: 'clean-restack-policy',
          reason: skipReason('verify.e2e.afterCleanRestack'),
        }),
      ])
      checkIncremental(buildReducer, log)
      expect(decideNext(log, config)).toEqual(wait('awaiting-pr'))
    })

    test('a failure routes through the repair loop and a later approval restores ordinary verify', () => {
      const report = { kind: 'verify-report:types', rev: 1 }
      const failed = [...restacked, ...verifyRun('types', 2, false, report)]
      expect(decide(failed)).toEqual(
        runPhase('implement', 2, { verify: { step: 'types', report } }),
      )
      const repaired = [...failed, ...implementRound(2, 'repaired'), ...codeReview(2, 'approve')]
      expect(decide(repaired)).toMatchObject({ kind: 'run-check', step: 'types', attempt: 3 })
      expect(decide([...repaired, ...verifyRun('types', 3, true)])).toMatchObject({
        kind: 'run-check',
        step: 'unit',
        attempt: 3,
      })
    })

    test('a clean-restack cycle after an epilogue reconcile applies only the clean policy', () => {
      const reconciled = [...throughFinalize, ...reconcileCycle(1, 'sha-main-2')]
      const reconcileSeq = throughFinalize.length + 3
      const writes = [...reconciled, ...cleanRestack(reconcileSeq, typesOnly)]
      expect(decide(writes)).toMatchObject({ kind: 'run-check', step: 'types', attempt: 3 })
      expect(decide([...writes, ...verifyRun('types', 3, true)])).toMatchObject({
        kind: 'skip-verify',
        step: 'unit',
        skipCause: 'clean-restack-policy',
      })
    })

    test('policy exclusion precedes always; an enabled step still honors paths', () => {
      const gated = parseConfig(
        CONFIG_TOML.replace(
          'command = "typecheck"\n',
          'command = "typecheck"\npaths = ["src/**"]\n',
        ).replace('command = "test"\n', 'command = "test"\nalways = true\n'),
      )
      const log = toLog(restacked)
      expect(decideNext(log, gated)).toMatchObject({
        kind: 'evaluate-verify',
        step: 'types',
        paths: ['src/**'],
      })
      expect(
        decideNext(toLog([...restacked, ...verifyRun('types', 2, true)]), gated),
      ).toMatchObject({ kind: 'skip-verify', step: 'unit', skipCause: 'clean-restack-policy' })
    })
  })

  test('post-reconcile verification failures remain bounded by maxVerifyAttempts', () => {
    const report = (attempt: number) => ({
      kind: 'verify-report:types',
      rev: attempt,
    })
    expect(
      decide([
        ...throughFinalize,
        ev('pr.conflicted', { baseSha: 'sha-main-2' }),
        ev('reconcile.started', { attempt: 1, baseSha: 'sha-main-2' }),
        ev('reconcile.completed', {
          mergeCommit: 'sha-mc-1',
          artifact: { kind: 'reconcile-notes', rev: 0 },
        }),
        ...verifyRun('types', 2, false, report(2)),
        ...implementRound(2, 'sha-r2'),
        ...codeReview(2, 'approve'),
        ...verifyRun('types', 3, false, report(3)),
        ...implementRound(3, 'sha-r3'),
        ...codeReview(3, 'approve'),
        ...verifyRun('types', 4, false, report(4)),
      ]),
    ).toEqual({
      kind: 'raise-escalation',
      source: 'policy',
      policyCause: 'verify-failure-limit',
      phase: 'verify:types',
      question:
        'maxVerifyAttempts (3) exhausted: 3 failed verify cycles count against the build-wide budget: ' +
        'attempt 2 (verify:types), attempt 3 (verify:types), attempt 4 (verify:types). ' +
        'verify:types failed in every counted cycle.',
    })
  })

  test('a repeat conflict requests one authoritative progress check before routing', () => {
    const history = [
      ...throughFinalize,
      ...reconcileCycle(1, 'sha-main-2'),
      ev('pr.conflicted', { baseSha: 'stale-detection-sha' }),
    ]
    expect(decide(history)).toEqual({
      kind: 'check-reconcile-progress',
      conflictSeq: history.length,
      completedAttempt: 1,
      nextAttempt: 2,
    })
  })

  test('an advanced base permits another reconcile even after the no-progress budget is exhausted', () => {
    const stable = 'sha-main-stable'
    const history = [
      ...throughFinalize,
      ...reconcileCycle(1, stable),
      ...reconcileCycle(2, stable),
      ...reconcileCycle(3, stable),
      ...reconcileCycle(4, stable),
      ev('pr.conflicted', { baseSha: 'stale-detection-sha' }),
    ]
    // Attempts 1–3 have already made no progress. The authoritative check for
    // attempt 4 proves a moving-base race, so the exhausted budget is bypassed.
    expect(decide(withProgressCheck(history, 4, 'sha-main-advanced'))).toEqual({
      kind: 'run-phase',
      phase: 'reconcile',
      round: 5,
      reconcile: { attempt: 5 },
    })
  })

  test('only unchanged-base outcomes exhaust maxReconcileAttempts, once per conflict', () => {
    const stable = 'sha-main-stable'
    const history = [
      ...throughFinalize,
      ...reconcileCycle(1, stable),
      ...reconcileCycle(2, stable),
      ...reconcileCycle(3, stable),
      ev('pr.conflicted', { baseSha: 'stale-detection-sha' }),
    ]
    const checked = withProgressCheck(history, 3, stable)
    const question =
      'maxReconcileAttempts (3) exhausted: reconciliation made no progress against an unchanged base'
    const expected: Decision = {
      kind: 'raise-escalation',
      source: 'policy',
      policyCause: 'reconcile-no-progress',
      phase: 'reconcile',
      question,
    }
    expect(decide(checked)).toEqual(expected)
    expect(
      decide([
        ...checked,
        ev(
          'escalation.raised',
          {
            id: 'e_9',
            phase: 'reconcile',
            source: 'policy',
            policyCause: 'reconcile-no-progress',
            question,
          },
          KERNEL,
        ),
      ]),
    ).toEqual(wait('blocked'))
  })

  test('a round-scoped runner policy escalation does not acknowledge no-progress exhaustion', () => {
    const stable = 'sha-main-stable'
    const history = [
      ...throughFinalize,
      ...reconcileCycle(1, stable),
      ...reconcileCycle(2, stable),
      ...reconcileCycle(3, stable),
      ev('pr.conflicted', { baseSha: 'stale-detection-sha' }),
    ]
    const conflictSeq = history.length
    const runnerQuestion =
      'reconcile round 4 failed 2 times (maxPhaseAttempts 2); last error: origin unavailable'
    const checkedAfterAnswer = [
      ...history,
      ev(
        'escalation.raised',
        {
          id: 'e_runner',
          phase: 'reconcile',
          round: 4,
          source: 'policy',
          policyCause: 'phase-attempt-limit',
          question: runnerQuestion,
        },
        KERNEL,
      ),
      ev('escalation.answered', {
        id: 'e_runner',
        answer: 'Origin is available again.',
        resolution: 'guidance',
      }),
      ev('reconcile.progress-checked', {
        conflictSeq,
        attempt: 3,
        baseSha: stable,
      }),
    ]

    expect(decide(checkedAfterAnswer)).toEqual({
      kind: 'raise-escalation',
      source: 'policy',
      policyCause: 'reconcile-no-progress',
      phase: 'reconcile',
      question:
        'maxReconcileAttempts (3) exhausted: reconciliation made no progress against an unchanged base',
    })
  })

  test('only the matching cause deduplicates among two roundless reconcile policy conditions', () => {
    const stable = 'sha-main-stable'
    const history = [
      ...throughFinalize,
      ...reconcileCycle(1, stable),
      ...reconcileCycle(2, stable),
      ...reconcileCycle(3, stable),
      ev('pr.conflicted', { baseSha: 'stale-detection-sha' }),
    ]
    const conflictSeq = history.length
    const distinctAnswered = [
      ...history,
      ev(
        'escalation.raised',
        {
          id: 'e_distinct',
          phase: 'reconcile',
          source: 'policy',
          policyCause: 'non-retryable-phase-failure',
          question: 'A distinct roundless reconcile policy condition',
        },
        KERNEL,
      ),
      ev('escalation.answered', {
        id: 'e_distinct',
        answer: 'Retry that condition.',
        resolution: 'retry',
      }),
      ev('reconcile.progress-checked', {
        conflictSeq,
        attempt: 3,
        baseSha: stable,
      }),
    ]

    const required: Decision = {
      kind: 'raise-escalation',
      source: 'policy',
      policyCause: 'reconcile-no-progress',
      phase: 'reconcile',
      question:
        'maxReconcileAttempts (3) exhausted: reconciliation made no progress against an unchanged base',
    }
    expect(decide(distinctAnswered)).toEqual(required)

    expect(
      decide([
        ...distinctAnswered,
        ev(
          'escalation.raised',
          {
            id: 'e_no_progress',
            phase: 'reconcile',
            source: 'policy',
            policyCause: 'reconcile-no-progress',
            question: required.kind === 'raise-escalation' ? required.question : '',
          },
          KERNEL,
        ),
        ev('escalation.answered', {
          id: 'e_no_progress',
          answer: 'Try one more reconcile.',
          resolution: 'retry',
        }),
      ]),
    ).toEqual({
      kind: 'run-phase',
      phase: 'reconcile',
      round: 4,
      reconcile: { attempt: 4 },
    })
  })

  test('a historical cause-less roundless reconcile policy raise retains no-progress meaning', () => {
    const stable = 'sha-main-stable'
    const history = [
      ...throughFinalize,
      ...reconcileCycle(1, stable),
      ...reconcileCycle(2, stable),
      ...reconcileCycle(3, stable),
      ev('pr.conflicted', { baseSha: 'stale-detection-sha' }),
    ]
    const checked = withProgressCheck(history, 3, stable)
    // Deliberately bypass validateEventWrite: this is the persisted pre-field
    // shape, not a legal current append.
    const legacyRaise = {
      actor: KERNEL,
      type: 'escalation.raised',
      payload: {
        id: 'e_legacy',
        phase: 'reconcile',
        source: 'policy',
        question: 'legacy no-progress exhaustion',
      },
    } satisfies EventWrite<'escalation.raised'>

    expect(
      decide([
        ...checked,
        legacyRaise,
        ev('escalation.answered', {
          id: 'e_legacy',
          answer: 'Try one more reconcile.',
          resolution: 'retry',
        }),
      ]),
    ).toEqual({
      kind: 'run-phase',
      phase: 'reconcile',
      round: 4,
      reconcile: { attempt: 4 },
    })
  })

  test('mixed history counts historical next-start observations but not races', () => {
    const stable = 'sha-main-stable'
    const history = [
      ...throughFinalize,
      ...reconcileCycle(1, stable),
      ...reconcileCycle(2, stable), // attempt 1 made no progress
      ...reconcileCycle(3, 'sha-main-advanced'), // attempt 2 lost a race
      ev('pr.conflicted', { baseSha: 'stale-detection-sha' }),
    ]
    // The explicit unchanged check is only the second budget-consuming
    // outcome, so attempt 4 remains due.
    expect(decide(withProgressCheck(history, 3, 'sha-main-advanced'))).toEqual({
      kind: 'run-phase',
      phase: 'reconcile',
      round: 4,
      reconcile: { attempt: 4 },
    })
  })

  test('an answered no-progress escalation permits one retry and the next unchanged conflict re-arms it', () => {
    const stable = 'sha-main-stable'
    const firstConflict = [
      ...throughFinalize,
      ...reconcileCycle(1, stable),
      ...reconcileCycle(2, stable),
      ...reconcileCycle(3, stable),
      ev('pr.conflicted', { baseSha: 'stale-detection-sha' }),
    ]
    const checked = withProgressCheck(firstConflict, 3, stable)
    const question =
      'maxReconcileAttempts (3) exhausted: reconciliation made no progress against an unchanged base'
    const answered = [
      ...checked,
      ev(
        'escalation.raised',
        {
          id: 'e_9',
          phase: 'reconcile',
          source: 'policy',
          policyCause: 'reconcile-no-progress',
          question,
        },
        KERNEL,
      ),
      ev('escalation.answered', {
        id: 'e_9',
        answer: 'Keep trying, base settled.',
        resolution: 'guidance',
      }),
    ]
    expect(decide(answered)).toEqual({
      kind: 'run-phase',
      phase: 'reconcile',
      round: 4,
      reconcile: { attempt: 4 },
    })

    const nextConflict = [
      ...answered,
      ev('reconcile.started', { attempt: 4, baseSha: stable }),
      ev('reconcile.completed', {
        mergeCommit: 'sha-mc-4',
        artifact: { kind: 'reconcile-notes', rev: 3 },
      }),
      ...verifyAllPass(5),
      ev('pr.conflicted', { baseSha: 'stale-detection-sha' }),
    ]
    expect(decide(withProgressCheck(nextConflict, 4, stable))).toEqual({
      kind: 'raise-escalation',
      source: 'policy',
      policyCause: 'reconcile-no-progress',
      phase: 'reconcile',
      question,
    })
  })
})

// ── Spec revision: the restart boundary (§6.3) ───────────────────────────────

describe('decideNext: spec revision restart (§6.3)', () => {
  // Everything approved and verified against spec rev 0, then a mid-flight
  // escalation forces rev 1. Includes a pre-restart verify FAILURE so the
  // attempt reset is observable.
  const preRestart: EventWrite[] = [
    ...prelude(), // 1-4
    ...planApproved(), // 5-8
    ...implementRound(1, 'sha-r1'), // 9-10
    ...codeReview(1, 'approve'), // 11-12
    ...verifyRun('types', 1, false, { kind: 'verify-report:types', rev: 0 }), // 13-14
    ev('escalation.raised', {
      id: 'e_1',
      phase: 'implement',
      round: 2,
      source: 'agent',
      question: 'The spec assumes an endpoint that does not exist.',
    }), // 15
  ]
  const revised: EventWrite[] = [
    ...preRestart,
    ev('escalation.answered', {
      id: 'e_1',
      answer: 'Right — spec updated to use the sessions endpoint.',
      resolution: 'revise-spec',
    }), // 16
    ev('spec.revised', { artifact: { kind: 'spec', rev: 1 }, escalation: 15 }), // 17
  ]

  for (const origin of ['verify-entry', 'post-pr'] as const) {
    test(`revision resumes the unfinished ${origin} reconcile before replanning`, () => {
      const writes: EventWrite[] = [
        ...prelude(),
        ...planApproved(),
        ...implementRound(1, 'original-change'),
        ...codeReview(1, 'approve'),
        ...(origin === 'post-pr' ? [ev('pr.conflicted', { baseSha: 'new-base' })] : []),
        ev('reconcile.started', { attempt: 2, baseSha: 'new-base' }),
        ev('escalation.raised', {
          id: 'replay',
          phase: 'reconcile',
          source: 'agent',
          question: 'Revise contract?',
        }),
      ]
      const escalation = writes.length
      expect(decide(writes)).toEqual(wait('blocked'))
      writes.push(
        ev('escalation.answered', {
          id: 'replay',
          answer: 'Revised.',
          resolution: 'revise-spec',
        }),
      )
      expect(decide(writes)).toEqual(wait('awaiting-spec'))
      writes.push(ev('spec.revised', { artifact: { kind: 'spec', rev: 1 }, escalation }))
      const expected: Decision = {
        kind: 'run-phase',
        phase: 'reconcile',
        round: 2,
        reconcile: { attempt: 2 },
      }
      expect(decide(writes)).toEqual(expected)
      expect(decide(writes)).toEqual(expected)
      const log = toLog(writes)
      checkIncremental(buildReducer, log)
      const state = reduceBuild(log)
      const restoredState = buildReducer.finish(
        JSON.parse(JSON.stringify(buildReducer.advance(buildReducer.initial(), log))),
      )
      const restoredIndex = logIndexReducer.finish(
        JSON.parse(JSON.stringify(logIndexReducer.advance(logIndexReducer.initial(), log))),
      )
      expect(decideNextFromFacts(restoredState, restoredIndex, config)).toEqual(expected)
      expect(state.currentPhase).toMatchObject({
        phase: 'reconcile',
        attempt: 2,
      })
      expect(state.specRev).toBe(1)
      writes.push(
        ev('escalation.raised', {
          id: 'again',
          phase: 'reconcile',
          source: 'agent',
          question: 'Revise again?',
        }),
      )
      const secondEscalation = writes.length
      writes.push(
        ev('escalation.answered', {
          id: 'again',
          answer: 'Revised again.',
          resolution: 'revise-spec',
        }),
      )
      expect(decide(writes)).toEqual(wait('awaiting-spec'))
      writes.push(
        ev('spec.revised', {
          artifact: { kind: 'spec', rev: 2 },
          escalation: secondEscalation,
        }),
      )
      expect(decide(writes)).toEqual(expected)
      writes.push(
        ev('reconcile.completed', {
          mergeCommit: 'resolved',
          artifact: { kind: 'reconcile-notes', rev: 0 },
        }),
      )
      expect(reduceBuild(toLog(writes)).currentPhase).toBeUndefined()
      expect(decide(writes)).toEqual(runPhase('plan', 2))
    })
  }

  test('revise-spec parks the build until spec.revised lands', () => {
    expect(decide(preRestart)).toEqual(wait('blocked'))
    expect(decide(revised.slice(0, revised.length - 1))).toEqual(wait('awaiting-spec'))
  })

  test('after spec.revised the build restarts from plan — stale approvals ignored', () => {
    // Plan was approved and code-review approved for rev 0; none of it carries.
    // Round numbers continue monotonically: next plan round is 2, not 1.
    expect(decide(revised)).toEqual(runPhase('plan', 2))
  })

  test('post-restart rounds continue monotonically in the code loop too', () => {
    expect(decide([...revised, ...planRound(2, 'approve')])).toEqual(runPhase('implement', 2))
  })

  test('pre-restart verify results are ignored for routing, but attempt numbers continue', () => {
    // The pre-restart failure neither counts toward exhaustion nor routes
    // (§6.3) — but its attempt NUMBER is taken: the post-restart cycle runs
    // at attempt 2, monotonic like loop rounds, so "attempt 1" still names
    // exactly one run. The independent sequence boundary prevents stale
    // pre-restart results from becoming current.
    expect(
      decide([
        ...revised,
        ...planRound(2, 'approve'),
        ...implementRound(2, 'sha-r2'),
        ...codeReview(2, 'approve'),
      ]),
    ).toEqual({
      kind: 'run-check',
      step: 'types',
      command: 'bun tsc --noEmit',
      attempt: 2,
    })
  })

  test('attempts stay collision-free across a restart with MULTIPLE pre-restart cycles', () => {
    // Regression: attempt used to be 1 + post-restart failure count, so this
    // rebuilt cycle re-ran at attempt 1 — colliding with the pre-restart
    // attempt-1 events (and any phase.failed keyed round=1, D5) — while legacy
    // attempt-keyed consumers could return the stale attempt-2 FAILURE on a
    // green build.
    const twoFailCycles: EventWrite[] = [
      ...prelude(), // 1-4
      ...planApproved(), // 5-8
      ...implementRound(1, 'sha-r1'), // 9-10
      ...codeReview(1, 'approve'), // 11-12
      ...verifyRun('types', 1, false, { kind: 'verify-report:types', rev: 0 }), // 13-14
      ...implementRound(2, 'sha-r2', {
        verify: {
          step: 'types',
          report: { kind: 'verify-report:types', rev: 0 },
        },
      }), // 15-16
      ...codeReview(2, 'approve'), // 17-18
      ...verifyRun('types', 2, false, { kind: 'verify-report:types', rev: 1 }), // 19-20
      ev('escalation.raised', {
        id: 'e_2',
        phase: 'implement',
        round: 3,
        source: 'agent',
        question: 'The spec is unimplementable as written.',
      }), // 21
      ev('escalation.answered', {
        id: 'e_2',
        answer: 'Spec updated.',
        resolution: 'revise-spec',
      }), // 22
      ev('spec.revised', {
        artifact: { kind: 'spec', rev: 1 },
        escalation: 21,
      }), // 23
      // Rounds continue monotonically across the restart (§6.3): plan was at
      // round 1, implement at round 2.
      ...planRound(2, 'approve'),
      ...implementRound(3, 'sha-r3'),
      ...codeReview(3, 'approve'),
    ]
    expect(decide(twoFailCycles)).toEqual({
      kind: 'run-check',
      step: 'types',
      command: 'bun tsc --noEmit',
      attempt: 3, // max attempt ever (2) + 1 — never a reused number
    })
    // The crashed-step rule still holds at the continued number: a started-
    // but-not-completed step re-runs at the SAME attempt (§15.6-C).
    expect(decide([...twoFailCycles, ev('verify.started', { step: 'types', attempt: 3 })])).toEqual(
      {
        kind: 'run-check',
        step: 'types',
        command: 'bun tsc --noEmit',
        attempt: 3,
      },
    )
  })

  test('spec revision clears a widened ceiling and counts the default budget from zero', () => {
    const oldRounds: EventWrite[] = [
      ...prelude(),
      ...planRound(1, 'revise', [finding('f_old_1')]),
      ...planRound(2, 'revise', [finding('f_old_2')]),
      ...planRound(3, 'revise', [finding('f_old_3')]),
      ...planRound(4, 'revise', [finding('f_old_4')]),
      ...planRound(5, 'revise', [finding('f_old_5')]),
      ...planRound(6, 'revise', [finding('f_old_6')]),
      ev(
        'escalation.raised',
        {
          id: 'e_old_limit',
          phase: 'plan-review',
          round: 6,
          source: 'policy',
          policyCause: 'review-round-limit',
          question: 'old limit',
        },
        KERNEL,
      ),
      ev('escalation.answered', {
        id: 'e_old_limit',
        answer: 'widen',
        resolution: 'retry',
        reviewRoundCeiling: 12,
      }),
      ev('escalation.raised', {
        id: 'e_respec',
        phase: 'plan',
        round: 7,
        source: 'agent',
        question: 'revise the spec',
      }),
      ev('escalation.answered', {
        id: 'e_respec',
        answer: 'revised',
        resolution: 'revise-spec',
      }),
      ev('spec.revised', {
        artifact: { kind: 'spec', rev: 1 },
        escalation: 18,
      }),
    ]
    const throughFive = [
      ...oldRounds,
      ...planRound(7, 'revise', [finding('f_new_1')]),
      ...planRound(8, 'revise', [finding('f_new_2')]),
      ...planRound(9, 'revise', [finding('f_new_3')]),
      ...planRound(10, 'revise', [finding('f_new_4')]),
      ...planRound(11, 'revise', [finding('f_new_5')]),
    ]
    expect(decide(throughFive)).toEqual(runPhase('plan', 12, { findings: ['f_new_5'] }))
    expect(decide([...throughFive, ...planRound(12, 'revise', [finding('f_new_6')])])).toEqual({
      kind: 'raise-escalation',
      source: 'policy',
      policyCause: 'review-round-limit',
      phase: 'plan-review',
      round: 12,
      question: 'maxReviewRounds (6) exhausted without approval',
    })
  })

  test('a crashed plan round after the restart re-runs at the continued number', () => {
    expect(decide([...revised, ev('plan.started', { round: 2 })])).toEqual(runPhase('plan', 2))
  })
})

describe('decideNextFromFacts', () => {
  test('is exactly decideNext over the reduced facts, including through a serialized accumulator', () => {
    for (const seed of [1, 2, 3, 4, 5, 6, 7, 8]) {
      const log = randomBuildLog(seed, 60)
      for (const cut of [0, 1, 7, 20, 41, log.length]) {
        const prefix = log.slice(0, cut)
        const facts = decideNextFromFacts(
          reduceBuild(prefix),
          logIndexReducer.reduce(prefix),
          config,
        )
        expect(facts).toEqual(decideNext(prefix, config))
        // A snapshot-restored index (JSON round trip, advanced by the rest) agrees.
        const head = JSON.parse(
          JSON.stringify(
            logIndexReducer.advance(logIndexReducer.initial(), prefix.slice(0, cut >> 1)),
          ),
        )
        const restored = logIndexReducer.finish(
          logIndexReducer.advance(head, prefix.slice(cut >> 1)),
        )
        expect(decideNextFromFacts(reduceBuild(prefix), restored, config)).toEqual(facts)
      }
    }
  })
})

describe('failure cycle accounting', () => {
  const report0 = { kind: 'verify-report:types', rev: 0 }
  test('AUT-841: three passed target cycles followed by failure 4 spend one failure', () => {
    const writes = [
      ...prelude(),
      ...planApproved(),
      ...implementRound(1, 'sha-r1'),
      ...codeReview(1, 'approve'),
    ]
    for (let attempt = 1; attempt <= 3; attempt++) {
      writes.push(
        ...verifyRun('types', attempt, true),
        ...verifyRun('unit', attempt, true),
        ...verifyRun('e2e', attempt, true),
      )
      writes.push(
        ev('reconcile.completed', {
          mergeCommit: `target-${attempt}`,
          artifact: { kind: 'reconcile-notes', rev: attempt - 1 },
        }),
      )
    }
    writes.push(...verifyRun('types', 4, false, report0))
    const events = toLog(writes)
    const decision = decideNext(events, config)
    expect(decision).toMatchObject({
      kind: 'run-phase',
      phase: 'implement',
      feedback: { verify: { step: 'types', report: report0 } },
    })
    checkIncremental(logIndexReducer, events)
  })
  const mixedStepConfig = (maxVerifyAttempts: number) =>
    parseConfig(`
[tickets]
source = "file"
readyState = "ready"

[policy]
maxVerifyAttempts = ${maxVerifyAttempts}

[commands]
postgres = "bun run test:postgres"
website = "bun run test:website"
unit = "bun test"

[verify]
steps = ["postgres", "website", "unit"]

[verify.postgres]
kind = "check"
command = "postgres"

[verify.website]
kind = "check"
command = "website"

[verify.unit]
kind = "check"
command = "unit"
`)
  const postgresReport = { kind: 'verify-report:postgres', rev: 0 }
  const websiteReport = { kind: 'verify-report:website', rev: 0 }
  const unitReport = { kind: 'verify-report:unit', rev: 0 }
  // AUT-841: three real failures on three different steps, the last one after
  // a passing cycle and target movement.
  const mixedStepHistory = (): EventWrite[][] => [
    [
      ...prelude(),
      ...planApproved(),
      ...implementRound(1, 'sha-r1'),
      ...codeReview(1, 'approve'),
      ...verifyRun('postgres', 1, false, postgresReport),
    ],
    [
      ...implementRound(2, 'sha-r2', {
        verify: { step: 'postgres', report: postgresReport },
      }),
      ...codeReview(2, 'approve'),
      ...verifyRun('postgres', 2, true),
      ...verifyRun('website', 2, false, websiteReport),
    ],
    [
      ...implementRound(3, 'sha-r3', {
        verify: { step: 'website', report: websiteReport },
      }),
      ...codeReview(3, 'approve'),
      ...verifyRun('postgres', 3, true),
      ...verifyRun('website', 3, true),
      ...verifyRun('unit', 3, true),
      ev('reconcile.completed', {
        mergeCommit: 'target-3',
        artifact: { kind: 'reconcile-notes', rev: 0 },
      }),
      ...verifyRun('postgres', 4, true),
      ...verifyRun('website', 4, true),
      ...verifyRun('unit', 4, false, unitReport),
    ],
  ]

  test('AUT-841: failures on postgres, website and unit exhaust the build-wide budget and say so', () => {
    const limited = mixedStepConfig(3)
    const [first, second, third] = mixedStepHistory()
    expect(decideNext(toLog(first!), limited)).toMatchObject({
      kind: 'run-phase',
      phase: 'implement',
      feedback: { verify: { step: 'postgres', report: postgresReport } },
    })
    expect(decideNext(toLog([...first!, ...second!]), limited)).toMatchObject({
      kind: 'run-phase',
      phase: 'implement',
      feedback: { verify: { step: 'website', report: websiteReport } },
    })
    const events = toLog([...first!, ...second!, ...third!])
    expect(decideNext(events, limited)).toEqual({
      kind: 'raise-escalation',
      source: 'policy',
      policyCause: 'verify-failure-limit',
      phase: 'verify:unit',
      question:
        'maxVerifyAttempts (3) exhausted: 3 failed verify cycles count against the build-wide budget: ' +
        'attempt 1 (verify:postgres), attempt 2 (verify:website), attempt 4 (verify:unit). ' +
        'No single step failed in every counted cycle; the latest failed cycle, attempt 4, failed verify:unit.',
    })
    checkIncremental(logIndexReducer, events)
  })
  test('the same mixed-step history under a larger configured limit routes back to implement', () => {
    const events = toLog(mixedStepHistory().flat())
    expect(decideNext(events, mixedStepConfig(4))).toMatchObject({
      kind: 'run-phase',
      phase: 'implement',
      feedback: { verify: { step: 'unit', report: unitReport } },
    })
  })
  test('duplicate failure records for one logical cycle cannot exhaust the budget', () => {
    const writes = [
      ...prelude(),
      ...planApproved(),
      ...implementRound(1, 'sha-r1'),
      ...codeReview(1, 'approve'),
      ...verifyRun('types', 1, false, report0),
      ...verifyRun('types', 1, false, report0),
      ...verifyRun('types', 1, false, report0),
    ]
    expect(decide(writes)).toMatchObject({
      kind: 'run-phase',
      phase: 'implement',
    })
  })
})

test('read deferral projection is exact-session, terminal-first and incremental across answer', () => {
  const start = ev('session.started', {
    session: 's_read',
    phase: 'plan',
    round: 1,
    role: 'plan',
    runner: 'scripted',
  })
  const marker = ev('session.build-read-failed', {
    session: 's_read',
    phase: 'plan',
    round: 1,
    operation: 'context',
    reason: 'own-build-read',
    diagnostic: 'cannot decode',
  })
  const ended = ev('session.ended', {
    session: 's_read',
    outcome: 'reclaimed',
    reclaimedBy: { instance: 'old', resumedFromSeq: 0 },
  })
  const log = toLog([...prelude(), start, marker, ended])
  expect(decideNext(log, config)).toMatchObject({
    kind: 'raise-read-deferral',
    session: 's_read',
    settled: false,
  })
  checkIncremental(logIndexReducer, log)
  const settled = ev('phase.deferred', {
    session: 's_read',
    phase: 'plan',
    round: 1,
    reason: 'own-build-read',
    diagnostic: 'cannot decode',
  })
  const raise = ev('phase.deferral-escalated', {
    id: 'esc_read',
    session: 's_read',
    phase: 'plan',
    round: 1,
    evidenceSeq: log.length - 1,
    question: 'Repair access then retry',
    refs: [`own-build-read:${log.length - 1}`],
  })
  const raised = toLog([...prelude(), start, marker, ended, settled, raise])
  expect(decideNext(raised, config)).toEqual({
    kind: 'wait',
    reason: 'blocked',
  })
  checkIncremental(logIndexReducer, raised)
  checkIncremental(buildReducer, raised)
  const answered = toLog([
    ...prelude(),
    start,
    marker,
    ended,
    settled,
    raise,
    ev('escalation.answered', {
      id: 'esc_read',
      answer: 'repaired',
      resolution: 'retry',
    }),
  ])
  expect(decideNext(answered, config)).toMatchObject({
    kind: 'run-phase',
    phase: 'plan',
    round: 1,
  })
  checkIncremental(logIndexReducer, answered)
  const recovered = toLog([
    ...prelude(),
    start,
    marker,
    ev(
      'plan.completed',
      { round: 1, artifact: { kind: 'plan', rev: 0 } },
      { kind: 'agent', role: 'plan', session: 's_read' },
    ),
    ended,
  ])
  expect(decideNext(recovered, config)).toMatchObject({
    kind: 'run-phase',
    phase: 'plan-review',
  })
  expect(decideNext(toLog([...prelude(), marker, ended]), config)).toMatchObject({
    kind: 'run-phase',
    phase: 'plan',
  })
})

describe('read deferral recovery', () => {
  const handle = {
    version: 1 as const,
    runner: 'pi',
    nativeId: 'native',
    host: 'host',
    workspacePath: '/repo',
  }
  const started = (session: string, phase: 'plan' | 'finalize', predecessor?: string) =>
    ev('session.started', {
      session,
      phase,
      round: 1,
      role: phase === 'finalize' ? 'release-notes' : 'plan',
      runner: 'pi',
      ...(predecessor
        ? {
            continuation: {
              predecessor,
              root: predecessor,
              handle,
              cause: 'shutdown' as const,
              activeMs: 100,
              budgetMs: 1000,
            },
          }
        : {}),
    })
  const failed = (session: string, phase: 'plan' | 'finalize', diagnostic = 'cannot decode') =>
    ev('session.build-read-failed', {
      session,
      phase,
      round: 1,
      operation: 'context',
      reason: 'own-build-read',
      diagnostic,
    })
  const recovered = (
    session: string,
    phase: 'plan' | 'finalize',
    evidenceSeq: number,
    failureSeq: number,
  ) =>
    ev('session.build-read-recovered', {
      session,
      phase,
      round: 1,
      operation: 'context',
      reason: 'own-build-read',
      evidenceSeq,
      failureSeq,
    })
  const ended = (session: string) =>
    ev('session.ended', {
      session,
      outcome: 'reclaimed',
      reclaimedBy: { instance: 'old', resumedFromSeq: 0 },
    })
  const stepCompleted = (session: string) =>
    ev(
      'finalize.step-completed',
      { step: 'release-notes', ok: true },
      { kind: 'agent', role: 'release-notes', session },
    )
  /** 1-based seq the next write will receive. */
  const seqOf = (writes: EventWrite[]) => writes.length + 1
  const pendingOf = (log: AbEvent[]) => {
    checkIncremental(logIndexReducer, log)
    return logIndexReducer.reduce(log).readDeferrals
  }

  test('a native continuation inherits the pending item and its terminal clears it', () => {
    const writes = [...prelude(), started('s_p', 'plan')]
    const evidence = seqOf(writes)
    writes.push(failed('s_p', 'plan'), started('s_c', 'plan', 's_p'))
    expect(pendingOf(toLog(writes))).toMatchObject([
      {
        session: 's_c',
        evidenceSeq: evidence,
        lastFailureSeq: evidence,
        recovered: false,
      },
    ])
    writes.push(
      ev(
        'plan.completed',
        { round: 1, artifact: { kind: 'plan', rev: 0 } },
        { kind: 'agent', role: 'plan', session: 's_c' },
      ),
      ended('s_c'),
      ended('s_p'),
    )
    const log = toLog(writes)
    expect(pendingOf(log)).toEqual([])
    expect(decideNext(log, config)).toMatchObject({
      kind: 'run-phase',
      phase: 'plan-review',
    })
  })

  test('a continuation that ends without a terminal parks the chain once', () => {
    const writes = [...prelude(), started('s_p', 'plan')]
    const evidence = seqOf(writes)
    writes.push(failed('s_p', 'plan'), started('s_c', 'plan', 's_p'))
    const second = seqOf(writes)
    writes.push(failed('s_c', 'plan', 'still failing'), ended('s_c'), ended('s_p'))
    const log = toLog(writes)
    expect(pendingOf(log)).toEqual([
      {
        session: 's_c',
        phase: 'plan',
        round: 1,
        evidenceSeq: evidence,
        lastFailureSeq: second,
        recovered: false,
        diagnostic: 'still failing',
        ended: true,
        settled: false,
      },
    ])
    expect(decideNext(log, config)).toMatchObject({
      kind: 'raise-read-deferral',
      session: 's_c',
      evidenceSeq: evidence,
    })
  })

  test('a recovered finalize post-step clears on its step outcome; an unrecovered one parks', () => {
    const writes = [...prelude(), started('s_f', 'finalize')]
    const evidence = seqOf(writes)
    writes.push(failed('s_f', 'finalize'))
    const unrecovered = toLog([...writes, ended('s_f')])
    expect(pendingOf(unrecovered)).toHaveLength(1)
    expect(decideNext(unrecovered, config)).toMatchObject({
      kind: 'raise-read-deferral',
      session: 's_f',
    })
    // An agent step outcome without recovery evidence clears nothing.
    expect(pendingOf(toLog([...writes, ended('s_f'), stepCompleted('s_f')]))).toHaveLength(1)

    writes.push(recovered('s_f', 'finalize', evidence, evidence), ended('s_f'))
    expect(pendingOf(toLog(writes))).toMatchObject([{ recovered: true, ended: true }])
    writes.push(stepCompleted('s_f'))
    expect(pendingOf(toLog(writes))).toEqual([])
  })

  test('mismatched or post-end recovery evidence is ignored', () => {
    const writes = [...prelude(), started('s_f', 'finalize')]
    const evidence = seqOf(writes)
    writes.push(failed('s_f', 'finalize'))
    for (const stale of [
      recovered('s_f', 'finalize', evidence + 1, evidence),
      recovered('s_f', 'finalize', evidence, evidence + 1),
      recovered('s_other', 'finalize', evidence, evidence),
    ]) {
      const log = toLog([...writes, stale, ended('s_f'), stepCompleted('s_f')])
      expect(pendingOf(log)).toMatchObject([{ recovered: false }])
    }
    const late = toLog([
      ...writes,
      ended('s_f'),
      recovered('s_f', 'finalize', evidence, evidence),
      stepCompleted('s_f'),
    ])
    expect(pendingOf(late)).toMatchObject([{ recovered: false }])
    expect(decideNext(late, config)).toMatchObject({
      kind: 'raise-read-deferral',
    })
  })

  test('a later failure invalidates recovery until newer evidence arrives', () => {
    const writes = [...prelude(), started('s_f', 'finalize')]
    const first = seqOf(writes)
    writes.push(failed('s_f', 'finalize'), recovered('s_f', 'finalize', first, first))
    const second = seqOf(writes)
    writes.push(failed('s_f', 'finalize', 'again'))
    const stale = [...writes, recovered('s_f', 'finalize', first, first), ended('s_f')]
    expect(pendingOf(toLog(stale))).toMatchObject([
      {
        evidenceSeq: first,
        lastFailureSeq: second,
        recovered: false,
        diagnostic: 'again',
      },
    ])
    expect(pendingOf(toLog([...stale, stepCompleted('s_f')]))).toHaveLength(1)
    expect(decideNext(toLog(stale), config)).toMatchObject({
      kind: 'raise-read-deferral',
    })

    writes.push(recovered('s_f', 'finalize', first, second), ended('s_f'))
    expect(pendingOf(toLog(writes))).toMatchObject([{ recovered: true }])
    writes.push(stepCompleted('s_f'))
    expect(pendingOf(toLog(writes))).toEqual([])
  })

  test('recovery before a continuation does not survive a later failure in the continuation', () => {
    const writes = [...prelude(), started('s_p', 'finalize')]
    const first = seqOf(writes)
    writes.push(
      failed('s_p', 'finalize'),
      recovered('s_p', 'finalize', first, first),
      started('s_c', 'finalize', 's_p'),
    )
    expect(pendingOf(toLog(writes))).toMatchObject([{ session: 's_c', recovered: true }])
    const second = seqOf(writes)
    writes.push(failed('s_c', 'finalize'))
    const parked = toLog([...writes, ended('s_c')])
    expect(pendingOf(parked)).toMatchObject([
      {
        session: 's_c',
        evidenceSeq: first,
        lastFailureSeq: second,
        recovered: false,
      },
    ])
    expect(decideNext(parked, config)).toMatchObject({
      kind: 'raise-read-deferral',
      session: 's_c',
    })

    writes.push(recovered('s_c', 'finalize', first, second), ended('s_c'), stepCompleted('s_c'))
    expect(pendingOf(toLog(writes))).toEqual([])
  })
})

test('interleaved target passes never erase failures and the third distinct failed cycle escalates once', () => {
  const writes = [...prelude(), ...planApproved()]
  let round = 0
  for (let attempt = 1; attempt <= 5; attempt++) {
    if (attempt === 1 || attempt === 2 || attempt === 4) {
      round++
      writes.push(...implementRound(round, `head-${attempt}`), ...codeReview(round, 'approve'))
    }
    const baseSha = String(attempt).repeat(40)
    const headSha = (attempt + 5).toString(16).repeat(40)
    writes.push(ev('target.moved', { branch: 'main', sha: baseSha }))
    writes.push(
      ev('restack.completed', {
        ...leafTransaction,
        id: `restack-${attempt}`,
        targetBase: baseSha,
        headSha,
        cycle: writes.length,
      }),
    )
    const outcome = attempt % 2 ? 'fail' : 'pass'
    for (const step of outcome === 'fail' ? ['types'] : ['types', 'unit', 'e2e']) {
      writes.push(
        ev('verify.started', {
          step,
          attempt,
          baseSha,
          headSha,
          restackId: `restack-${attempt}`,
        }),
      )
      writes.push(
        ev('verify.completed', {
          step,
          attempt,
          baseSha,
          headSha,
          restackId: `restack-${attempt}`,
          outcome,
          ...(outcome === 'fail' ? { report: { kind: 'verify-report:types', rev: attempt } } : {}),
        }),
      )
    }
    if (attempt < 5)
      writes.push(
        ev('reconcile.completed', {
          mergeCommit: headSha,
          artifact: { kind: 'reconcile-notes', rev: attempt },
        }),
      )
  }
  expect(decide(writes)).toMatchObject({
    kind: 'raise-escalation',
    policyCause: 'verify-failure-limit',
  })
  writes.push(
    ev('escalation.raised', {
      id: 'esc_failures',
      source: 'policy',
      phase: 'verify:types',
      policyCause: 'verify-failure-limit',
      question: 'three failures',
    }),
  )
  expect(decide(writes)).toEqual({ kind: 'wait', reason: 'blocked' })
  writes.push(
    ev('escalation.answered', {
      id: 'esc_failures',
      answer: 'retry',
      resolution: 'retry',
    }),
  )
  expect(decide(writes)).toMatchObject({
    kind: 'run-phase',
    phase: 'implement',
  })
})

describe('ordered concurrent verification stages', () => {
  const grouped = parseConfig(
    CONFIG_TOML.replace('steps = ["types", "unit", "e2e"]', 'steps = [["types", "unit"], "e2e"]'),
  )
  const ready = [
    ...prelude(),
    ...planApproved(),
    ...implementRound(1, 'sha-r1'),
    ...codeReview(1, 'approve'),
  ]
  test('launches every member and keeps the barrier after an early failure', () => {
    const launch = decideNext(toLog(ready), grouped)
    expect(launch.kind).toBe('run-verify-stage')
    if (launch.kind !== 'run-verify-stage') throw new Error('missing stage')
    expect(launch.members.map((m) => m.step)).toEqual(['types', 'unit'])
    const partial = [...ready, ...verifyRun('types', 1, false)]
    const next = decideNext(toLog(partial), grouped)
    expect(next.kind).toBe('run-verify-stage')
    if (next.kind === 'run-verify-stage') expect(next.members.map((m) => m.step)).toEqual(['unit'])
    const settled = [...partial, ...verifyRun('unit', 1, false)]
    const receipt = decideNext(toLog(settled), grouped)
    expect(receipt.kind).toBe('record-verify-stage-failure')
    if (receipt.kind !== 'record-verify-stage-failure') throw new Error('missing receipt')
    expect(receipt.failure.failed.map((f) => f.step)).toEqual(['types', 'unit'])
    const log = toLog([...settled, ev('verify.stage-failed', receipt.failure)])
    const implement = decideNext(log, grouped)
    expect(implement).toMatchObject({
      kind: 'run-phase',
      phase: 'implement',
      round: 2,
      verifyStageFailure: log.at(-1)!.seq,
    })
    expect(log.some((e) => e.type === 'verify.started' && e.payload.step === 'e2e')).toBe(false)
  })
  test('does not advance until all passes or skips, then launches the next stage', () => {
    const next = decideNext(
      toLog([...ready, ...verifyRun('types', 1, true), ...verifySkip('unit', 1, 'not applicable')]),
      grouped,
    )
    expect(next.kind).toBe('run-verify-stage')
    if (next.kind === 'run-verify-stage') expect(next.members.map((m) => m.step)).toEqual(['e2e'])
  })
  test('fail-fast preserves completed siblings and requires execution replacement', () => {
    const fast = {
      ...grouped,
      verify: {
        ...grouped.verify,
        stepConfigs: {
          ...grouped.verify.stepConfigs,
          types: { ...grouped.verify.stepConfigs.types!, failFast: true },
        },
      },
    }
    const failed = [...ready, ...verifyRun('types', 1, false)]
    expect(decideNext(toLog(failed), fast)).toEqual({
      kind: 'cancel-verify-stage',
      steps: ['unit'],
      cause: 'types',
      attempt: 1,
    })
    const cancelled = [
      ...failed,
      ev('verify.cancelled', {
        step: 'unit',
        attempt: 1,
        cause: { step: 'types' },
      }),
    ]
    expect(decideNext(toLog(cancelled), fast)).toEqual({
      kind: 'restart-execution',
    })
    const replacement = [
      ...cancelled,
      ev('execution.started', {
        provider: 'test',
        workspaceRef: '/ws',
        instance: 'new',
      }),
    ]
    expect(decideNext(toLog(replacement), fast).kind).toBe('record-verify-stage-failure')
    expect(decideNext(toLog([...failed, ...verifyRun('unit', 1, true)]), fast).kind).toBe(
      'record-verify-stage-failure',
    )
  })
})

describe('stage carry matches the engine exemption (SPEC §12 "What holds a slot")', () => {
  // `escalationCarried`'s (A) keeps a blocked build's slot exactly while the
  // engine still runs the question's siblings; the two change together.
  const grouped = parseConfig(
    CONFIG_TOML.replace('steps = ["types", "unit", "e2e"]', 'steps = [["unit", "e2e"], "types"]'),
  )
  const session = 's_e2e'
  const raised = (overrides: Partial<PayloadInput<'escalation.raised'>> = {}) =>
    ev(
      'escalation.raised',
      {
        id: 'esc_e2e',
        phase: 'verify:e2e',
        round: 1,
        source: 'agent',
        question: 'which fixture?',
        ...overrides,
      },
      { kind: 'agent', role: 'verify', session },
    )
  const staged = [
    ...prelude(),
    ...planApproved(),
    ...implementRound(1, 'sha-r1'),
    ...codeReview(1, 'approve'),
    ev('verify.started', { step: 'unit', attempt: 1 }),
    ev('verify.started', { step: 'e2e', attempt: 1 }),
    ev('session.started', {
      session,
      role: 'verify',
      runner: 'scripted',
      phase: 'verify:e2e',
      round: 1,
    }),
  ]
  // (A) alone: no execution or launch record enters.
  const carried = (writes: EventWrite[]) =>
    escalationCarried({
      ...escalationCarryInput(reduceBuild(toLog(writes))),
      liveExecution: undefined,
      slotAdmittedSeq: undefined,
    })
  const blocked = (writes: EventWrite[]) => {
    const decision = decideNext(toLog(writes), grouped)
    return decision.kind === 'wait' && decision.reason === 'blocked'
  }
  test('a member question with a running sibling: carried, and the engine runs on', () => {
    const log = [...staged, raised()]
    expect(carried(log)).toBe(true)
    expect(blocked(log)).toBe(false)
  })
  test('any other open question: not carried, and the engine waits blocked', () => {
    for (const log of [
      [
        ...staged,
        ev(
          'escalation.raised',
          {
            id: 'esc_p',
            phase: 'verify:e2e',
            round: 1,
            source: 'policy',
            policyCause: 'phase-attempt-limit',
            question: 'q',
          },
          KERNEL,
        ),
      ],
      [
        ...staged,
        raised(),
        ev('escalation.raised', {
          id: 'esc_h',
          phase: 'implement',
          round: 1,
          source: 'agent',
          question: 'q',
        }),
      ],
    ]) {
      expect(carried(log)).toBe(false)
      expect(blocked(log)).toBe(true)
    }
  })
  test('once the siblings finish, nothing carries and the engine runs nothing', () => {
    const log = [
      ...staged,
      raised(),
      ev('verify.completed', { step: 'unit', attempt: 1, pass: true }),
    ]
    expect(carried(log)).toBe(false)
    expect(decideNext(toLog(log), grouped)).toEqual({
      kind: 'wait',
      reason: 'verify-stage',
    })
  })
})

describe('verification stages resumed by a clean wait-resume restack', () => {
  // SPEC §11 "Ticket waits": a clean replay after a verify:* wait opens a new
  // verify cycle. Stage selection and the cycle boundary must both drop the
  // prior base's outcomes and cancellations. No `verify.config-captured`
  // follows the restack, covering paths without a captured pipeline.
  const T1 = '2'.repeat(40)
  const RESTACKED = '5'.repeat(40)
  const typesUnitFirst = parseConfig(
    CONFIG_TOML.replace('steps = ["types", "unit", "e2e"]', 'steps = [["types", "unit"], "e2e"]'),
  )
  const typesE2eFirst = parseConfig(
    CONFIG_TOML.replace('steps = ["types", "unit", "e2e"]', 'steps = [["types", "e2e"], "unit"]'),
  )
  const failFast = (config: typeof typesE2eFirst) => ({
    ...config,
    verify: {
      ...config.verify,
      stepConfigs: {
        ...config.verify.stepConfigs,
        types: { ...config.verify.stepConfigs.types!, failFast: true },
      },
    },
  })
  const ready = (): EventWrite[] => [
    ...prelude(),
    ...planApproved(),
    ...implementRound(1, 'sha-r1'),
    ...codeReview(1, 'approve'),
  ]
  const agentActor: Actor = { kind: 'agent', role: 'e2e', session: 's_e2e' }
  /** The e2e verifier starts at attempt 1 and declares a wait on B. */
  const e2eWaits = (): EventWrite[] => [
    ev('verify.started', { step: 'e2e', attempt: 1 }),
    ev('session.started', {
      session: 's_e2e',
      role: 'e2e',
      runner: 'test',
      phase: 'verify:e2e',
      round: 1,
    }),
    ev(
      'wait.requested',
      {
        id: 'wait_1',
        phase: 'verify:e2e',
        round: 1,
        tickets: ['B'],
        reason: 'needs B',
      },
      agentActor,
    ),
    ev('session.ended', {
      session: 's_e2e',
      outcome: 'reclaimed',
      reclaimedBy: { instance: 'old', resumedFromSeq: 0 },
    }),
    ev('wait.entered', {
      id: 'wait_1',
      escalation: 'esc_w',
      tickets: [{ source: 'file', id: 'B' }],
      reason: 'needs B',
      question: 'Waiting on B to complete',
    }),
  ]
  /** The wait ends automatically and the build cleanly restacks onto T1. */
  const resumed = (writes: EventWrite[]): EventWrite[] => {
    const ended = [
      ...writes,
      ev('wait.ended', {
        id: 'wait_1',
        cause: 'automatic',
        message: 'B completed',
      }),
    ]
    const tx = {
      ...leafTransaction,
      id: 'rs-wait',
      trigger: 'wait-resume' as const,
      cycle: ended.length,
      oldBase: 'a'.repeat(40),
      targetBase: T1,
    }
    return [
      ...ended,
      ev('target.moved', { branch: 'main', sha: T1 }),
      ev('restack.prepared', tx),
      ev('restack.replayed', { id: 'rs-wait', conflicted: false }),
      ev('restack.publish-intended', { ...tx, headSha: RESTACKED }),
      ev('restack.completed', { ...tx, headSha: RESTACKED }),
    ]
  }
  const members = (decision: Decision) =>
    decision.kind === 'run-verify-stage'
      ? decision.members.map((member) => [member.step, member.attempt])
      : decision

  test('a passed preceding stage re-runs on the restacked base', () => {
    const waited = [
      ...ready(),
      ...verifyRun('types', 1, true),
      ...verifyRun('unit', 1, true),
      ...e2eWaits(),
    ]
    const log = toLog(resumed(waited))
    expect(logIndexReducer.reduce(log).waitResumeVerifyBoundary).toBe(log.at(-1)!.seq)
    expect(members(decideNext(log, typesUnitFirst))).toEqual([
      ['types', 2],
      ['unit', 2],
    ])
  })

  test('a waiting member with a failed sibling relaunches the whole stage', () => {
    const waited = [...ready(), ...e2eWaits(), ...verifyRun('types', 1, false)]
    expect(decideNext(toLog(waited), typesE2eFirst)).toEqual({
      kind: 'wait',
      reason: 'blocked',
    })
    const log = resumed(waited)
    const decision = decideNext(toLog(log), typesE2eFirst)
    expect(members(decision)).toEqual([
      ['types', 2],
      ['e2e', 2],
    ])
    // The declaring verifier still receives the wait's answer.
    expect(decision).toMatchObject({
      members: [
        {},
        {
          feedback: {
            guidance: { escalation: 'esc_w', answer: 'B completed' },
          },
        },
      ],
    })
  })

  test('an old cancellation does not finish its member in the resumed stage', () => {
    const fast = failFast(typesE2eFirst)
    const waited = [
      ...ready(),
      ...e2eWaits(),
      ...verifyRun('types', 1, false),
      ev('verify.cancelled', {
        step: 'e2e',
        attempt: 1,
        cause: { step: 'types' },
      }),
      ev('execution.started', {
        provider: 'test',
        workspaceRef: '/ws',
        instance: 'new',
      }),
    ]
    const log = toLog(resumed(waited))
    const boundary = leafVerifyCycleInputs(logIndexReducer.reduce(log))
    expect(boundary).toBe(log.at(-1)!.seq)
    const stage = activeVerifyStage(
      fast.verify,
      logIndexReducer.reduce(log).verifyCompleted,
      reduceBuild(log).verifyStage,
      boundary,
    )
    expect(stage).toMatchObject({
      stage: ['types', 'e2e'],
      failures: [],
      cancellations: [],
      unfinished: ['types', 'e2e'],
      settled: false,
    })
    expect(members(decideNext(log, fast))).toEqual([
      ['types', 2],
      ['e2e', 2],
    ])
  })

  test('an interrupted resumed stage re-decides the same attempt', () => {
    const log = resumed([
      ...ready(),
      ...verifyRun('types', 1, true),
      ...verifyRun('unit', 1, true),
      ...e2eWaits(),
    ])
    const first = decideNext(toLog(log), typesUnitFirst)
    expect(decideNext(toLog(log), typesUnitFirst)).toEqual(first)
    expect(first).not.toMatchObject({ kind: 'restack' })
    const crashed = [...log, ev('verify.started', { step: 'types', attempt: 2 })]
    expect(members(decideNext(toLog(crashed), typesUnitFirst))).toEqual([
      ['types', 2],
      ['unit', 2],
    ])
    const half = [...log, ...verifyRun('types', 2, true)]
    expect(members(decideNext(toLog(half), typesUnitFirst))).toEqual([['unit', 2]])
  })

  test('a failure in the resumed stage records only that cycle, then routes to implement', () => {
    const report = { kind: 'verify-report:types', rev: 2 }
    const log = resumed([...ready(), ...e2eWaits(), ...verifyRun('types', 1, false)])
    const boundary = toLog(log).at(-1)!.seq
    const settled = [...log, ...verifyRun('types', 2, false, report), ...verifyRun('e2e', 2, true)]
    const receipt = decideNext(toLog(settled), typesE2eFirst)
    expect(receipt).toEqual({
      kind: 'record-verify-stage-failure',
      failure: {
        cycle: boundary,
        stage: ['types', 'e2e'],
        attempt: 2,
        failed: [{ step: 'types', report }],
        cancelled: [],
      },
    })
    if (receipt.kind !== 'record-verify-stage-failure') throw new Error('missing receipt')
    const recorded = toLog([...settled, ev('verify.stage-failed', receipt.failure)])
    expect(decideNext(recorded, typesE2eFirst)).toMatchObject({
      kind: 'run-phase',
      phase: 'implement',
      round: 2,
      verifyStageFailure: recorded.at(-1)!.seq,
    })
  })
})

test('verifier escalation holds only its member; fail-fast supersedes it without an answer', () => {
  const grouped = parseConfig(
    CONFIG_TOML.replace('steps = ["types", "unit", "e2e"]', 'steps = [["types", "e2e"], "unit"]'),
  )
  const ready = [
    ...prelude(),
    ...planApproved(),
    ...implementRound(1, 'sha-r1'),
    ...codeReview(1, 'approve'),
  ]
  const held = [
    ...ready,
    ev('verify.started', { step: 'e2e', attempt: 1 }),
    ev('session.started', {
      session: 's_held',
      role: 'e2e',
      runner: 'test',
      phase: 'verify:e2e',
      round: 1,
    }),
    ev(
      'escalation.raised',
      {
        id: 'held',
        phase: 'verify:e2e',
        source: 'agent',
        question: 'question',
      },
      { kind: 'agent', role: 'e2e', session: 's_held' },
    ),
  ]
  const decision = decideNext(toLog(held), grouped)
  expect(decision.kind).toBe('run-verify-stage')
  if (decision.kind === 'run-verify-stage')
    expect(decision.members.map((m) => m.step)).toEqual(['types'])
  const failed = [...held, ...verifyRun('types', 1, false)]
  expect(decideNext(toLog(failed), grouped)).toEqual({
    kind: 'wait',
    reason: 'verify-stage',
  })
  const answered = [
    ...failed,
    ev('escalation.answered', {
      id: 'held',
      answer: 'retry this verifier',
      resolution: 'guidance',
    }),
  ]
  const rerun = decideNext(toLog(answered), grouped)
  expect(rerun).toMatchObject({
    kind: 'run-verify-stage',
    members: [
      {
        kind: 'run-agent-verify',
        step: 'e2e',
        feedback: {
          guidance: { escalation: 'held', answer: 'retry this verifier' },
        },
      },
    ],
  })
  const fast = {
    ...grouped,
    verify: {
      ...grouped.verify,
      stepConfigs: {
        ...grouped.verify.stepConfigs,
        types: { ...grouped.verify.stepConfigs.types!, failFast: true },
      },
    },
  }
  expect(decideNext(toLog(failed), fast)).toEqual({
    kind: 'cancel-verify-stage',
    steps: ['e2e'],
    cause: 'types',
    attempt: 1,
  })
  const cancelled = [
    ...failed,
    ev('verify.cancelled', {
      step: 'e2e',
      attempt: 1,
      cause: { step: 'types' },
    }),
  ]
  expect(reduceBuild(toLog(cancelled)).openEscalations).toEqual([])
  const unrelated = [
    ...cancelled,
    ev('escalation.raised', {
      id: 'other',
      phase: 'implement',
      source: 'policy',
      policyCause: 'phase-attempt-limit',
      question: 'unrelated',
    }),
  ]
  expect(decideNext(toLog(unrelated), fast)).toEqual({
    kind: 'wait',
    reason: 'blocked',
  })
})

describe('landingRestackDue', () => {
  const state = reduceBuild([])
  const moved = { branch: 'main', sha: 'b'.repeat(40), seq: 9 } as never
  test('due when the target moved past the last restack base or a post-step landed after it', () => {
    expect(landingRestackDue(state, { restack: { gates: {} } })).toBe(false)
    expect(
      landingRestackDue(state, {
        restack: { gates: {}, initialBase: 'a'.repeat(40), target: moved },
      }),
    ).toBe(true)
    expect(
      landingRestackDue(state, {
        restack: { gates: {}, initialBase: 'b'.repeat(40), target: moved },
      }),
    ).toBe(false)
    const targeted = {
      ...state,
      target: { build: 'node', ticket: { source: 'file', id: 'n' } },
    }
    expect(
      landingRestackDue(targeted, {
        restack: {
          gates: {},
          initialBase: 'b'.repeat(40),
          target: moved,
          postStepAt: 12,
          completedAt: 10,
        },
      }),
    ).toBe(true)
  })

  test('never due once the PR merged: the work is already on the target', () => {
    expect(
      landingRestackDue(
        { ...state, prState: 'merged' },
        { restack: { gates: {}, initialBase: 'a'.repeat(40), target: moved } },
      ),
    ).toBe(false)
  })
})

describe('decideNext: optimization node starting measurement', () => {
  const pin = 'a'.repeat(40)
  const objective = {
    purpose: 'faster search',
    metric: {
      kind: 'command' as const,
      command: 'bun bench.ts',
      direction: 'minimize' as const,
      samples: 3,
      harness: ['bench/**'],
    },
    target: { epsilon: { absolute: 1 } },
    budget: { maxAttempts: 5 },
    stop: { mode: 'abort' as const },
    proposer: { concurrency: 1 },
  }
  const opened: EventWrite[] = [
    ev('build.created', {
      ticket: { source: 'linear', id: 'ENG-7' },
      repo: 'defrex/app',
      baseBranch: 'main',
      kind: 'node',
    }),
    ev('optimization.objective-accepted', {
      objective,
      revision: 1,
      harnessPin: pin,
      specRev: 0,
    }),
    ev('node.opened', { sha: pin }),
  ]

  test('an opened command node measures its harness pin first', () => {
    expect(decide(opened)).toEqual({
      kind: 'measure-baseline',
      revision: 1,
      harnessPin: pin,
    })
  })

  test('once measured, the node waits as before', () => {
    expect(
      decide([
        ...opened,
        ev('optimization.baseline-measured', {
          revision: 1,
          head: pin,
          harnessPin: pin,
          samples: 3,
          median: 10,
          spread: 0.2,
        }),
      ]),
    ).toEqual(wait('awaiting-pr'))
  })

  test('a blocker, pause or abort outranks the measurement', () => {
    expect(
      decide([
        ...opened,
        ev('escalation.raised', {
          id: 'esc-m',
          phase: 'measurement',
          source: 'policy',
          policyCause: 'measurement-failed',
          question: 'exited 1',
        }),
      ]),
    ).toEqual(wait('blocked'))
    expect(decide([...opened, ev('build.abort-requested', {})])).toEqual({
      kind: 'acknowledge',
      command: 'abort',
    })
    expect(decide([...opened, ev('build.pause-requested', {})])).toEqual({
      kind: 'acknowledge',
      command: 'pause',
    })
  })

  test('an answered measurement escalation measures again', () => {
    expect(
      decide([
        ...opened,
        ev('escalation.raised', {
          id: 'esc-m',
          phase: 'measurement',
          source: 'policy',
          policyCause: 'measurement-failed',
          question: 'exited 1',
        }),
        ev('escalation.answered', {
          id: 'esc-m',
          answer: 'retry',
          resolution: 'guidance',
        }),
      ]),
    ).toEqual({ kind: 'measure-baseline', revision: 1, harnessPin: pin })
  })
})

describe('the optimization proposer', () => {
  const node = () =>
    new OptimizationLogBuilder(BUILD)
      .push({
        actor: DISPATCHER,
        type: 'build.created',
        payload: {
          repo: 'repo',
          ticket: { source: 'file', id: 'node' },
          baseBranch: 'main',
          kind: 'node',
        },
      })
      .accept(commandObjective(), 1)
      .push({
        actor: DISPATCHER,
        type: 'node.opened',
        payload: { sha: OPTIMIZATION_SHA('a') },
      })
      .baseline(1, 50, 1)

  test('an open request runs propose at its round; a deposit or withdrawal does not', () => {
    expect(decideNext(node().request('r1', 2).events, config)).toEqual({
      kind: 'run-phase',
      phase: 'propose',
      round: 1,
      propose: { request: 'r1', head: OPTIMIZATION_SHA('a') },
    })
    const deposited = decideNext(node().request('r1', 2).deposit('r1', 1, ['a']).events, config)
    expect(deposited).toMatchObject({ kind: 'wait' })
    const withdrawn = decideNext(node().request('r1', 2).withdraw('r1', 'budget').events, config)
    expect(withdrawn).toMatchObject({ kind: 'wait' })
  })

  test('an open escalation outranks propose', () => {
    const blocked = node()
      .request('r1', 2)
      .push({
        actor: KERNEL,
        type: 'escalation.raised',
        payload: {
          id: 'e1',
          phase: 'propose',
          round: 1,
          source: 'agent',
          question: 'why?',
        },
      })
    expect(decideNext(blocked.events, config)).toEqual({
      kind: 'wait',
      reason: 'blocked',
    })
  })
})

describe('baseline and proposer ordering after a ruler change', () => {
  function pending(started: boolean) {
    const log = new OptimizationLogBuilder(BUILD)
      .push({
        actor: DISPATCHER,
        type: 'build.created',
        payload: {
          repo: 'repo',
          ticket: { source: 'file', id: 'node' },
          baseBranch: 'main',
          kind: 'node',
        },
      })
      .accept(commandObjective(), 1)
      .push({
        actor: DISPATCHER,
        type: 'node.opened',
        payload: { sha: OPTIMIZATION_SHA('a') },
      })
      .baseline(1, 50, 1)
      .request('r1', 2)
    if (started)
      log.push({
        actor: KERNEL,
        type: 'propose.started',
        payload: { round: 1, request: 'r1' },
      })
    return log.accept(
      commandObjective({
        metric: {
          ...commandObjective().metric,
          kind: 'command',
          command: 'bun new-bench.ts',
          direction: 'minimize',
          samples: 7,
        },
      }),
      2,
    )
  }
  test('an admitted proposer finishes before the replacement baseline, then proposing resumes', () => {
    const log = pending(true)
    expect(decideNext(log.events, config)).toMatchObject({
      kind: 'run-phase',
      phase: 'propose',
    })
    log.deposit('r1', 1, ['a']).file('r1', ['a'])
    expect(decideNext(log.events, config)).toMatchObject({
      kind: 'measure-baseline',
      revision: 2,
    })
    log.baseline(2, 45, 1).request('r2', 1)
    expect(decideNext(log.events, config)).toMatchObject({
      kind: 'run-phase',
      phase: 'propose',
      round: 2,
    })
  })
  test('a waiting proposer runs only after the replacement baseline', () => {
    const log = pending(false)
    expect(decideNext(log.events, config)).toMatchObject({
      kind: 'measure-baseline',
      revision: 2,
    })
    log.baseline(2, 45, 1)
    expect(decideNext(log.events, config)).toMatchObject({
      kind: 'run-phase',
      phase: 'propose',
    })
  })
})

describe('decideNext: panel node starting measurement and progress', () => {
  const pin = 'a'.repeat(40)
  const head = 'c'.repeat(40)
  const objective = {
    purpose: 'clearer prose',
    metric: {
      kind: 'panel' as const,
      judges: 3,
      rubric: 'evals/rubric.md',
      harness: ['evals/**'],
    },
    target: { threshold: 0.8, epsilon: { absolute: 0.1 } },
    budget: { maxAttempts: 5 },
    stop: { mode: 'drain' as const },
    proposer: { concurrency: 1 },
  }
  const opened: EventWrite[] = [
    ev('build.created', {
      ticket: { source: 'linear', id: 'ENG-8' },
      repo: 'defrex/app',
      baseBranch: 'main',
      kind: 'node',
    }),
    ev('optimization.objective-accepted', {
      objective,
      revision: 1,
      harnessPin: pin,
      specRev: 0,
    }),
    ev('node.opened', { sha: pin }),
  ]
  const accepted: EventWrite[] = [
    ...opened,
    ev('optimization.baseline-measured', {
      revision: 1,
      head: pin,
      harnessPin: pin,
      samples: 3,
      median: 0.5,
      spread: 0,
    }),
    ev('optimization.proposal-requested', {
      id: 'r1',
      head: pin,
      room: 1,
      budgetUsed: { attempts: 0, hours: 0 },
    }),
    ev('optimization.attempts-proposed', {
      request: 'r1',
      proposals: [
        {
          id: 'p1',
          ticket: { source: 'linear', id: 'ENG-9' },
          title: 'One',
          strategy: 's',
        },
      ],
    }),
    ev('attempt.settled', {
      attempt: { proposal: 'p1', ticket: { source: 'linear', id: 'ENG-9' } },
      outcome: 'accepted',
      measurement: { revision: 1, baseline: 0.5, candidate: 0.7, delta: 0.2 },
      head,
    }),
  ]

  test('an opened panel node judges its harness pin against itself first', () => {
    expect(decide(opened)).toEqual({
      kind: 'measure-baseline',
      revision: 1,
      harnessPin: pin,
    })
  })

  test('an accepted head is judged against the starting head', () => {
    expect(decide(accepted)).toEqual({
      kind: 'measure-progress',
      revision: 1,
      head,
      start: pin,
      harnessPin: pin,
    })
  })

  test.each([false, true])(
    'progress waits for an admitted proposer only: started=%s',
    (started) => {
      const request = ev('optimization.proposal-requested', {
        id: 'r2',
        head,
        room: 1,
        budgetUsed: { attempts: 1, hours: 0 },
      })
      const pending = [...accepted, request]
      if (started) pending.push(ev('propose.started', { round: 2, request: 'r2' }))
      expect(decide(pending)).toMatchObject(
        started
          ? { kind: 'run-phase', phase: 'propose', round: 2 }
          : { kind: 'measure-progress', head },
      )
      if (started) {
        pending.push(
          ev('propose.completed', {
            round: 2,
            request: 'r2',
            artifact: { kind: 'attempts', rev: 2 },
            proposals: ['p2'],
          }),
        )
        pending.push(
          ev('optimization.attempts-proposed', {
            request: 'r2',
            proposals: [
              {
                id: 'p2',
                ticket: { source: 'linear', id: 'ENG-10' },
                title: 'Two',
                strategy: 's',
              },
            ],
          }),
        )
        expect(decide(pending)).toMatchObject({
          kind: 'measure-progress',
          head,
        })
        pending.push(
          ev('optimization.proposal-requested', {
            id: 'r3',
            head,
            room: 1,
            budgetUsed: { attempts: 2, hours: 0 },
          }),
        )
      }
      pending.push(
        ev('optimization.progress-measured', {
          revision: 1,
          head,
          start: pin,
          winRate: 0.7,
          judges: 3,
        }),
      )
      expect(decide(pending)).toMatchObject({
        kind: 'run-phase',
        phase: 'propose',
      })
    },
  )

  test('recorded progress falls through to integration', () => {
    expect(
      decide([
        ...accepted,
        ev('optimization.progress-measured', {
          revision: 1,
          head,
          start: pin,
          winRate: 0.7,
          judges: 3,
        }),
      ]),
    ).toEqual(wait('awaiting-pr'))
  })

  test('a blocker or pause outranks progress', () => {
    expect(
      decide([
        ...accepted,
        ev('escalation.raised', {
          id: 'esc-p',
          phase: 'measurement',
          source: 'policy',
          policyCause: 'measurement-failed',
          question: 'judges failed',
        }),
      ]),
    ).toEqual(wait('blocked'))
    expect(decide([...accepted, ev('build.pause-requested', {})])).toEqual({
      kind: 'acknowledge',
      command: 'pause',
    })
  })
})

// ── Reopening a settled leaf (§15.7) ─────────────────────────────────────────

describe('decideNext: a reopened settled leaf', () => {
  const settledThrough = (body: EventWrite[]): EventWrite[] => {
    const log = toLog(body)
    const finalize = log.findLast((e) => e.type === 'finalize.completed')!
    return [...body, ev('pipeline.settled', { cycle: finalize.seq })]
  }
  const settled = settledThrough([
    ...prelude(),
    ...planApproved(),
    ...implementRound(1, 'sha-r1'),
    ...codeReview(1, 'revise', [finding('f1')]),
    ...implementRound(2, 'sha-r2'),
    ...codeReview(2, 'approve'),
    ...verifyAllPass(1),
    ...finalized(),
  ])
  const reopened = (payload: PayloadInput<'build.reopened'>) => ev('build.reopened', payload)

  test('the settled leaf waits for its PR', () => {
    expect(decide(settled)).toEqual(wait('awaiting-pr'))
  })

  test('feedback re-enters implement at the next round with no stale feedback; the plan stays approved', () => {
    const log = [...settled, reopened({ feedback: 'rename the flag' })]
    expect(decide(log)).toEqual(runPhase('implement', 3))
    // A crashed reopened implement re-runs the same round, still without
    // the earlier revise findings as feedback.
    expect(decide([...log, ev('implement.started', { round: 3 })])).toEqual(
      runPhase('implement', 3),
    )
  })

  test('the reopened code half runs review, verify, finalize and post-steps again', () => {
    const base = [...settled, reopened({ feedback: 'rename the flag' })]
    const implemented = [...base, ...implementRound(3, 'sha-r3')]
    expect(decide(implemented)).toEqual(runPhase('code-review', 3))
    const approved = [...implemented, ...codeReview(3, 'approve')]
    expect(decide(approved)).toEqual({
      kind: 'run-check',
      step: 'types',
      command: 'bun tsc --noEmit',
      attempt: 2,
    })
    const verified = [...approved, ...verifyAllPass(2)]
    expect(decide(verified)).toEqual(runPhase('finalize', 1))
    expect(
      decide([...verified, ev('finalize.started', {}), ev('finalize.completed', { pr: PR })]),
    ).toEqual({
      kind: 'run-finalize-step',
      step: 'release-notes',
      action: { kind: 'agent', skill: 'ab-release-notes' },
    })
    expect(decide([...verified, ...finalized()])).toEqual(wait('awaiting-pr'))
  })

  test('the verify failure budget restarts with the reopen', () => {
    const exhausted = settledThrough([
      ...prelude(),
      ...planApproved(),
      ...implementRound(1, 'sha-r1'),
      ...codeReview(1, 'approve'),
      ...verifyRun('types', 1, false),
      ...implementRound(2, 'sha-r2'),
      ...codeReview(2, 'approve'),
      ...verifyRun('types', 2, false),
      ...implementRound(3, 'sha-r3'),
      ...codeReview(3, 'approve'),
      ...verifyAllPass(3),
      ...finalized(),
    ])
    const failed = [
      ...exhausted,
      reopened({ feedback: 'one more change' }),
      ...implementRound(4, 'sha-r4'),
      ...codeReview(4, 'approve'),
      ...verifyRun('types', 4, false),
    ]
    expect(decide(failed)).toEqual(runPhase('implement', 5))
  })

  test('a spec reopen waits for publication, then restarts from plan', () => {
    const recorded = [...settled, reopened({ spec: { artifact: { kind: 'spec', rev: 1 } } })]
    expect(decide(recorded)).toEqual(wait('awaiting-spec'))
    const published = [
      ...recorded,
      ev('spec.revised', {
        artifact: { kind: 'spec', rev: 1 },
        operator: { user: 'aron' },
      }),
    ]
    expect(decide(published)).toEqual(runPhase('plan', 2))
  })

  test('a pending abort after a reopen is acknowledged first', () => {
    for (const payload of [
      { feedback: 'x' },
      { spec: { artifact: { kind: 'spec', rev: 1 } } },
    ] as const)
      expect(decide([...settled, reopened(payload), ev('build.abort-requested', {})])).toEqual({
        kind: 'acknowledge',
        command: 'abort',
      })
  })
})

describe('decideNext: a leaf on a rewritten target (SPEC §7.4)', () => {
  const A = 'a'.repeat(40)
  const B = 'b'.repeat(40)
  const C = 'c'.repeat(40)
  const rewritten = (previousSha = A, sha = B) =>
    ev('target.rewritten', { branch: 'main', previousSha, sha }, DISPATCHER)
  const raise = (id: string, phase: PayloadInput<'escalation.raised'>['phase'] = 'setup') =>
    ev(
      'escalation.raised',
      {
        id,
        phase,
        source: 'policy',
        policyCause: 'target-rewritten',
        question: 'q',
      },
      KERNEL,
    )
  const answer = (id: string, resolution: 'accept-target' | 'retry') =>
    ev('escalation.answered', { id, answer: 'a', resolution }, humanActor('aron'))
  const prepared = () =>
    ev('target.rewrite-reprovision-prepared', {
      branch: 'main',
      previousSha: A,
      base: A,
      from: A,
      sha: B,
    })
  const accepted = (pendingLocal?: PayloadInput<'target.rewrite-recovered'>['pendingLocal']) =>
    ev('target.rewrite-recovered', {
      branch: 'main',
      previousSha: A,
      sha: B,
      base: A,
      recovery: 'accepted',
      escalation: 'e1',
      ...(pendingLocal ? { pendingLocal } : {}),
    })
  const seqOf = (log: AbEvent[], type: AbEvent['type']) => log.findLast((e) => e.type === type)!.seq

  test('the episode decides recover, waits on its open escalation and accepts on accept-target', () => {
    const base = [...prelude(), ...planApproved(), rewritten()]
    expect(decide(base)).toEqual({ kind: 'recover-target-rewrite' })
    // A repeated rewrite of the same baseline stays the same episode.
    expect(decide([...base, raise('e1'), rewritten(A, C)])).toEqual(wait('target-rewritten'))
    expect(decide([...base, raise('e1'), answer('e1', 'accept-target')])).toEqual({
      kind: 'accept-target-rewrite',
      escalation: 'e1',
    })
    // Any other answer re-classifies once.
    expect(decide([...base, raise('e1'), answer('e1', 'retry')])).toEqual({
      kind: 'recover-target-rewrite',
    })
  })

  test("an earlier episode's accept does not count, and a node keeps waiting", () => {
    const earlier = [
      ...prelude(),
      rewritten(),
      raise('e1'),
      answer('e1', 'accept-target'),
      ev('target.moved', { branch: 'main', sha: A }, DISPATCHER),
      rewritten(A, C),
    ]
    expect(decide(earlier)).toEqual({ kind: 'recover-target-rewrite' })
    const node = toLog([
      ev('build.created', {
        ticket: { source: 'file', id: 'N' },
        repo: 'defrex/app',
        baseBranch: 'main',
        kind: 'node',
      }),
      rewritten(),
    ])
    expect(decideNext(node, config)).toEqual(wait('target-rewritten'))
  })

  test('an open no-work reset is completed before phase work even after the rewrite cleared', () => {
    const base = [
      ...prelude(),
      rewritten(),
      prepared(),
      ev('target.moved', { branch: 'main', sha: A }, DISPATCHER),
    ]
    expect(reduceBuild(toLog(base)).targetRewrite).toBeUndefined()
    expect(decide(base)).toEqual({ kind: 'recover-target-rewrite' })
    expect(decide([...base, raise('e1')])).toEqual(wait('target-rewritten'))
    expect(decide([...base, raise('e1'), answer('e1', 'accept-target')])).toEqual({
      kind: 'accept-target-rewrite',
      escalation: 'e1',
    })
    // The completion clears the preparation; the plan loop resumes.
    expect(
      decide([
        ...base,
        ev('target.rewrite-recovered', {
          branch: 'main',
          previousSha: A,
          sha: B,
          base: A,
          recovery: 'reprovisioned',
        }),
      ]),
    ).toEqual(runPhase('plan', 1))
  })

  test('an accept on a verified leaf restacks onto the target and re-verifies from the first step', () => {
    const verified = [
      ...prelude(),
      ...planApproved(),
      ...implementRound(1, 'sha-r1'),
      ...codeReview(1, 'approve'),
      ...verifyAllPass(1),
      rewritten(),
      raise('e1'),
      answer('e1', 'accept-target'),
      accepted(),
    ]
    const log = toLog(verified)
    const boundary = seqOf(log, 'target.rewrite-recovered')
    expect(decideNext(log, config)).toEqual({
      kind: 'restack',
      trigger: 'verify-entry',
      cycle: boundary,
    })
    const restacked = toLog([
      ...verified,
      ev('restack.completed', {
        ...leafTransaction,
        cycle: boundary,
        headSha: 'f'.repeat(40),
      }),
    ])
    expect(decideNextFromFacts(reduceBuild(restacked), indexLog(restacked), config)).toEqual({
      kind: 'run-check',
      step: 'types',
      command: 'bun tsc --noEmit',
      attempt: 2,
    })
    expect(reduceBuild(restacked).verify.cycleSince).toBe(boundary)
  })

  test('pending local work withholds the boundary until its owner publishes', () => {
    const failed = [
      ...prelude(),
      ...planApproved(),
      ...implementRound(1, 'sha-r1'),
      ...codeReview(1, 'approve'),
      ...verifyRun('types', 1, false),
      ev('implement.started', { round: 2 }),
      rewritten(),
      raise('e1', 'implement'),
      answer('e1', 'accept-target'),
      accepted({ head: C, owner: { kind: 'phase', phase: 'implement' } }),
    ]
    // The pending implement round resumes; no early restack.
    expect(decide(failed)).toEqual(runPhase('implement', 2))
    const published = toLog([
      ...failed,
      ev('implement.completed', {
        round: 2,
        commits: { base: A, head: C },
        artifact: { kind: 'implement-notes', rev: 1 },
      }),
    ])
    const completedAt = seqOf(published, 'implement.completed')
    expect(acceptedRewriteBoundary(indexLog(published))).toBe(completedAt)
    expect(acceptedRewriteBoundary(indexLog(toLog(failed)))).toBeUndefined()
    expect(reduceBuild(published).verify.cycleSince).toBe(completedAt)
  })

  test('an interrupted finalize post-step owns its local commit, then restacks', () => {
    const steps = [
      ...prelude(),
      ...planApproved(),
      ...implementRound(1, 'sha-r1'),
      ...codeReview(1, 'approve'),
      ...verifyAllPass(1),
      ev('finalize.started', {}),
      ev('finalize.completed', { pr: PR }),
      ev('finalize.step-started', { step: 'release-notes' }),
    ]
    const startedSeq = toLog(steps).length
    const owned = [
      ...steps,
      rewritten(),
      raise('e1', 'finalize'),
      answer('e1', 'accept-target'),
      accepted({
        head: C,
        owner: { kind: 'finalize-step', step: 'release-notes', startedSeq },
      }),
    ]
    const log = toLog(owned)
    expect(openPublishingOwner(reduceBuild(log), indexLog(log))).toEqual({
      kind: 'finalize-step',
      step: 'release-notes',
      startedSeq,
    })
    expect(decideNext(log, config)).toEqual({
      kind: 'run-finalize-step',
      step: 'release-notes',
      action: { kind: 'agent', skill: 'ab-release-notes' },
    })
    const done = toLog([
      ...owned,
      ev('finalize.step-completed', {
        step: 'release-notes',
        ok: true,
        headSha: C,
      }),
    ])
    expect(decideNext(done, config)).toEqual({
      kind: 'restack',
      trigger: 'verify-entry',
      cycle: seqOf(done, 'finalize.step-completed'),
    })
  })

  test('a target-rewrite raise never suppresses another policy guard for the same phase', () => {
    const exhausted = [
      ...prelude(),
      ...planApproved(),
      ...implementRound(1, 'sha-r1'),
      ...codeReview(1, 'approve'),
      ...verifyRun('types', 1, false),
      ...implementRound(2, 'sha-r2'),
      ...codeReview(2, 'approve'),
      ...verifyRun('types', 2, false),
      ...implementRound(3, 'sha-r3'),
      ...codeReview(3, 'approve'),
      ...verifyRun('types', 3, false),
      rewritten(),
      raise('e1', 'verify:types'),
      answer('e1', 'accept-target'),
      accepted(),
    ]
    expect(decide(exhausted)).toMatchObject({
      kind: 'raise-escalation',
      source: 'policy',
      policyCause: 'verify-failure-limit',
      phase: 'verify:types',
    })
  })
})

// ── Dirty tracked worktree recovery (SPEC §11 policy/dirty-worktree) ─────────

describe('decideNext: answered dirty-worktree escalation', () => {
  /** Sequenced without toLog's synthetic entry restack: these fixtures own
   * their restack facts. */
  const rawDecide = (writes: EventWrite[]): Decision => {
    const clock = steppingClock()
    const log = writes.map(
      (write, index) =>
        ({
          build: BUILD,
          seq: index + 1,
          ts: clock().toISOString(),
          actor: write.actor,
          type: write.type,
          payload: write.payload,
        }) as AbEvent,
    )
    checkIncremental(logIndexReducer, log, { stepwise: false })
    return decideNext(log, config)
  }
  const QUESTION = 'setup modified tracked files outside [[generated]]: src/a.ts'
  const raised = () =>
    ev('escalation.raised', {
      id: 'esc_d',
      phase: 'implement',
      source: 'policy',
      policyCause: 'dirty-worktree',
      question: QUESTION,
    })
  const answered = (resolution: 'guidance' | 'retry', answer = 'commit it') =>
    ev('escalation.answered', { id: 'esc_d', answer, resolution })
  const approved = (): EventWrite[] => [
    ...prelude(),
    ...planApproved(),
    ...implementRound(1, 'sha-r1'),
    ...codeReview(1, 'approve'),
  ]
  const tx = { ...leafTransaction, id: 'rs-dirty', cycle: 1 }
  const recovery = (decision: Decision) => {
    if (decision.kind !== 'run-phase') throw new Error(`unexpected ${decision.kind}`)
    const feedback = decision.feedback
    return {
      phase: decision.phase,
      round: decision.round,
      dirtyRecovery: decision.dirtyRecovery,
      answer: feedback !== undefined && 'guidance' in feedback ? feedback.guidance.answer : '',
    }
  }

  test('with nothing frozen, guidance or retry routes implement at the next round', () => {
    for (const [resolution, answer] of [
      ['guidance', 'commit it'],
      ['retry', 'Retry without guidance.'],
    ] as const) {
      const result = recovery(rawDecide([...approved(), raised(), answered(resolution, answer)]))
      expect(result).toMatchObject({ phase: 'implement', round: 2, dirtyRecovery: 'esc_d' })
      expect(result.answer).toContain('src/a.ts')
      expect(result.answer).toContain(
        resolution === 'retry' ? 'Operator answer: retry.' : 'Operator answer: commit it',
      )
    }
  })

  test('while open, the build waits blocked', () => {
    expect(rawDecide([...approved(), raised()])).toEqual(wait('blocked'))
  })

  test('an unintended frozen restack is superseded first', () => {
    const writes = [...approved(), ev('restack.prepared', tx), raised(), answered('guidance')]
    expect(rawDecide(writes)).toEqual({
      kind: 'supersede-dirty-preparation',
      escalation: 'esc_d',
      attempt: 1,
      cycle: tx.cycle,
      restackId: tx.id,
    })
    const superseded = [
      ...writes,
      ev('reconcile.superseded', {
        attempt: 1,
        cycle: tx.cycle,
        cause: 'dirty-worktree',
        restackId: tx.id,
      }),
    ]
    expect(recovery(rawDecide(superseded))).toMatchObject({ phase: 'implement', round: 2 })
  })

  test('an open epilogue reconcile without intent is superseded at its attempt', () => {
    const writes = [
      ...approved(),
      ...verifyAllPass(1),
      ...finalized(),
      ev('pr.conflicted', { baseSha: 'sha-main-2' }),
      ev('reconcile.started', { attempt: 1, baseSha: 'sha-main-2' }),
      raised(),
      answered('retry', 'Retry without guidance.'),
    ]
    const conflict = writes.findIndex((write) => write.type === 'pr.conflicted') + 1
    expect(rawDecide(writes)).toEqual({
      kind: 'supersede-dirty-preparation',
      escalation: 'esc_d',
      attempt: 1,
      cycle: conflict,
    })
    const superseded = [
      ...writes,
      ev('reconcile.superseded', { attempt: 1, cycle: conflict, cause: 'dirty-worktree' }),
    ]
    expect(recovery(rawDecide(superseded))).toMatchObject({ phase: 'implement', round: 2 })
  })

  test('an intended frozen restack falls through so its candidate settles', () => {
    const writes = [
      ...approved(),
      ev('restack.prepared', tx),
      ev('restack.replayed', { id: tx.id, conflicted: false }),
      ev('restack.publish-intended', { ...tx, headSha: 'e'.repeat(40) }),
      raised(),
      answered('guidance'),
    ]
    expect(rawDecide(writes)).toEqual({ kind: 'restack', trigger: 'verify-entry', cycle: tx.cycle })
  })

  test('the started recovery round reruns with the same feedback until it completes', () => {
    const base = [...approved(), raised(), answered('retry', 'Retry without guidance.')]
    const first = rawDecide(base)
    if (first.kind !== 'run-phase' || first.feedback === undefined) throw new Error('no recovery')
    const started = [...base, ev('implement.started', { round: 2, feedback: first.feedback })]
    expect(rawDecide(started)).toEqual(first)
    const setAside = [
      ...started,
      ev('observation.recorded', {
        id: 'dirty-worktree:esc_d:set-aside',
        kind: 'followup',
        summary: 'set aside',
      }),
    ]
    const rerun = recovery(rawDecide(setAside))
    expect(rerun).toMatchObject({ round: 2, dirtyRecovery: 'esc_d' })
    expect(rerun.answer).toContain('src/a.ts')
    expect(rerun.answer).toContain('ab artifact download "$AB_BUILD" dirty-worktree-esc_d')
    const completed = [
      ...started,
      ev('implement.completed', {
        round: 2,
        commits: { base: 'sha-base', head: 'sha-r2' },
        artifact: { kind: 'implement-notes', rev: 1 },
      }),
    ]
    expect(rawDecide(completed)).toEqual(runPhase('code-review', 2))
  })

  test('a spec revision after the answer suppresses the recovery', () => {
    const writes = [
      ...approved(),
      raised(),
      answered('guidance'),
      ev('escalation.raised', {
        id: 'e_spec',
        phase: 'implement',
        round: 1,
        source: 'agent',
        question: 'spec wrong?',
      }),
      ev('escalation.answered', {
        id: 'e_spec',
        answer: 'Spec updated.',
        resolution: 'revise-spec',
      }),
    ]
    const revised = [
      ...writes,
      ev('spec.revised', { artifact: { kind: 'spec', rev: 1 }, escalation: writes.length - 1 }),
    ]
    expect(rawDecide(revised)).toEqual(runPhase('plan', 2))
  })
})
