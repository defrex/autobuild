/** Seeded generated repository journals for the incremental reducer property tests. */
import { DISPATCHER, KERNEL, humanActor } from '../../events/envelope'
import type { RepositoryEvent } from '../../events/repository'
import { pick, seededRandom } from '../incremental-contract'

type Spec = { type: string; payload: Record<string, unknown>; actor?: RepositoryEvent['actor'] }

function toJournal(specs: Spec[], shuffleTs = false): RepositoryEvent[] {
  return specs.map(
    (spec, index) =>
      ({
        repo: 'acme/repo',
        seq: index + 1,
        ts: new Date(
          Date.UTC(2026, 0, 1, 0, 0, shuffleTs ? (index * 7) % 13 : index),
        ).toISOString(),
        actor: spec.actor ?? KERNEL,
        type: spec.type,
        payload: spec.payload,
      }) as RepositoryEvent,
  )
}

/** Valid harvest lifecycles only (the reducer throws on dangling references):
 * runs start one at a time with fresh observations; pause/resume facts and
 * failures interleave while a run is open. */
export function randomHarvestJournal(seed: number, length: number): RepositoryEvent[] {
  const rand = seededRandom(seed)
  const specs: Spec[] = []
  let runNo = 0
  let open: { run: string; obs: Array<{ build: string; seq: number }> } | undefined
  let parked = false
  for (let i = 0; i < length; i++) {
    const r = rand()
    if (open === undefined) {
      runNo += 1
      const obs = [{ build: `b${runNo}`, seq: 1 }]
      open = { run: `h_${runNo}`, obs }
      parked = false
      specs.push({
        type: 'harvest.started',
        payload: { run: open.run, observations: obs, scan: { kind: 'harvest-scan', rev: runNo } },
      })
      continue
    }
    if (r < 0.15) {
      specs.push({ type: 'harvest.pause-requested', payload: {}, actor: humanActor('aron') })
    } else if (r < 0.25) {
      specs.push({ type: 'harvest.resume-requested', payload: {}, actor: humanActor('aron') })
    } else if (r < 0.35) {
      specs.push({ type: 'harvest.paused', payload: {} })
    } else if (r < 0.5) {
      specs.push({ type: 'harvest.resumed', payload: {} })
      parked = false
    } else if (r < 0.6 && !parked) {
      const session = `hs_${i}`
      const handle = {
        version: 1,
        runner: 'pi',
        nativeId: session,
        host: 'capture',
        workspacePath: '/capture',
      }
      specs.push(
        {
          type: 'harvest.session.started',
          payload: {
            run: open.run,
            session,
            role: 'harvest',
            runner: 'pi',
            args: [],
            step: 'synthesize',
            round: 1,
          },
        },
        {
          type: 'harvest.session.native-handle-recorded',
          payload: { run: open.run, session, handle },
        },
        {
          type: 'harvest.session.suspended',
          payload: {
            run: open.run,
            session,
            cause: 'cutover',
            transcript: { kind: 'harvest-transcript', rev: i },
          },
        },
        {
          type: 'harvest.session.started',
          payload: {
            run: open.run,
            session: `${session}_next`,
            role: 'harvest',
            runner: 'pi',
            args: [],
            step: 'synthesize',
            round: 1,
            continuation: { predecessor: session, root: session, handle, cause: 'cutover' },
          },
        },
        ...(rand() < 0.5
          ? [
              {
                type: 'harvest.session.resumed',
                payload: {
                  run: open.run,
                  session: `${session}_next`,
                  predecessor: session,
                  root: session,
                  handle,
                },
              },
            ]
          : [
              {
                type: 'harvest.session.resume-fallback',
                payload: {
                  run: open.run,
                  session: `${session}_next`,
                  reason: 'missing-state',
                  message: 'native state unavailable',
                },
              },
            ]),
        {
          type: 'harvest.session.ended',
          payload: {
            run: open.run,
            session: `${session}_next`,
            transcript: { kind: 'harvest-transcript', rev: i + 1 },
            usage: { inputTokens: 1, outputTokens: 2, turns: 1 },
          },
        },
      )
    } else if (r < 0.7 && !parked) {
      const willRetry = rand() < 0.5
      specs.push({
        type: 'harvest.failed',
        payload: { run: open.run, step: 'file', attempt: 1, error: 'boom', willRetry },
      })
      if (!willRetry) parked = true
    } else if (r < 0.8 && !parked) {
      specs.push({
        type: 'harvest.completed',
        payload: {
          run: open.run,
          dispositions: [
            { occurrence: open.obs[0], action: 'suppressed', proposalKey: `k${runNo}` },
          ],
          report: { kind: 'harvest-report', rev: runNo },
        },
      })
      open = undefined
    } else if (r < 0.9 && !parked) {
      specs.push({
        type: 'harvest.escalated',
        payload: { run: open.run, source: 'agent', reason: 'judgment', observations: open.obs },
      })
      open = undefined
    } else if (r < 0.95) {
      const execution = `x${i % 3}`
      specs.push(
        rand() < 0.6
          ? {
              type: 'harvest.execution.started',
              payload: { execution, provider: 'vercel', environmentId: 'env', sessionId: 's' },
              actor: DISPATCHER,
            }
          : {
              type: 'harvest.execution.released',
              payload: { execution, environmentId: 'env', snapshots: { outcome: 'confirmed' } },
              actor: DISPATCHER,
            },
      )
    } else {
      specs.push({
        type: 'dispatcher.intake-set',
        payload: { enabled: rand() < 0.5 },
        actor: DISPATCHER,
      })
    }
  }
  return toJournal(specs)
}

