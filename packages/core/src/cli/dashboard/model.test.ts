/**
 * The dashboard projection (src/cli/dashboard/model.ts) — the highest-value
 * seam here: pure, no terminal, and the place every correctness bug in this
 * feature has actually lived.
 *
 * Scenarios are hand-built event logs run through the REAL `reduceBuild`, not
 * hand-written `BuildState` literals: the projection's whole job is to agree
 * with the reducer and the engine, and a literal would let it agree with a
 * fiction instead.
 *
 * Every scenario also runs through two GENERIC guards (see `project`). Five
 * rounds of per-row auditing missed a defect every time — twice in rows a
 * reviewer had just cleared — so the guards, not the hand-written cases, are
 * the real defense. Guard B in particular asks the engine itself.
 */
import { describe, expect, test } from 'bun:test'
import type { z } from 'zod'
import { parseConfig } from '../../config/load'
import {
  REPOSITORY_RUN_SCOPED_EVENT_TYPES,
  projectRepositoryStateEvents,
} from '../../store/repo-state-events'
import {
  validateEventWrite,
  allowedActorKinds,
  type AbEvent,
  type EventWrite,
} from '../../events/catalog'
import { DISPATCHER, KERNEL, agentActor, humanActor, type Actor } from '../../events/envelope'
import type { RepositoryEvent } from '../../events/repository'
import type { eventPayloadSchemas, EventType } from '../../events/payloads'
import { autoMergeDeferralRef } from '../../kernel/auto-merge'
import { reduceDispatchSettings } from '../../kernel/dispatch-settings'
import { decideNext } from '../../kernel/engine'
import { reduceBuild } from '../../kernel/reducer'
import type { Config } from '../../config/schema'
import type { Finding, Phase } from '../../ontology'
import { verifyPhase } from '../../ontology'
import { landingPolicyDisplay, mergeSummary } from './landing-display'
import { steppingClock } from '../../testing/fixed'
import { MemoryBuildStore } from '../../store/memory'
import type { BuildRecord } from '../../store/types'
import { buildStatusText } from './vocabulary'
import { projectAttention } from './row-text'
import { buildActionAvailability } from './actions'
import {
  decorateSlotWaits,
  buildDashboard,
  buildDashboardFromProjected,
  dashboardBuildControl,
  projectBuild,
  projectRepositoryHarvest,
  restingStatus,
  statusBasis,
  type DashboardBuild,
  type PipelineStep,
} from './model'

const BUILD = 'auth-rate-limit'

/** A zeroed tick-counters payload, the shape every dispatcher tick fact carries. */
function tickCounters(): Record<string, number> {
  return {
    merged: 0,
    closed: 0,
    conflicted: 0,
    abandoned: 0,
    discarded: 0,
    janitorFailed: 0,
    recovered: 0,
    dispatchFailed: 0,
    resumed: 0,
    swept: 0,
    dispatched: 0,
    authored: 0,
    bounced: 0,
    claimRaces: 0,
    invalidTickets: 0,
    dependencyBlocked: 0,
    harvestStarted: 0,
    harvestResumed: 0,
    harvestCompleted: 0,
    harvestEscalated: 0,
    harvestFailed: 0,
  }
}

/** The catalog's allowed author per repository event type — the default actor
 * `appendTestRepoEvents` applies when a table entry omits one. */
function defaultRepoActor(type: RepositoryEvent['type']): Actor {
  if (
    type === 'dispatcher.operator-reported' ||
    type === 'dispatcher.intake-set' ||
    type === 'dispatcher.pause-set' ||
    type === 'dispatcher.auto-merge-default-set' ||
    type === 'harvest.pause-requested' ||
    type === 'harvest.resume-requested'
  ) {
    return humanActor('op')
  }
  if (type === 'harvest.proposals.submitted' || type === 'harvest.review.verdict') {
    return agentActor('harvest', 's1')
  }
  if (type.startsWith('dispatcher.')) return DISPATCHER
  if (type.startsWith('orchestrator.sandbox.')) return humanActor('op')
  return KERNEL
}

/** Journal one validated repository event — the test-side mirror of
 * `store.appendRepo` that keeps the event tables in the AUT-545 equivalence
 * tests below terse: each entry names its type and payload, and the catalog's
 * allowed actor for that type is applied unless the entry overrides it. */
async function appendTestRepoEvents(
  store: MemoryBuildStore,
  repo: string,
  events: Array<{ actor?: Actor; type: RepositoryEvent['type']; payload: unknown }>,
): Promise<void> {
  await store.ensureRepo(repo)
  for (const event of events) {
    const { type, payload } = event
    const actor = event.actor ?? defaultRepoActor(type)
    await store.appendRepo(repo, {
      actor,
      type,
      payload,
    } as Parameters<MemoryBuildStore['appendRepo']>[1])
  }
}

/** Default policy: maxVerifyAttempts 3, maxReviewRounds 6. `[finalize].steps`
 * defaults to `[]` — the DEFAULT config path, and the one the merge row's
 * vacuous-`every` window lives in. */
const CONFIG = parseConfig(`
[tickets]
source = "file"
readyState = "ready"

[commands]
lint = "bun lint"
test = "bun test"

[verify]
steps = ["lint", "test"]

[verify.lint]
kind = "check"
command = "lint"

[verify.test]
kind = "check"
command = "test"
`)

/** Same, with a finalize post-step. */
const CONFIG_POST_STEPS = parseConfig(`
[tickets]
source = "file"
readyState = "ready"

[commands]
lint = "bun lint"
test = "bun test"

[verify]
steps = ["lint", "test"]

[verify.lint]
kind = "check"
command = "lint"

[verify.test]
kind = "check"
command = "test"

[finalize]
steps = ["changelog"]

[finalize.changelog]
kind = "agent"
skill = "ab-changelog"
`)

// ── Fixture plumbing (reducer-test style: seq by index, every write validated)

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

function ev<T extends EventType>(type: T, payload: PayloadInput<T>): EventWrite {
  return validateEventWrite({ actor: defaultActor(type), type, payload })
}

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

function withAutoMergeDeferral(writes: EventWrite[], summary: string): EventWrite[] {
  const commandSeq = writes.length + 1
  return [
    ...writes,
    ev('build.auto-merge-requested', {}),
    ev('observation.recorded', {
      id: `obs_${commandSeq}`,
      kind: 'followup',
      summary,
      refs: [autoMergeDeferralRef(7, commandSeq)],
    }),
  ]
}

const RECORD: BuildRecord = {
  slug: BUILD,
  repo: '/repos/app',
  ticket: { source: 'linear', id: 'ENG-42', title: 'Auth rate limiting' },
  createdAt: '2026-01-01T00:00:00.000Z',
  updatedAt: '2026-01-01T00:00:00.000Z',
}

function finding(id: string): Finding {
  return { id, severity: 'blocking', summary: `finding ${id}`, persists: [] }
}

// ── Fixture segments ─────────────────────────────────────────────────────────

