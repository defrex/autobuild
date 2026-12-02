/**
 * Check-kind verify steps under an orderly stop (#1458): the runner's own
 * shutdown signal, observed at any point before the `verify.completed` append,
 * records nothing; a failure while that signal is not in effect stays a
 * failed cycle.
 */
import { describe, expect, test } from 'bun:test'
import { parseConfig } from '../config/load'
import type { AbEvent } from '../events/catalog'
import { DISPATCHER, KERNEL, agentActor } from '../events/envelope'
import { sequentialIds } from '../ids'
import type { Decision } from '../kernel/engine'
import { verifyReportKind } from '../ontology'
import { normalizeVerifyCompletion } from '../events/payloads'
import { FakeForge } from '../ports/forge/fake'
import { ScriptedAgentRunner, defaultTurnResult } from '../ports/runner/fake'
import type { Exec, ExecResult } from '../ports/workspace/git-worktree'
import { MemoryBuildStore } from '../store/memory'
import { steppingClock } from '../testing/fixed'
import { BuildRunner } from './build-runner'

const SLUG = 'check-stop'
const COMMAND = 'bun tsc --noEmit'
const CONFIG = `
[tickets]
source = "file"
readyState = "ready"

[commands]
typecheck = "${COMMAND}"

[verify]
steps = ["types"]

[verify.types]
kind = "check"
command = "typecheck"

[roles.default]
runtime = "scripted"
`

async function seedCodeApproved(store: MemoryBuildStore): Promise<void> {
  await store.createBuild({ slug: SLUG, repo: 'acme/app', branch: `ab/${SLUG}` })
  const writes = [
    {
      actor: DISPATCHER,
      type: 'build.created',
      payload: { ticket: { source: 'file', id: 'T-1' }, repo: 'acme/app', baseBranch: 'main' },
    },
    { actor: KERNEL, type: 'plan.started', payload: { round: 1 } },
    {
      actor: agentActor('plan', 's_seed'),
      type: 'plan.completed',
      payload: { round: 1, artifact: { kind: 'plan', rev: 0 } },
    },
    { actor: KERNEL, type: 'plan-review.started', payload: { round: 1 } },
    {
      actor: agentActor('plan-review', 's_seed'),
      type: 'plan-review.verdict',
      payload: {
        round: 1,
        verdict: 'approve',
        findings: [],
        artifact: { kind: 'plan-review', rev: 0 },
      },
    },
    { actor: KERNEL, type: 'implement.started', payload: { round: 1 } },
    {
      actor: agentActor('implement', 's_seed'),
      type: 'implement.completed',
      payload: {
        round: 1,
        commits: { base: 'sha-base', head: 'sha-head-1' },
        artifact: { kind: 'implement-notes', rev: 0 },
      },
    },
    { actor: KERNEL, type: 'code-review.started', payload: { round: 1 } },
    {
      actor: agentActor('code-review', 's_seed'),
      type: 'code-review.verdict',
      payload: {
        round: 1,
        verdict: 'approve',
        findings: [],
        artifact: { kind: 'code-review', rev: 0 },
      },
    },
  ] as const
  for (const write of writes) await store.append(SLUG, write)
}

async function fixture(result: ExecResult, stopInWindow = false) {
  const shutdown = new AbortController()
  const store = new MemoryBuildStore()
  await seedCodeApproved(store)
  let exited = false
  let fired = false
  const read = store.getReducerValue.bind(store)
  store.getReducerValue = async (scope, request) => {
    // The first build-facts read after the command returns is the one inside
    // the serialized verify write: past the post-exec guard, before the append.
    if (stopInWindow && exited && !fired && request.reducer === 'buildReadFacts') {
      fired = true
      shutdown.abort()
    }
    return read(scope, request)
  }
  const exec: Exec = async (cmd) => {
    if (cmd[0] !== 'sh') return { stdout: '', stderr: '', exitCode: 0 }
    exited = true
    return result
  }
  const runner = new BuildRunner({
    store: store.scopeBuild(SLUG),
    config: parseConfig(CONFIG),
    runtimes: {
      scripted: {
        runner: new ScriptedAgentRunner({ script: () => defaultTurnResult() }),
        servesModels: [''],
      },
    },
    workspacePath: '/ws',
    branch: `ab/${SLUG}`,
    slug: SLUG,
    exec,
    shutdownSignal: shutdown.signal,
    timeoutSignal: () => new AbortController().signal,
    forge: new FakeForge(),
    ids: sequentialIds(),
    clock: steppingClock(),
    instance: 'runner-1',
    host: 'test',
    runtimeIdentity: {
      version: '0.0.0-test',
      commit: 'unknown',
      source: { kind: 'package', location: '/autobuild' },
    },
  })
  const internals = runner as unknown as {
    runCheck(decision: Extract<Decision, { kind: 'run-check' }>): Promise<void>
  }
  const run = () =>
    internals.runCheck({ kind: 'run-check', step: 'types', command: COMMAND, attempt: 1 })
  return { store, run, fired: () => fired }
}

const ofType = <T extends AbEvent['type']>(events: AbEvent[], type: T) =>
  events.filter((e): e is Extract<AbEvent, { type: T }> => e.type === type)

describe('a check interrupted by the runner own shutdown', () => {
  for (const exitCode of [0, 1])
    test(`records nothing when the stop lands between the guard and the append (exit ${exitCode})`, async () => {
      const { store, run, fired } = await fixture(
        { stdout: '', stderr: exitCode ? 'Terminated' : '', exitCode },
        true,
      )
      await run()
      expect(fired()).toBe(true)
      const events = await store.getEvents(SLUG)
      expect(ofType(events, 'verify.started').map((e) => e.payload)).toMatchObject([
        { step: 'types', attempt: 1 },
      ])
      expect(ofType(events, 'verify.completed')).toHaveLength(0)
      expect(ofType(events, 'phase.failed')).toHaveLength(0)
      const reports = await store.listArtifacts(SLUG)
      expect(reports.filter((a) => a.kind === verifyReportKind('types'))).toHaveLength(0)
    })
})

describe('a check failure while the runner is not shutting down', () => {
  for (const result of [
    { stdout: 'error TS2304', stderr: '', exitCode: 1 },
    // Killed by a signal the runner did not send (another process's pkill).
    { stdout: '', stderr: 'Terminated', exitCode: 143 },
  ])
    test(`stays a failed cycle (exit ${result.exitCode})`, async () => {
      const { store, run } = await fixture(result)
      await run()
      const events = await store.getEvents(SLUG)
      const completed = ofType(events, 'verify.completed')
      expect(completed).toHaveLength(1)
      const outcome = normalizeVerifyCompletion(completed[0]!.payload)
      expect(outcome).toMatchObject({ step: 'types', attempt: 1, outcome: 'fail' })
      const report = outcome.report!
      expect(report.kind).toBe(verifyReportKind('types'))
      expect(await store.getArtifact(SLUG, report.kind, report.rev)).not.toBeNull()
    })
})