export function randomSettingsJournal(seed: number, length: number): RepositoryEvent[] {
  const rand = seededRandom(seed)
  const specs: Spec[] = Array.from({ length }, () => ({
    type: pick(rand, [
      'dispatcher.intake-set',
      'dispatcher.pause-set',
      'dispatcher.auto-merge-default-set',
      'harvest.paused',
    ]),
    payload: { enabled: rand() < 0.5 },
    actor: humanActor('aron'),
  }))
  return toJournal(specs)
}

const counters = {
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

export function randomStatusJournal(seed: number, length: number): RepositoryEvent[] {
  const rand = seededRandom(seed)
  const specs: Spec[] = []
  for (let i = 0; i < length; i++) {
    const run = pick(rand, ['run-a', 'run-b'])
    const templates: Array<() => Spec> = [
      // Shares a slot deterministically (no rand draw) so the sequence holds.
      (): Spec =>
        i % 2 === 0
          ? {
              type: 'dispatcher.forge-degraded',
              payload: {
                forge: 'github',
                message: 'rate limited',
                firstFailureAt: '2026-01-01T00:00:00.000Z',
                resetAt: '2026-01-01T00:01:00.000Z',
              },
            }
          : {
              type: 'forge.webhook-received',
              payload: { forge: 'github', event: 'push', deliveryId: `d-${i}` },
              actor: { kind: 'ingester', source: 'github-webhook' },
            },
      // Shares a slot deterministically (no rand draw) so the sequence holds.
      (): Spec =>
        i % 4 === 0
          ? { type: 'dispatcher.forge-recovered', payload: { forge: 'github' } }
          : i % 4 === 1
            ? {
                type: 'forge.webhook-unannounced',
                payload: { forge: 'github', slug: `b${i % 3}`, changes: ['merge'] },
              }
            : i % 4 === 2
              ? {
                  type: 'forge.webhook-degraded',
                  payload: {
                    forge: 'github',
                    unannounced: [
                      { slug: 'b', changes: ['target'], at: '2026-01-01T00:00:00.000Z' },
                    ],
                  },
                }
              : {
                  type: 'forge.webhook-recovered',
                  payload: { forge: 'github', deliveryId: `d-${i}`, event: 'ping' },
                },
      () => ({
        type: 'dispatcher.kernel-git-unavailable',
        payload: { executable: 'git', detail: 'Executable not found in $PATH: "git"' },
      }),
      () => ({ type: 'dispatcher.kernel-git-recovered', payload: { executable: 'git' } }),
      () => ({
        type: 'hook.failing',
        payload: {
          hook: 'notify',
          since: '2026-01-01T00:00:00.000Z',
          attempts: 3,
          error: 'exit status 1',
          record: 'repo:1',
        },
      }),
      () => ({
        type: 'hook.recovered',
        payload: { hook: 'notify', since: '2026-01-01T00:00:00.000Z', attempts: 3 },
      }),
      () => ({
        type: 'hook.skipped',
        payload: { hook: 'notify', reason: 'cursor too old', ranges: [] },
      }),
      () => ({
        type: 'dispatcher.run-started',
        payload: {
          run,
          pid: 100,
          effectiveConfig: { kind: 'dispatcher-effective-config', rev: i },
          roleWarnings: ['w'],
        },
      }),
      () => ({
        type: 'dispatcher.tick-completed',
        payload: {
          run,
          queued: i,
          // Deterministic (no rand draw) so the other templates' sequence holds.
          ...(i % 2 === 0 ? { triage: i } : {}),
          counters: { ...counters, creationWithheld: 1 },
          janitorDiagnostics: ['j'],
          ticketDiagnostics: [],
          dependencyDiagnostics: [],
        },
      }),
      () => ({ type: 'dispatcher.tick-failed', payload: { run, error: 'e' } }),
      () => ({ type: 'dispatcher.tick-started', payload: { run } }),
      () => ({
        type: 'dispatcher.forge-readiness-failed',
        payload: {
          run,
          forge: 'github',
          rootBranch: 'main',
          check: 'squash',
          detail: 'Squash merging disabled',
          remediation: 'Enable squash merging',
        },
      }),
      () => ({ type: 'dispatcher.config-rejected', payload: { run, error: 'bad' } }),
      () => ({
        type: 'dispatcher.operator-reported',
        payload: { run, level: pick(rand, ['info', 'warning']), message: 'm' },
      }),
      // Shares a slot deterministically (no rand draw) so the sequence holds.
      () =>
        i % 5 !== 0
          ? { type: 'dispatcher.upgrade-available', payload: { run, version: '1.0.0' } }
          : {
              type: 'dispatcher.summary-handoff',
              payload: { run, slug: 'b', status: 'verifying' },
            },
      () => ({
        type: 'dispatcher.run-stopped',
        payload: { run, outcome: pick(rand, ['normal', 'abnormal']) },
      }),
    ]
    specs.push({ actor: DISPATCHER, ...pick(rand, templates)() })
  }
  return toJournal(specs)
}

export function randomSandboxJournal(seed: number, length: number): RepositoryEvent[] {
  const rand = seededRandom(seed)
  const specs: Spec[] = []
  for (let i = 0; i < length; i++) {
    const base = { operator: 'op', environmentId: pick(rand, ['env_1', 'env_2']) }
    const templates: Array<() => Spec> = [
      () => ({
        type: 'orchestrator.sandbox.provisioned',
        payload: {
          ...base,
          provider: 'vercel',
          workspacePath: '/w',
          ...(rand() < 0.5 ? { sessionId: 's' } : {}),
        },
      }),
      () => ({ type: 'orchestrator.sandbox.resumed', payload: { ...base, provider: 'vercel' } }),
      () => ({ type: 'orchestrator.sandbox.activity', payload: base }),
      () => ({ type: 'orchestrator.sandbox.stopped', payload: { ...base, reason: 'idle' } }),
      () => ({ type: 'orchestrator.sandbox.reset', payload: base }),
      () => ({
        type: 'orchestrator.sandbox.released',
        payload: { ...base, snapshots: { outcome: 'confirmed' } },
      }),
      () => ({
        type: 'orchestrator.sandbox.provisioning',
        payload: { ...base, provider: 'vercel', kind: rand() < 0.5 ? 'provision' : 'resume' },
      }),
      () => ({
        type: 'orchestrator.sandbox.provision-failed',
        payload: { ...base, stage: 'setup', message: 'boom' },
      }),
      () => ({ type: 'orchestrator.sandbox.closed', payload: base }),
      () => ({
        type: 'orchestrator.sandbox.refreshed',
        payload: { ...base, baseSha: 'a'.repeat(40), headSha: 'a'.repeat(40) },
      }),
    ]
    specs.push({ ...pick(rand, templates)(), actor: DISPATCHER })
  }
  // Non-monotonic timestamps exercise the `lastEvidenceTs <= ts` guards.
  return toJournal(specs, true)
}