function prelude(): EventWrite[] {
  return [
    ev('build.created', {
      ticket: { source: 'linear', id: 'ENG-42', title: 'Auth rate limiting' },
      repo: '/repos/app',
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

function planRound(round: number, verdict: 'approve' | 'revise'): EventWrite[] {
  return [
    ev('plan.started', { round }),
    ev('plan.completed', { round, artifact: { kind: 'plan', rev: round - 1 } }),
    ev('plan-review.started', { round }),
    ev('plan-review.verdict', {
      round,
      verdict,
      findings: verdict === 'revise' ? [finding(`f_p${round}`)] : [],
      artifact: { kind: 'plan-review', rev: round - 1 },
    }),
  ]
}

function codeRound(round: number, verdict: 'approve' | 'revise'): EventWrite[] {
  return [
    ev('implement.started', { round }),
    ev('implement.completed', {
      round,
      commits: { base: 'sha-base', head: `sha-r${round}` },
      artifact: { kind: 'implement-notes', rev: round - 1 },
    }),
    ev('code-review.started', { round }),
    ev('code-review.verdict', {
      round,
      verdict,
      findings: verdict === 'revise' ? [finding(`f_c${round}`)] : [],
      artifact: { kind: 'code-review', rev: round - 1 },
    }),
  ]
}

function verifyRun(step: string, attempt: number, pass: boolean): EventWrite[] {
  return [
    ev('verify.started', { step, attempt }),
    ev('verify.completed', {
      step,
      attempt,
      pass,
      ...(pass ? {} : { report: { kind: `verify-report:${step}`, rev: 0 } }),
    }),
  ]
}

function verifySkip(step: string, attempt: number, reason: string): EventWrite[] {
  return [
    ev('verify.started', { step, attempt }),
    ev('verify.completed', { step, attempt, outcome: 'skipped', reason }),
  ]
}

function finalized(): EventWrite[] {
  return [
    ev('finalize.started', {}),
    ev('finalize.completed', {
      pr: { number: 7, url: 'https://github.com/defrex/app/pull/7', headSha: 'sha-r1' },
    }),
  ]
}

function reviseSpec(escalationSeq: number, phase: Phase): EventWrite[] {
  return [
    ev('escalation.raised', {
      id: 'e_respec',
      phase,
      source: 'policy',
      policyCause: 'phase-attempt-limit',
      question: 'the spec does not say what to do here',
    }),
    ev('escalation.answered', {
      id: 'e_respec',
      answer: 'rewriting the spec',
      resolution: 'revise-spec',
    }),
    ev('spec.revised', { artifact: { kind: 'spec', rev: 1 }, escalation: escalationSeq }),
  ]
}

/** The happy path up to (and including) the code-review approve at round 1. */
function throughCodeReview(): EventWrite[] {
  return [...prelude(), ...planRound(1, 'approve'), ...codeRound(1, 'approve')]
}

// ── The projection under the guards ──────────────────────────────────────────

function stepFor(build: DashboardBuild, label: string): PipelineStep | undefined {
  return build.steps.find((s) => s.label === label)
}

function stateOf(build: DashboardBuild, label: string): PipelineStep['state'] | undefined {
  return stepFor(build, label)?.state
}

/**
 * Project a log AND run the generic guards over the result. Every scenario in
 * this file goes through here — that is the point of the guards.
 */
function project(log: AbEvent[], config: Config = CONFIG): DashboardBuild {
  const build = projectBuild(RECORD, reduceBuild(log), config, log)
  if (build === null) throw new Error('projectBuild returned null — the build is not active')
  guardA(log, build)
  guardB(log, build, config)
  return build
}

/**
 * **Guard A — no `done` after an unsettled step**, plus at most one `current`.
 * Both `pending` and `provisional` are unsettled: the latter proves output was
 * produced, not that the engine has stopped re-running the step.
 *
 * Skipped once the build has reconciled: §15.7 deliberately loops verify back
 * BEHIND a completed finalize, so `verify:test [ ] … finalize [x]` is correct
 * there and the linear reading no longer holds. The exclusion keys off a
 * `reconcile.completed` in the LOG rather than off the finalize row, so a
 * buggy row can never switch its own guard off — which matters, because
 * `finalize [x]` sitting after a pending plan is exactly the defect
 * `f_03d0f6d4` was. (Without a reconcile, verify can only be pending while
 * finalize is done if a restart happened, and a restart un-does finalize too.)
 */
function guardA(log: AbEvent[], build: DashboardBuild): void {
  const currents = build.steps.filter((s) => s.state === 'current')
  expect(currents.length).toBeLessThanOrEqual(1)

  if (log.some((e) => e.type === 'reconcile.completed')) return
  // `merge` is never done and sits past the epilogue rows; the core pipeline is
  // what must read linearly.
  const core = build.steps.filter((s) => s.label !== 'merge' && s.label !== 'reconcile')
  const firstUnsettled = core.findIndex((s) => s.state !== 'done')
  if (firstUnsettled === -1) return
  expect(core.slice(firstUnsettled).filter((s) => s.state === 'done')).toEqual([])
}

/**
 * **Guard B — the engine oracle.** The plan-wide semantic (*a step is `done`
 * iff the engine will not re-run it*) made executable: ask `decideNext` what
 * runs next and assert that step is not rendered `done`.
 *
 * This is the guard that compares against the engine itself rather than
 * against a shape a row happens to have, which is why it catches the defects
 * shape-based guards structurally cannot (`f_9ce5ba8d`'s row is
 * `implement [x] code-review [x] verify [ ]` — every done precedes every
 * pending, so no ordering guard can see it).
 *
 * It has **two halves**, because `done` was never the only predicate that can
 * disagree with the engine — `f_7edf2816` was a `current` that did:
 *
 *   B1. the step the engine names is not `done`.
 *   B2. if a row is `current`, the engine names THAT phase.
 *
 * B2 is the sound direction only. The converse — "the named phase IS current"
 * — is **not** an invariant and must not be asserted: `run-phase plan` is also
 * the answer when plan is merely DUE, and the plan documents intentional
 * zero-current windows (see the test below). B2 rests on §15.6-C instead: a
 * started-without-terminal phase is exactly what the engine re-runs FROM ITS
 * START, so if something is genuinely running, `decideNext` names it. A
 * non-run decision (wait / acknowledge / raise-escalation) names no phase and
 * is exempt.
 *
 * **Known blind spot:** a `wait` decision names no phase — and that covers the
 * two durable, human-paced states an operator stares hardest at (blocked on an
 * escalation; awaiting a spec revision). Those get explicit hand-written cases
 * below. Do NOT read a green Guard B as covering them.
 */
function guardB(log: AbEvent[], build: DashboardBuild, config: Config): void {
  const decision = decideNext(log, config)
  const notDone = (label: string): void => {
    const step = stepFor(build, label)
    expect(step).toBeDefined()
    expect(step?.state).not.toBe('done')
  }

  // B1 — the engine's next step is not already ticked.
  switch (decision.kind) {
    case 'run-phase':
      notDone(decision.phase)
      break
    case 'run-check':
    case 'run-agent-verify':
    case 'evaluate-verify':
      notDone(verifyPhase(decision.step))
      break
    case 'run-finalize-step':
      notDone(decision.step)
      break
    default:
      break
  }

  // B2 — nothing else claims to be running. `merge` is exempt: it is not a
  // phase, and when it is current the engine is parked on `wait{awaiting-pr}`,
  // which this switch already skips.
  const named =
    decision.kind === 'run-phase'
      ? decision.phase
      : decision.kind === 'run-check' ||
          decision.kind === 'run-agent-verify' ||
          decision.kind === 'evaluate-verify'
        ? verifyPhase(decision.step)
        : undefined
  if (named === undefined) return
  const current = build.steps.find((s) => s.state === 'current')
  if (current === undefined) return
  expect(current.label).toBe(named)
}

// ── Tests ────────────────────────────────────────────────────────────────────

describe('projectBuild: the dashboard-visible build filter', () => {
  test('heartbeat and lease differences do not change running or abort-cleanup rows', () => {
    const withoutLiveness = { ...RECORD }
    const withLiveness: BuildRecord = {
      ...RECORD,
      heartbeatAt: '2026-01-02T15:00:00.000Z',
      lease: { holder: 'runner-1', expiresAt: '2026-01-02T15:01:00.000Z' },
    }

    const runningLog = toLog(prelude())
    const runningState = reduceBuild(runningLog)
    expect(projectBuild(withLiveness, runningState, CONFIG, runningLog)).toEqual(
      projectBuild(withoutLiveness, runningState, CONFIG, runningLog),
    )

    const abortedLog = toLog([...prelude(), ev('build.aborted', {})])
    const abortedState = reduceBuild(abortedLog)
    const cleaning = projectBuild(withLiveness, abortedState, CONFIG, abortedLog)
    expect(cleaning).toEqual(projectBuild(withoutLiveness, abortedState, CONFIG, abortedLog))
    expect(cleaning?.status).toBe('cleaning')
    expect(cleaning).not.toHaveProperty('progress')
  })

  test('lifecycle rows and abort cleanup are listed; only completed builds are excluded', () => {
    const queued = toLog(prelude().slice(0, 3)) // no runner.attached
    expect(projectBuild(RECORD, reduceBuild(queued), CONFIG, queued)).toMatchObject({
      status: 'queued',
      dispatch: 'runner attachment pending',
      steps: [],
    })

    const running = toLog(prelude())
    expect(projectBuild(RECORD, reduceBuild(running), CONFIG, running)).not.toBeNull()

    const done = toLog([...prelude(), ev('build.completed', { outcome: 'merged' })])
    expect(projectBuild(RECORD, reduceBuild(done), CONFIG, done)).toBeNull()

    const aborted = toLog([...prelude(), ev('build.aborted', {})])
    expect(projectBuild(RECORD, reduceBuild(aborted), CONFIG, aborted)).toMatchObject({
      status: 'cleaning',
      abortProgress: 'running work stopped; abort cleanup pending or in progress',
    })

    const cleanupCompleted = toLog([
      ...prelude(),
      ev('build.aborted', {}),
      ev('build.completed', { outcome: 'abandoned' }),
    ])
    expect(projectBuild(RECORD, reduceBuild(cleanupCompleted), CONFIG, cleanupCompleted)).toBeNull()

    const paused = toLog([...prelude(), ev('build.paused', {})])
    expect(projectBuild(RECORD, reduceBuild(paused), CONFIG, paused)?.status).toBe('paused')
  })

  test('a done build with an open post-completion escalation is a blocked row until acknowledged', () => {
    const question = 'Integration result requires attention: verified a, merged b.'
    const audit = {
      ...ev('escalation.raised', {
        id: 'integration-audit',
        phase: 'verify:integration',
        source: 'agent',
        question,
      }),
      actor: KERNEL,
    }
    const done = [...prelude(), ev('build.completed', { outcome: 'merged' }), audit]
    const escalated = toLog(done)
    const row = projectBuild(RECORD, reduceBuild(escalated), CONFIG, escalated)
    expect(row).toMatchObject({
      status: 'blocked',
      statusBasis: { resting: 'blocked', runner: false, done: true },
      blockers: [question],
    })
    expect(row).not.toHaveProperty('slot')
    expect(buildStatusText({ status: row!.status, basis: row!.statusBasis! })).toMatchObject({
      word: 'BLOCKED',
      note: 'done',
      tone: 'alert',
    })
    expect(buildActionAvailability(row!)).toEqual({
      abort: false,
      discard: false,
      autoMerge: false,
      answer: true,
    })
    // A command recorded after completion never reads as aborting or pausing.
    const commanded = toLog([...done, ev('build.abort-requested', {})])
    expect(projectBuild(RECORD, reduceBuild(commanded), CONFIG, commanded)?.status).toBe('blocked')

    const acknowledged = toLog([
      ...done,
      ev('escalation.answered', { id: 'integration-audit', answer: 'ok', resolution: 'retry' }),
    ])
    expect(projectBuild(RECORD, reduceBuild(acknowledged), CONFIG, acknowledged)).toBeNull()
    // The abort closes the question open when it was accepted; one raised
    // after it stays visible.
    const abandoned = toLog([
      ...prelude(),
      audit,
      ev('build.aborted', {}),
      ev('build.completed', { outcome: 'abandoned' }),
    ])
    expect(projectBuild(RECORD, reduceBuild(abandoned), CONFIG, abandoned)).toBeNull()
    const lateRaise = toLog([
      ...prelude(),
      ev('build.aborted', {}),
      ev('build.completed', { outcome: 'abandoned' }),
      audit,
    ])
    expect(projectBuild(RECORD, reduceBuild(lateRaise), CONFIG, lateRaise)).toMatchObject({
      status: 'blocked',
      statusBasis: { done: true },
      blockers: [question],
    })

    // A landed node: every step done, the question as its row alert, listed
    // once for attention.
    const node = toLog([
      ev('build.created', {
        ticket: { source: 'linear', id: 'ENG-42', title: 'Auth rate limiting' },
        repo: '/repos/app',
        baseBranch: 'main',
        kind: 'node',
      }),
      ev('build.completed', { outcome: 'merged' }),
      audit,
    ])
    const nodeRow = projectBuild(RECORD, reduceBuild(node), CONFIG, node)!
    expect(nodeRow.integrationRow?.alert).toEqual({ tone: 'red', text: question })
    expect(nodeRow.integrationRow?.steps.every((step) => step.state === 'done')).toBe(true)
    expect(projectAttention([nodeRow]).map((item) => [item.kind, item.text])).toEqual([
      ['escalation', question],
    ])
  })

  test('queued rows name pending boundaries, durable failures, and discard intent', () => {
    const failed = toLog([
      ev('build.created', {
        ticket: { source: 'linear', id: 'ENG-42' },
        repo: '/repos/app',
        baseBranch: 'main',
      }),
      ev('dispatch.failed', { stage: 'workspace', attempt: 3, error: 'missing credentials' }),
    ])
    expect(projectBuild(RECORD, reduceBuild(failed), CONFIG, failed)?.dispatch).toBe(
      'dispatch workspace failed (attempt 3): missing credentials',
    )

    const commentRecovered = toLog([
      ...prelude()
        .slice(0, 3)
        .map(({ actor, type, payload }) => ({ actor, type, payload })),
      ev('dispatch.failed', { stage: 'comment', attempt: 1, error: 'tracker offline' }),
      ev('dispatch.comment-posted', {}),
    ])
    expect(
      projectBuild(RECORD, reduceBuild(commentRecovered), CONFIG, commentRecovered)?.dispatch,
    ).toBe('runner attachment pending')

    const discarding = toLog([
      ...failed.map(({ actor, type, payload }) => ({ actor, type, payload })),
      ev('build.discard-requested', {}),
    ])
    expect(projectBuild(RECORD, reduceBuild(discarding), CONFIG, discarding)?.dispatch).toContain(
      'discard requested',
    )
  })

  test('projects a durable setup error until a successful attachment clears it', () => {
    const failed = toLog([
      ...prelude().map(({ actor, type, payload }) => ({ actor, type, payload })),
      ev('runner.setup-failed', {
        command: 'bun install',
        attempt: 2,
        exitStatus: 1,
        output: 'missing package.json',
      }),
    ])
    expect(projectBuild(RECORD, reduceBuild(failed), CONFIG, failed)?.setupError).toBe(
      '[commands].setup "bun install" failed (attempt 2, exit status 1): missing package.json',
    )

    const recovered = toLog([
      ...failed.map(({ actor, type, payload }) => ({ actor, type, payload })),
      ev('runner.attached', { instance: 'runner-2', host: 'local' }),
    ])
    expect(
      projectBuild(RECORD, reduceBuild(recovered), CONFIG, recovered)?.setupError,
    ).toBeUndefined()
  })

  test('projects durable system provisioning diagnostics through the shared setup field', () => {
    const diagnostic =
      'system provisioning step "browser-smoke" failed\nstdout:\nserver ready\nstderr:\nchromium missing\nremediation: rerun ab init --validate'
    const failed = toLog([
      ...prelude().map(({ actor, type, payload }) => ({ actor, type, payload })),
      ev('infrastructure.failed', {
        provider: 'vercel-sandbox',
        workspaceRef: 'sandbox-g0',
        instance: 'i1',
        operation: 'provision',
        cause: 'provider-error',
        attempt: 2,
        retryable: true,
        cleanupPending: false,
        error: diagnostic,
      }),
    ])
    expect(projectBuild(RECORD, reduceBuild(failed), CONFIG, failed)?.setupError).toBe(
      `vercel-sandbox provision failed (attempt 2, provider-error): ${diagnostic}`,
    )
  })

  test('carries reducer-projected review round ceilings and clears them on spec revision', () => {
    const withCeiling = toLog([
      ...prelude(),
      ev('escalation.raised', {
        id: 'esc-rounds',
        phase: 'code-review',
        round: 6,
        source: 'policy',
        policyCause: 'review-round-limit',
        question: 'round limit',
      }),
      ev('escalation.answered', {
        id: 'esc-rounds',
        answer: 'continue',
        resolution: 'retry',
        reviewRoundCeiling: 10,
      }),
    ])
    expect(
      projectBuild(RECORD, reduceBuild(withCeiling), CONFIG, withCeiling)?.reviewRoundCeilings,
    ).toEqual({ code: 10 })

    const revised = toLog([
      ...withCeiling.map(({ actor, type, payload }) => ({ actor, type, payload })),
      ev('spec.revised', { artifact: { kind: 'spec', rev: 1 }, escalation: 5 }),
    ])
    expect(projectBuild(RECORD, reduceBuild(revised), CONFIG, revised)).not.toHaveProperty(
      'reviewRoundCeilings',
    )
  })

  test('buildDashboard drops only terminals and sorts by slug for a stable frame', () => {
    const activeLog = toLog(prelude())
    const queuedLog = toLog(prelude().slice(0, 3))
    const goneLog = toLog([...prelude(), ev('build.completed', { outcome: 'merged' })])
    const active = reduceBuild(activeLog)
    const queued = reduceBuild(queuedLog)
    const gone = reduceBuild(goneLog)
    const model = buildDashboard(
      [
        { record: { ...RECORD, slug: 'zebra' }, state: active, events: activeLog },
        { record: { ...RECORD, slug: 'queued' }, state: queued, events: queuedLog },
        { record: { ...RECORD, slug: 'gone' }, state: gone, events: goneLog },
        { record: { ...RECORD, slug: 'alpha' }, state: active, events: activeLog },
      ],
      CONFIG,
      { repo: '/repos/app', queued: 2, triage: 4 },
    )
    expect(model.builds.map((b) => b.slug)).toEqual(['alpha', 'queued', 'zebra'])
    expect(model).toMatchObject({
      repo: '/repos/app',
      queued: 2,
      triage: 4,
      active: { current: 3, limit: 1 },
      drained: false,
      repositoryPaused: false,
      defaultAutoMerge: false,
      harvestPaused: false,
    })
    expect(model.warningLines).toBeUndefined()
    expect('mode' in model).toBe(false)

    const alpha = projectBuild({ ...RECORD, slug: 'alpha' }, active, CONFIG, activeLog)
    const queuedRow = projectBuild({ ...RECORD, slug: 'queued' }, queued, CONFIG, queuedLog)
    const zebra = projectBuild({ ...RECORD, slug: 'zebra' }, active, CONFIG, activeLog)
    if (alpha === null || queuedRow === null || zebra === null) {
      throw new Error('expected nonterminal rows')
    }
    const held = { state: 'held' } as const
    const preprojected = buildDashboardFromProjected([zebra, queuedRow, alpha], {
      repo: '/repos/app',
      queued: 2,
      activeCount: 3,
      capacity: 1,
      capacityProjection: {
        configured: 1,
        occupied: 3,
        effective: 1,
        borrowingNodes: [],
        slots: { alpha: held, queued: held, zebra: held },
      },
      triage: 4,
    })
    expect(preprojected).toEqual(model)
    expect(preprojected).not.toHaveProperty('drift')
    expect(preprojected.triage).toBe(4)
    expect(preprojected).not.toHaveProperty('observations')
    // Rows carry their slot state from the projection on copies; cached
    // projected rows stay intact.
    expect(preprojected.builds).toEqual(
      [alpha, queuedRow, zebra].map((row) => ({ ...row, slot: held })),
    )
    for (const row of [alpha, queuedRow, zebra]) expect(row).not.toHaveProperty('slot')
    // Without a projection a row's slot state is unknown: absent.
    const unknown = buildDashboardFromProjected([alpha], {
      repo: '/repos/app',
      queued: 0,
      activeCount: 1,
      capacity: 1,
    })
    expect(unknown.builds[0]).toBe(alpha)

    const settings = buildDashboard([], CONFIG, { repo: '/repos/app', queued: 2 }, [
      {
        repo: '/repos/app',
        seq: 1,
        ts: '2026-07-20T00:00:00.000Z',
        actor: humanActor('operator'),
        type: 'dispatcher.intake-set',
        payload: { enabled: false },
      },
      {
        repo: '/repos/app',
        seq: 2,
        ts: '2026-07-20T00:00:01.000Z',
        actor: humanActor('operator'),
        type: 'dispatcher.auto-merge-default-set',
        payload: { enabled: true },
      },
    ])
    expect(settings.drained).toBe(true)
    expect(settings.repositoryPaused).toBe(false)
    expect(settings.defaultAutoMerge).toBe(true)

    const paused = buildDashboard([], CONFIG, { repo: '/repos/app', queued: 1 }, [
      {
        repo: '/repos/app',
        seq: 1,
        ts: '2026-07-20T00:00:00.000Z',
        actor: humanActor('operator'),
        type: 'dispatcher.pause-set',
        payload: { enabled: true },
      },
      {
        repo: '/repos/app',
        seq: 2,
        ts: '2026-07-20T00:00:01.000Z',
        actor: humanActor('operator'),
        type: 'dispatcher.intake-set',
        payload: { enabled: true },
      },
      {
        repo: '/repos/app',
        seq: 3,
        ts: '2026-07-20T00:00:02.000Z',
        actor: humanActor('operator'),
        type: 'dispatcher.auto-merge-default-set',
        payload: { enabled: true },
      },
    ])
    expect(paused.repositoryPaused).toBe(true)
    expect(paused.drained).toBe(false)
    expect(paused.defaultAutoMerge).toBe(true)

    const resumed = buildDashboard([], CONFIG, { repo: '/repos/app', queued: 1 }, [
      {
        repo: '/repos/app',
        seq: 1,
        ts: '2026-07-20T00:00:00.000Z',
        actor: humanActor('operator'),
        type: 'dispatcher.pause-set',
        payload: { enabled: true },
      },
      {
        repo: '/repos/app',
        seq: 2,
        ts: '2026-07-20T00:00:01.000Z',
        actor: humanActor('operator'),
        type: 'dispatcher.pause-set',
        payload: { enabled: false },
      },
    ])
    expect(resumed.repositoryPaused).toBe(false)
  })

  test('process-local warnings are optional header state, not a reserved blank row', () => {
    const clean = buildDashboard([], CONFIG, {
      repo: '/repos/app',
      queued: 0,
    })
    const warned = buildDashboard([], CONFIG, {
      repo: '/repos/app',
      queued: 0,
      warningLines: ['store unavailable', 'autobuild.toml: [roles.ghost] is declared'],
    })
    // An empty array is the same absence as an omitted field: no chrome.
    const empty = buildDashboard([], CONFIG, {
      repo: '/repos/app',
      queued: 0,
      warningLines: [],
    })
    expect(clean.warningLines).toBeUndefined()
    expect(empty.warningLines).toBeUndefined()
    expect(warned.warningLines).toEqual([
      'store unavailable',
      'autobuild.toml: [roles.ghost] is declared',
    ])
  })

  test('the header gate follows acknowledgements, not pending commands or a synthetic row', async () => {
    const store = new MemoryBuildStore()
    await store.ensureRepo('/repos/app')
    await store.appendRepo('/repos/app', {
      actor: humanActor('operator'),
      type: 'harvest.pause-requested',
      payload: {},
    })
    let model = buildDashboard(
      [],
      CONFIG,
      { repo: '/repos/app', queued: 2 },
      await store.getRepoEvents('/repos/app'),
    )
    expect(model.harvestPaused).toBe(false)
    expect(model.harvest).toBeUndefined()

    await store.appendRepo('/repos/app', {
      actor: KERNEL,
      type: 'harvest.paused',
      payload: {},
    })
    model = buildDashboard(
      [],
      CONFIG,
      { repo: '/repos/app', queued: 2 },
      await store.getRepoEvents('/repos/app'),
    )
    expect(model.harvestPaused).toBe(true)
    expect(model.harvest).toBeUndefined()

    await store.appendRepo('/repos/app', {
      actor: humanActor('other-operator'),
      type: 'harvest.resume-requested',
      payload: {},
    })
    model = buildDashboard(
      [],
      CONFIG,
      { repo: '/repos/app', queued: 2 },
      await store.getRepoEvents('/repos/app'),
    )
    expect(model.harvestPaused).toBe(true)

    await store.appendRepo('/repos/app', {
      actor: KERNEL,
      type: 'harvest.resumed',
      payload: {},
    })
    model = buildDashboard(
      [],
      CONFIG,
      { repo: '/repos/app', queued: 2 },
      await store.getRepoEvents('/repos/app'),
    )
    expect(model.harvestPaused).toBe(false)
  })
})

describe('projectBuild: native auto-merge display state', () => {
  test('distinguishes off, requested, enabled, and pending cancellation', () => {
    const off = toLog(prelude())
    expect(project(off).autoMerge).toBe('off')

    const requested = toLog([
      ...prelude(),
      ev('build.auto-merge-requested', {}), // seq 5
    ])
    expect(project(requested).autoMerge).toBe('requested')

    const enabled = toLog([
      ...prelude(),
      ev('build.auto-merge-requested', {}), // seq 5
      ev('pr.auto-merge-enabled', { commandSeq: 5 }),
    ])
    expect(project(enabled).autoMerge).toBe('enabled')

    const clearedBeforePr = toLog([
      ...prelude(),
      ev('build.auto-merge-requested', {}),
      ev('build.auto-merge-cancelled', {}),
    ])
    expect(project(clearedBeforePr).autoMerge).toBe('off')

    const cancelling = toLog([
      ...prelude(),
      ev('finalize.completed', {
        pr: { number: 7, url: 'https://github.com/acme/app/pull/7', headSha: 'head' },
      }), // seq 5
      ev('build.auto-merge-requested', {}), // seq 6
      ev('pr.auto-merge-enabled', { commandSeq: 6 }),
      ev('build.auto-merge-cancelled', {}), // seq 8
    ])
    expect(projectBuild(RECORD, reduceBuild(cancelling), CONFIG, cancelling)?.autoMerge).toBe(
      'cancelling',
    )

    const disabled = toLog([
      ...prelude(),
      ev('finalize.completed', {
        pr: { number: 7, url: 'https://github.com/acme/app/pull/7', headSha: 'head' },
      }),
      ev('build.auto-merge-requested', {}),
      ev('pr.auto-merge-enabled', { commandSeq: 6 }),
      ev('build.auto-merge-cancelled', {}),
      ev('pr.auto-merge-disabled', { commandSeq: 8 }),
    ])
    expect(projectBuild(RECORD, reduceBuild(disabled), CONFIG, disabled)?.autoMerge).toBe('off')
  })
})

describe('projectBuild: effective status (a DISPLAY rule, not a lifecycle one)', () => {
  test('setup no-progress escalation projects the same blocker for terminal and web views', () => {
    const question = '3 empty executions; dispatcher expected verify:unit'
    const log = toLog([
      ...prelude(),
      ev('escalation.raised', {
        id: 'empty',
        phase: 'setup',
        source: 'policy',
        policyCause: 'execution-no-progress',
        question,
      }),
    ])
    const build = project(log)
    expect(build.status).toBe('blocked')
    expect(build.blockers).toEqual([question])
  })

  const blockedAndPaused = toLog([
    ...prelude(),
    ev('plan.started', { round: 1 }),
    ev('escalation.raised', {
      id: 'e_1',
      phase: 'plan',
      round: 1,
      source: 'agent',
      question: 'which rate limit algorithm?',
    }),
    ev('build.paused', {}),
  ])

  test('open escalation + build.paused ⇒ blocked, with the pause still visible', () => {
    const build = project(blockedAndPaused)
    expect(build.status).toBe('blocked')
    expect(build.alsoPaused).toBe(true)
    expect(build.blockers).toEqual(['which rate limit algorithm?'])
  })

  test('…and the LIFECYCLE is untouched — the reducer still says paused', () => {
    // §15.5's precedence (paused > blocked) is deliberate: pausing is the
    // operator's explicit instruction. The spec asks for the opposite
    // VISUALLY, and "changing lifecycle semantics" is out of scope — so the
    // override lives in the display and this assertion pins that it stayed
    // there. `decideNext` must still park a paused+blocked build on `paused`.
    expect(reduceBuild(blockedAndPaused).status).toBe('paused')
    expect(decideNext(blockedAndPaused, CONFIG)).toEqual({ kind: 'wait', reason: 'paused' })
  })

  test('pending commands project pausing and resuming, with cancellation returning to running', () => {
    const pausingWrites = [
      ...prelude(),
      ev('plan.started', { round: 1 }),
      ev('build.pause-requested', {}),
    ]
    const pausingLog = toLog(pausingWrites)
    expect(project(pausingLog).status).toBe('pausing')
    expect(dashboardBuildControl('pausing')).toEqual({
      key: 'p',
      action: 'cancel-pause',
      label: 'cancel pause',
    })

    const cancelledLog = toLog([...pausingWrites, ev('build.resume-requested', {})])
    expect(project(cancelledLog).status).toBe('running')
    expect(dashboardBuildControl('running')?.key).toBe('p')

    const resumingLog = toLog([
      ...prelude(),
      ev('plan.started', { round: 1 }),
      ev('build.paused', {}),
      ev('build.resume-requested', {}),
    ])
    expect(project(resumingLog).status).toBe('resuming')
    expect(dashboardBuildControl('resuming')).toBeUndefined()
    expect(dashboardBuildControl('paused')?.key).toBe('r')
    expect(dashboardBuildControl('blocked')?.key).toBe('r')
  })

  test('abort intent outranks queued, running, pause transitions, and blocked overlaps', () => {
    const blocked = [
      ...prelude(),
      ev('plan.started', { round: 1 }),
      ev('escalation.raised', {
        id: 'e_abort',
        phase: 'plan',
        round: 1,
        source: 'agent',
        question: 'still blocked?',
      }),
      ev('build.paused', {}),
    ]
    const cases: EventWrite[][] = [
      [...prelude().slice(0, 3), ev('build.abort-requested', {})],
      [...prelude(), ev('build.abort-requested', {})],
      [...prelude(), ev('build.pause-requested', {}), ev('build.abort-requested', {})],
      [...prelude(), ev('build.paused', {}), ev('build.abort-requested', {})],
      [
        ...prelude(),
        ev('build.paused', {}),
        ev('build.resume-requested', {}),
        ev('build.abort-requested', {}),
      ],
      [...blocked, ev('build.abort-requested', {})],
      [
        ...prelude(),
        ev('plan.started', { round: 1 }),
        ev('escalation.raised', {
          id: 'e_answered_abort',
          phase: 'plan',
          round: 1,
          source: 'agent',
          question: 'Continue?',
        }),
        ev('escalation.answered', {
          id: 'e_answered_abort',
          answer: 'Abort this build.',
          resolution: 'abort',
        }),
      ],
    ]

    for (const writes of cases) {
      const log = toLog(writes)
      const row = projectBuild(RECORD, reduceBuild(log), CONFIG, log)
      expect(row?.status).toBe('aborting')
      expect(row?.abortProgress).toContain('abort requested')
      expect(row?.steps).toEqual([])
      expect(dashboardBuildControl(row!.status)).toBeUndefined()
    }
  })

  test('terminal outcomes outrank later explicit and escalation-answer abort intent', () => {
    const cases = [
      { terminal: 'aborted' as const, source: 'explicit' as const },
      { terminal: 'aborted' as const, source: 'answer' as const },
      { terminal: 'done' as const, source: 'explicit' as const },
      { terminal: 'done' as const, source: 'answer' as const },
    ]

    for (const { terminal, source } of cases) {
      const escalation =
        source === 'answer'
          ? [
              ev('plan.started', { round: 1 }),
              ev('escalation.raised', {
                id: `e_terminal_${terminal}`,
                phase: 'plan' as const,
                round: 1,
                source: 'agent' as const,
                question: 'Should this build stop?',
              }),
            ]
          : []
      const terminalEvent =
        terminal === 'aborted'
          ? ev('build.aborted', {})
          : ev('build.completed', { outcome: 'merged' })
      const lateAbort =
        source === 'explicit'
          ? ev('build.abort-requested', {})
          : ev('escalation.answered', {
              id: `e_terminal_${terminal}`,
              answer: 'Abort this build.',
              resolution: 'abort',
            })
      const log = toLog([...prelude(), ...escalation, terminalEvent, lateAbort])
      const state = reduceBuild(log)

      expect(state.status).toBe(terminal)
      // The abort closed the escalation, so a later answer to it is inert.
      expect(state.pendingCommands.some((command) => command.command === 'abort')).toBe(
        !(terminal === 'aborted' && source === 'answer'),
      )
      expect(decideNext(log, CONFIG)).toEqual({ kind: 'wait', reason: terminal })

      const row = projectBuild(RECORD, state, CONFIG, log)
      const dashboard = buildDashboard([{ record: RECORD, state, events: log }], CONFIG, {
        repo: '/repos/app',
        queued: 0,
      })
      expect(dashboard.active.current).toBe(0)

      if (terminal === 'aborted') {
        expect(row?.status).toBe('cleaning')
        expect(row?.abortProgress).toBe(
          'running work stopped; abort cleanup pending or in progress',
        )
        expect(row?.abortProgress).not.toContain('waiting')
        expect(dashboardBuildControl(row!.status)).toBeUndefined()
      } else {
        expect(row).toBeNull()
        expect(dashboard.builds).toEqual([])
      }
    }
  })

  test('acknowledgement changes aborting to cleaning, and cleanup visibility consumes no capacity', () => {
    const requestedLog = toLog([...prelude(), ev('build.abort-requested', {})])
    expect(projectBuild(RECORD, reduceBuild(requestedLog), CONFIG, requestedLog)?.status).toBe(
      'aborting',
    )

    const cleaningLog = toLog([
      ...prelude(),
      ev('build.abort-requested', {}),
      ev('build.aborted', {}),
      ev('workspace.released', {}),
    ])
    const cleaningState = reduceBuild(cleaningLog)
    const dashboard = buildDashboard(
      [{ record: RECORD, state: cleaningState, events: cleaningLog }],
      CONFIG,
      { repo: '/repos/app', queued: 0 },
    )
    expect(dashboard.builds).toHaveLength(1)
    expect(dashboard.builds[0]?.status).toBe('cleaning')
    expect(dashboard.active.current).toBe(0)

    const completedLog = toLog([
      ...cleaningLog.map(({ actor, type, payload }) => ({ actor, type, payload })),
      ev('build.completed', { outcome: 'abandoned' }),
    ])
    expect(projectBuild(RECORD, reduceBuild(completedLog), CONFIG, completedLog)).toBeNull()
  })

  test('paused alone stays paused; blocked alone stays blocked', () => {
    const paused = project(toLog([...prelude(), ev('build.paused', {})]))
    expect(paused.status).toBe('paused')
    expect(paused.alsoPaused).toBe(false)

    const blocked = project(
      toLog([
        ...prelude(),
        ev('plan.started', { round: 1 }),
        ev('escalation.raised', {
          id: 'e_1',
          phase: 'plan',
          round: 1,
          source: 'agent',
          question: 'which algorithm?',
        }),
      ]),
    )
    expect(blocked.status).toBe('blocked')
    expect(blocked.alsoPaused).toBe(false)
  })
})

describe('projectBuild: blockers', () => {
  test('every unresolved blocker shows; an answered one does not', () => {
    const build = project(
      toLog([
        ...prelude(),
        ev('plan.started', { round: 1 }),
        ev('escalation.raised', {
          id: 'e_1',
          phase: 'plan',
          round: 1,
          source: 'agent',
          question: 'first question',
        }),
        ev('escalation.raised', {
          id: 'e_2',
          phase: 'plan',
          round: 1,
          source: 'agent',
          question: 'second question',
        }),
        ev('escalation.answered', { id: 'e_1', answer: 'do it this way', resolution: 'guidance' }),
        ev('escalation.raised', {
          id: 'e_3',
          phase: 'plan',
          round: 1,
          source: 'agent',
          question: 'third question',
        }),
      ]),
    )
    expect(build.blockers).toEqual(['second question', 'third question'])
  })

  test('projection preserves escalation bytes across newlines, controls, and non-ASCII', () => {
    const question = 'first line\n\nfinal café\u001b[2J'
    const log = toLog([
      ...prelude(),
      ev('plan.started', { round: 1 }),
      ev('escalation.raised', {
        id: 'e_exact',
        phase: 'plan',
        round: 1,
        source: 'agent',
        question,
      }),
    ])
    const source = log.find((event) => event.type === 'escalation.raised')!
    expect(source.payload.question).toBe(question)
    expect(project(log).blockers).toEqual([question])
  })
})

describe('projectBuild: the plan loop', () => {
  test('a fresh build is all pending, with plan current', () => {
    const build = project(toLog([...prelude(), ev('plan.started', { round: 1 })]))
    expect(stateOf(build, 'plan')).toBe('current')
    expect(stateOf(build, 'plan-review')).toBe('pending')
    expect(build.steps.filter((s) => s.state === 'done')).toEqual([])
    expect(build.ticketId).toBe('ENG-42')
  })

  test('a completed producer is provisional while its reviewer is current', () => {
    const build = project(
      toLog([
        ...prelude(),
        ev('plan.started', { round: 1 }),
        ev('plan.completed', { round: 1, artifact: { kind: 'plan', rev: 0 } }),
        ev('plan-review.started', { round: 1 }),
      ]),
    )
    expect(stateOf(build, 'plan')).toBe('provisional')
    expect(stateOf(build, 'plan-review')).toBe('current')
  })

  test('a revise verdict leaves both current-round outputs provisional', () => {
    const build = project(toLog([...prelude(), ...planRound(1, 'revise')]))
    expect(stateOf(build, 'plan')).toBe('provisional')
    expect(stateOf(build, 'plan-review')).toBe('provisional')
  })

  test('the next producer round drops prior-round output and carries round 2', () => {
    const build = project(
      toLog([...prelude(), ...planRound(1, 'revise'), ev('plan.started', { round: 2 })]),
    )
    expect(stateOf(build, 'plan')).toBe('current')
    expect(stateOf(build, 'plan-review')).toBe('pending')
    expect(stepFor(build, 'plan')?.count).toBe(2)
    expect(stepFor(build, 'plan-review')?.count).toBe(2)
  })

  test('the zero-current window between plan.completed r2 and plan-review.started r2 is INTENTIONAL', () => {
    // The producer has output, but the pair is not durably settled until
    // approved and no phase is running. Do not patch this into a phantom
    // `current`; `provisional` is the display-only distinction.
    const build = project(
      toLog([
        ...prelude(),
        ...planRound(1, 'revise'),
        ev('plan.started', { round: 2 }),
        ev('plan.completed', { round: 2, artifact: { kind: 'plan', rev: 1 } }),
      ]),
    )
    expect(stateOf(build, 'plan')).toBe('provisional')
    expect(stateOf(build, 'plan-review')).toBe('pending')
    expect(build.steps.filter((s) => s.state === 'current')).toEqual([])
  })

  test('approval keeps both rows durably done', () => {
    const build = project(toLog([...prelude(), ...planRound(1, 'approve')]))
    expect(stateOf(build, 'plan')).toBe('done')
    expect(stateOf(build, 'plan-review')).toBe('done')
  })
})

describe('projectBuild: provisional code-loop output', () => {
  test('a completed implement is provisional while code-review is current', () => {
    const build = project(
      toLog([
        ...prelude(),
        ...planRound(1, 'approve'),
        ev('implement.started', { round: 1 }),
        ev('implement.completed', {
          round: 1,
          commits: { base: 'sha-base', head: 'sha-r1' },
          artifact: { kind: 'implement-notes', rev: 0 },
        }),
        ev('code-review.started', { round: 1 }),
      ]),
    )
    expect(stateOf(build, 'implement')).toBe('provisional')
    expect(stateOf(build, 'code-review')).toBe('current')
  })

  test('a revise verdict leaves both current-round outputs provisional', () => {
    const build = project(
      toLog([...prelude(), ...planRound(1, 'approve'), ...codeRound(1, 'revise')]),
    )
    expect(stateOf(build, 'implement')).toBe('provisional')
    expect(stateOf(build, 'code-review')).toBe('provisional')
  })

  test('current wins over a matching provisional output fact', () => {
    // A repeated start is the smallest validated raw-log fixture that makes
    // both facts true at once. Bypass the engine-oracle wrapper: this case
    // pins the projection helper's precedence, not a legal engine transition.
    const log = toLog([
      ...prelude(),
      ev('plan.started', { round: 1 }),
      ev('plan.completed', { round: 1, artifact: { kind: 'plan', rev: 0 } }),
      ev('plan.started', { round: 1 }),
    ])
    const build = projectBuild(RECORD, reduceBuild(log), CONFIG, log)
    expect(build).not.toBeNull()
    expect(stateOf(build!, 'plan')).toBe('current')
  })
})

// ── The regression suite: seven found instances, one per row ──────────────────
//
// Each names the finding that caught it. The shape is always the same: a
// reducer fact says "approved/passed/opened", the engine has since moved a
// boundary that invalidates it, and the row renders `done` for work that is
// about to re-run.

describe('f_9ce5ba8d: a verify failure reopens the code loop THE MOMENT it merges', () => {
  // Plan@3 identified this and closed it with `approval.round === implement.round`
  // — a clause that only engages once `implement.started` at the new round
  // lands. This asserts at the state that exposes the gap, NOT after it.
  const failedCycle = toLog([
    ...throughCodeReview(),
    ...verifyRun('lint', 1, true),
    ...verifyRun('test', 1, false),
  ])

  test('implement and code-review are NOT done before any implement.started r2', () => {
    const build = project(failedCycle)
    expect(stateOf(build, 'implement')).toBe('provisional')
    expect(stateOf(build, 'code-review')).toBe('provisional')
    // The engine has ALREADY decided to rewrite the code…
    expect(decideNext(failedCycle, CONFIG)).toMatchObject({
      kind: 'run-phase',
      phase: 'implement',
      round: 2,
    })
    // …while the reducer's full-log booleans still read approved. That gap is
    // the whole defect: `codeReviewApproved` is not a progress indicator.
    expect(reduceBuild(failedCycle).codeReviewApproved).toBe(true)
    expect(reduceBuild(failedCycle).implement.round).toBe(1)
  })

  test('…and still not done once implement.started r2 merges', () => {
    const build = project(toLog([...failedCycleWrites(), ev('implement.started', { round: 2 })]))
    expect(stateOf(build, 'implement')).toBe('current')
    expect(stateOf(build, 'code-review')).toBe('pending')
  })

  test('planDone does NOT over-fire: a verify failure reopens only the CODE loop', () => {
    // engine.ts:347-355 routes to implement, never plan — so `&& !cycleFailed`
    // must not leak into planDone.
    const build = project(failedCycle)
    expect(stateOf(build, 'plan')).toBe('done')
    expect(stateOf(build, 'plan-review')).toBe('done')
  })

  test('the DURABLE variant: policy exhausted ⇒ blocked, and Guard B is blind here', () => {
    // maxVerifyAttempts exhausted ⇒ the engine raises a policy escalation and
    // rule 3 parks the build `blocked`. No `implement.started` EVER lands until
    // a human answers, so plan@4's round clause never engages — this is the
    // state that persists, in red, with the blocker text, on the exact screen
    // this feature exists to provide.
    const config = parseConfig(`
[tickets]
source = "file"
readyState = "ready"

[commands]
lint = "bun lint"
test = "bun test"

[verify]
steps = ["lint", "test"]

[verify.lint]
kind = "check"
command = "lint"

[verify.test]
kind = "check"
command = "test"

[policy]
maxVerifyAttempts = 1
`)
    const log = toLog([
      ...failedCycleWrites(),
      ev('escalation.raised', {
        id: 'e_policy',
        phase: 'verify:test',
        source: 'policy',
        policyCause: 'verify-failure-limit',
        question: 'maxVerifyAttempts (1) exhausted: verify:test is still failing',
      }),
    ])
    // Guard B cannot see this state — decideNext names no phase.
    expect(decideNext(log, config)).toEqual({ kind: 'wait', reason: 'blocked' })

    const build = project(log, config)
    expect(build.status).toBe('blocked')
    expect(build.blockers).toEqual([
      'maxVerifyAttempts (1) exhausted: verify:test is still failing',
    ])
    expect(stateOf(build, 'implement')).toBe('provisional')
    expect(stateOf(build, 'code-review')).toBe('provisional')
  })
})

function failedCycleWrites(): EventWrite[] {
  return [...throughCodeReview(), ...verifyRun('lint', 1, true), ...verifyRun('test', 1, false)]
}

describe('f_23e76d34: the verify cycle boundary', () => {
  test('mid-window — an earlier PASS in a failed cycle is not done', () => {
    const build = project(toLog(failedCycleWrites()))
    expect(stateOf(build, 'verify:lint')).toBe('provisional')
    expect(stepFor(build, 'verify:lint')?.qualifier).toBeUndefined()
    // The failing step keeps the information without claiming to be settled.
    expect(stateOf(build, 'verify:test')).toBe('provisional')
    expect(stepFor(build, 'verify:test')?.qualifier).toBe('failed')
  })

  test('post-approve — the boundary moved, so attempt 1 stops reading as done', () => {
    const log = toLog([...failedCycleWrites(), ...codeRound(2, 'approve')])
    const build = project(log)
    expect(stateOf(build, 'verify:lint')).toBe('pending')
    expect(stateOf(build, 'verify:test')).toBe('pending')
    // The code loop IS settled again — `&& !cycleFailed` must not over-fire.
    expect(stateOf(build, 'implement')).toBe('done')
    expect(stateOf(build, 'code-review')).toBe('done')
    expect(decideNext(log, CONFIG)).toMatchObject({ kind: 'restack', trigger: 'verify-entry' })
  })

  test('a passing step in the CURRENT cycle is done', () => {
    const build = project(toLog([...throughCodeReview(), ...verifyRun('lint', 1, true)]))
    expect(stateOf(build, 'verify:lint')).toBe('done')
    expect(stateOf(build, 'verify:test')).toBe('pending')
  })

  test('policy skips use shared vocabulary only in their current cycle', () => {
    const writes = [
      ...throughCodeReview(),
      ev('verify.completed', {
        step: 'lint',
        attempt: 1,
        outcome: 'skipped',
        reason: 'skipped by post-reconcile policy: verify.afterReconcile = false',
        skipCause: 'post-reconcile-policy',
      }),
    ]
    const build = project(toLog(writes))
    expect(stepFor(build, 'verify:lint')?.qualifier).toBe('skipped')
    expect(stepFor(build, 'verify:lint')?.reason).toContain('skipped by post-reconcile policy')
    expect(stateOf(build, 'verify:lint')).toBe('done')
    const later = project(
      toLog([
        ...writes,
        ev('reconcile.completed', {
          mergeCommit: 'merge2',
          artifact: { kind: 'reconcile-notes', rev: 1 },
        }),
      ]),
    )
    expect(stepFor(later, 'verify:lint')?.qualifier).toBeUndefined()
    expect(stepFor(later, 'verify:lint')?.reason).toBeUndefined()
  })

  test('a skipped step is satisfied but remains textually distinct from a pass', () => {
    const log = toLog([
      ...throughCodeReview(),
      ...verifySkip('lint', 1, 'No lintable files changed'),
    ])
    const build = project(log)

    expect(stateOf(build, 'verify:lint')).toBe('done')
    expect(stepFor(build, 'verify:lint')?.qualifier).toBe('skipped')
    expect(stateOf(build, 'verify:test')).toBe('pending')
    expect(decideNext(log, CONFIG)).toMatchObject({ kind: 'run-check', step: 'test' })
  })

  test('another step failure makes an earlier skip provisional without hiding its outcome', () => {
    const build = project(
      toLog([
        ...throughCodeReview(),
        ...verifySkip('lint', 1, 'No lintable files changed'),
        ...verifyRun('test', 1, false),
      ]),
    )

    expect(stateOf(build, 'verify:lint')).toBe('provisional')
    expect(stepFor(build, 'verify:lint')?.qualifier).toBe('skipped')
    expect(stateOf(build, 'verify:test')).toBe('provisional')
    expect(stepFor(build, 'verify:test')?.qualifier).toBe('failed')
  })
})

describe('projectBuild: a pinned build projects from its own pipeline (SPEC §16.1)', () => {
  // The live dispatcher snapshot carries a base-branch verify step this
  // build's pinned pipeline never had — the AUT-366 divergence. The row must
  // describe the pipeline the build actually runs, not the base branch.
  const PINNED = parseConfig(`
[tickets]
source = "file"
readyState = "ready"

[commands]
lint = "bun lint"

[verify]
steps = ["lint"]

[verify.lint]
kind = "check"
command = "lint"
`)

  test('the verify universe and the next-action come from the pinned config', () => {
    const log = toLog([...throughCodeReview(), ...verifyRun('lint', 1, true)])
    // Under the live snapshot the build looks mid-verify, one step short.
    expect(decideNext(log, CONFIG)).toMatchObject({ kind: 'run-check', step: 'test' })
    expect(stepFor(project(log), 'verify:test')).toBeDefined()
    // Under the pinned pipeline lint drained the cycle: the row drops the
    // base-branch step and agrees with the engine the build actually runs.
    const build = projectBuild(RECORD, reduceBuild(log), CONFIG, log, undefined, PINNED)
    if (build === null) throw new Error('projectBuild returned null — the build is not active')
    expect(stepFor(build, 'verify:test')).toBeUndefined()
    expect(stateOf(build, 'verify:lint')).toBe('done')
    guardA(log, build)
    guardB(log, build, PINNED)
    expect(decideNext(log, PINNED)).toMatchObject({ kind: 'run-phase', phase: 'finalize' })
  })

  test('a build with no pinned artifact still projects from the live config', () => {
    const log = toLog([...throughCodeReview(), ...verifyRun('lint', 1, true)])
    const build = projectBuild(RECORD, reduceBuild(log), CONFIG, log)
    if (build === null) throw new Error('projectBuild returned null — the build is not active')
    expect(stepFor(build, 'verify:test')).toBeDefined()
  })
})

describe('f_89defd3e: the attempt count names the attempt ACTUALLY running', () => {
  const postApprove = [...failedCycleWrites(), ...codeRound(2, 'approve')]

  test('no attempt count on the verify steps after a boundary move, before the fresh cycle starts', () => {
    // `verify.maxAttemptSeen` is still 1 here and names the PREVIOUS cycle;
    // the current cycle is empty, so the verify steps carry no count or
    // completed state.
    const build = project(toLog(postApprove))
    expect(reduceBuild(toLog(postApprove)).verify.maxAttemptSeen).toBe(1)
    expect(stepFor(build, 'verify:lint')?.count).toBeUndefined()
    expect(stepFor(build, 'verify:test')?.count).toBeUndefined()
  })

  test('count 2 appears on the running step once verify.started a2 merges', () => {
    const build = project(
      toLog([...postApprove, ev('verify.started', { step: 'lint', attempt: 2 })]),
    )
    expect(stateOf(build, 'verify:lint')).toBe('current')
    expect(stepFor(build, 'verify:lint')?.count).toBe(2)
    // …and only on the running step.
    expect(stepFor(build, 'verify:test')?.count).toBeUndefined()
  })
})

describe('f_fe651adc: a spec restart re-runs both loops', () => {
  const restarted = [
    ...prelude(),
    ...planRound(1, 'approve'),
    ...codeRound(1, 'approve'),
    ...reviseSpec(13, 'code-review'),
  ]

  test('no loop step is done after spec.revised, before any post-restart plan.started', () => {
    const build = project(toLog(restarted))
    expect(stateOf(build, 'plan')).toBe('pending')
    expect(stateOf(build, 'plan-review')).toBe('pending')
    expect(stateOf(build, 'implement')).toBe('pending')
    expect(stateOf(build, 'code-review')).toBe('pending')
    // The full-log booleans still read approved — that is exactly why the row
    // may not be built from them.
    const state = reduceBuild(toLog(restarted))
    expect(state.plan.approved).toBe(true)
    expect(state.codeReviewApproved).toBe(true)
    expect(decideNext(toLog(restarted), CONFIG)).toMatchObject({ kind: 'run-phase', phase: 'plan' })
  })

  test('…and again after plan.started r2', () => {
    const build = project(toLog([...restarted, ev('plan.started', { round: 2 })]))
    expect(stateOf(build, 'plan')).toBe('current')
    expect(stateOf(build, 'plan-review')).toBe('pending')
    expect(stateOf(build, 'implement')).toBe('pending')
    expect(stateOf(build, 'code-review')).toBe('pending')
  })
})

describe('f_03d0f6d4: finalize across a spec restart', () => {
  const restartedAfterPr = [
    ...throughCodeReview(),
    ...verifyRun('lint', 1, true),
    ...verifyRun('test', 1, true),
    ...finalized(),
    ...reviseSpec(19, 'finalize'),
  ]

  test('finalize is NOT done after the restart, though prState never moved', () => {
    const log = toLog(restartedAfterPr)
    const build = project(log)
    expect(stateOf(build, 'finalize')).toBe('pending')
    // The row must be right WITHOUT the underlying fact having moved: prState
    // is read by the janitor and the restart-orthogonal epilogue, so the fix
    // had to be additive.
    expect(reduceBuild(log).prState).toBe('open')
    expect(decideNext(log, CONFIG)).toMatchObject({ kind: 'run-phase', phase: 'plan' })
  })

  test('…and still not done after plan.started r2', () => {
    const build = project(toLog([...restartedAfterPr, ev('plan.started', { round: 2 })]))
    expect(stateOf(build, 'finalize')).toBe('pending')
  })

  test('a pre-revision post-step remains historical but is pending in the restarted scope', () => {
    const log = toLog([
      ...throughCodeReview(),
      ...verifyRun('lint', 1, true),
      ...verifyRun('test', 1, true),
      ...finalized(),
      ev('finalize.step-completed', { step: 'changelog', ok: false }),
      ...reviseSpec(20, 'finalize'),
    ])
    const state = reduceBuild(log)
    expect(state.finalizeSteps).toEqual([{ step: 'changelog', ok: false, seq: 19 }])
    expect(state.finalizeSteps[0]!.seq).toBeLessThan(state.restartSince)

    const build = project(log, CONFIG_POST_STEPS)
    expect(stateOf(build, 'changelog')).toBe('pending')
    expect(stateOf(build, 'merge')).toBe('pending')
    expect(decideNext(log, CONFIG_POST_STEPS)).toMatchObject({ kind: 'run-phase', phase: 'plan' })
  })

  test('merge is not current in the post-restart rebuild window (DEFAULT config)', () => {
    // Instance #6: after the rebuild re-passes verify and before
    // finalize.started, `verifyDrained` is true again, `currentPhase` is
    // undefined (the terminal event cleared it), `prState` is the STALE 'open'
    // from the old PR, and `postStepsDrained` is VACUOUSLY true because
    // [finalize].steps defaults to []. All four hold at once — only
    // `finalizeDone` keeps `merge [>] waiting` off the screen.
    const log = toLog([
      ...restartedAfterPr,
      ...planRound(2, 'approve'),
      ...codeRound(2, 'approve'),
      ...verifyRun('lint', 2, true),
      ...verifyRun('test', 2, true),
    ])
    const state = reduceBuild(log)
    expect(state.prState).toBe('open') // stale
    expect(state.currentPhase).toBeUndefined()
    expect(CONFIG.finalize.steps).toEqual([]) // the vacuous-every path

    const build = project(log)
    expect(stateOf(build, 'merge')).toBe('pending')
    expect(stateOf(build, 'finalize')).toBe('pending')
    expect(decideNext(log, CONFIG)).toMatchObject({ kind: 'run-phase', phase: 'finalize' })
  })
})

describe('an unlanded revise-spec answer parks the WHOLE pipeline (instance #8)', () => {
  // Found re-deriving the step table against engine.ts, as the plan's Risks
  // section instructed. engine.ts:221-227 parks on `wait{awaiting-spec}` until
  // the human lands rev N+1 — a HUMAN-paced window, so it is durable, and
  // every step behind it is about to re-run. `restartSince` has not moved yet,
  // so without the pending-restart boundary the dashboard renders
  // `finalize [x] merge [>] waiting` for work that is about to be thrown away.
  // Guard B is blind here (a `wait` decision names no phase), so this is
  // asserted by hand.
  const answered = [
    ...throughCodeReview(),
    ...verifyRun('lint', 1, true),
    ...verifyRun('test', 1, true),
    ...finalized(),
    ...reviseSpec(19, 'finalize').slice(0, 2), // raised + answered, NO spec.revised
  ]

  test('the engine is parked awaiting the spec, and nothing reads done', () => {
    const log = toLog(answered)
    expect(decideNext(log, CONFIG)).toEqual({ kind: 'wait', reason: 'awaiting-spec' })
    expect(reduceBuild(log).restartSince).toBe(0) // the boundary has NOT moved

    const build = project(log)
    expect(build.steps.filter((s) => s.state === 'done')).toEqual([])
    // The effective restart boundary suppresses old terminal outputs too.
    expect(build.steps.filter((s) => s.state === 'provisional')).toEqual([])
    expect(stateOf(build, 'merge')).toBe('pending')
    expect(stateOf(build, 'finalize')).toBe('pending')
  })

  test('the finalize post-steps re-run too, so they do not read done either', () => {
    const log = toLog([
      ...throughCodeReview(),
      ...verifyRun('lint', 1, true),
      ...verifyRun('test', 1, true),
      ...finalized(),
      ev('finalize.step-completed', { step: 'changelog', ok: true }),
      ...reviseSpec(20, 'finalize').slice(0, 2),
    ])
    const state = reduceBuild(log)
    expect(state.restartSince).toBe(0)
    expect(state.finalizeSteps).toEqual([{ step: 'changelog', ok: true, seq: 19 }])

    const build = project(log, CONFIG_POST_STEPS)
    expect(stateOf(build, 'changelog')).toBe('pending')
    expect(stateOf(build, 'merge')).toBe('pending')
  })

  test('a revise-spec answer BEFORE the last restart does not re-park', () => {
    // The guard is `answeredSeq > restartSince`, exactly engine.ts:223 — once
    // the revision lands, the answer is spent.
    const log = toLog([...prelude(), ...planRound(1, 'approve'), ...reviseSpec(9, 'plan-review')])
    expect(decideNext(log, CONFIG)).toMatchObject({ kind: 'run-phase', phase: 'plan', round: 2 })
    expect(reduceBuild(log).restartSince).toBeGreaterThan(0)
    project(log) // guards only — the pending-restart branch must be off here
  })
})

describe('f_7edf2816: `current` is scoped to the current spec too', () => {
  // The plan's rule only ever quantified over `done`, so `at()` read the
  // full-log `currentPhase` — which `spec.revised` does not touch, because
  // `start()` sets it and only that phase's OWN terminal clears it, and
  // `escalation.raised` deliberately does not (the phase still needs
  // re-running). A phase in flight when a restart lands therefore kept
  // rendering as running.
  //
  // The canonical revise-spec path, no mutation, default config: an
  // implementer escalates because the spec is self-contradictory (an accepted
  // phase terminal, §8.4), so `implement.completed` never lands.
  const escalatedMidImplement = [
    ...prelude(),
    ...planRound(1, 'approve'),
    ev('implement.started', { round: 1 }),
    ev('escalation.raised', {
      id: 'e_respec',
      phase: 'implement',
      round: 1,
      source: 'agent',
      question: 'the spec contradicts itself',
    }),
    ev('escalation.answered', {
      id: 'e_respec',
      answer: 'rewriting it',
      resolution: 'revise-spec',
    }),
  ]
  const restartLanded = [
    ...escalatedMidImplement,
    ev('spec.revised', { artifact: { kind: 'spec', rev: 1 }, escalation: 10 }),
  ]

  test('window A — pending restart: nothing is running, so nothing is current', () => {
    const log = toLog(escalatedMidImplement)
    // The build is parked on the human. It is NOT blocked (the escalation is
    // answered), so it is listed and reads `running` — the operator sees the
    // row and must not be told `implement` is in flight.
    expect(decideNext(log, CONFIG)).toEqual({ kind: 'wait', reason: 'awaiting-spec' })
    expect(reduceBuild(log).currentPhase).toMatchObject({ phase: 'implement', round: 1 })

    const build = project(log)
    expect(build.status).toBe('running')
    expect(build.blockers).toEqual([])
    expect(build.steps.filter((s) => s.state === 'current')).toEqual([])
  })

  test('window B — restart merged: the engine runs plan r2, so implement is not current', () => {
    const log = toLog(restartLanded)
    expect(decideNext(log, CONFIG)).toMatchObject({ kind: 'run-phase', phase: 'plan', round: 2 })
    // The reducer still carries the pre-restart context — that is the fact the
    // row may not be built from, exactly as with `plan.approved` and `prState`.
    expect(reduceBuild(log).currentPhase).toMatchObject({ phase: 'implement', round: 1 })

    const build = project(log)
    expect(stateOf(build, 'implement')).toBe('pending')
    expect(build.steps.filter((s) => s.state === 'current')).toEqual([])
  })

  test('…and plan goes current once the post-restart plan.started merges', () => {
    const build = project(toLog([...restartLanded, ev('plan.started', { round: 2 })]))
    expect(stateOf(build, 'plan')).toBe('current')
    expect(stateOf(build, 'implement')).toBe('pending')
  })

  test('a completed pre-restart phase leaves nothing current either (lastCompletedPhase is full-log)', () => {
    // `currentPhase` and `lastCompletedPhase` both survive a restart. Here the
    // pre-restart phase COMPLETED, so `currentPhase` is clear and only
    // `lastCompletedPhase` carries the stale context — but the scoped `current`
    // predicate keys off `currentPhase` only, so nothing reads as running.
    const log = toLog([
      ...prelude(),
      ...planRound(1, 'approve'),
      ...codeRound(1, 'approve'),
      ...reviseSpec(13, 'code-review'),
    ])
    expect(reduceBuild(log).phase).toBe('code-review')
    expect(project(log).steps.filter((s) => s.state === 'current')).toEqual([])
  })

  test('no restart ⇒ current behaves exactly as before', () => {
    const build = project(
      toLog([...prelude(), ...planRound(1, 'approve'), ev('implement.started', { round: 1 })]),
    )
    expect(stateOf(build, 'implement')).toBe('current')
  })
})

describe('f_3535ef75 / merge is gated on drained work', () => {
  const throughPr = [
    ...throughCodeReview(),
    ...verifyRun('lint', 1, true),
    ...verifyRun('test', 1, true),
    ...finalized(),
  ]

  test('merge is current once the PR is open and everything behind it drained', () => {
    const log = toLog(throughPr)
    expect(decideNext(log, CONFIG)).toEqual({ kind: 'wait', reason: 'awaiting-pr' })
    const build = project(log)
    expect(stateOf(build, 'merge')).toBe('current')
    expect(stepFor(build, 'merge')?.qualifier).toBe('waiting')
    expect(build.pr).toEqual({ url: 'https://github.com/defrex/app/pull/7', state: 'open' })
    expect(build.blockers).toEqual([])
  })

  test('a parked merge step names the missing consent — and requested/enabled do not', () => {
    const pending = project(toLog(throughPr))
    expect(stepFor(pending, 'merge')?.reason).toBe('Merge policy decision pending')
    const ready = [
      ...throughPr,
      ev('landing.decided', {
        candidate: { head: 'sha-r1', parent: 'base', cycle: '1' },
        from: 'leaf',
        into: { kind: 'root' },
        labels: [],
        mode: 'consent',
        rule: { default: true },
      }),
    ]
    const held = project(toLog([...ready, ev('build.hold-requested', {})]))
    expect(stepFor(held, 'merge')?.reason).toContain('Merge held')
    expect(stepFor(held, 'merge')?.reason).not.toContain('awaits consent')
    const reasoned = project(
      toLog([...ready, ev('build.hold-requested', { reason: 'waiting on Q-1' })]),
    )
    expect(stepFor(reasoned, 'merge')?.reason).toBe(
      'Merge held — waiting on Q-1; use ab merge auth-rate-limit when ready to release the hold',
    )
    expect(landingPolicyDisplay(reasoned.landing)).toBe('held — waiting on Q-1')
    expect(reasoned.tree?.holdReason).toBe('waiting on Q-1')
    const bare = project(toLog(ready))
    expect(stepFor(bare, 'merge')?.reason).toBe(
      'Merge awaits consent — use ab merge auth-rate-limit; use ab hold auth-rate-limit to withdraw consent',
    )
    const consented = project(toLog([...ready, ev('build.auto-merge-requested', {})]))
    expect(stepFor(consented, 'merge')?.reason).toBeUndefined()
    const enabled = project(
      toLog([
        ...ready,
        ev('build.auto-merge-requested', {}),
        ev('pr.auto-merge-enabled', { commandSeq: 6 }),
      ]),
    )
    expect(stepFor(enabled, 'merge')?.reason).toBeUndefined()
  })

  test('status basis: runner, settled landing variants, and a blocked build with an abort pending', () => {
    const basis = (writes: EventWrite[]) => statusBasis(reduceBuild(toLog(writes)))
    const execution = ev('execution.started', {
      provider: 'local',
      workspaceRef: '/ws/auth-rate-limit',
      instance: 'runner-1',
    })
    expect(basis([...prelude(), execution])?.runner).toBe(true)
    expect(
      basis([
        ...prelude(),
        execution,
        ev('execution.ended', {
          instance: 'runner-1',
          workspaceRef: '/ws/auth-rate-limit',
          outcome: 'completed',
        }),
      ])?.runner,
    ).toBe(false)
    const settledLog = toLog(throughPr)
    const settled = [
      ...throughPr,
      ev('pipeline.settled', { cycle: settledLog.at(-1)!.seq }),
      ev('landing.decided', {
        candidate: { head: 'sha-r1', parent: 'base', cycle: '1' },
        from: 'leaf',
        into: { kind: 'root' },
        labels: [],
        mode: 'consent',
        rule: { default: true },
      }),
    ]
    expect(basis(settled)?.settled).toBe('decision')
    expect(basis([...settled, ev('build.hold-requested', {})])?.settled).toBe('hold')
    expect(basis([...settled, ev('build.auto-merge-requested', {})])?.settled).toBe('merging')
    expect(basis(settled)?.merged).toBeUndefined()
    expect(basis([...settled, ev('pr.merged', { sha: 'squash' })])?.merged).toBe(true)
    const blocked = [
      ...prelude(),
      ev('escalation.raised', { id: 'e1', phase: 'plan', source: 'agent', question: 'q?' }),
      ev('build.abort-requested', {}),
    ]
    expect(basis(blocked)).toMatchObject({ resting: 'blocked', abort: true })
    expect(restingStatus(reduceBuild(toLog(blocked)))).toBe('blocked')
  })

  test('failing forge CI at the PR head is a red row alert until it clears', () => {
    const red = ev('pr.checks-failed', {
      pr: 7,
      head: 'sha-r1',
      buildHead: 'sha-r1',
      checks: [{ name: 'unit', source: 'check-run', conclusion: 'failure' }],
      total: 3,
      digest: 'e'.repeat(64),
    })
    expect(project(toLog(throughPr)).alert).toBeUndefined()
    const build = project(toLog([...throughPr, red]))
    expect(build.alert).toEqual({ tone: 'red', text: 'Forge CI failing at sha-r1: unit (+2 more)' })
    expect(build.tree?.ciFailure).toBe('forge CI failing at sha-r1: unit (+2 more)')
    const cleared = project(
      toLog([
        ...throughPr,
        red,
        ev('pr.checks-cleared', { pr: 7, head: 'sha-r1', cause: 'passing' }),
      ]),
    )
    expect(cleared.alert).toBeUndefined()
  })

  test('a fallback landing route names itself on the row, the merge step and the blockers', () => {
    const candidate = { head: 'sha-r1', parent: 'base', cycle: '1' }
    const decided = [
      ...throughPr,
      ev('landing.decided', {
        candidate,
        from: 'leaf',
        into: { kind: 'root' },
        labels: [],
        mode: 'auto',
        rule: { default: true },
      }),
    ]
    const decisionSeq = decided.length
    const polling = [
      ...decided,
      ev('landing.polling-selected', {
        candidate,
        decisionSeq,
        detail: 'GitHub GraphQL is unavailable',
      }),
    ]
    const pollingRow = project(toLog(polling))
    const pollingReason =
      'Landing by polling because GitHub GraphQL is unavailable — Autobuild merges PR #7 when ' +
      'GitHub reports it clear to merge; this needs a running dispatcher'
    expect(pollingRow.autoMerge).toBe('polling')
    expect(mergeSummary(pollingRow)).toBe('merge polling')
    expect(stepFor(pollingRow, 'merge')?.reason).toBe(pollingReason)
    expect(pollingRow.blockers).toEqual([pollingReason])

    const settled = project(
      toLog([
        ...polling,
        ev('landing.human-merge-required', {
          candidate,
          decisionSeq,
          cause: 'merge-refused',
          detail: 'Pull Request is not mergeable',
        }),
      ]),
    )
    const humanReason =
      'Awaiting a human merge — GitHub refused the merge: "Pull Request is not mergeable"; ' +
      'merge PR #7 on GitHub'
    expect(settled.autoMerge).toBe('human-merge')
    expect(mergeSummary(settled)).toBe('merge awaits a human merge')
    expect(stepFor(settled, 'merge')?.reason).toBe(humanReason)
    expect(settled.blockers).toEqual([humanReason])

    // A new decision for a new candidate retires the route.
    const redecided = project(
      toLog([
        ...polling,
        ev('landing.decided', {
          candidate: { ...candidate, head: 'sha-r2' },
          from: 'leaf',
          into: { kind: 'root' },
          labels: [],
          mode: 'auto',
          rule: { default: true },
        }),
      ]),
    )
    expect(redecided.autoMerge).toBe('requested')
    expect(redecided.blockers).toEqual([])
  })

  test('an awaiting-PR deferral surfaces its complete forge-agnostic provider detail', () => {
    const reason =
      "Auto-merge gate could not apply consent for PR #7: local merge is blocked — error: Entry 'autobuild.toml' not uptodate."
    const log = toLog(withAutoMergeDeferral(throughPr, reason))
    expect(decideNext(log, CONFIG)).toEqual({ kind: 'wait', reason: 'awaiting-pr' })
    expect(project(log).blockers).toEqual([reason])
  })

  test('a deferral ends at the merge fact — a merged build never lists an auto-merge warning', () => {
    const reason = 'Auto-merge gate could not apply consent for PR #7: provider detail'
    const log = toLog([
      ...withAutoMergeDeferral(throughPr, reason),
      ev('pr.merged', { sha: 'squash-7' }),
    ])
    // The engine still parks on awaiting-pr between the merge fact and
    // build.completed; the row must not resurrect the deferral there.
    expect(decideNext(log, CONFIG)).toEqual({ kind: 'wait', reason: 'awaiting-pr' })
    expect(project(log).blockers).toEqual([])
  })

  test('a reconcile.completed after the deferral supersedes it until consent is re-examined', () => {
    const reason = 'Auto-merge gate could not apply consent for PR #7: provider detail'
    const log = toLog([
      ...withAutoMergeDeferral(throughPr, reason),
      ev('pr.conflicted', { baseSha: 'sha-base-2' }),
      ev('reconcile.started', { attempt: 1, baseSha: 'sha-base-2' }),
      ev('reconcile.completed', {
        mergeCommit: 'sha-merge',
        artifact: { kind: 'reconcile-notes', rev: 0 },
      }),
      ...verifyRun('lint', 2, true),
      ...verifyRun('test', 2, true),
    ])
    // Verify has re-run and the janitor waits to merge; the stale observation
    // must not surface while the gate has not re-examined consent.
    expect(decideNext(log, CONFIG)).toEqual({ kind: 'wait', reason: 'awaiting-pr' })
    expect(project(log).blockers).toEqual([])
  })

  test('a pending deferral is suppressed while finalize work or a human gate takes precedence', () => {
    const reason = 'Auto-merge gate deferred — provider-specific detail'
    const finalizeDue = toLog(withAutoMergeDeferral(throughPr, reason))
    expect(decideNext(finalizeDue, CONFIG_POST_STEPS)).toMatchObject({
      kind: 'run-finalize-step',
    })
    expect(project(finalizeDue, CONFIG_POST_STEPS).blockers).toEqual([])

    const paused = toLog([...withAutoMergeDeferral(throughPr, reason), ev('build.paused', {})])
    expect(decideNext(paused, CONFIG)).toEqual({ kind: 'wait', reason: 'paused' })
    expect(project(paused).blockers).toEqual([])

    const blocked = toLog([
      ...withAutoMergeDeferral(throughPr, reason),
      ev('escalation.raised', {
        id: 'e_merge',
        phase: 'finalize',
        source: 'agent',
        question: 'operator decision required',
      }),
    ])
    expect(decideNext(blocked, CONFIG)).toEqual({ kind: 'wait', reason: 'blocked' })
    expect(project(blocked).blockers).toEqual(['operator decision required'])
  })

  test('an applied or superseded deferral remains historical rather than current', () => {
    const reason = 'Auto-merge gate deferred — stale detail'
    const appliedWrites = withAutoMergeDeferral(throughPr, reason)
    const commandSeq = throughPr.length + 1
    const applied = toLog([...appliedWrites, ev('pr.auto-merge-enabled', { commandSeq })])
    expect(project(applied).blockers).toEqual([])

    const superseded = toLog([...appliedWrites, ev('build.auto-merge-requested', {})])
    expect(project(superseded).blockers).toEqual([])
  })

  test('a skipped verify step drains into finalize and merge without becoming a pass', () => {
    const log = toLog([
      ...throughCodeReview(),
      ...verifySkip('lint', 1, 'No lintable files changed'),
      ...verifyRun('test', 1, true),
      ...finalized(),
    ])
    expect(decideNext(log, CONFIG)).toEqual({ kind: 'wait', reason: 'awaiting-pr' })

    const build = project(log)
    expect(stateOf(build, 'verify:lint')).toBe('done')
    expect(stepFor(build, 'verify:lint')?.qualifier).toBe('skipped')
    expect(stateOf(build, 'finalize')).toBe('done')
    expect(stateOf(build, 'merge')).toBe('current')
  })

  test('case 1: a finalize post-step still outstanding ⇒ merge not current', () => {
    const log = toLog(throughPr)
    const build = project(log, CONFIG_POST_STEPS)
    expect(stateOf(build, 'changelog')).toBe('pending')
    expect(stateOf(build, 'merge')).toBe('pending')
    expect(decideNext(log, CONFIG_POST_STEPS)).toEqual({
      kind: 'run-finalize-step',
      step: 'changelog',
      action: { kind: 'agent', skill: 'ab-changelog' },
    })
  })

  test('a successful current-spec post-step counts as done and drains into merge', () => {
    const log = toLog([
      ...throughPr,
      ev('finalize.step-completed', { step: 'changelog', ok: true }),
    ])
    expect(decideNext(log, CONFIG_POST_STEPS)).toEqual({ kind: 'wait', reason: 'awaiting-pr' })

    const build = project(log, CONFIG_POST_STEPS)
    expect(stateOf(build, 'changelog')).toBe('done')
    expect(stepFor(build, 'changelog')?.qualifier).toBeUndefined()
    expect(stateOf(build, 'merge')).toBe('current')
  })

  test('a post-step that FAILED still counts as done — post-steps are failure-tolerant (§5)', () => {
    const build = project(
      toLog([...throughPr, ev('finalize.step-completed', { step: 'changelog', ok: false })]),
      CONFIG_POST_STEPS,
    )
    expect(stateOf(build, 'changelog')).toBe('done')
    expect(stepFor(build, 'changelog')?.qualifier).toBe('failed')
    expect(stateOf(build, 'merge')).toBe('current')
  })

  test('case 2: post-reconcile, with verify re-running ⇒ merge not current', () => {
    const log = toLog([
      ...throughPr,
      ev('pr.conflicted', { baseSha: 'sha-base-2' }),
      ev('reconcile.started', { attempt: 1, baseSha: 'sha-base-2' }),
      ev('reconcile.completed', {
        mergeCommit: 'sha-merge',
        artifact: { kind: 'reconcile-notes', rev: 0 },
      }),
      ...verifyRun('lint', 2, true),
    ])
    const build = project(log)
    expect(stateOf(build, 'merge')).toBe('pending')
    expect(stateOf(build, 'verify:test')).toBe('pending')
    expect(decideNext(log, CONFIG)).toMatchObject({ kind: 'run-check', step: 'test' })
  })
})

describe('f_8cd6c173: reconcile is conditional, and stays done behind the verify re-run', () => {
  const throughPr = [
    ...throughCodeReview(),
    ...verifyRun('lint', 1, true),
    ...verifyRun('test', 1, true),
    ...finalized(),
  ]

  test('the row is absent until a conflict activates it', () => {
    expect(stepFor(project(toLog(throughPr)), 'reconcile')).toBeUndefined()
  })

  test('present and current once conflicted', () => {
    const build = project(toLog([...throughPr, ev('pr.conflicted', { baseSha: 'sha-base-2' })]))
    expect(stateOf(build, 'reconcile')).toBe('pending')
    const running = project(
      toLog([
        ...throughPr,
        ev('pr.conflicted', { baseSha: 'sha-base-2' }),
        ev('reconcile.started', { attempt: 1, baseSha: 'sha-base-2' }),
      ]),
    )
    expect(stateOf(running, 'reconcile')).toBe('current')
    // Detail renders every round/attempt, including the first. The compact
    // renderer remains responsible for suppressing its historical `/1`.
    expect(stepFor(running, 'reconcile')?.count).toBe(1)
  })

  test('stays done while the post-reconcile verify re-runs', () => {
    // `reconcileAttempts` is full-log — legitimately: the engine routes the
    // epilogue on the same full-log values (engine.ts:402,:416), so a restart
    // genuinely does not re-run reconcile and the display agrees. Full-log is
    // not the defect; DISAGREEING with the engine is.
    const build = project(
      toLog([
        ...throughPr,
        ev('pr.conflicted', { baseSha: 'sha-base-2' }),
        ev('reconcile.started', { attempt: 1, baseSha: 'sha-base-2' }),
        ev('reconcile.completed', {
          mergeCommit: 'sha-merge',
          artifact: { kind: 'reconcile-notes', rev: 0 },
        }),
        ...verifyRun('lint', 2, true),
      ]),
    )
    expect(stateOf(build, 'reconcile')).toBe('done')
  })
})

// ── Durations (the new derivation) ────────────────────────────────────────────
//
// `toLog` stamps each event 1 s after the last (steppingClock, stepMs 1000), so
// every interval below is an exact multiple of 1000 ms and the assertions can be
// on precise durations rather than ranges. The timing is derived from the raw
// log the way the reducer never keeps it, so these run over real reduced state.

function tsMsOf(log: AbEvent[], seq: number): number {
  const ev = log.find((e) => e.seq === seq)
  if (ev === undefined) throw new Error(`no event at seq ${seq}`)
  return Date.parse(ev.ts)
}

describe('durations: accumulation and scope', () => {
  test('a done loop step sums its wall-clock across all rounds in scope (AC 11)', () => {
    // plan runs twice (revise then approve); each `.started`→`.completed` pair
    // is one 1 s step, so the cumulative plan time is exactly 2 s.
    const log = toLog([...prelude(), ...planRound(1, 'revise'), ...planRound(2, 'approve')])
    const build = project(log)
    expect(stateOf(build, 'plan')).toBe('done')
    expect(stepFor(build, 'plan')?.timing?.accumulatedMs).toBe(2000)
    expect(stepFor(build, 'plan')?.timing?.runningSince).toBeUndefined()
    expect(stepFor(build, 'plan')?.count).toBe(2)
  })

  test('a running step reports runningSince and an empty accumulator', () => {
    const log = toLog([...prelude(), ev('plan.started', { round: 1 })])
    const build = project(log)
    expect(build.status).toBe('running')
    const timing = stepFor(build, 'plan')?.timing
    expect(timing?.accumulatedMs).toBe(0)
    // The open interval stays open — the renderer ticks it against `now`.
    expect(timing?.runningSince).toBe(tsMsOf(log, 5)) // the plan.started seq
  })

  test('a pausing build keeps its open timer live while a resuming one stays frozen', () => {
    const pausing = toLog([
      ...prelude(),
      ev('plan.started', { round: 1 }),
      ev('build.pause-requested', {}),
    ])
    const pausingBuild = project(pausing)
    expect(pausingBuild.status).toBe('pausing')
    expect(stepFor(pausingBuild, 'plan')?.timing).toEqual({
      accumulatedMs: 0,
      runningSince: tsMsOf(pausing, 5),
    })

    const resuming = toLog([
      ...prelude(),
      ev('plan.started', { round: 1 }),
      ev('build.paused', {}),
      ev('build.resume-requested', {}),
    ])
    const resumingBuild = project(resuming)
    expect(resumingBuild.status).toBe('resuming')
    expect(stepFor(resumingBuild, 'plan')?.timing).toEqual({ accumulatedMs: 1000 })
  })

  test('a paused build freezes its open timer at the last event (AC 10)', () => {
    // plan.started, then build.paused one step later: the open interval is
    // closed at the pause, so the accumulator holds that 1 s and there is no
    // live `runningSince` to advance.
    const log = toLog([...prelude(), ev('plan.started', { round: 1 }), ev('build.paused', {})])
    const build = project(log)
    expect(build.status).toBe('paused')
    const timing = stepFor(build, 'plan')?.timing
    expect(timing?.runningSince).toBeUndefined()
    expect(timing?.accumulatedMs).toBe(1000)
  })

  test('distance refreshes preserve blocked phase timing across known and unknown samples', () => {
    const writes = [
      ...prelude(),
      ev('plan.started', { round: 1 }),
      ev('escalation.raised', {
        id: 'timing',
        phase: 'plan',
        source: 'agent',
        question: 'Need a decision',
      }),
    ]
    const blocked = project(toLog(writes))
    expect(blocked.status).toBe('blocked')
    expect(stepFor(blocked, 'plan')?.timing).toEqual({ accumulatedMs: 1000 })
    for (const count of [7, 0, null]) {
      writes.push(
        ev('target.distance', {
          branch: 'main',
          sha: 'a'.repeat(40),
          head: 'b'.repeat(40),
          count,
        }),
      )
      const refreshed = project(toLog(writes))
      expect(refreshed.status).toBe('blocked')
      expect(stepFor(refreshed, 'plan')?.timing).toEqual(stepFor(blocked, 'plan')?.timing)
    }
  })

  test('never-run steps carry no timing (AC 6)', () => {
    const build = project(toLog([...prelude(), ev('plan.started', { round: 1 })]))
    // implement has not started — no interval, no time shown.
    expect(stepFor(build, 'implement')?.timing).toBeUndefined()
  })

  test('a verify pass shows only its CURRENT-cycle time, none pre-restart (AC 12)', () => {
    // verify:lint passes once, the spec is revised (restart), then the whole
    // pipeline re-runs and verify:lint passes again. Only the post-restart
    // occurrence is in scope, so its time is a single 1 s step — the pre-restart
    // attempt is excluded exactly as its DONE state is.
    const log = toLog([
      ...throughCodeReview(),
      ...verifyRun('lint', 1, true),
      ...verifyRun('test', 1, true),
      ...finalized(),
      ...reviseSpec(19, 'finalize'),
      ...planRound(2, 'approve'),
      ...codeRound(2, 'approve'),
      ...verifyRun('lint', 2, true),
    ])
    const build = project(log)
    expect(stateOf(build, 'verify:lint')).toBe('done')
    expect(stepFor(build, 'verify:lint')?.timing?.accumulatedMs).toBe(1000) // NOT 2000
    expect(stepFor(build, 'verify:lint')?.count).toBe(2)
  })

  test('merge waiting ticks from the drain (lastEvent) ts (AC 9)', () => {
    const log = toLog([
      ...throughCodeReview(),
      ...verifyRun('lint', 1, true),
      ...verifyRun('test', 1, true),
      ...finalized(),
    ])
    const build = project(log)
    expect(stateOf(build, 'merge')).toBe('current')
    const timing = stepFor(build, 'merge')?.timing
    // finalize.completed is the last event, and merge-ready starts there.
    expect(timing?.accumulatedMs).toBe(0)
    expect(timing?.runningSince).toBe(tsMsOf(log, reduceBuild(log).lastSeq))
  })
})

describe("the legacy frame's bounded repository read is replay-equivalent (AUT-545)", () => {
  // renderOnce() (cli/dispatch.ts) reads the AUT-489 bounded subset instead of
  // the full journal. Its only journal consumers are projectRepositoryHarvest
  // (reduceHarvest + the harvest-only raw scans in projectHarvestRun and
  // escalationAttentionDismissed) and reduceDispatchSettings — every one of
  // them durable-type-only, so the equivalence must hold with NO anchor
  // dependence (stronger than the frontend seed, which folds
  // reduceDispatchStatus and therefore needs the latest-run tail). These tests
  // are that claim, over mixed journals that bury the durable signal in
  // run-scoped noise — anchored and anchor-less — and over the raw-scan edges:
  // the post-terminal attention pairing and the failed-run `detail` string.

  /** Run-scoped dispatcher noise: the growing part of a hosted journal, and
   * the part the bounded subset drops here. */
  const runNoise = (run: string): Array<{ type: RepositoryEvent['type']; payload: unknown }> => [
    {
      type: 'dispatcher.run-started',
      payload: {
        run,
        pid: 1,
        effectiveConfig: { kind: 'dispatcher-config', rev: 1 },
        roleWarnings: [],
      },
    },
    { type: 'dispatcher.tick-started', payload: { run } },
    {
      type: 'dispatcher.tick-completed',
      payload: {
        run,
        queued: 0,
        counters: tickCounters(),
        janitorDiagnostics: [],
        ticketDiagnostics: [],
        dependencyDiagnostics: [],
      },
    },
    {
      type: 'dispatcher.operator-reported',
      payload: { run, level: 'info', message: 'tick: idle' },
    },
    { type: 'dispatcher.run-stopped', payload: { run, outcome: 'normal', exitCode: 0 } },
  ]

  /** A run the kernel escalated mid-flight: terminal, and its escalation is
   * exactly what the attention scan pairs post-terminal facts against. */
  const escalatedLifecycle: Array<{ type: RepositoryEvent['type']; payload: unknown }> = [
    {
      type: 'harvest.started',
      payload: {
        run: 'r1',
        observations: [{ build: 'b1', seq: 1 }],
        scan: { kind: 'harvest-scan', rev: 0 },
      },
    },
    { type: 'harvest.step.started', payload: { run: 'r1', step: 'synthesize', round: 1 } },
    {
      type: 'harvest.step.completed',
      payload: { run: 'r1', step: 'synthesize', outcome: 'approve', round: 1 },
    },
    {
      type: 'harvest.proposals.submitted',
      payload: { run: 'r1', round: 1, artifact: { kind: 'harvest-proposals', rev: 1 } },
    },
    {
      type: 'harvest.review.verdict',
      payload: {
        run: 'r1',
        round: 1,
        verdict: 'revise',
        findings: [],
        artifact: { kind: 'harvest-review', rev: 1 },
      },
    },
    { type: 'harvest.step.started', payload: { run: 'r1', step: 'review', round: 1 } },
    {
      type: 'harvest.escalated',
      payload: {
        run: 'r1',
        source: 'stall',
        reason: 'no progress for 3 rounds',
        round: 1,
        observations: [{ build: 'b1', seq: 1 }],
      },
    },
  ]

  /** A failed run whose automatic recovery was requested, acknowledged by the
   * kernel resume, and then failed again non-retriably — the terminal shape
   * whose `detail` string the frame renders from a reverse scan over
   * `harvest.failed`, with the acknowledged recovery count in it. */
  const failedLifecycle: Array<{ type: RepositoryEvent['type']; payload: unknown }> = [
    {
      type: 'harvest.started',
      payload: {
        run: 'r2',
        observations: [{ build: 'b2', seq: 1 }],
        scan: { kind: 'harvest-scan', rev: 2 },
      },
    },
    {
      type: 'harvest.failed',
      payload: {
        run: 'r2',
        step: 'synthesize',
        round: 1,
        attempt: 1,
        error: 'provider unavailable',
        willRetry: false,
      },
    },
    { type: 'harvest.recovery-requested', payload: { run: 'r2', attempt: 1, limit: 2 } },
    { type: 'harvest.resumed', payload: {} },
    {
      type: 'harvest.failed',
      payload: {
        run: 'r2',
        step: 'review',
        round: 2,
        attempt: 2,
        error: 'sandbox vanished',
        willRetry: false,
      },
    },
  ]

  /** The durable controls the settings reducer folds, ordered so latest-wins
   * is not the first value. */
  const settingLifecycle: Array<{ type: RepositoryEvent['type']; payload: unknown }> = [
    { type: 'dispatcher.intake-set', payload: { enabled: false } },
    { type: 'dispatcher.pause-set', payload: { enabled: true } },
    { type: 'dispatcher.auto-merge-default-set', payload: { enabled: true } },
    { type: 'dispatcher.pause-set', payload: { enabled: false } },
  ]

  for (const anchored of [true, false]) {
    test(`the bounded subset replays identically for the frame's consumers (${anchored ? 'anchored' : 'anchor-less'} mixed journal)`, async () => {
      const repo = anchored ? '/repos/anchored' : '/repos/anchor-less'
      const store = new MemoryBuildStore()
      await appendTestRepoEvents(store, repo, [
        ...runNoise('legacy-run-1'),
        ...escalatedLifecycle,
        // Post-terminal pairing input for r1's escalation: a human pause
        // invalidates a pending resume; a resume followed by the kernel ack
        // dismisses the attention. All three types are in the raw scan.
        { type: 'harvest.resume-requested', payload: {} },
        { type: 'harvest.resumed', payload: {} },
        ...settingLifecycle,
        ...runNoise('legacy-run-2'),
        ...failedLifecycle,
        ...(anchored ? runNoise('legacy-run-3') : []),
      ])
      const full = await store.getRepoEvents(repo)
      const subset = projectRepositoryStateEvents(full)
      if (anchored) {
        // The subset really is a subset — noise before the last anchor is
        // gone — so the equality below is not vacuous.
        expect(subset.length).toBeLessThan(full.length)
      } else {
        // The anchor-less journal's subset is the durable types only — every
        // run-scoped fact (run-started, tick-*, operator-reported,
        // run-stopped) was dropped, so the anchor really plays no part.
        const dropped = full.filter((event) => !subset.includes(event))
        expect(dropped.length).toBeGreaterThan(0)
        expect(
          dropped.every((event) => REPOSITORY_RUN_SCOPED_EVENT_TYPES.includes(event.type)),
        ).toBe(true)
      }

      // The two frame consumers, over the full journal (the oracle) and over
      // the bounded subset (what renderOnce now reads): identical.
      expect(projectRepositoryHarvest(subset)).toEqual(projectRepositoryHarvest(full))
      expect(reduceDispatchSettings(subset)).toEqual(reduceDispatchSettings(full))

      // The raw-scan edges named in the anchor analysis, directly: the frame
      // renders r2 (failed on its second, non-retriable boundary — r1's
      // attention was dismissed by the post-terminal pairing above), and its
      // `detail` string comes from the reverse `harvest.failed` find plus the
      // acknowledged recovery count.
      const projection = projectRepositoryHarvest(subset)
      expect(projection.harvest).toBeDefined()
      expect(projection.harvest?.run).toBe('r2')
      expect(projection.harvest?.status).toBe('failed')
      expect(projection.harvest?.detail).toContain('stopped at review r2')
      expect(projection.harvest?.detail).toContain('automatic recovery 1/2')
      expect(projection.harvest?.detail).toContain('sandbox vanished')
      await store.close()
    })
  }

  test('the equivalent full-journal replay is the same shape (sanity)', async () => {
    // A guard on the harness above: a full replay of the mixed journal is the
    // reference — if the reference projection were undefined, the equality in
    // the tests above would be true for nothing.
    const repo = '/repos/sanity'
    const store = new MemoryBuildStore()
    await appendTestRepoEvents(store, repo, [
      ...escalatedLifecycle,
      { type: 'harvest.resume-requested', payload: {} },
      { type: 'harvest.resumed', payload: {} },
      ...failedLifecycle,
    ])
    const projection = projectRepositoryHarvest(await store.getRepoEvents(repo))
    expect(projection.harvestPaused).toBe(false)
    expect(projection.harvest?.run).toBe('r2')
    expect(projection.harvest?.status).toBe('failed')
    await store.close()
  })
})

test('invocation standby is forwarded independently and omitted for holders', () => {
  const header = {
    repo: '/repo',
    queued: 0,
    activeCount: 0,
    capacity: 4,
  }
  expect(buildDashboardFromProjected([], header)).not.toHaveProperty('standby')
  // An omitted triage sample stays unknown rather than becoming zero.
  expect(buildDashboardFromProjected([], header)).not.toHaveProperty('triage')
  expect(buildDashboardFromProjected([], { ...header, triage: 0 }).triage).toBe(0)
  expect(buildDashboardFromProjected([], { ...header, standby: 'peer' }).standby).toBe('peer')
})

test.each([0, 1])('node without a PR uses one shared integration term (ahead=%s)', (ahead) => {
  const log = toLog([
    ev('build.created', {
      ticket: { source: 'fake', id: 'NODE' },
      repo: RECORD.repo,
      baseBranch: 'main',
      kind: 'node',
    }),
    ev('node.opened', { sha: 'opening' }),
    ev('node.compared', { parentSha: 'parent', headSha: 'node', ahead }),
  ])
  const row = projectBuild(RECORD, reduceBuild(log), CONFIG, log)!
  expect(row.integration).toBe(ahead === 0 ? 'empty' : 'collecting')
  expect(row.steps.find((s) => s.label === row.integration)).toBeDefined()
  if (ahead > 0) expect(row.steps.find((s) => s.label === 'empty')).toBeUndefined()
})

test('repository account attention uses the same source/remedy and clears on recovery', () => {
  const header = {
    repo: '/repos/app',
    queued: 0,
    activeCount: 0,
    capacity: 1,
  }
  const missing = {
    name: 'billing',
    descriptor: { kind: 'claude-subscription', credentialEnv: 'BILLING_TOKEN' },
    source: 'project-secrets',
    remedy: 'account "billing" (BILLING_TOKEN): ab secrets set BILLING_TOKEN',
  } as const
  const event = {
    repo: header.repo,
    seq: 1,
    ts: '2026-10-29T00:00:00Z',
    actor: DISPATCHER,
    type: 'account.credentials-unavailable',
    payload: missing,
  } as const
  const held = buildDashboardFromProjected([], header, [event])
  expect(held.warningLines).toEqual([`Missing credentials: ${missing.remedy} [project-secrets]`])
  const recovered = buildDashboardFromProjected([], header, [
    event,
    { ...event, seq: 2, type: 'account.credentials-recovered', payload: { name: missing.name } },
  ])
  expect(recovered.warningLines).toBeUndefined()
})

import type { DispatchCapacity } from '../../kernel/dispatch-capacity'

function node(slug: string, alert?: { tone: 'red' | 'yellow'; text: string }): DashboardBuild {
  return {
    slug,
    integrationRow: {
      destination: 'main',
      children: { known: false },
      verified: false,
      steps: [],
      openChildren: [],
      ...(alert ? { alert } : {}),
    },
  } as unknown as DashboardBuild
}

const capacity: DispatchCapacity = {
  configured: 2,
  occupied: 2,
  effective: 2,
  borrowingNodes: [],
  waitingNodes: [
    { slug: 'waiting', request: 'verification' },
    { slug: 'conflicted', request: 'reconcile' },
  ],
}

test('a waiting node row says it waits for a slot; red alerts and input rows are kept', () => {
  const conflict = { tone: 'red' as const, text: 'restack conflict' }
  const rows = [node('waiting'), node('conflicted', conflict), node('idle')]
  const before = structuredClone(rows)
  const decorated = decorateSlotWaits(rows, capacity)
  expect(decorated[0]!.integrationRow!.alert).toEqual({
    tone: 'yellow',
    text: 'verification waiting for a slot ahead of normal ticket claims',
  })
  expect(decorated[1]!.integrationRow!.alert).toEqual(conflict)
  expect(decorated[2]).toBe(rows[2]!)
  expect(rows).toEqual(before)
})

test('a legacy capacity projection without waiting nodes decorates nothing', () => {
  const rows = [node('waiting')]
  const { waitingNodes: _, ...legacy } = capacity
  expect(decorateSlotWaits(rows, legacy)).toEqual(rows)
  expect(decorateSlotWaits(rows, undefined)).toEqual(rows)
})

test('a parked work row waiting for a slot carries a yellow alert; cached rows stay intact', () => {
  const rows = [
    { slug: 'parked', steps: [] } as unknown as DashboardBuild,
    { slug: 'other', steps: [] } as unknown as DashboardBuild,
  ]
  const before = structuredClone(rows)
  const decorated = decorateSlotWaits(rows, {
    ...capacity,
    waitingNodes: undefined,
    waitingBuilds: [{ slug: 'parked', request: 'reconcile' }],
  })
  expect(decorated[0]!.alert).toEqual({
    tone: 'yellow',
    text: 'reconcile waiting for a slot ahead of normal ticket claims',
  })
  expect(decorated[0]!.integrationRow).toBeUndefined()
  expect(decorated[1]).toBe(rows[1]!)
  expect(rows).toEqual(before)
})

test('urgent waiting rows say they wait ahead of high, normal and low work', () => {
  const rows = [{ slug: 'parked', steps: [] } as unknown as DashboardBuild, node('waiting')]
  const decorated = decorateSlotWaits(rows, {
    ...capacity,
    waitingNodes: [{ slug: 'waiting', request: 'verification', priority: 'urgent' }],
    waitingBuilds: [{ slug: 'parked', request: 'reconcile', priority: 'urgent' }],
  })
  expect(decorated[0]!.alert).toEqual({
    tone: 'yellow',
    text: 'urgent reconcile waiting for a slot ahead of high, normal and low work',
  })
  expect(decorated[1]!.integrationRow!.alert).toEqual({
    tone: 'yellow',
    text: 'urgent verification waiting for a slot ahead of high, normal and low work',
  })
})

describe('ticket waits project as waiting, not blocked', () => {
  function waitWrites(): EventWrite[] {
    return [
      ...prelude(),
      ev('plan.started', { round: 1 }),
      validateEventWrite({
        actor: agentActor('plan', 's_plan'),
        type: 'wait.requested',
        payload: { id: 'wait_1', phase: 'plan', round: 1, tickets: ['B', 'C'], reason: 'needs B' },
      }),
      ev('wait.entered', {
        id: 'wait_1',
        escalation: 'esc_w',
        tickets: [
          { source: 'linear', id: 'B' },
          { source: 'linear', id: 'C' },
        ],
        reason: 'needs B',
        question: 'Waiting on B, C to complete: needs B.',
      }),
    ]
  }
  const rowOf = (writes: EventWrite[]): DashboardBuild => {
    const log = toLog(writes)
    const row = projectBuild(RECORD, reduceBuild(log), CONFIG, log)
    if (row === null) throw new Error('not visible')
    return row
  }

  test('an open wait alone reads waiting with the shared wording and no blocker', () => {
    const row = rowOf(waitWrites())
    expect(row.status).toBe('waiting')
    expect(row.blockers).toEqual([])
    expect(row.alsoPaused).toBe(false)
    expect(row.wait).toMatchObject({
      tickets: ['B', 'C'],
      reason: 'needs B',
      escalation: 'esc_w',
      question: 'Waiting on B, C to complete: needs B.',
      text: 'waiting on B, C — needs B',
    })
  })

  test('another open escalation outranks the wait and only it is a blocker', () => {
    const row = rowOf([
      ...waitWrites(),
      ev('escalation.raised', {
        id: 'esc_other',
        phase: 'plan',
        round: 1,
        source: 'policy',
        policyCause: 'execution-no-progress',
        question: 'other question',
      }),
    ])
    expect(row.status).toBe('blocked')
    expect(row.blockers).toEqual(['other question'])
    expect(row.wait?.tickets).toEqual(['B', 'C'])
  })

  test('a requested wait is not yet waiting', () => {
    const row = rowOf(waitWrites().slice(0, -1))
    expect(row.status).not.toBe('waiting')
    expect(row.wait).toBeUndefined()
  })

  test('an answered wait is no longer waiting', () => {
    const row = rowOf([
      ...waitWrites(),
      ev('escalation.answered', { id: 'esc_w', answer: 'B landed', resolution: 'guidance' }),
    ])
    expect(row.status).not.toBe('waiting')
    expect(row.wait).toBeUndefined()
  })

  test('waiting overrides paused and keeps the pause visible', () => {
    const row = rowOf([...waitWrites(), ev('build.paused', {})])
    expect(row.status).toBe('waiting')
    expect(row.alsoPaused).toBe(true)
  })

  test('a pending abort outranks waiting', () => {
    const row = rowOf([...waitWrites(), ev('build.abort-requested', {})])
    expect(row.status).toBe('aborting')
    expect(row.blockers).toEqual([])
  })
})

describe('a reopened settled leaf (SPEC §15.7)', () => {
  const settled = [
    ...throughCodeReview(),
    ...verifyRun('lint', 1, true),
    ...verifyRun('test', 1, true),
    ...finalized(),
  ]
  const settledLog = () => {
    const log = toLog(settled)
    const finalize = log.findLast((e) => e.type === 'finalize.completed')!
    return [...settled, ev('pipeline.settled', { cycle: finalize.seq })]
  }

  test('feedback returns the code half to pending and names who reopened it', () => {
    const before = project(toLog(settledLog()))
    expect(stateOf(before, 'merge')).toBe('current')
    const build = project(
      toLog([...settledLog(), ev('build.reopened', { feedback: 'rename the flag\nand more' })]),
    )
    expect(stateOf(build, 'plan')).toBe('done')
    expect(stateOf(build, 'plan-review')).toBe('done')
    expect(stateOf(build, 'implement')).not.toBe('done')
    expect(stateOf(build, 'code-review')).not.toBe('done')
    expect(stateOf(build, verifyPhase('lint'))).toBe('pending')
    expect(stateOf(build, 'finalize')).toBe('pending')
    expect(stateOf(build, 'merge')).toBe('pending')
    expect(stepFor(build, 'implement')?.reason).toBe(
      'reopened by aron → implement: rename the flag',
    )
  })

  test('a spec reopen restarts every step while publication is pending', () => {
    const build = project(
      toLog([
        ...settledLog(),
        ev('build.reopened', { spec: { artifact: { kind: 'spec', rev: 1 } } }),
      ]),
    )
    expect(stateOf(build, 'plan')).not.toBe('done')
    expect(stateOf(build, 'finalize')).toBe('pending')
    expect(stateOf(build, 'merge')).toBe('pending')
    expect(stepFor(build, 'plan')?.reason).toBe('reopened by aron → plan with spec rev 1')
  })
})
