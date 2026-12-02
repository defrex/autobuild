import { terminalGuardReducer } from './terminal-guard'
import { buildPriority, leafHoldsSlot } from './dispatch-capacity'
import { leafTransaction, leafRestackLog } from './generators/leaf-restack-log'
/**
 * Reducer seam tests (SPEC §15.5), fixture-driven off the walkthroughs in
 * §15.6. Envelopes are constructed directly — seq by index, ts from a
 * steppingClock — and every fixture write passes `validateEventWrite`, so a
 * fixture that drifts from the vocabulary fails loudly.
 */
import { describe, expect, test } from 'bun:test'
import type { z } from 'zod'
import { DISPATCHER, KERNEL, humanActor, type Actor } from '../events/envelope'
import {
  validateEventWrite,
  allowedActorKinds,
  type AbEvent,
  type EventWrite,
} from '../events/catalog'
import type { eventPayloadSchemas, EventType } from '../events/payloads'
import type { Finding } from '../ontology'
import { steppingClock } from '../testing/fixed'
import { resetsPhaseFailureBudget } from '../processes/phase-failure-budget'
import { checkIncremental } from './incremental-contract'
import { buildReducer, reduceBuild as reduceBuildWhole, type BuildState } from './reducer'

/** Every fixture log reduced here is also held to the incremental contract
 * (every split point, JSON round trip), once per distinct log array. */
const checkedLogs = new WeakSet<AbEvent[]>()
function reduceBuild(events: AbEvent[]): BuildState {
  if (!checkedLogs.has(events)) {
    checkedLogs.add(events)
    checkIncremental(buildReducer, events, { stepwise: false })
  }
  return reduceBuildWhole(events)
}

const BUILD = 'auth-rate-limit'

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
  return writes.map(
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
}

/** Reduce the prefix ending at (and including) the nth event of `type`. */
function stateAfter(log: AbEvent[], type: EventType, nth = 1): BuildState {
  let seen = 0
  for (const event of log) {
    if (event.type === type) {
      seen += 1
      if (seen === nth) return reduceBuild(log.slice(0, event.seq))
    }
  }
  throw new Error(`fixture has no occurrence ${nth} of ${type}`)
}

function finding(id: string, persists: string[] = []): Finding {
  return { id, severity: 'blocking', summary: `finding ${id}`, persists }
}

// ── Fixture segments ─────────────────────────────────────────────────────────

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

function planApproved(): EventWrite[] {
  return [
    ev('plan.started', { round: 1 }),
    ev('plan.completed', { round: 1, artifact: { kind: 'plan', rev: 0 } }),
    ev('plan-review.started', { round: 1 }),
    ev('plan-review.verdict', {
      round: 1,
      verdict: 'approve',
      findings: [],
      artifact: { kind: 'plan-review', rev: 0 },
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
    ev('implement.completed', {
      round,
      commits: { base: 'sha-base', head },
      artifact: { kind: 'implement-notes', rev: round - 1 },
    }),
  ]
}

function codeReview(
  round: number,
  verdict: 'approve' | 'revise',
  findings: Finding[] = [],
): EventWrite[] {
  return [
    ev('code-review.started', { round }),
    ev('code-review.verdict', {
      round,
      verdict,
      findings,
      artifact: { kind: 'code-review', rev: round - 1 },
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

// ── Tests ────────────────────────────────────────────────────────────────────

describe('reduceBuild: empty log', () => {
  test('reduces to queued with zeroed projections', () => {
    const state = reduceBuild([])
    expect(state.status).toBe('queued')
    expect(state.phase).toBeUndefined()
    expect(state.round).toBe(0)
    expect(state.currentPhase).toBeUndefined()
    expect(state.lastCompletedPhase).toBeUndefined()
    expect(state.lastSeq).toBe(0)
    expect(state.lastEvent).toBeUndefined()
    expect(state.specRev).toBeUndefined()
    expect(state.pr).toBeUndefined()
    expect(state.prState).toBeUndefined()
    expect(state.plan).toEqual({ round: 0, approved: false })
    expect(state.implement).toEqual({ round: 0 })
    expect(state.codeReviewApproved).toBe(false)
    expect(state.reviewFindings).toEqual({ planReview: [], codeReview: [] })
    expect(state.verify).toEqual({ maxAttemptSeen: 0, results: [], cycleSince: 0 })
    expect(state.restartSince).toBe(0)
    expect(state.finalizeCompletedSeq).toBe(0)
    expect(state.finalizeSteps).toEqual([])
    expect(state.codeReviewApproval).toBeUndefined()
    expect(state.reconcileAttempts).toBe(0)
    expect(state.openEscalations).toEqual([])
    expect(state.answeredEscalations).toEqual([])
    expect(state.observations).toEqual([])
    expect(state.setupFailures).toEqual([])
    expect(state.setupFailure).toBeUndefined()
    expect(state.pendingCommands).toEqual([])
    expect(state.sessions.open).toMatchObject([])
    expect(state.failures).toEqual({})
  })
})

describe('reduceBuild: durable setup failure', () => {
  test('retains history, projects the current error, and clears it on successful attachment', () => {
    const failed = toLog([
      ev('runner.attached', { instance: 'runner-1', host: 'local' }),
      ev('runner.setup-failed', {
        command: 'bun install',
        attempt: 1,
        exitStatus: 1,
        output: 'missing package.json',
      }),
    ])
    expect(reduceBuild(failed).setupFailure).toEqual({
      command: 'bun install',
      attempt: 1,
      exitStatus: 1,
      output: 'missing package.json',
      seq: 2,
    })

    const recovered = toLog([
      ...failed.map(({ actor, type, payload }) => ({ actor, type, payload }) as EventWrite),
      ev('runner.attached', { instance: 'runner-2', host: 'local', resumedFromSeq: 2 }),
    ])
    expect(reduceBuild(recovered).setupFailures).toHaveLength(1)
    expect(reduceBuild(recovered).setupFailure).toBeUndefined()
  })

  test('a setup-targeted escalation blocks and answers through the ordinary protocol', () => {
    const log = toLog([
      ev('runner.setup-failed', {
        command: 'bun install',
        attempt: 3,
        exitStatus: null,
        output: 'spawn failed',
      }),
      ev('escalation.raised', {
        id: 'esc_setup',
        phase: 'setup',
        source: 'policy',
        policyCause: 'setup-failure-limit',
        question: 'setup still fails',
      }),
      ev('escalation.answered', {
        id: 'esc_setup',
        answer: 'retry after fixing the environment',
        resolution: 'guidance',
      }),
    ])
    const open = stateAfter(log, 'escalation.raised')
    expect(open.status).toBe('blocked')
    expect(open.openEscalations[0]?.policyCause).toBe('setup-failure-limit')
    expect(reduceBuild(log).status).toBe('queued')
    expect(reduceBuild(log).answeredEscalations[0]).toMatchObject({
      phase: 'setup',
      policyCause: 'setup-failure-limit',
    })
  })

  test('a persisted cause-less historical policy raise remains reducible', () => {
    // Deliberately bypass validateEventWrite: current appends require a cause,
    // while replay must retain the pre-field payload shape.
    const legacyRaise = {
      actor: KERNEL,
      type: 'escalation.raised',
      payload: {
        id: 'esc_legacy',
        phase: 'reconcile',
        source: 'policy',
        question: 'legacy no-progress exhaustion',
      },
    } satisfies EventWrite<'escalation.raised'>
    const state = reduceBuild(toLog([legacyRaise]))
    expect(state.openEscalations[0]).toMatchObject({
      id: 'esc_legacy',
      phase: 'reconcile',
      source: 'policy',
    })
    expect(state.openEscalations[0]).not.toHaveProperty('policyCause')
  })

  test('a persisted dispatcher retry answer still replays and re-arms its policy budget', () => {
    // Deliberately bypass validateEventWrite: dispatchers cannot append new
    // answers, but already-persisted envelopes remain authoritative history.
    const legacyAnswer = {
      actor: { kind: 'dispatcher' },
      type: 'escalation.answered',
      payload: { id: 'esc_policy', answer: 'restart retry', resolution: 'retry' },
    } satisfies EventWrite<'escalation.answered'>
    const state = reduceBuild(
      toLog([
        ev('escalation.raised', {
          id: 'esc_policy',
          phase: 'plan',
          round: 2,
          source: 'policy',
          policyCause: 'phase-attempt-limit',
          question: 'plan attempts exhausted',
        }),
        legacyAnswer,
      ]),
    )

    expect(state.openEscalations).toEqual([])
    expect(state.answeredEscalations[0]).toMatchObject({
      id: 'esc_policy',
      answer: 'restart retry',
      resolution: 'retry',
      policyCause: 'phase-attempt-limit',
    })
    expect(resetsPhaseFailureBudget(state.answeredEscalations[0]!, 'plan', 2)).toBe(true)
  })
})

describe('reduceBuild: dispatch recovery and discard', () => {
  test('retains ordered failures and clears discard intent at terminal completion', () => {
    const requested = toLog([
      ev('dispatch.failed', { stage: 'workspace', attempt: 1, error: 'offline' }),
      ev('dispatch.failed', { stage: 'workspace', attempt: 2, error: 'still offline' }),
      ev('build.discard-requested', {}),
    ])
    expect(reduceBuild(requested)).toMatchObject({
      status: 'queued',
      dispatchFailures: [
        { stage: 'workspace', attempt: 1, error: 'offline', seq: 1 },
        { stage: 'workspace', attempt: 2, error: 'still offline', seq: 2 },
      ],
      discardRequest: { seq: 3 },
    })

    const completed = toLog([
      ev('build.discard-requested', {}),
      ev('build.completed', { outcome: 'discarded' }),
    ])
    expect(reduceBuild(completed)).toMatchObject({ status: 'done', outcome: 'discarded' })
    expect(reduceBuild(completed).discardRequest).toBeUndefined()
  })
})

describe('reduceBuild: open sessions carry the stream id (SPEC §9)', () => {
  test('session.started passes the optional stream through; historical logs omit it', () => {
    const streamed = toLog([
      ...prelude(),
      ev('session.started', {
        session: 's_plan',
        role: 'plan',
        runner: 'claude',
        phase: 'plan',
        round: 1,
        stream: 'st_abc',
      }),
    ])
    expect(reduceBuild(streamed).sessions.open).toMatchObject([
      {
        session: 's_plan',
        role: 'plan',
        runner: 'claude',
        model: undefined,
        phase: 'plan',
        round: 1,
        stream: 'st_abc',
        seq: 5,
      },
    ])
    const historical = toLog([
      ...prelude(),
      ev('session.started', {
        session: 's_plan',
        role: 'plan',
        runner: 'claude',
        phase: 'plan',
        round: 1,
      }),
    ])
    expect(reduceBuild(historical).sessions.open[0]?.stream).toBeUndefined()
  })
})

describe('reduceBuild: open sessions carry the effective prompt', () => {
  test('session.started passes the optional prompt through; historical logs omit it', () => {
    const prompted = toLog([
      ...prelude(),
      ev('session.started', {
        session: 's_plan',
        role: 'plan',
        runner: 'codex',
        phase: 'plan',
        round: 1,
        prompt: '$ab-plan Run this skill for the build whose slug is "stop-the-tools".',
      }),
    ])
    expect(reduceBuild(prompted).sessions.open[0]?.prompt).toBe(
      '$ab-plan Run this skill for the build whose slug is "stop-the-tools".',
    )
    const historical = toLog([
      ...prelude(),
      ev('session.started', {
        session: 's_plan',
        role: 'plan',
        runner: 'codex',
        phase: 'plan',
        round: 1,
      }),
    ])
    expect(reduceBuild(historical).sessions.open[0]?.prompt).toBeUndefined()
  })
})

describe('reduceBuild: §15.6 happy path', () => {
  const log = toLog([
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
    ...implementRound(1, 'sha-r1').slice(1), // 13 (completed only; started was 11)
    ...codeReview(1, 'approve'), // 14-15
    ...verifyRun('types', 1, true), // 16-17
    ...verifyRun('unit', 1, true), // 18-19
    ...verifyRun('e2e', 1, true), // 20-21
    ev('finalize.started', {}), // 22
    ev('finalize.completed', {
      pr: { number: 7, url: 'https://github.com/defrex/app/pull/7', headSha: 'sha-r1' },
    }), // 23
    ev('finalize.step-completed', { step: 'release-notes', ok: true }), // 24
    ev('pr.merged', { sha: 'sha-squash' }), // 25
    ev('workspace.released', {}), // 26
    ev('build.completed', { outcome: 'merged' }), // 27
  ])

  test('queued until runner.attached, running after (§15.5)', () => {
    const beforeAttach = stateAfter(log, 'spec.imported')
    expect(beforeAttach.status).toBe('queued')
    expect(beforeAttach.specRev).toBe(0)
    const afterAttach = stateAfter(log, 'runner.attached')
    expect(afterAttach.status).toBe('running')
    expect(afterAttach.phase).toBeUndefined()
    expect(afterAttach.round).toBe(0)
  })

  test('session brackets project into sessions.open', () => {
    const during = stateAfter(log, 'plan.started')
    expect(during.sessions.open).toMatchObject([
      {
        session: 's_plan_1',
        role: 'plan',
        runner: 'claude',
        model: undefined,
        phase: 'plan',
        round: 1,
        seq: 5,
      },
    ])
    const after = stateAfter(log, 'session.ended')
    expect(after.sessions.open).toMatchObject([])
  })

  test('plan loop: started sets currentPhase, terminal moves it to lastCompleted', () => {
    const started = stateAfter(log, 'plan.started')
    expect(started.currentPhase).toEqual({ phase: 'plan', round: 1, seq: 6 })
    expect(started.phase).toBe('plan')
    expect(started.round).toBe(1)

    const completed = stateAfter(log, 'plan.completed')
    expect(completed.currentPhase).toBeUndefined()
    expect(completed.lastCompletedPhase).toEqual({ phase: 'plan', round: 1, seq: 7 })
    expect(completed.phase).toBe('plan') // falls back to lastCompletedPhase
    expect(completed.plan).toEqual({ round: 1, approved: false, artifactRev: 0 })

    const reviewed = stateAfter(log, 'plan-review.verdict')
    expect(reviewed.plan.approved).toBe(true)
    expect(reviewed.reviewFindings.planReview).toEqual([[]])
    expect(reviewed.lastCompletedPhase?.phase).toBe('plan-review')
  })

  test('implement records commits and notes; observation is captured', () => {
    const done = stateAfter(log, 'implement.completed')
    expect(done.implement).toEqual({
      round: 1,
      commits: { base: 'sha-base', head: 'sha-r1' },
      artifactRev: 0,
    })
    expect(done.observations).toEqual([
      { id: 'o_1', kind: 'refactor', summary: 'extract limiter config', files: ['src/auth.ts'] },
    ])
    const reviewed = stateAfter(log, 'code-review.verdict')
    expect(reviewed.codeReviewApproved).toBe(true)
  })

  test('verify steps run in order within attempt 1', () => {
    const duringUnit = stateAfter(log, 'verify.started', 2)
    expect(duringUnit.currentPhase).toEqual({ phase: 'verify:unit', attempt: 1, seq: 18 })
    expect(duringUnit.phase).toBe('verify:unit')
    expect(duringUnit.round).toBe(1) // verify does not reset the loop round
    expect(duringUnit.verify.currentStep).toBe('unit')
    expect(duringUnit.verify.results).toEqual([
      { step: 'types', attempt: 1, outcome: 'pass', report: undefined, seq: 17 },
    ])

    const allDone = stateAfter(log, 'verify.completed', 3)
    expect(allDone.verify.maxAttemptSeen).toBe(1)
    expect(allDone.verify.currentStep).toBeUndefined()
    expect(allDone.verify.results.map((r) => [r.step, r.outcome])).toEqual([
      ['types', 'pass'],
      ['unit', 'pass'],
      ['e2e', 'pass'],
    ])
  })

  test('finalize opens the PR; janitor merges it; build completes done{merged}', () => {
    const finalized = stateAfter(log, 'finalize.completed')
    expect(finalized.pr).toEqual({
      number: 7,
      url: 'https://github.com/defrex/app/pull/7',
      headSha: 'sha-r1',
    })
    expect(finalized.prState).toBe('open')
    expect(finalized.lastCompletedPhase?.phase).toBe('finalize')
    expect(finalized.status).toBe('running')

    const merged = stateAfter(log, 'pr.merged')
    expect(merged.prState).toBe('merged')
    expect(merged.status).toBe('running') // done only after build.completed

    const final = reduceBuild(log)
    expect(final.status).toBe('done')
    expect(final.outcome).toBe('merged')
    expect(final.prState).toBe('merged')
    expect(final.lastSeq).toBe(27)
    expect(final.lastEvent?.type).toBe('build.completed')
    expect(final.openEscalations).toEqual([])
    expect(final.pendingCommands).toEqual([])
  })

  test('post-completion attachment cleanup facts are audit-only and leave the build done', () => {
    const cleanupLog = toLog([
      ...prelude(),
      ev('pr-attachment.designated', {
        artifact: { kind: 'visual:screenshot', rev: 0 },
        filename: 'screenshot.png',
        mediaType: 'image/png',
      }),
      ev('pr-attachment.hosted', {
        designationSeq: 5,
        asset: {
          provider: 'github-release',
          repository: 'acme/review-assets',
          releaseId: 42,
          assetId: 7,
          url: 'https://github.com/acme/review-assets/releases/download/review/screenshot.png',
        },
      }),
      ev('build.completed', { outcome: 'merged' }),
      ev('pr-attachment.reclaim-failed', {
        hostedSeq: 6,
        attempt: 1,
        error: 'temporary timeout',
      }),
      ev('pr-attachment.reclaimed', { hostedSeq: 6 }),
    ])
    const state = reduceBuild(cleanupLog)
    expect(state.status).toBe('done')
    expect(state.outcome).toBe('merged')
    expect(state.phase).toBeUndefined()
    expect(state.failures).toEqual({})
    expect(state.lastEvent?.type).toBe('pr-attachment.reclaimed')
  })
})

describe('reduceBuild: walkthrough A — verify failure routes back (§15.6-A)', () => {
  const report = { kind: 'verify-report:e2e', rev: 0 }
  const log = toLog([
    ...prelude(),
    ...planApproved(),
    ...implementRound(1, 'sha-r1'),
    ...codeReview(1, 'approve'),
    ...verifyRun('types', 1, true),
    ...verifyRun('e2e', 1, false, report),
    ev('implement.started', { round: 2, feedback: { verify: { step: 'e2e', report } } }),
    ev('implement.completed', {
      round: 2,
      commits: { base: 'sha-base', head: 'sha-r2' },
      artifact: { kind: 'implement-notes', rev: 1 },
    }),
    ...codeReview(2, 'approve'),
    ...verifyRun('types', 2, true),
    ...verifyRun('e2e', 2, true),
  ])

  test('the failed step records its report and closes the verify phase', () => {
    const failed = stateAfter(log, 'verify.completed', 2)
    expect(failed.verify.results).toEqual([
      { step: 'types', attempt: 1, outcome: 'pass', report: undefined, seq: 14 },
      { step: 'e2e', attempt: 1, outcome: 'fail', report, seq: 16 },
    ])
    expect(failed.verify.currentStep).toBeUndefined()
    expect(failed.currentPhase).toBeUndefined()
    expect(failed.lastCompletedPhase).toEqual({ phase: 'verify:e2e', attempt: 1, seq: 16 })
    expect(failed.status).toBe('running') // a fail verdict is a fact, not a block
  })

  test('failure re-enters the code loop as implement round 2', () => {
    const reentered = stateAfter(log, 'implement.started', 2)
    expect(reentered.currentPhase).toEqual({ phase: 'implement', round: 2, seq: 17 })
    expect(reentered.round).toBe(2)
    expect(reentered.implement.round).toBe(2)
    // commits still point at round 1's pushed head until round 2 completes (D3)
    expect(reentered.implement.commits).toEqual({ base: 'sha-base', head: 'sha-r1' })
  })

  test('verify re-runs from the FIRST step with attempt 2', () => {
    const rerun = stateAfter(log, 'verify.started', 3)
    expect(rerun.verify.maxAttemptSeen).toBe(2)
    expect(rerun.verify.currentStep).toBe('types')
    expect(rerun.currentPhase?.phase).toBe('verify:types')
    expect(rerun.currentPhase?.attempt).toBe(2)

    const final = reduceBuild(log)
    expect(final.verify.maxAttemptSeen).toBe(2)
    // The current cycle is seq-based, not attempt-based (§15.6-A): the round-2
    // code-review approve moved `cycleSince` past attempt 1's results.
    const currentCycle = final.verify.results.filter((r) => r.seq > final.verify.cycleSince)
    expect(currentCycle.map((r) => [r.step, r.outcome])).toEqual([
      ['types', 'pass'],
      ['e2e', 'pass'],
    ])
    expect(final.verify.results).toHaveLength(4) // history keeps attempt 1
  })
})

describe('reduceBuild: walkthrough B — review stall escalates (§15.6-B)', () => {
  const log = toLog([
    ...prelude(),
    ...planApproved(),
    ...implementRound(1, 'sha-r1'),
    ...codeReview(1, 'revise', [finding('f_1')]),
    ...implementRound(2, 'sha-r2', { findings: ['f_1'] }),
    ...codeReview(2, 'revise', [finding('f_2', ['f_1'])]),
    ...implementRound(3, 'sha-r3', { findings: ['f_2'] }),
    ...codeReview(3, 'revise', [finding('f_3', ['f_2'])]),
    ev(
      'escalation.raised',
      {
        id: 'e_1',
        phase: 'code-review',
        round: 3,
        source: 'stall',
        question: 'Finding f_1 has persisted for 3 rounds — who is right?',
        refs: ['f_1', 'f_2', 'f_3'],
      },
      KERNEL, // stall escalations come from the kernel, not the reviewer (§15.4)
    ),
    ev('escalation.answered', {
      id: 'e_1',
      answer: 'The reviewer is right: validate at the boundary.',
      resolution: 'guidance',
    }),
  ])

  test('three revise rounds accumulate findings with persists chains', () => {
    const stalled = stateAfter(log, 'code-review.verdict', 3)
    expect(stalled.reviewFindings.codeReview).toHaveLength(3)
    expect(stalled.reviewFindings.codeReview[0]?.[0]?.id).toBe('f_1')
    expect(stalled.reviewFindings.codeReview[1]?.[0]?.persists).toEqual(['f_1'])
    expect(stalled.reviewFindings.codeReview[2]?.[0]?.persists).toEqual(['f_2'])
    expect(stalled.codeReviewApproved).toBe(false)
    expect(stalled.status).toBe('running')
  })

  test('escalation.raised{source: stall} blocks the build', () => {
    const blocked = stateAfter(log, 'escalation.raised')
    expect(blocked.status).toBe('blocked')
    expect(blocked.openEscalations).toEqual([
      {
        id: 'e_1',
        phase: 'code-review',
        round: 3,
        source: 'stall',
        question: 'Finding f_1 has persisted for 3 rounds — who is right?',
        refs: ['f_1', 'f_2', 'f_3'],
        seq: 21,
      },
    ])
  })

  test('escalation.answered{guidance} unblocks with the resolution recorded', () => {
    const answered = reduceBuild(log)
    expect(answered.status).toBe('running')
    expect(answered.openEscalations).toEqual([])
    expect(answered.answeredEscalations).toHaveLength(1)
    expect(answered.answeredEscalations[0]).toMatchObject({
      id: 'e_1',
      resolution: 'guidance',
      answer: 'The reviewer is right: validate at the boundary.',
      phase: 'code-review',
      round: 3,
      seq: 21,
      answeredSeq: 22,
    })
  })
})

describe('reduceBuild: walkthrough C — sandbox death and resume (§15.6-C)', () => {
  const deadEnd: EventWrite[] = [
    ...prelude(),
    ...planApproved(),
    ...implementRound(1, 'sha-r1'),
    ...codeReview(1, 'revise', [finding('f_1')]),
    ev('session.started', {
      session: 's_impl_2',
      role: 'implement',
      runner: 'claude',
      phase: 'implement',
      round: 2,
    }),
    ev('implement.started', { round: 2, feedback: { findings: ['f_1'] } }),
    // …sandbox dies here: no terminal event, no session.ended
  ]
  const deadLog = toLog(deadEnd)
  const deadSeq = deadLog.length

  test('log ending at implement.started r2 exposes the phase to re-run', () => {
    const state = reduceBuild(deadLog)
    expect(state.status).toBe('running') // liveness is lease columns, not events (§15.2.6)
    expect(state.currentPhase).toEqual({ phase: 'implement', round: 2, seq: deadSeq })
    expect(state.phase).toBe('implement')
    expect(state.round).toBe(2)
    // Legacy orphan-only logs remain readable and visibly open until a future
    // runner records explicit reclamation.
    expect(state.sessions.open.map((s) => s.session)).toEqual(['s_impl_2'])
    // Resume anchor (D3): round 1's pushed head is where the fresh sandbox fetches.
    expect(state.implement.commits).toEqual({ base: 'sha-base', head: 'sha-r1' })
    expect(state.lastSeq).toBe(deadSeq)
  })

  test('a fresh sandbox re-attaches and re-runs the phase from its start', () => {
    const resumed = toLog([
      ...deadEnd,
      ev('workspace.provisioned', {
        provider: 'sandbox',
        ref: 'sb-2',
        branch: 'ab/auth-rate-limit',
        base: { source: 'existing', sha: 'sha-r1' },
      }),
      ev('session.ended', {
        session: 's_impl_2',
        outcome: 'reclaimed',
        reclaimedBy: { instance: 'runner-2', resumedFromSeq: deadSeq },
      }),
      ev('runner.attached', {
        instance: 'runner-2',
        host: 'sandbox-2',
        resumedFromSeq: deadSeq,
      }),
      ev('session.started', {
        session: 's_impl_3',
        role: 'implement',
        runner: 'claude',
        phase: 'implement',
        round: 2,
      }),
      ev('implement.completed', {
        round: 2,
        commits: { base: 'sha-base', head: 'sha-r2' },
        artifact: { kind: 'implement-notes', rev: 1 },
      }),
    ])
    const state = reduceBuild(resumed)
    expect(state.status).toBe('running')
    expect(state.currentPhase).toBeUndefined()
    expect(state.lastCompletedPhase?.phase).toBe('implement')
    expect(state.lastCompletedPhase?.round).toBe(2)
    expect(state.implement.commits).toEqual({ base: 'sha-base', head: 'sha-r2' })
    expect(state.implement.artifactRev).toBe(1)
    // Reclamation closes the orphan; only the rerun can still be alive.
    expect(state.sessions.open.map((s) => s.session)).toEqual(['s_impl_3'])
  })

  test('unmatched and repeated reclaimed endings remain total', () => {
    const endings: EventWrite[] = [
      ev('session.ended', {
        session: 'missing',
        outcome: 'reclaimed',
        reclaimedBy: { instance: 'runner-2', resumedFromSeq: deadSeq },
      }),
      ev('session.ended', {
        session: 's_impl_2',
        outcome: 'reclaimed',
        reclaimedBy: { instance: 'runner-2', resumedFromSeq: deadSeq },
      }),
      ev('session.ended', {
        session: 's_impl_2',
        outcome: 'reclaimed',
        reclaimedBy: { instance: 'runner-3', resumedFromSeq: deadSeq + 1 },
      }),
    ]
    expect(reduceBuild(toLog([...deadEnd, ...endings])).sessions.open).toMatchObject([])
  })
})

describe('reduceBuild: pause/resume and the paused+blocked overlap (§15.5)', () => {
  const log = toLog([
    ...prelude(),
    ev('escalation.raised', {
      id: 'e_1',
      phase: 'plan',
      round: 1,
      source: 'agent',
      question: 'Is backwards compatibility in scope?',
    }),
    ev('build.pause-requested', { reason: 'investigating' }),
    ev('build.paused', {}),
    ev('build.resume-requested', {}),
    ev('build.resumed', {}),
    ev('escalation.answered', { id: 'e_1', answer: 'No.', resolution: 'guidance' }),
    ev('build.pause-requested', {}),
    ev('build.paused', {}),
    ev('build.resumed', {}),
  ])

  test('pause request is pending until the kernel acknowledges', () => {
    const requested = stateAfter(log, 'build.pause-requested')
    expect(requested.status).toBe('blocked') // request alone changes nothing
    expect(requested.pendingCommands).toEqual([
      { command: 'pause', seq: 6, reason: 'investigating', actor: humanActor('aron') },
    ])
    const paused = stateAfter(log, 'build.paused')
    expect(paused.pendingCommands).toEqual([])
  })

  test('paused wins over blocked while both hold; unpausing re-reports blocked', () => {
    const blocked = stateAfter(log, 'escalation.raised')
    expect(blocked.status).toBe('blocked')

    // Overlap: escalation still open AND build.paused — paused takes precedence,
    // and the escalation is not lost.
    const paused = stateAfter(log, 'build.paused')
    expect(paused.status).toBe('paused')
    expect(paused.openEscalations).toHaveLength(1)

    const resumed = stateAfter(log, 'build.resumed')
    expect(resumed.status).toBe('blocked') // still blocked: escalation unanswered

    const answered = stateAfter(log, 'escalation.answered')
    expect(answered.status).toBe('running')
  })

  test('a plain pause/resume cycle with no escalation returns to running', () => {
    const paused = stateAfter(log, 'build.paused', 2)
    expect(paused.status).toBe('paused')
    const resumed = stateAfter(log, 'build.resumed', 2)
    expect(resumed.status).toBe('running')
    expect(resumed.pendingCommands).toEqual([])
  })

  test('an opposing request expires earlier pending requests (last command wins, §15.2.7)', () => {
    // Regression: a resume-request retained from before a pause used to
    // survive as pending and later be acknowledged AGAINST the pause — the
    // stale command resurrecting. A request now supersedes every earlier
    // pending request of the opposing kind.
    const staleResume = toLog([
      ...prelude(),
      ev('build.resume-requested', {}), // while running — retained…
      ev('build.pause-requested', {}), // …until the opposing request expires it
    ])
    const state = reduceBuild(staleResume)
    expect(state.pendingCommands.map((c) => c.command)).toEqual(['pause'])

    const stalePause = toLog([
      ...prelude(),
      ev('build.pause-requested', {}),
      ev('build.paused', {}),
      ev('build.pause-requested', {}), // duplicate while paused — never acked…
      ev('build.resume-requested', {}), // …expired by the opposing request
    ])
    expect(reduceBuild(stalePause).pendingCommands.map((c) => c.command)).toEqual(['resume'])
  })
})

describe('reduceBuild: native auto-merge intent and application facts', () => {
  const log = toLog([
    ...prelude(),
    ev('build.auto-merge-requested', {}), // seq 5
    ev('pr.auto-merge-enabled', { commandSeq: 5 }), // seq 6
    ev('build.auto-merge-cancelled', {}), // seq 7
    // A late acknowledgement of the superseded enable must not rewrite the
    // latest human intent. It remains visibly stale until disable lands.
    ev('pr.auto-merge-enabled', { commandSeq: 5 }), // seq 8
    ev('pr.auto-merge-disabled', { commandSeq: 7 }), // seq 9
    ev('build.auto-merge-requested', {}), // seq 10 — latest command wins
  ])

  test('request and cancellation retain desired state and their command seq', () => {
    expect(stateAfter(log, 'build.auto-merge-requested').autoMerge).toEqual({
      requested: true,
      commandSeq: 5,
    })
    expect(stateAfter(log, 'build.auto-merge-cancelled').autoMerge).toEqual({
      requested: false,
      commandSeq: 7,
      applied: { enabled: true, commandSeq: 5 },
    })
  })

  test('matching enable/disable facts acknowledge exactly one command', () => {
    expect(stateAfter(log, 'pr.auto-merge-enabled').autoMerge).toEqual({
      requested: true,
      commandSeq: 5,
      applied: { enabled: true, commandSeq: 5 },
    })
    expect(stateAfter(log, 'pr.auto-merge-disabled').autoMerge).toEqual({
      requested: false,
      commandSeq: 7,
      applied: { enabled: false, commandSeq: 7 },
    })
  })

  test('a stale application fact never erases a newer command', () => {
    const stale = stateAfter(log, 'pr.auto-merge-enabled', 2).autoMerge
    expect(stale.requested).toBe(false)
    expect(stale.commandSeq).toBe(7)
    expect(stale.applied).toEqual({ enabled: true, commandSeq: 5 })
  })

  test('latest human command wins without fabricating a forge acknowledgement', () => {
    expect(reduceBuild(log).autoMerge).toEqual({
      requested: true,
      commandSeq: 10,
      applied: { enabled: false, commandSeq: 7 },
    })
  })

  test('commands are human-only and application commandSeq is positive', () => {
    expect(() =>
      validateEventWrite({ actor: KERNEL, type: 'build.auto-merge-requested', payload: {} }),
    ).toThrow(/actor kind "kernel" may not emit/)
    expect(() =>
      validateEventWrite({
        actor: KERNEL,
        type: 'pr.auto-merge-enabled',
        payload: { commandSeq: 0 },
      }),
    ).toThrow(/invalid payload/)
  })

  test('a per-build command preserves the previous fan-out provenance', () => {
    const log = toLog([
      ...prelude(),
      // A fan-out command carrying the default fact it answered.
      ev('build.auto-merge-requested', { defaultSeq: 7 }), // seq 5
      // A later per-build cancel with no provenance: it must NOT clear the
      // marker, or the next tick would re-fan this override.
      ev('build.auto-merge-cancelled', {}), // seq 6
    ])
    expect(stateAfter(log, 'build.auto-merge-cancelled').autoMerge.defaultSeq).toBe(7)
    expect(reduceBuild(log).autoMerge.defaultSeq).toBe(7)
  })

  test('a fan-out command advances the provenance', () => {
    const log = toLog([
      ...prelude(),
      ev('build.auto-merge-requested', { defaultSeq: 3 }), // seq 5
      ev('build.auto-merge-cancelled', { defaultSeq: 9 }), // seq 6
    ])
    expect(reduceBuild(log).autoMerge.defaultSeq).toBe(9)
  })

  test('a no-op observation advances provenance without touching the command', () => {
    const log = toLog([
      ...prelude(),
      ev('build.auto-merge-default-observed', { defaultSeq: 5 }), // seq 5
    ])
    expect(reduceBuild(log).autoMerge).toEqual({ requested: false, defaultSeq: 5 })
    // A stale observation never lowers the cursor.
    expect(
      reduceBuild(
        toLog([
          ...prelude(),
          ev('build.auto-merge-default-observed', { defaultSeq: 5 }),
          ev('build.auto-merge-default-observed', { defaultSeq: 2 }),
        ]),
      ).autoMerge.defaultSeq,
    ).toBe(5)
  })
})

describe('reduceBuild: abort — accepted intent vs acknowledged (D2)', () => {
  const explicitLog = toLog([
    ...prelude(),
    ev('build.abort-requested', { reason: 'wrong ticket' }),
    ev('build.aborted', {}),
  ])
  const escalationLog = toLog([
    ...prelude(),
    ev('build.pause-requested', { reason: 'older hold' }),
    ev('escalation.raised', {
      id: 'e_abort',
      phase: 'plan',
      source: 'agent',
      question: 'Continue with the wrong ticket?',
    }),
    ev('escalation.answered', {
      id: 'e_abort',
      answer: 'Abort this build.',
      resolution: 'abort',
    }),
    ev('build.aborted', {}),
  ])

  test('explicit and escalation-based aborts expose equivalent pending intent', () => {
    const explicit = stateAfter(explicitLog, 'build.abort-requested')
    expect(explicit.status).toBe('running')
    expect(explicit.pendingCommands).toEqual([
      { command: 'abort', seq: 5, reason: 'wrong ticket', actor: humanActor('aron') },
    ])

    const escalation = stateAfter(escalationLog, 'escalation.answered')
    expect(escalation.status).toBe('running')
    expect(escalation.pendingCommands).toEqual([
      { command: 'pause', seq: 5, reason: 'older hold', actor: humanActor('aron') },
      { command: 'abort', seq: 7, reason: 'Abort this build.', actor: humanActor('aron') },
    ])
    expect(escalation.pendingCommands.filter((command) => command.command === 'abort')).toEqual([
      {
        command: 'abort',
        seq: 7,
        reason: 'Abort this build.',
        actor: humanActor('aron'),
      },
    ])
    expect(escalation.pendingCommands.at(-1)?.command).toBe(explicit.pendingCommands[0]?.command)
    expect(escalation.pendingCommands.at(-1)?.actor).toEqual(explicit.pendingCommands[0]?.actor)
  })

  test('only an answer matched to an open escalation creates abort intent', () => {
    const state = reduceBuild(
      toLog([
        ...prelude(),
        ev('escalation.answered', {
          id: 'unknown',
          answer: 'Abort this build.',
          resolution: 'abort',
        }),
      ]),
    )
    expect(state.pendingCommands).toEqual([])
    expect(state.status).toBe('running')
  })

  test('build.aborted acknowledges either pathway and clears all pending abort intent', () => {
    for (const log of [explicitLog, escalationLog]) {
      const aborted = reduceBuild(log)
      expect(aborted.status).toBe('aborted')
      expect(aborted.pendingCommands.some((command) => command.command === 'abort')).toBe(false)
    }
  })

  test('terminal statuses: latest wins in either order (§15.5)', () => {
    const abortedLast = reduceBuild(
      toLog([...prelude(), ev('build.completed', { outcome: 'merged' }), ev('build.aborted', {})]),
    )
    expect(abortedLast.status).toBe('aborted')

    const doneLast = reduceBuild(
      toLog([
        ...prelude(),
        ev('build.aborted', {}),
        ev('build.completed', { outcome: 'abandoned' }),
      ]),
    )
    expect(doneLast.status).toBe('done')
    expect(doneLast.outcome).toBe('abandoned')
  })

  test('terminal wins over paused and blocked', () => {
    const state = reduceBuild(
      toLog([
        ...prelude(),
        ev('escalation.raised', { id: 'e_1', phase: 'plan', source: 'agent', question: 'q?' }),
        ev('build.paused', {}),
        ev('build.aborted', {}),
      ]),
    )
    expect(state.status).toBe('aborted')
  })

  // #1387: the first `build.aborted` closes every escalation open when the
  // abort is accepted, unanswered, and ends the janitor failure episode.
  const raise = (id: string, source: 'agent' | 'policy' = 'agent') =>
    ev('escalation.raised', {
      id,
      phase: 'implement',
      source,
      question: `${id}?`,
      ...(source === 'policy' ? { policyCause: 'execution-no-progress' as const } : {}),
    })
  const janitorFailed = (firstFailureAt: string, attempt: number) =>
    ev('build.janitor-attempt-failed', {
      firstFailureAt,
      attempt,
      message: 'forge unavailable',
      nextAttemptAt: '2026-07-16T00:00:00.000Z',
    })
  const janitorEscalated = (firstFailureAt: string, operation: string) =>
    ev('build.janitor-escalated', {
      id: `janitor:${firstFailureAt}`,
      operation,
      message: 'forge unavailable',
      attempt: 3,
      firstFailureAt,
      question: `Janitor ${operation} has failed.`,
    })
  const A = '2026-07-15T12:00:00.000Z'
  const B = '2026-07-15T14:00:00.000Z'
  const ids = (state: BuildState) => state.openEscalations.map((open) => open.id)
  const abandoned = ev('build.completed', { outcome: 'abandoned' })

  test('the first abort closes every open escalation unanswered and ends the janitor episode', () => {
    const accepted = [
      ...prelude(),
      janitorFailed(A, 1),
      janitorEscalated(A, 'PR check'),
      raise('e1'),
      raise('e2', 'policy'),
      ev('build.abort-requested', {}),
      ev('build.aborted', {}),
    ]
    const aborted = reduceBuild(toLog(accepted))
    expect(aborted.status).toBe('aborted')
    expect(aborted.openEscalations).toEqual([])
    expect(aborted.answeredEscalations).toEqual([])
    expect(aborted.janitor).toBeUndefined()
    const done = reduceBuild(toLog([...accepted, abandoned]))
    expect(done.status).toBe('done')
    expect(done.openEscalations).toEqual([])

    // A cleanup failure after the abort is a new episode under a new id.
    const cleanup = [
      ...accepted,
      janitorFailed(B, 1),
      janitorEscalated(B, 'abort cleanup'),
      abandoned,
    ]
    const failing = reduceBuild(toLog(cleanup))
    expect(ids(failing)).toEqual([`janitor:${B}`])
    expect(failing.janitor?.firstFailureAt).toBe(B)
    expect(failing.status).toBe('done')
    const recovered = reduceBuild(toLog([...cleanup, ev('build.janitor-recovered', {})]))
    expect(recovered.openEscalations).toEqual([])
  })

  test('a repeated or post-completion abort closes nothing raised after the first terminal', () => {
    const retried = reduceBuild(
      toLog([
        ...prelude(),
        ev('build.aborted', {}),
        raise('e3'),
        ev('build.aborted', {}),
        abandoned,
      ]),
    )
    expect(ids(retried)).toEqual(['e3'])
    const audited = reduceBuild(
      toLog([
        ...prelude(),
        ev('build.completed', { outcome: 'merged' }),
        raise('audit'),
        ev('build.aborted', {}),
      ]),
    )
    expect(ids(audited)).toEqual(['audit'])
  })

  test('an answer racing the abort neither reopens nor double-closes', () => {
    const answeredFirst = reduceBuild(
      toLog([
        ...prelude(),
        raise('e1'),
        ev('build.abort-requested', {}),
        ev('escalation.answered', { id: 'e1', answer: 'go on', resolution: 'guidance' }),
        ev('build.aborted', {}),
      ]),
    )
    expect(answeredFirst.openEscalations).toEqual([])
    expect(answeredFirst.answeredEscalations.map((e) => [e.id, e.resolution])).toEqual([
      ['e1', 'guidance'],
    ])
    const answeredAfter = reduceBuild(
      toLog([
        ...prelude(),
        raise('e1'),
        ev('build.aborted', {}),
        ev('escalation.answered', { id: 'e1', answer: 'Abort.', resolution: 'abort' }),
      ]),
    )
    expect(answeredAfter.openEscalations).toEqual([])
    expect(answeredAfter.answeredEscalations).toEqual([])
    expect(answeredAfter.pendingCommands).toEqual([])
  })

  test('an abort through an answer closes the other open escalations too', () => {
    const state = reduceBuild(
      toLog([
        ...prelude(),
        raise('e2'),
        raise('e_abort'),
        ev('escalation.answered', { id: 'e_abort', answer: 'Abort.', resolution: 'abort' }),
        ev('build.aborted', {}),
      ]),
    )
    expect(state.openEscalations).toEqual([])
    expect(state.answeredEscalations.map((e) => e.id)).toEqual(['e_abort'])
  })
})

describe('reduceBuild: spec revision (§6.3)', () => {
  test('unfinished reconcile survives a revision and clears only on completion', () => {
    const writes: EventWrite[] = [
      ...prelude(),
      ev('reconcile.started', { attempt: 3, baseSha: 'frozen-target' }),
      ev('escalation.raised', {
        id: 'replay',
        phase: 'reconcile',
        source: 'agent',
        question: 'Revise?',
      }),
      ev('escalation.answered', { id: 'replay', answer: 'Revised', resolution: 'revise-spec' }),
      ev('spec.revised', { artifact: { kind: 'spec', rev: 1 }, escalation: 6 }),
    ]
    expect(reduceBuild(toLog(writes)).currentPhase).toEqual({
      phase: 'reconcile',
      attempt: 3,
      seq: 5,
    })
    writes.push(
      ev('reconcile.completed', {
        mergeCommit: 'resolved',
        artifact: { kind: 'reconcile-notes', rev: 0 },
      }),
    )
    const completed = reduceBuild(toLog(writes))
    expect(completed.currentPhase).toBeUndefined()
    expect(completed.specRev).toBe(1)
    expect(completed.restartSince).toBe(8)
  })

  const log = toLog([
    ...prelude(), // spec.imported rev 0
    ev('plan.started', { round: 1 }),
    ev('escalation.raised', {
      id: 'e_1',
      phase: 'plan',
      round: 1,
      source: 'agent',
      question: 'The spec assumes an endpoint that does not exist.',
    }),
    ev('escalation.answered', {
      id: 'e_1',
      answer: 'Right — spec updated to use the sessions endpoint.',
      resolution: 'revise-spec',
      artifact: { kind: 'spec', rev: 1 },
    }),
    ev('spec.revised', { artifact: { kind: 'spec', rev: 1 }, escalation: 6 }),
    ev('plan.started', { round: 2 }), // build restarts from plan
  ])

  test('spec.revised bumps specRev and the resolution routes revise-spec', () => {
    expect(stateAfter(log, 'spec.imported').specRev).toBe(0)
    const revised = stateAfter(log, 'spec.revised')
    expect(revised.specRev).toBe(1)
    expect(revised.answeredEscalations[0]?.resolution).toBe('revise-spec')
    expect(revised.answeredEscalations[0]?.artifact).toEqual({ kind: 'spec', rev: 1 })
    const restarted = reduceBuild(log)
    expect(restarted.currentPhase).toEqual({ phase: 'plan', round: 2, seq: 9 })
    expect(restarted.status).toBe('running')
  })
})

describe('reduceBuild: multiple escalations, out-of-order answers', () => {
  const log = toLog([
    ...prelude(),
    ev('escalation.raised', { id: 'e_1', phase: 'plan', source: 'agent', question: 'first?' }),
    ev('escalation.raised', {
      id: 'e_2',
      phase: 'plan',
      source: 'policy',
      policyCause: 'phase-attempt-limit',
      question: 'second?',
    }),
    ev('escalation.answered', { id: 'e_9', answer: 'stray', resolution: 'guidance' }), // no match: ignored
    ev('escalation.answered', { id: 'e_2', answer: 'B', resolution: 'dismiss-finding' }),
    ev('escalation.answered', { id: 'e_1', answer: 'A', resolution: 'guidance' }),
  ])

  test('blocked while ANY escalation is open; answers match by id', () => {
    const bothOpen = stateAfter(log, 'escalation.raised', 2)
    expect(bothOpen.status).toBe('blocked')
    expect(bothOpen.openEscalations.map((e) => e.id)).toEqual(['e_1', 'e_2'])

    const strayAnswered = stateAfter(log, 'escalation.answered', 1)
    expect(strayAnswered.openEscalations).toHaveLength(2) // unknown id ignored, still total
    expect(strayAnswered.answeredEscalations).toHaveLength(0)

    const secondAnswered = stateAfter(log, 'escalation.answered', 2)
    expect(secondAnswered.status).toBe('blocked') // e_1 still open
    expect(secondAnswered.openEscalations.map((e) => e.id)).toEqual(['e_1'])
    expect(secondAnswered.answeredEscalations.map((e) => e.id)).toEqual(['e_2'])

    const allAnswered = reduceBuild(log)
    expect(allAnswered.status).toBe('running')
    expect(allAnswered.openEscalations).toEqual([])
    expect(allAnswered.answeredEscalations.map((e) => [e.id, e.resolution])).toEqual([
      ['e_2', 'dismiss-finding'],
      ['e_1', 'guidance'],
    ])
  })
})

describe('reduceBuild: reconcile cycle (§15.7)', () => {
  const log = toLog([
    ...prelude(),
    ...planApproved(),
    ...implementRound(1, 'sha-r1'),
    ...codeReview(1, 'approve'),
    ...verifyRun('types', 1, true),
    ev('finalize.started', {}),
    ev('finalize.completed', {
      pr: { number: 9, url: 'https://github.com/defrex/app/pull/9', headSha: 'sha-r1' },
    }),
    ev('pr.conflicted', { baseSha: 'sha-main-2' }),
    ev('reconcile.started', { attempt: 1, baseSha: 'sha-main-2' }),
    ev('reconcile.completed', {
      mergeCommit: 'sha-mc-1',
      artifact: { kind: 'reconcile-notes', rev: 0 },
    }),
    ...verifyRun('types', 2, true), // reconcile changed code: full verify re-run
    ev('pr.conflicted', { baseSha: 'sha-main-3' }),
    ev('reconcile.started', { attempt: 2, baseSha: 'sha-main-3' }),
    ev('reconcile.completed', {
      mergeCommit: 'sha-mc-2',
      artifact: { kind: 'reconcile-notes', rev: 1 },
    }),
    ...verifyRun('types', 3, true),
    ev('pr.merged', { sha: 'sha-squash' }),
    ev('build.completed', { outcome: 'merged' }),
  ])

  test('pr.conflicted holds until reconcile.completed returns the PR to open', () => {
    const conflicted = stateAfter(log, 'pr.conflicted')
    expect(conflicted.prState).toBe('conflicted')
    expect(conflicted.status).toBe('running') // a conflict is work, not a block

    const reconciling = stateAfter(log, 'reconcile.started')
    expect(reconciling.prState).toBe('conflicted')
    expect(reconciling.currentPhase).toEqual({ phase: 'reconcile', attempt: 1, seq: 18 })
    expect(reconciling.reconcileAttempts).toBe(1)

    const reconciled = stateAfter(log, 'reconcile.completed')
    expect(reconciled.prState).toBe('open')
    expect(reconciled.currentPhase).toBeUndefined()
    expect(reconciled.lastCompletedPhase).toEqual({
      phase: 'reconcile',
      attempt: 1,
      seq: 19,
    })
  })

  test('repeat conflicts preserve occurrence identity and count attempts; the cycle ends merged', () => {
    const secondStarted = stateAfter(log, 'reconcile.started', 2)
    const occurrenceIdentity = {
      phase: secondStarted.currentPhase?.phase,
      attempt: secondStarted.currentPhase?.attempt,
    }
    expect(occurrenceIdentity).toEqual({ phase: 'reconcile', attempt: 2 })
    expect(secondStarted.currentPhase?.seq).toBe(23)
    expect(secondStarted.reconcileAttempts).toBe(2)

    const second = stateAfter(log, 'reconcile.completed', 2)
    expect(second.currentPhase).toBeUndefined()
    expect({
      phase: second.lastCompletedPhase?.phase,
      attempt: second.lastCompletedPhase?.attempt,
    }).toEqual(occurrenceIdentity)
    expect(second.lastCompletedPhase?.seq).toBe(24)
    expect(second.reconcileAttempts).toBe(2)
    expect(second.prState).toBe('open')

    const final = reduceBuild(log)
    expect(final.prState).toBe('merged')
    expect(final.status).toBe('done')
    expect(final.outcome).toBe('merged')
    expect(final.verify.maxAttemptSeen).toBe(3)
  })
})

describe('reduceBuild: review approval tracks the latest verdict', () => {
  test('plan: revise then approve on the revised rev', () => {
    const log = toLog([
      ...prelude(),
      ev('plan.started', { round: 1 }),
      ev('plan.completed', { round: 1, artifact: { kind: 'plan', rev: 0 } }),
      ev('plan-review.started', { round: 1 }),
      ev('plan-review.verdict', {
        round: 1,
        verdict: 'revise',
        findings: [finding('f_1')],
        artifact: { kind: 'plan-review', rev: 0 },
      }),
      ev('plan.started', { round: 2 }),
      ev('plan.completed', { round: 2, artifact: { kind: 'plan', rev: 1 } }),
      ev('plan-review.started', { round: 2 }),
      ev('plan-review.verdict', {
        round: 2,
        verdict: 'approve',
        findings: [],
        artifact: { kind: 'plan-review', rev: 1 },
      }),
    ])
    const afterRevise = stateAfter(log, 'plan-review.verdict', 1)
    expect(afterRevise.plan.approved).toBe(false)
    expect(afterRevise.reviewFindings.planReview).toEqual([[finding('f_1')]])

    const afterApprove = reduceBuild(log)
    expect(afterApprove.plan).toEqual({
      round: 2,
      approved: true,
      artifactRev: 1,
      approval: { seq: 12, round: 2 },
    })
    expect(afterApprove.reviewFindings.planReview).toEqual([[finding('f_1')], []])
  })

  test('a verdict of escalate is not approval', () => {
    const log = toLog([
      ...prelude(),
      ev('plan.started', { round: 1 }),
      ev('plan.completed', { round: 1, artifact: { kind: 'plan', rev: 0 } }),
      ev('plan-review.started', { round: 1 }),
      ev('plan-review.verdict', {
        round: 1,
        verdict: 'escalate',
        findings: [],
        artifact: { kind: 'plan-review', rev: 0 },
        reason: 'spec conflict',
      }),
    ])
    expect(reduceBuild(log).plan.approved).toBe(false)
  })
})

describe('reduceBuild: phase.failed tally (§8.4 retry policy input)', () => {
  const log = toLog([
    ...prelude(),
    ev('plan.started', { round: 1 }),
    ev('phase.failed', {
      phase: 'plan',
      round: 1,
      attempt: 1,
      error: 'no-terminal',
      willRetry: true,
    }),
    ev('phase.failed', {
      phase: 'plan',
      round: 1,
      attempt: 2,
      error: 'no-terminal',
      willRetry: false,
    }),
    ev('phase.failed', {
      phase: 'verify:e2e',
      attempt: 1,
      error: 'store unreachable',
      willRetry: true,
    }),
  ])

  test('failures tally per phase, including verify steps', () => {
    const state = reduceBuild(log)
    expect(state.failures).toEqual({ plan: 2, 'verify:e2e': 1 })
  })

  test('a failed phase stays started-not-completed — it is what re-runs', () => {
    const state = stateAfter(log, 'phase.failed', 2)
    expect(state.currentPhase).toEqual({ phase: 'plan', round: 1, seq: 5 })
    expect(state.status).toBe('running')
  })
})

// ── The dashboard's read model (step 1: the seven additive projections) ───────
//
// These fields exist so a display can ask "will the engine re-run this?" and
// get the same answer the engine gives. The full-log booleans beside them
// (`plan.approved`, `codeReviewApproved`, `prState`) stay exactly as they were
// — the engine and the janitor route on them.

describe('reduceBuild: restartSince', () => {
  test('0 with no spec.revised; the latest spec.revised seq otherwise', () => {
    expect(reduceBuild(toLog(prelude())).restartSince).toBe(0)

    const log = toLog([
      ...prelude(),
      ev('escalation.raised', {
        id: 'e_1',
        phase: 'code-review',
        source: 'policy',
        policyCause: 'review-round-limit',
        question: 'stuck',
      }),
      ev('escalation.answered', { id: 'e_1', answer: 'respec', resolution: 'revise-spec' }),
      ev('spec.revised', { artifact: { kind: 'spec', rev: 1 }, escalation: 5 }),
    ])
    const state = reduceBuild(log)
    expect(state.restartSince).toBe(7)
    expect(state.specRev).toBe(1)
  })
})

describe('reduceBuild: standing approvals carry seq and round', () => {
  test('plan.approval and codeReviewApproval mirror their booleans in both directions', () => {
    const log = toLog([
      ...prelude(),
      ...planApproved(),
      ...implementRound(1, 'sha-r1'),
      ...codeReview(1, 'approve'),
    ])

    const planned = stateAfter(log, 'plan-review.verdict')
    expect(planned.plan.approved).toBe(true)
    expect(planned.plan.approval).toEqual({ seq: 8, round: 1 })

    const reviewed = reduceBuild(log)
    expect(reviewed.codeReviewApproved).toBe(true)
    expect(reviewed.codeReviewApproval).toEqual({ seq: 12, round: 1 })
  })

  test('a revise verdict clears the standing approval — approval !== undefined ⇔ approved', () => {
    const log = toLog([
      ...prelude(),
      ...planApproved(),
      ...implementRound(1, 'sha-r1'),
      ...codeReview(1, 'approve'),
      ...implementRound(2, 'sha-r2'),
      ...codeReview(2, 'revise', [finding('f_1')]),
    ])
    const state = reduceBuild(log)
    expect(state.codeReviewApproved).toBe(false)
    expect(state.codeReviewApproval).toBeUndefined()
  })

  test('an escalate verdict clears the standing approval too', () => {
    const log = toLog([
      ...prelude(),
      ev('plan.started', { round: 1 }),
      ev('plan.completed', { round: 1, artifact: { kind: 'plan', rev: 0 } }),
      ev('plan-review.started', { round: 1 }),
      ev('plan-review.verdict', {
        round: 1,
        verdict: 'escalate',
        findings: [],
        reason: 'spec is ambiguous',
        artifact: { kind: 'plan-review', rev: 0 },
      }),
    ])
    const state = reduceBuild(log)
    expect(state.plan.approved).toBe(false)
    expect(state.plan.approval).toBeUndefined()
  })
})

describe('reduceBuild: finalize projections', () => {
  const finalize = (): EventWrite[] => [
    ev('finalize.started', {}),
    ev('finalize.completed', {
      pr: { number: 7, url: 'https://github.com/defrex/app/pull/7', headSha: 'sha-r1' },
    }),
  ]

  test('finalizeCompletedSeq is 0 without one, the event seq otherwise', () => {
    expect(reduceBuild(toLog(prelude())).finalizeCompletedSeq).toBe(0)
    const log = toLog([...prelude(), ...finalize()])
    const state = reduceBuild(log)
    expect(state.finalizeCompletedSeq).toBe(6)
  })

  test('pipelineSettled folds pipeline.settled by maximum and is absent without one', () => {
    expect(reduceBuild(toLog([...prelude(), ...finalize()])).pipelineSettled).toBeUndefined()
    const log = toLog([
      ...prelude(),
      ...finalize(),
      ev('pipeline.settled', { cycle: 6 }),
      ev('pipeline.settled', { cycle: 3 }),
    ])
    expect(reduceBuild(log).pipelineSettled).toBe(6)
    expect(reduceBuild(log.slice(0, 7)).pipelineSettled).toBe(6)
  })

  test('slot seqs: only build.created and slot.admitted admit; release facts release (SPEC §12)', () => {
    expect(reduceBuild([])).not.toHaveProperty('slotAdmittedSeq')
    expect(reduceBuild([])).not.toHaveProperty('slotReleasedSeq')
    const log = toLog([
      ...prelude(),
      // The claim's first execution stops on the question.
      ev('execution.started', { provider: 'p', workspaceRef: 'w', instance: 'i0' }),
      ev('execution.ended', { instance: 'i0', workspaceRef: 'w', outcome: 'completed' }),
      ev('escalation.raised', {
        id: 'esc_1',
        phase: 'implement',
        round: 1,
        source: 'agent',
        question: 'which API?',
      }),
      ev('escalation.answered', { id: 'unknown', answer: 'a', resolution: 'guidance' }),
      ev('escalation.answered', { id: 'esc_1', answer: 'the new one', resolution: 'guidance' }),
      // Runner allocation never admits (f_43f94fec).
      ev('workspace.provision-started', { provider: 'p', branch: 'ab/x', generation: 1 }),
      ev('execution.started', { provider: 'p', workspaceRef: 'w', instance: 'i' }),
      ev('runner.attached', { instance: 'runner-2', host: 'local' }),
      ev('session.started', {
        session: 's',
        phase: 'implement',
        round: 1,
        role: 'r',
        runner: 'c',
      }),
      ev('slot.admitted', { request: 'resume' }),
      ev('build.pause-requested', {}),
      ev('build.paused', {}),
      ev('build.resume-requested', {}),
      ev('build.resumed', {}),
      ev('spec.revised', {
        artifact: { kind: 'spec', rev: 1 },
        operator: { user: 'aron' },
      }),
      ev('pipeline.settled', { cycle: 3 }),
    ])
    const at = (seq: number) => reduceBuild(log.slice(0, seq))
    expect(at(4)).toMatchObject({ slotAdmittedSeq: 1 })
    expect(at(4)).not.toHaveProperty('slotReleasedSeq')
    // An answer to an unknown escalation releases nothing.
    expect(at(8)).not.toHaveProperty('slotReleasedSeq')
    expect(at(9)).toMatchObject({ slotAdmittedSeq: 1, slotReleasedSeq: 9 })
    expect(at(13)).toMatchObject({ slotAdmittedSeq: 1, slotReleasedSeq: 9 })
    expect(at(14)).toMatchObject({ slotAdmittedSeq: 14, slotReleasedSeq: 9 })
    expect(at(16)).toMatchObject({ slotAdmittedSeq: 14, slotReleasedSeq: 16 })
    // Resume and spec revision neither admit nor release.
    expect(at(19)).toMatchObject({ slotAdmittedSeq: 14, slotReleasedSeq: 16 })
    expect(at(20)).toMatchObject({ slotAdmittedSeq: 14, slotReleasedSeq: 20 })
  })

  test('a node admission names its need; one without a need clears it (SPEC §12)', () => {
    const log = toLog([
      ...prelude(),
      ev('slot.admitted', { request: 'verification', need: 'integration:c:4' }),
      ev('slot.admitted', { request: 'resume' }),
    ])
    expect(reduceBuild(log.slice(0, 1))).not.toHaveProperty('slotAdmittedNeed')
    expect(reduceBuild(log.slice(0, -1)).slotAdmittedNeed).toBe('integration:c:4')
    expect(reduceBuild(log)).not.toHaveProperty('slotAdmittedNeed')
  })

  test('prState is UNCHANGED by the addition — it stays the full-log PR fact', () => {
    // f_03d0f6d4's constraint: the janitor (dispatcher.ts:342,:367,:396) and
    // the restart-orthogonal epilogue (engine.ts:402) read prState, so the fix
    // had to be a new seq BESIDE it, never a re-scoping of it.
    const log = toLog([
      ...prelude(),
      ...finalize(),
      ev('escalation.raised', {
        id: 'e_1',
        phase: 'finalize',
        source: 'policy',
        policyCause: 'phase-attempt-limit',
        question: 'stuck',
      }),
      ev('escalation.answered', { id: 'e_1', answer: 'respec', resolution: 'revise-spec' }),
      ev('spec.revised', { artifact: { kind: 'spec', rev: 1 }, escalation: 7 }),
    ])
    const state = reduceBuild(log)
    expect(state.prState).toBe('open') // survives the restart, by design
    expect(state.pr?.number).toBe(7)
    // …while the restart-scoped fact correctly says finalize has NOT run for
    // the current spec.
    expect(state.finalizeCompletedSeq).toBeLessThan(state.restartSince)
  })

  test('finalize.step-completed projects with ok true and false; absent ⇒ []', () => {
    expect(reduceBuild(toLog(prelude())).finalizeSteps).toEqual([])
    const log = toLog([
      ...prelude(),
      ...finalize(),
      ev('finalize.step-completed', { step: 'changelog', ok: true }),
      ev('finalize.step-completed', { step: 'notify', ok: false, note: 'slack down' }),
    ])
    expect(reduceBuild(log).finalizeSteps).toEqual([
      { step: 'changelog', ok: true, seq: 7 },
      { step: 'notify', ok: false, seq: 8 },
    ])
  })

  test('spec.revised retains post-step history while its boundary selects current progress', () => {
    const log = toLog([
      ...prelude(),
      ...finalize(),
      ev('finalize.step-completed', { step: 'changelog', ok: true }),
      ev('escalation.raised', {
        id: 'e_1',
        phase: 'finalize',
        source: 'policy',
        policyCause: 'phase-attempt-limit',
        question: 'stuck',
      }),
      ev('escalation.answered', { id: 'e_1', answer: 'respec', resolution: 'revise-spec' }),
      ev('spec.revised', { artifact: { kind: 'spec', rev: 1 }, escalation: 8 }),
      ev('finalize.step-completed', { step: 'changelog', ok: false }),
    ])
    const state = reduceBuild(log)
    expect(state.restartSince).toBe(10)
    expect(state.finalizeSteps).toEqual([
      { step: 'changelog', ok: true, seq: 7 },
      { step: 'changelog', ok: false, seq: 11 },
    ])
    expect(state.finalizeSteps.filter((completion) => completion.seq > state.restartSince)).toEqual(
      [{ step: 'changelog', ok: false, seq: 11 }],
    )
  })
})

describe('reduceBuild: the verify cycle boundary (§15.6-A)', () => {
  test('a skipped completion is queryable with its reason and closes the phase', () => {
    const log = toLog([
      ...prelude(),
      ...planApproved(),
      ...implementRound(1, 'sha-r1'),
      ...codeReview(1, 'approve'),
      ev('verify.started', { step: 'e2e', attempt: 1 }),
      ev('verify.completed', {
        step: 'e2e',
        attempt: 1,
        outcome: 'skipped',
        reason: 'No browser-facing behavior changed',
      }),
    ])
    const state = reduceBuild(log)

    expect(state.verify.results).toEqual([
      {
        step: 'e2e',
        attempt: 1,
        outcome: 'skipped',
        report: undefined,
        reason: 'No browser-facing behavior changed',
        seq: 14,
      },
    ])
    expect(state.verify.currentStep).toBeUndefined()
    expect(state.currentPhase).toBeUndefined()
    expect(state.lastCompletedPhase).toEqual({ phase: 'verify:e2e', attempt: 1, seq: 14 })
  })

  test('verify.results carry the verify.completed seq', () => {
    const log = toLog([
      ...prelude(),
      ...planApproved(),
      ...implementRound(1, 'sha-r1'),
      ...codeReview(1, 'approve'),
      ...verifyRun('types', 1, true),
    ])
    const state = reduceBuild(log)
    expect(state.verify.results).toEqual([
      { step: 'types', attempt: 1, outcome: 'pass', report: undefined, seq: 14 },
    ])
  })

  test('a new approval retires a failed cycle before the next verify attempt starts', () => {
    const log = toLog([
      ...prelude(),
      ...planApproved(),
      ...implementRound(1, 'sha-r1'),
      ...codeReview(1, 'approve'),
      ...verifyRun('types', 1, true),
      ...verifyRun('e2e', 1, false, { kind: 'verify-report:e2e', rev: 0 }),
      ...implementRound(2, 'sha-r2'),
      ...codeReview(2, 'approve'),
    ])
    const state = reduceBuild(log)

    // No attempt-2 start exists yet: the full-log high-water still describes
    // the failed cycle, while the sequence boundary already describes the new
    // code. Attempt equality would therefore report attempt 1's pass as fresh.
    expect(state.verify.maxAttemptSeen).toBe(1)
    expect(state.verify.results).toHaveLength(2)
    expect(state.verify.cycleSince).toBe(20)
    expect(state.verify.results.filter((r) => r.seq > state.verify.cycleSince)).toEqual([])
  })

  test('cycleSince is 0 before any boundary, then moves to the code-review approve', () => {
    const base = [...prelude(), ...planApproved(), ...implementRound(1, 'sha-r1')]
    expect(reduceBuild(toLog(base)).verify.cycleSince).toBe(0)

    const log = toLog([...base, ...codeReview(1, 'approve'), ...verifyRun('types', 1, true)])
    const approved = stateAfter(log, 'code-review.verdict')
    expect(approved.verify.cycleSince).toBe(12)
    expect(approved.verify.results.filter((r) => r.seq > approved.verify.cycleSince)).toEqual([])

    // The result that lands after the boundary IS the current cycle.
    const verified = reduceBuild(log)
    expect(verified.verify.results.filter((r) => r.seq > verified.verify.cycleSince)).toHaveLength(
      1,
    )
  })

  test('cycleSince moves to a later reconcile.completed — reconciliation changed the code', () => {
    const log = toLog([
      ...prelude(),
      ...planApproved(),
      ...implementRound(1, 'sha-r1'),
      ...codeReview(1, 'approve'),
      ...verifyRun('types', 1, true),
      ev('finalize.started', {}),
      ev('finalize.completed', {
        pr: { number: 7, url: 'https://github.com/defrex/app/pull/7', headSha: 'sha-r1' },
      }),
      ev('pr.conflicted', { baseSha: 'sha-base-2' }),
      ev('reconcile.started', { attempt: 1, baseSha: 'sha-base-2' }),
      ev('reconcile.completed', {
        mergeCommit: 'sha-merge',
        artifact: { kind: 'reconcile-notes', rev: 0 },
      }),
    ])
    const state = reduceBuild(log)
    expect(state.verify.cycleSince).toBe(19)
    expect(state.verify.results.filter((r) => r.seq > state.verify.cycleSince)).toEqual([])
  })

  test('cycleSince moves to a spec.revised seq', () => {
    const log = toLog([
      ...prelude(),
      ...planApproved(),
      ...implementRound(1, 'sha-r1'),
      ...codeReview(1, 'approve'),
      ...verifyRun('types', 1, true),
      ev('escalation.raised', {
        id: 'e_1',
        phase: 'verify:types',
        source: 'policy',
        policyCause: 'verify-failure-limit',
        question: 'stuck',
      }),
      ev('escalation.answered', { id: 'e_1', answer: 'respec', resolution: 'revise-spec' }),
      ev('spec.revised', { artifact: { kind: 'spec', rev: 1 }, escalation: 15 }),
    ])
    const state = reduceBuild(log)
    expect(state.verify.cycleSince).toBe(17)
    expect(state.restartSince).toBe(17)
    expect(state.verify.results.filter((r) => r.seq > state.verify.cycleSince)).toEqual([])
  })

  test('review round ceilings are loop-scoped, absolute, durable, and reset by spec revision', () => {
    const beforeRevision = toLog([
      ev('escalation.raised', {
        id: 'e_plan_1',
        phase: 'plan-review',
        round: 6,
        source: 'policy',
        policyCause: 'review-round-limit',
        question: 'plan exhausted',
      }),
      ev('escalation.answered', {
        id: 'e_plan_1',
        answer: 'continue',
        resolution: 'retry',
        reviewRoundCeiling: 12,
      }),
      ev('escalation.raised', {
        id: 'e_plan_2',
        phase: 'plan-review',
        round: 12,
        source: 'policy',
        policyCause: 'review-round-limit',
        question: 'plan exhausted again',
      }),
      ev('escalation.answered', {
        id: 'e_plan_2',
        answer: 'same ceiling',
        resolution: 'retry',
        reviewRoundCeiling: 12,
      }),
      ev('escalation.raised', {
        id: 'e_code',
        phase: 'code-review',
        round: 6,
        source: 'policy',
        policyCause: 'review-round-limit',
        question: 'code exhausted',
      }),
      ev('escalation.answered', {
        id: 'e_code',
        answer: 'continue',
        resolution: 'guidance',
        reviewRoundCeiling: 9,
      }),
    ])
    const projected = reduceBuild(beforeRevision)
    expect(projected.reviewRoundCeilings).toEqual({ plan: 12, code: 9 })
    expect(projected.answeredEscalations.at(-1)?.reviewRoundCeiling).toBe(9)
    expect(reduceBuild([...beforeRevision]).reviewRoundCeilings).toEqual({ plan: 12, code: 9 })

    const revised = reduceBuild(
      toLog([
        ...beforeRevision.map(
          ({ actor, type, payload }) => ({ actor, type, payload }) as EventWrite,
        ),
        ev('spec.revised', { artifact: { kind: 'spec', rev: 1 }, escalation: 5 }),
      ]),
    )
    expect(revised.reviewRoundCeilings).toEqual({})
  })

  test('a ceiling on a nonmatching answer is retained for audit but cannot change routing state', () => {
    const state = reduceBuild(
      toLog([
        ev('escalation.raised', {
          id: 'e_agent',
          phase: 'plan-review',
          round: 1,
          source: 'agent',
          question: 'question',
        }),
        ev('escalation.answered', {
          id: 'e_agent',
          answer: 'continue',
          resolution: 'retry',
          reviewRoundCeiling: 20,
        }),
      ]),
    )
    expect(state.reviewRoundCeilings).toEqual({})
    expect(state.answeredEscalations[0]?.reviewRoundCeiling).toBe(20)
  })

  test('cycleSince does NOT retreat when a later code-review revise lands', () => {
    // The step 1(d) warning, pinned: `cycleSince` answers "when did the code
    // last become approved-and-verifiable" (never cleared — engine.ts:637),
    // NOT "does an approval currently stand" (`codeReviewApproval`, cleared).
    // Conflating them silently moves the boundary backwards.
    const log = toLog([
      ...prelude(),
      ...planApproved(),
      ...implementRound(1, 'sha-r1'),
      ...codeReview(1, 'approve'),
      ...verifyRun('types', 1, false, { kind: 'verify-report:types', rev: 0 }),
      ...implementRound(2, 'sha-r2'),
      ...codeReview(2, 'revise', [finding('f_1')]),
    ])
    const state = reduceBuild(log)
    expect(state.codeReviewApproval).toBeUndefined() // the approval is gone…
    expect(state.verify.cycleSince).toBe(12) // …but the boundary held
  })
})

describe('reduceBuild: publication loss record (AUT-328)', () => {
  test('publication.lost advances sequence and polling activity without changing workflow', () => {
    const before = toLog([
      ev('runner.attached', { instance: 'runner-1', host: 'local' }),
      ev('publication.requested', {
        operation: 'implement',
        branch: 'ab/rate-limit',
        sha: 'a'.repeat(40),
        round: 1,
        base: 'b'.repeat(40),
        artifact: { kind: 'implement-notes', rev: 0 },
      }),
    ])
    const state = reduceBuild(before)
    const after = toLog([
      ev('runner.attached', { instance: 'runner-1', host: 'local' }),
      ev('publication.requested', {
        operation: 'implement',
        branch: 'ab/rate-limit',
        sha: 'a'.repeat(40),
        round: 1,
        base: 'b'.repeat(40),
        artifact: { kind: 'implement-notes', rev: 0 },
      }),
      // The dispatcher recorded the loss ahead of a workspace release.
      ev('publication.lost', {
        request: 2,
        operation: 'implement',
        branch: 'ab/rate-limit',
        sha: 'a'.repeat(40),
        reason: 'replacement',
      }),
    ])
    const next = reduceBuild(after)
    // Workflow remains unchanged; polling activity wakes recovery and children.
    // Recovery runs through the abandoned-publication flow, not the reducer.
    expect({ ...next, pollingActivity: undefined, lastSeq: 0, lastEvent: undefined }).toEqual({
      ...state,
      pollingActivity: undefined,
      lastSeq: 0,
      lastEvent: undefined,
    })
    expect(next.lastSeq).toBe(state.lastSeq + 1)
    expect(next.lastEvent?.type).toBe('publication.lost')
    expect(next.pollingActivity?.['publication.lost']).toBe(String(next.lastSeq))
  })
})

describe('reduceBuild: workspace.provisioned remote marker stays inert', () => {
  const provisioned = (remote?: boolean): EventWrite<'workspace.provisioned'> => ({
    actor: DISPATCHER,
    type: 'workspace.provisioned',
    payload: {
      provider: 'vercel-sandbox',
      ref: 'sandbox-g0',
      path: '/vercel/sandbox/workspace',
      ...(remote !== undefined ? { remote } : {}),
      branch: 'ab/build',
      base: { source: 'existing', sha: 'b'.repeat(40) },
    },
  })

  test.each([
    ['legacy journal without a marker', undefined],
    ['the remote marker', true],
    ['the local marker', false],
  ])('%s reduces to the same projection as before the field existed', (_name, remote) => {
    const log = toLog([
      {
        actor: DISPATCHER,
        type: 'build.created',
        payload: {
          ticket: { source: 'fake', id: 'T-1', title: 'x' },
          repo: 'acme/app',
          baseBranch: 'main',
        },
      },
      provisioned(remote),
    ])
    const state = reduceBuild(log)
    expect(state.status).toBe('queued')
    expect(state.phase).toBeUndefined()
    expect(state.round).toBe(0)
    expect(state.lastSeq).toBe(2)
    expect(state.lastEvent?.type).toBe('workspace.provisioned')
    expect(state.plan).toEqual({ round: 0, approved: false })
    expect(state.implement).toEqual({ round: 0 })
    expect(state.verify).toEqual({ maxAttemptSeen: 0, results: [], cycleSince: 0 })
  })
})

describe('pinnedAssets (SPEC §6.3)', () => {
  const pin = (name: string, revision: number) => ({
    kind: 'mock',
    name,
    revision,
    layout: 'file' as const,
    size: 3,
    fileCount: 1,
    dirCount: 0,
  })
  const created = (assets?: ReturnType<typeof pin>[]) =>
    ev('build.created', {
      ticket: { source: 'linear', id: 'ENG-42' },
      repo: 'defrex/app',
      baseBranch: 'main',
      ...(assets !== undefined ? { assets } : {}),
    })
  const revise = (assets?: ReturnType<typeof pin>[]) => [
    ev('escalation.raised', {
      id: 'e_1',
      phase: 'plan-review',
      source: 'agent',
      question: 'q',
    }),
    ev('escalation.answered', {
      id: 'e_1',
      answer: 'a',
      resolution: 'revise-spec',
      artifact: { kind: 'spec', rev: 1 },
      ...(assets !== undefined ? { assets } : {}),
    }),
    ev('spec.revised', {
      artifact: { kind: 'spec', rev: 1 },
      escalation: 2,
      ...(assets !== undefined ? { assets } : {}),
    }),
  ]

  test('is empty for a build without a pin (historical logs)', () => {
    expect(reduceBuild(toLog([created()])).pinnedAssets).toEqual([])
  })

  test('comes from build.created', () => {
    expect(reduceBuild(toLog([created([pin('a', 0)])])).pinnedAssets).toEqual([pin('a', 0)])
  })

  test('a spec.revised carrying assets replaces the set, including with none', () => {
    const replaced = reduceBuild(toLog([created([pin('a', 0)]), ...revise([pin('a', 2)])]))
    expect(replaced.pinnedAssets).toEqual([pin('a', 2)])
    const emptied = reduceBuild(toLog([created([pin('a', 0)]), ...revise([])]))
    expect(emptied.pinnedAssets).toEqual([])
  })

  test('a spec.revised without assets (supplied body) leaves the set unchanged', () => {
    const state = reduceBuild(toLog([created([pin('a', 0)]), ...revise()]))
    expect(state.pinnedAssets).toEqual([pin('a', 0)])
  })

  test('answeredEscalations carry the assets sampled with the authorization', () => {
    const state = reduceBuild(toLog([created(), ...revise([pin('b', 1)])]))
    expect(state.answeredEscalations[0]?.assets).toEqual([pin('b', 1)])
  })
})

test('dispatch exhaustion uses the ordinary blocked and answered projection', () => {
  const writes = [
    ev('build.created', {
      repo: '/repo',
      ticket: { source: 'file', id: 'T-1', title: 'dispatch' },
      baseBranch: 'main',
    }),
    ev(
      'escalation.raised',
      {
        id: 'dispatch-limit',
        phase: 'setup',
        source: 'policy',
        policyCause: 'dispatch-failure-limit',
        question: 'comment: offline',
      },
      DISPATCHER,
    ),
  ]
  expect(reduceBuild(toLog(writes)).status).toBe('blocked')
  writes.push(
    ev('escalation.answered', {
      id: 'dispatch-limit',
      answer: 'try again',
      resolution: 'guidance',
    }),
  )
  const state = reduceBuild(toLog(writes))
  expect(state.status).toBe('queued')
  expect(state.openEscalations).toEqual([])
})

describe('current contribution range after leaf publication', () => {
  test.each([undefined, null, 'f'.repeat(40)])(
    'restacks use proven heads, observed %s',
    (observedHead) => {
      const log = leafRestackLog()
      const rewrittenIndex = log.findIndex((e) => e.type === 'restack.rewritten')
      const original = { ...reduceBuild(log.slice(0, rewrittenIndex)).implement }
      expect(original.commits).toEqual({
        base: leafTransaction.oldBase,
        head: leafTransaction.oldHead,
      })
      const rewrite = log[rewrittenIndex]!
      if (rewrite.type !== 'restack.rewritten') throw new Error('fixture')
      if (observedHead !== undefined) rewrite.payload.observedHead = observedHead
      for (const end of [rewrittenIndex + 1, rewrittenIndex + 2]) {
        expect(reduceBuild(log.slice(0, end)).implement).toEqual({
          ...original,
          commits: { base: leafTransaction.targetBase, head: 'e'.repeat(40) },
        })
      }
      log.push(
        ...toLog([
          ev('restack.completed', {
            ...leafTransaction,
            targetBase: '1'.repeat(40),
            headSha: '2'.repeat(40),
          }),
        ]).map((e) => ({ ...e, seq: log.length + 1 })),
      )
      expect(reduceBuild(log).implement.commits).toEqual({
        base: '1'.repeat(40),
        head: '2'.repeat(40),
      })
    },
  )

  test('node builds retain their integration range through leaf-named rewrite facts', () => {
    const log = leafRestackLog()
    const created = log[0]!
    if (created.type !== 'build.created') throw new Error('fixture')
    created.payload.kind = 'node'
    const original = reduceBuild(log.slice(0, 7)).implement
    expect(reduceBuild(log).implement).toEqual(original)
  })

  test.each([false, true])('reconcile rewrite updates range, leaf restack=%s', (insideRestack) => {
    const initial = leafRestackLog().slice(0, 7)
    const {
      trigger: _trigger,
      cycle: _cycle,
      observation: _observation,
      message: _message,
      ...transaction
    } = leafTransaction
    const tx = { ...transaction, attempt: 1, ...(insideRestack ? { restackId: 'leaf-1' } : {}) }
    const original = reduceBuild(initial).implement
    const writes = [
      ev('reconcile.prepared', tx),
      ev('reconcile.publish-intended', {
        ...tx,
        headSha: 'e'.repeat(40),
        conflicted: true,
        artifact: { kind: 'reconcile-notes', rev: 0 },
      }),
      ev('reconcile.rewritten', {
        ...tx,
        headSha: 'e'.repeat(40),
        observedHead: 'f'.repeat(40),
        conflicted: true,
        archives: [],
      }),
      ev('reconcile.completed', {
        headSha: 'e'.repeat(40),
        rewriteId: tx.id,
        artifact: { kind: 'reconcile-notes', rev: 0 },
      }),
      ev('reconcile.completed', {
        mergeCommit: 'legacy',
        artifact: { kind: 'reconcile-notes', rev: 1 },
      }),
    ]
    const log = [
      ...initial,
      ...toLog(writes).map((e, i) => ({ ...e, seq: initial.length + i + 1 })),
    ]
    expect(reduceBuild(log.slice(0, 9)).implement).toEqual(original)
    for (const end of [10, 11, 12])
      expect(reduceBuild(log.slice(0, end)).implement).toEqual({
        ...original,
        commits: { base: tx.targetBase, head: 'e'.repeat(40) },
      })
  })
})

describe('durable native session handles', () => {
  const handle = {
    version: 1 as const,
    runner: 'codex',
    nativeId: 'thread',
    host: 'worker',
    workspacePath: '/repo',
  }
  test('legacy logs have no handle; open and ended brackets retain reported identity with incremental parity', () => {
    const started = ev('session.started', {
      session: 's_a',
      role: 'implement',
      runner: 'aliased-codex',
      phase: 'implement',
      round: 1,
    })
    const log = toLog([started])
    expect(reduceBuild(log).sessions.nativeHandles).toEqual({})
    expect(reduceBuild(log).sessions.open[0]?.nativeHandle).toBeUndefined()
    const recorded = ev('session.native-handle-recorded', {
      session: 's_a',
      phase: 'implement',
      round: 1,
      handle,
    })
    const open = toLog([started, recorded])
    expect(reduceBuild(open).sessions.open[0]?.nativeHandle).toEqual(handle)
    const ended = ev('session.ended', {
      session: 's_a',
      transcript: { kind: 'transcript', rev: 0 },
      usage: { inputTokens: 1, outputTokens: 1, turns: 1 },
    })
    const next = ev('session.started', {
      session: 's_b',
      role: 'implement',
      runner: 'aliased-codex',
      phase: 'implement',
      round: 2,
    })
    const state = reduceBuild(
      toLog([
        started,
        recorded,
        ended,
        next,
        ev('session.native-handle-recorded', {
          session: 's_b',
          phase: 'implement',
          round: 2,
          handle,
        }),
      ]),
    )
    expect(state.sessions.nativeHandles).toEqual({ s_a: handle, s_b: handle })
  })
  test('unmatched, closed, and mismatched bracket facts are ignored', () => {
    const started = ev('session.started', {
      session: 's_a',
      role: 'implement',
      runner: 'codex',
      phase: 'implement',
      round: 1,
    })
    const state = reduceBuild(
      toLog([
        started,
        ev('session.native-handle-recorded', {
          session: 'unknown',
          phase: 'implement',
          round: 1,
          handle,
        }),
        ev('session.native-handle-recorded', { session: 's_a', phase: 'plan', round: 1, handle }),
        ev('session.native-handle-recorded', {
          session: 's_a',
          phase: 'implement',
          round: 2,
          handle,
        }),
        ev('session.ended', {
          session: 's_a',
          transcript: { kind: 'transcript', rev: 0 },
          usage: { inputTokens: 0, outputTokens: 0, turns: 0 },
        }),
        ev('session.native-handle-recorded', {
          session: 's_a',
          phase: 'implement',
          round: 1,
          handle,
        }),
      ]),
    )
    expect(state.sessions.nativeHandles).toEqual({})
  })
})

test('native lifecycle conserves active time, usage and transcripts across repeated interruptions', () => {
  const handle = {
    version: 1 as const,
    runner: 'pi',
    nativeId: 'native',
    host: 'host',
    workspacePath: '/repo',
  }
  const started = (session: string, predecessor?: string) =>
    ev('session.started', {
      session,
      role: 'plan',
      runner: 'pi',
      phase: 'plan',
      round: 1,
      budgetMs: 1000,
      ...(predecessor
        ? {
            continuation: {
              predecessor,
              root: 'a',
              handle,
              cause: 'shutdown' as const,
              activeMs: predecessor === 'a' ? 100 : 300,
              budgetMs: 1000,
            },
          }
        : {}),
    })
  const suspended = (session: string, activeMs: number, rev: number) =>
    ev('session.suspended', {
      session,
      phase: 'plan',
      round: 1,
      handle,
      cause: 'shutdown',
      activeMs,
      transcript: { kind: 'transcript', rev },
      usage: { inputTokens: 1, outputTokens: 2, turns: 1 },
    })
  const log = toLog([
    ...prelude(),
    ev('plan.started', { round: 1 }),
    started('a'),
    suspended('a', 100, 0),
    suspended('a', 100, 0),
    started('b', 'a'),
    suspended('b', 200, 1),
    started('c', 'b'),
    ev('session.ended', {
      session: 'c',
      activeMs: 50,
      transcript: { kind: 'transcript', rev: 2 },
      usage: { inputTokens: 3, outputTokens: 4, turns: 1 },
    }),
  ])
  const state = reduceBuild(log)
  expect(state.sessions.open).toEqual([])
  expect(state.sessions.suspended).toEqual([])
  expect(state.sessions.totals.a).toEqual({
    activeMs: 350,
    usage: { inputTokens: 5, outputTokens: 8, turns: 3 },
    transcripts: [0, 1, 2].map((rev) => ({ kind: 'transcript', rev })),
  })
})

test('handle-free pause suspension replays incrementally and preserves an observed identity', () => {
  const handle = {
    version: 1 as const,
    runner: 'pi',
    nativeId: 'native',
    host: 'host',
    workspacePath: '/repo',
  }
  for (const observed of [false, true]) {
    const log = toLog([
      ...prelude(),
      ev('plan.started', { round: 1 }),
      ev('session.started', {
        session: 'paused',
        role: 'plan',
        runner: 'pi',
        phase: 'plan',
        round: 1,
      }),
      ...(observed
        ? [
            ev('session.native-handle-recorded', {
              session: 'paused',
              phase: 'plan',
              round: 1,
              handle,
            }),
          ]
        : []),
      ev('session.suspended', {
        session: 'paused',
        phase: 'plan',
        round: 1,
        cause: 'pause',
        activeMs: 42,
        transcript: { kind: 'transcript', rev: 0 },
      }),
    ])
    const state = reduceBuild(log)
    expect(state.sessions.open).toEqual([])
    expect(state.sessions.suspended[0]).toMatchObject({
      suspensionCause: 'pause',
      suspendedActiveMs: 42,
    })
    expect(state.sessions.suspended[0]!.nativeHandle).toEqual(observed ? handle : undefined)
  }
})

test('a dispatcher-settled suspension retains the ended execution', () => {
  const handle = {
    version: 1 as const,
    runner: 'pi',
    nativeId: 'native',
    host: 'host',
    workspacePath: '/repo',
  }
  const execution = { instance: 'runner-1', outcome: 'completed' as const }
  const state = reduceBuild(
    toLog([
      ...prelude(),
      ev('plan.started', { round: 1 }),
      ev('session.started', { session: 's', role: 'plan', runner: 'pi', phase: 'plan', round: 1 }),
      ev('session.suspended', {
        session: 's',
        phase: 'plan',
        round: 1,
        handle,
        cause: 'shutdown',
        activeMs: 42,
        transcript: { kind: 'transcript', rev: 0 },
        execution,
      }),
    ]),
  )
  expect(state.sessions.open).toEqual([])
  expect(state.sessions.suspended[0]).toMatchObject({
    nativeHandle: handle,
    suspensionCause: 'shutdown',
    suspendedActiveMs: 42,
    suspendedExecution: execution,
  })
  expect(() =>
    ev('session.suspended', {
      session: 's',
      phase: 'plan',
      round: 1,
      cause: 'shutdown',
      activeMs: 0,
      transcript: { kind: 'transcript', rev: 0 },
      execution: { instance: 'runner-1', outcome: 'vanished' as 'lost' },
    }),
  ).toThrow()
})

test('node polling checkpoints replay incrementally without becoming activity', () => {
  const log = toLog([
    ev('node.opened', { sha: 'head' }),
    ev('node.compared', { headSha: 'head', parentSha: 'parent', ahead: 0 }),
    ev('node.poll-checked', {
      activityKey: 'stable-key',
      unchangedSince: '2026-07-15T12:00:00.000Z',
      nodeIdleAfterSeconds: 600,
      nodeIdlePollSeconds: 120,
    }),
  ])
  const state = reduceBuild(log)
  const checkpoint = log[2]!
  if (checkpoint.type !== 'node.poll-checked') throw new Error('expected checkpoint fixture')
  expect(state.nodePolling).toEqual({ ...checkpoint.payload, checkedAt: checkpoint.ts })
  expect(state.pollingActivity?.['node.poll-checked']).toBeUndefined()
  expect(reduceBuild([]).nodePolling).toBeUndefined()
})

test('cancelled verifier escalations and raced answers stay historical, including late raises', () => {
  const owner = { kind: 'agent' as const, role: 'verify', session: 's_cancelled' }
  const start = [
    ...prelude(),
    ev('verify.started', { step: 'review', attempt: 1 }),
    ev('session.started', {
      session: 's_cancelled',
      role: 'review',
      runner: 'test',
      phase: 'verify:review',
      round: 1,
    }),
    ev(
      'escalation.raised',
      { id: 'held', phase: 'verify:review', source: 'agent', question: 'question' },
      owner,
    ),
  ]
  expect(reduceBuild(toLog(start)).openEscalations.map((e) => e.id)).toEqual(['held'])
  const cancelled = [
    ...start,
    ev('verify.cancelled', { step: 'review', attempt: 1, cause: { step: 'types' } }),
  ]
  for (const suffix of [
    [],
    [ev('escalation.answered', { id: 'held', answer: 'stop', resolution: 'abort' })],
    [
      ev(
        'escalation.raised',
        { id: 'late', phase: 'verify:review', source: 'agent', question: 'late' },
        owner,
      ),
    ],
  ]) {
    const state = reduceBuild(toLog([...cancelled, ...suffix]))
    expect(state.openEscalations).toEqual([])
    expect(state.answeredEscalations).toEqual([])
    expect(state.pendingCommands).toEqual([])
    expect(state.verifyStage.superseded[0]!.cancellation.cause.step).toBe('types')
  }
})

test('cancellation fences the verifier terminal before and after session end', () => {
  const writes = [
    ...prelude(),
    ev('verify.started', { step: 'e2e', attempt: 1 }),
    ev('session.started', {
      session: 's_fenced',
      role: 'e2e',
      runner: 'test',
      phase: 'verify:e2e',
      round: 1,
    }),
    ev('verify.cancelled', { step: 'e2e', attempt: 1, cause: { step: 'types' } }),
  ]
  const guard = terminalGuardReducer({ phase: 'verify:e2e', round: 1, session: 's_fenced' })
  expect(guard.reduce(toLog(writes)).diagnostic).toContain('cancelled by verify:types')
  expect(
    guard.reduce(
      toLog([
        ...writes,
        ev('session.ended', {
          session: 's_fenced',
          outcome: 'reclaimed',
          reclaimedBy: { instance: 'new', resumedFromSeq: 1 },
        }),
      ]),
    ).diagnostic,
  ).toContain('cancelled')
})

describe('build priority (SPEC §12 "Slot admission order")', () => {
  const created = (priority?: 'urgent') =>
    ev('build.created', {
      ticket: { source: 'file', id: 'file-1' },
      repo: 'defrex/app',
      baseBranch: 'main',
      ...(priority !== undefined ? { priority } : {}),
    })
  const set = (priority: 'urgent' | 'normal') => ev('build.priority-set', { priority })

  test('a historical build has no priority and reads as normal', () => {
    const state = reduceBuild(toLog([created()]))
    expect(state).not.toHaveProperty('priority')
    expect(buildPriority(state)).toBe('normal')
  })

  test('the claimed ticket freezes urgent priority on build.created', () => {
    expect(reduceBuild(toLog([created('urgent')])).priority).toBe('urgent')
  })

  test('the latest priority-set wins', () => {
    expect(reduceBuild(toLog([created('urgent'), set('normal')])).priority).toBe('normal')
    expect(reduceBuild(toLog([created(), set('normal'), set('urgent')])).priority).toBe('urgent')
  })

  test('high and low refine the two-level fields, and a later set clears them', () => {
    const level = (value: 'high' | 'low') =>
      ev('build.priority-set', { priority: 'normal', level: value })
    const high = ev('build.created', {
      ticket: { source: 'file', id: 'file-1' },
      repo: 'defrex/app',
      baseBranch: 'main',
      level: 'high',
    })
    expect(buildPriority(reduceBuild(toLog([high])))).toBe('high')
    const steps: [ReturnType<typeof set>, 'urgent' | 'high' | 'normal' | 'low'][] = [
      [level('high'), 'high'],
      [set('urgent'), 'urgent'],
      [level('low'), 'low'],
      [set('normal'), 'normal'],
    ]
    const log = [created()]
    for (const [step, expected] of steps) {
      log.push(step)
      expect(buildPriority(reduceBuild(toLog(log)))).toBe(expected)
    }
    expect(reduceBuild(toLog(log))).not.toHaveProperty('priorityLevel')
    // A log written before #1354 reduces with no refinement at all.
    expect(reduceBuild(toLog([created('urgent'), set('normal')]))).not.toHaveProperty(
      'priorityLevel',
    )
  })
})

describe('role profile (SPEC §9)', () => {
  const created = (profile?: string) =>
    ev('build.created', {
      ticket: { source: 'file', id: 'file-1' },
      repo: 'defrex/app',
      baseBranch: 'main',
      ...(profile !== undefined ? { profile } : {}),
    })
  const started = (session: string, profile?: { name: string; configured: boolean }) =>
    ev('session.started', {
      session,
      role: 'plan',
      runner: 'claude',
      phase: 'plan',
      round: 1,
      ...(profile !== undefined ? { profile } : {}),
    })

  test('is absent without a profile and frozen from build.created', () => {
    expect(reduceBuild(toLog([created()]))).not.toHaveProperty('profile')
    expect(reduceBuild(toLog([created('deep')])).profile).toEqual({
      name: 'deep',
      configured: true,
    })
  })

  test('the latest session start records whether the profile is still configured', () => {
    const removed = reduceBuild(
      toLog([created('deep'), started('s_1', { name: 'deep', configured: false })]),
    )
    expect(removed.profile).toEqual({ name: 'deep', configured: false })
    const restored = reduceBuild(
      toLog([
        created('deep'),
        started('s_1', { name: 'deep', configured: false }),
        started('s_2', { name: 'deep', configured: true }),
      ]),
    )
    expect(restored.profile).toEqual({ name: 'deep', configured: true })
  })

  test('a session start without a profile observation, or for another name, changes nothing', () => {
    const state = reduceBuild(
      toLog([
        created('deep'),
        started('s_1'),
        started('s_2', { name: 'cheap', configured: false }),
      ]),
    )
    expect(state.profile).toEqual({ name: 'deep', configured: true })
    expect(reduceBuild(toLog([created(), started('s_1')]))).not.toHaveProperty('profile')
  })
})

describe('issueLinks (SPEC "Forge issue links")', () => {
  const created = (issueLinks?: { issue: number; intent: 'closes' | 'refs' }[]) =>
    ev('build.created', {
      ticket: { source: 'file', id: 'file-1' },
      repo: 'defrex/app',
      baseBranch: 'main',
      ...(issueLinks !== undefined ? { issueLinks } : {}),
    })
  const linked = created([
    { issue: 820, intent: 'closes' },
    { issue: 824, intent: 'closes' },
    { issue: 900, intent: 'refs' },
  ])
  const downgrade = (issue: number, reason = 'only the API half') =>
    ev('issue-link.downgraded', { issue, reason })
  const sealed = ev('issue-links.sealed', {})

  test('is empty for historical logs and frozen from build.created', () => {
    expect(reduceBuild(toLog([created()])).issueLinks).toEqual([])
    const state = reduceBuild(toLog([linked]))
    expect(state.issueLinks.map(({ issue, intent }) => `${intent} #${issue}`)).toEqual([
      'closes #820',
      'closes #824',
      'refs #900',
    ])
    expect(state.issueLinksSealedSeq).toBeUndefined()
  })

  test('a downgrade before the seal turns closes into refs with provenance', () => {
    const state = reduceBuild(toLog([linked, downgrade(824), sealed]))
    expect(state.issueLinks[1]).toEqual({
      issue: 824,
      intent: 'refs',
      downgrade: { reason: 'only the API half', seq: 2 },
    })
    expect(state.issueLinksSealedSeq).toBe(3)
  })

  test('a downgrade after any seal fact is inert', () => {
    const request = ev('publication.requested', {
      operation: 'finalize',
      branch: 'ab/x',
      sha: 'a'.repeat(40),
      description: { kind: 'pr-description', rev: 1 },
    })
    const completed = ev('finalize.completed', {
      pr: { number: 7, url: 'https://github.com/defrex/app/pull/7', headSha: 'sha-1' },
    })
    for (const seal of [sealed, request, completed]) {
      const state = reduceBuild(toLog([linked, seal, downgrade(824)]))
      expect(state.issueLinks[1]).toEqual({ issue: 824, intent: 'closes' })
      expect(state.issueLinksSealedSeq).toBe(2)
    }
    // A later seal fact never moves the window.
    expect(reduceBuild(toLog([linked, sealed, request])).issueLinksSealedSeq).toBe(2)
    // Non-finalize publications do not seal.
    const implement = ev('publication.requested', {
      operation: 'implement',
      branch: 'ab/x',
      sha: 'a'.repeat(40),
      round: 1,
      base: 'b'.repeat(40),
      artifact: { kind: 'implement-notes', rev: 1 },
    })
    expect(reduceBuild(toLog([linked, implement])).issueLinksSealedSeq).toBeUndefined()
  })

  test('downgrading a refs, an unknown or an already downgraded link is inert', () => {
    const state = reduceBuild(
      toLog([linked, downgrade(900), downgrade(1), downgrade(820), downgrade(820, 'again')]),
    )
    expect(state.issueLinks).toEqual([
      { issue: 820, intent: 'refs', downgrade: { reason: 'only the API half', seq: 4 } },
      { issue: 824, intent: 'closes' },
      { issue: 900, intent: 'refs' },
    ])
  })
})

describe('nodeIssueLinks (SPEC "Forge issue links")', () => {
  const node = ev('build.created', {
    ticket: { source: 'file', id: 'node-1' },
    repo: 'defrex/app',
    baseBranch: 'main',
    kind: 'node',
  })
  const recorded = (
    build: string,
    issueLinks: { issue: number; intent: 'closes' | 'refs'; downgraded?: true }[],
  ) => ev('node.issue-links-recorded', { build, issueLinks })

  test('a historical log has no field', () => {
    expect('nodeIssueLinks' in reduceBuild(toLog([node]))).toBe(false)
  })

  test('folds child contributions into the union and records each child once', () => {
    const state = reduceBuild(
      toLog([
        node,
        recorded('child-b', [
          { issue: 820, intent: 'closes' },
          { issue: 824, intent: 'closes' },
        ]),
        recorded('child-a', [
          { issue: 824, intent: 'refs', downgraded: true },
          { issue: 830, intent: 'refs' },
        ]),
        recorded('child-a', [
          { issue: 824, intent: 'refs', downgraded: true },
          { issue: 830, intent: 'refs' },
        ]),
        ev('node.issue-links-published', {
          pr: 7,
          issueLinks: [
            { issue: 820, intent: 'closes' },
            { issue: 824, intent: 'refs' },
          ],
        }),
      ]),
    )
    expect(state.nodeIssueLinks).toEqual({
      builds: ['child-a', 'child-b'],
      links: [
        { issue: 820, intent: 'closes' },
        { issue: 824, intent: 'refs', downgraded: true },
        { issue: 830, intent: 'refs' },
      ],
      published: {
        pr: 7,
        issueLinks: [
          { issue: 820, intent: 'closes' },
          { issue: 824, intent: 'refs' },
        ],
        seq: 5,
      },
    })
  })
})

describe('janitor escalation', () => {
  const id = 'janitor:2026-07-15T12:00:00.000Z'
  const failed = (attempt: number) =>
    ev('build.janitor-attempt-failed', {
      firstFailureAt: '2026-07-15T12:00:00.000Z',
      attempt,
      message: 'restore failed',
      nextAttemptAt: '2026-07-15T13:05:00.000Z',
    })
  const escalated = ev('build.janitor-escalated', {
    id,
    operation: 'PR check',
    message: 'restore failed',
    attempt: 13,
    firstFailureAt: '2026-07-15T12:00:00.000Z',
    question: 'Janitor PR check has failed 13 consecutive attempts.',
  })

  test('opens a janitor-marked escalation that blocks, and recovery closes it unanswered', () => {
    const before = reduceBuild(toLog([...prelude(), failed(12)])).status
    const log = toLog([
      ...prelude(),
      failed(12),
      failed(13),
      escalated,
      ev('build.janitor-recovered', {}),
    ])
    const open = stateAfter(log, 'build.janitor-escalated')
    expect(open.status).toBe('blocked')
    expect(open.openEscalations).toEqual([
      {
        id,
        phase: 'setup',
        source: 'policy',
        janitor: true,
        question: 'Janitor PR check has failed 13 consecutive attempts.',
        seq: 7,
      },
    ])
    expect(open.janitor?.escalation).toBe(id)
    const recovered = reduceBuild(log)
    expect(recovered.openEscalations).toEqual([])
    expect(recovered.answeredEscalations).toEqual([])
    expect(recovered.janitor).toBeUndefined()
    expect(recovered.status).toBe(before)
  })

  test('an answer requests a prompt retry; the next failure clears it and keeps the escalation', () => {
    const log = toLog([
      ...prelude(),
      failed(12),
      escalated,
      ev('escalation.answered', { id, answer: 'retry', resolution: 'retry' }),
      failed(13),
    ])
    const answered = stateAfter(log, 'escalation.answered')
    expect(answered.janitor).toMatchObject({ escalation: id, retryRequested: true })
    expect(answered.openEscalations).toEqual([])
    const escalation = answered.answeredEscalations[0]!
    expect(escalation).toMatchObject({ id, janitor: true, phase: 'setup' })
    // Inert routing: no phase's failure budget is re-armed.
    expect(resetsPhaseFailureBudget(escalation, 'implement', 1)).toBe(false)
    const next = reduceBuild(log).janitor!
    expect(next.retryRequested).toBeUndefined()
    expect(next.escalation).toBe(id)
    expect(next.attempt).toBe(13)
  })
})

describe('reduceBuild: implement.declined', () => {
  test('completes implement and records the decline', () => {
    const state = reduceBuild(
      toLog([
        ...prelude(),
        ...planApproved(),
        ev('implement.started', { round: 1 }),
        ev('implement.declined', { round: 1, reason: 'no measurable gain' }),
      ]),
    )
    expect(state.declined).toEqual({ round: 1, reason: 'no measurable gain', seq: 10 })
    expect(state.lastCompletedPhase).toEqual({ phase: 'implement', round: 1, seq: 10 })
    expect(state.currentPhase).toBeUndefined()
    expect(state.implement.commits).toBeUndefined()
  })
})

test('a reopen lets the re-run finalize record its terminal again', () => {
  const finalized = [
    ev('finalize.started', {}),
    ev('finalize.completed', { pr: { number: 7, url: 'https://forge/7', headSha: 'h1' } }),
  ]
  const finalize = terminalGuardReducer({ phase: 'finalize', round: 1, session: 's_final' })
  expect(finalize.reduce(toLog(finalized)).diagnostic).toContain('second terminal call rejected')
  expect(
    finalize.reduce(toLog([...finalized, ev('build.reopened', { feedback: 'rename it' })]))
      .diagnostic,
  ).toBeUndefined()
})

describe('answers release a slot only when the build was not carried (SPEC §12, #1348)', () => {
  const start = (instance: string) =>
    ev('execution.started', { provider: 'p', workspaceRef: 'w', instance })
  const end = (instance: string) =>
    ev('execution.ended', { instance, workspaceRef: 'w', outcome: 'completed' })
  const record = ev('slot.admitted', {})
  const raise = (id: string, session?: string) =>
    ev(
      'escalation.raised',
      session === undefined
        ? { id, phase: 'implement', round: 1, source: 'agent', question: 'which API?' }
        : { id, phase: 'verify:types', round: 1, source: 'agent', question: 'which fixture?' },
      { kind: 'agent', role: 'verify', session: session ?? 's_test' },
    )
  const answer = (id: string) =>
    ev('escalation.answered', { id, answer: 'the new one', resolution: 'guidance' })
  const janitor = ev('build.janitor-escalated', {
    id: 'jan',
    operation: 'read build state',
    message: 'store unavailable',
    attempt: 3,
    firstFailureAt: '2026-11-26T20:00:00.000Z',
    question: 'the janitor keeps failing',
  })
  const policyRaise = ev(
    'escalation.raised',
    {
      id: 'pol',
      phase: 'setup',
      source: 'policy',
      policyCause: 'dispatch-failure-limit',
      question: 'dispatch keeps failing',
    },
    DISPATCHER,
  )
  const provisioning = ev('workspace.provision-started', {
    provider: 'p',
    branch: 'ab/x',
    generation: 2,
  })
  const member = (step: string) => ev('verify.started', { step, attempt: 1 })
  const completed = (step: string) => ev('verify.completed', { step, attempt: 1, pass: true })
  const owns = ev('session.started', {
    session: 's_types',
    role: 'verify',
    runner: 'scripted',
    phase: 'verify:types',
    round: 1,
  })
  // The claim's first execution ran and ended: its `build.created` record is
  // spent, so each sequence below decides the slot by itself.
  const spent = [...prelude(), start('i0'), end('i0')]

  /** Reduced at every prefix from `from` (1-based): held throughout, and the
   * final state has released nothing. */
  function heldThroughout(writes: EventWrite[], from: number) {
    const log = toLog([...spent, ...writes])
    for (let n = spent.length + from; n <= log.length; n++)
      expect({ n, held: leafHoldsSlot({ state: reduceBuild(log.slice(0, n)) }) }).toEqual({
        n,
        held: true,
      })
    expect(reduceBuild(log).slotReleasedSeq).toBeUndefined()
  }
  function released(writes: EventWrite[]) {
    const state = reduceBuild(toLog([...spent, ...writes]))
    expect(state.slotReleasedSeq).toBe(state.lastSeq)
    expect(leafHoldsSlot({ state })).toBe(false)
  }

  test('a parallel verify question keeps the slot through a replacement and its answer', () => {
    // f_f68ee484: the original runner ends with siblings unfinished; its
    // recorded replacement carries once they finish.
    heldThroughout(
      [
        record,
        start('i1'),
        member('types'),
        member('unit'),
        member('docs'),
        owns,
        raise('esc', 's_types'),
        end('i1'),
        record,
        start('i2'),
        completed('unit'),
        completed('docs'),
        answer('esc'),
        end('i2'),
      ],
      1,
    )
  })

  test('the answer retains only while the runner works (criterion 3)', () => {
    heldThroughout([record, start('i1'), raise('esc'), answer('esc'), end('i1')], 1)
    released([record, start('i1'), raise('esc'), end('i1'), answer('esc')])
  })

  test('a janitor question never vetoes a recorded execution or launch (f_0990538c, f_90f217b1)', () => {
    heldThroughout([record, start('i1'), janitor, answer('jan'), end('i1')], 1)
    heldThroughout(
      [
        record,
        provisioning,
        janitor,
        answer('jan'),
        ev('workspace.provisioned', {
          provider: 'p',
          ref: '/ws/2',
          branch: 'ab/x',
          base: { source: 'remote', sha: 'base-sha' },
        }),
        start('i1'),
        end('i1'),
      ],
      1,
    )
    // A recorded launch failure ends the launch.
    released([
      record,
      provisioning,
      ev('dispatch.failed', { stage: 'workspace', attempt: 1, error: 'boom' }),
      janitor,
      answer('jan'),
    ])
  })

  test('a dispatcher question while provisioning keeps the slot to the start (f_73b4f1e7)', () => {
    heldThroughout([record, provisioning, policyRaise, answer('pol'), start('i1')], 1)
  })

  test('an acknowledgement launch records nothing and carries nothing', () => {
    released([
      start('i1'),
      raise('esc'),
      end('i1'),
      ev('build.pause-requested', {}),
      start('ack'),
      answer('esc'),
    ])
  })

  test('wait.ended follows the same rule', () => {
    const wait = [
      record,
      start('i1'),
      ev(
        'wait.requested',
        { id: 'w', phase: 'implement', round: 1, tickets: ['B'], reason: 'needs B' },
        { kind: 'agent', role: 'implement', session: 's_test' },
      ),
      ev('wait.entered', {
        id: 'w',
        escalation: 'esc_w',
        tickets: [{ source: 'file', id: 'B' }],
        reason: 'needs B',
        question: 'Waiting on B',
      }),
    ]
    const ended = ev('wait.ended', { id: 'w', cause: 'automatic', message: 'B completed' })
    heldThroughout([...wait, ended, end('i1')], 1)
    released([...wait, end('i1'), ended])
  })
})
