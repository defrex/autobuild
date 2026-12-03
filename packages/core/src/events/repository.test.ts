import { describe, expect, test } from 'bun:test'
import { z } from 'zod'
import { projectPayload } from './compatibility'
import { EventValidationError } from './catalog'
import { DISPATCHER, KERNEL, agentActor, humanActor } from './envelope'
import {
  isHarvestEvent,
  JANITOR_OPERATION_NAMES,
  MAX_PASS_STATE_PENDING,
  dispatcherStatusEventPayloadSchemas,
  janitorVisitsArtifactSchema,
  validateRepositoryEventWrite,
  type RepositoryEvent,
} from './repository'

const request = {
  run: 'h_1',
  attempt: 1,
  limit: 2,
}

const tickCounters = {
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

const exhausted = {
  run: 'h_1',
  step: 'file' as const,
  error: 'ticket provider unavailable',
  attempts: 2,
  limit: 2,
  releasedObservations: [{ build: 'a', seq: 1 }],
  committedDispositions: [],
  pendingProposals: [
    {
      proposalKey: 'cluster-a',
      action: 'create' as const,
      observations: [{ build: 'a', seq: 1 }],
    },
  ],
}

describe('repository event catalog', () => {
  test('harvest start accepts durable trigger provenance and historical omission', () => {
    const base = {
      run: 'h_1',
      observations: [{ build: 'a', seq: 1 }],
      scan: { kind: 'harvest-scan', rev: 0 },
    }
    for (const trigger of ['count', 'drift', 'both'] as const) {
      expect(
        validateRepositoryEventWrite({
          actor: KERNEL,
          type: 'harvest.started',
          payload: { ...base, trigger },
        }).payload,
      ).toEqual({ ...base, trigger })
    }
    expect(
      validateRepositoryEventWrite({
        actor: KERNEL,
        type: 'harvest.started',
        payload: base,
      }).payload,
    ).toEqual(base)
    expect(() =>
      validateRepositoryEventWrite({
        actor: KERNEL,
        type: 'harvest.started',
        payload: { ...base, trigger: 'age' },
      }),
    ).toThrow(/invalid payload/)
  })

  test('harvest execution facts are dispatcher-authored and the started environment is optional', () => {
    const base = {
      run: 'h_1',
      observations: [{ build: 'a', seq: 1 }],
      scan: { kind: 'harvest-scan', rev: 0 },
    }
    // Historical journals without the optional environment replay unchanged.
    expect(
      validateRepositoryEventWrite({ actor: KERNEL, type: 'harvest.started', payload: base })
        .payload,
    ).toEqual(base)
    const hosted = {
      ...base,
      environment: { provider: 'vercel-sandbox', environmentId: 'autobuild-harvest-abc1234567' },
    }
    expect(
      validateRepositoryEventWrite({ actor: KERNEL, type: 'harvest.started', payload: hosted })
        .payload,
    ).toEqual(hosted)
    expect(
      validateRepositoryEventWrite({
        actor: KERNEL,
        type: 'harvest.started',
        payload: {
          ...base,
          environment: {
            provider: 'vercel-sandbox',
            environmentId: 'autobuild-harvest-abc1234567',
            sessionId: 'session-9',
          },
        },
      }).payload,
    ).toEqual({
      ...base,
      environment: {
        provider: 'vercel-sandbox',
        environmentId: 'autobuild-harvest-abc1234567',
        sessionId: 'session-9',
      },
    })

    const started = {
      execution: 'host-harvest-i1',
      provider: 'vercel-sandbox',
      environmentId: 'autobuild-harvest-abc1234567',
    }
    expect(
      validateRepositoryEventWrite({
        actor: DISPATCHER,
        type: 'harvest.execution.started',
        payload: started,
      }).payload,
    ).toEqual(started)
    expect(
      validateRepositoryEventWrite({
        actor: DISPATCHER,
        type: 'harvest.execution.started',
        payload: { ...started, sessionId: 'session-9', commandId: 'cmd-9' },
      }).payload,
    ).toEqual({ ...started, sessionId: 'session-9', commandId: 'cmd-9' })
    for (const actor of [KERNEL, humanActor('operator')]) {
      expect(() =>
        validateRepositoryEventWrite({
          actor,
          type: 'harvest.execution.started',
          payload: started,
        }),
      ).toThrow(/may not emit/)
    }
    expect(() =>
      validateRepositoryEventWrite({
        actor: DISPATCHER,
        type: 'harvest.execution.started',
        payload: { ...started, extra: true },
      }),
    ).toThrow(/invalid payload/)

    const released = {
      execution: 'host-harvest-i1',
      environmentId: 'autobuild-harvest-abc1234567',
      snapshots: { outcome: 'confirmed' as const, deleted: 2 },
    }
    expect(
      validateRepositoryEventWrite({
        actor: DISPATCHER,
        type: 'harvest.execution.released',
        payload: released,
      }).payload,
    ).toEqual(released)
    expect(
      validateRepositoryEventWrite({
        actor: DISPATCHER,
        type: 'harvest.execution.released',
        payload: {
          execution: 'host-harvest-i1',
          environmentId: 'autobuild-harvest-abc1234567',
          snapshots: { outcome: 'unknown', error: 'provider unreachable' },
        },
      }).payload,
    ).toEqual({
      execution: 'host-harvest-i1',
      environmentId: 'autobuild-harvest-abc1234567',
      snapshots: { outcome: 'unknown', error: 'provider unreachable' },
    })
    for (const actor of [KERNEL, humanActor('operator')]) {
      expect(() =>
        validateRepositoryEventWrite({
          actor,
          type: 'harvest.execution.released',
          payload: released,
        }),
      ).toThrow(/may not emit/)
    }
    expect(() =>
      validateRepositoryEventWrite({
        actor: DISPATCHER,
        type: 'harvest.execution.released',
        payload: { ...released, snapshots: { outcome: 'absent' } },
      }),
    ).toThrow(/invalid payload/)
  })

  test('harvest automatic request and exhaustion facts are kernel-only', () => {
    expect(
      validateRepositoryEventWrite({
        actor: KERNEL,
        type: 'harvest.recovery-requested',
        payload: request,
      }),
    ).toEqual({
      actor: KERNEL,
      type: 'harvest.recovery-requested',
      payload: request,
    })
    expect(
      validateRepositoryEventWrite({
        actor: KERNEL,
        type: 'harvest.recovery-exhausted',
        payload: exhausted,
      }),
    ).toEqual({
      actor: KERNEL,
      type: 'harvest.recovery-exhausted',
      payload: exhausted,
    })

    for (const actor of [DISPATCHER, humanActor('operator')]) {
      expect(() =>
        validateRepositoryEventWrite({
          actor,
          type: 'harvest.recovery-requested',
          payload: request,
        }),
      ).toThrow(EventValidationError)
      expect(() =>
        validateRepositoryEventWrite({
          actor,
          type: 'harvest.recovery-exhausted',
          payload: exhausted,
        }),
      ).toThrow(EventValidationError)
    }
  })

  test('harvest recovery payloads reject invalid budgets and malformed pending descriptors', () => {
    expect(() =>
      validateRepositoryEventWrite({
        actor: KERNEL,
        type: 'harvest.recovery-requested',
        payload: { ...request, attempt: 0 },
      }),
    ).toThrow(/invalid payload/)
    expect(() =>
      validateRepositoryEventWrite({
        actor: KERNEL,
        type: 'harvest.recovery-exhausted',
        payload: {
          ...exhausted,
          pendingProposals: [{ proposalKey: '', action: 'create', observations: [] }],
        },
      }),
    ).toThrow(/invalid payload/)
  })

  test('config reload facts are dispatcher-only and strict', () => {
    const payload = {
      artifact: { kind: 'dispatcher-config', rev: 2 },
      restartRequired: ['forge', 'tickets.source'] as Array<'forge' | 'tickets.source'>,
      effectiveChanged: true,
    }
    expect(
      validateRepositoryEventWrite({
        actor: DISPATCHER,
        type: 'dispatcher.config-reloaded',
        payload,
      }),
    ).toEqual({ actor: DISPATCHER, type: 'dispatcher.config-reloaded', payload })

    for (const actor of [KERNEL, humanActor('operator'), agentActor('harvest', 'hs_1')]) {
      expect(() =>
        validateRepositoryEventWrite({
          actor,
          type: 'dispatcher.config-reloaded',
          payload,
        }),
      ).toThrow(/may not emit/)
    }
    for (const badPayload of [
      { ...payload, extra: true },
      { ...payload, restartRequired: ['unknown'] },
      { ...payload, restartRequired: ['forge', 'forge'] },
    ]) {
      expect(() =>
        validateRepositoryEventWrite({
          actor: DISPATCHER,
          type: 'dispatcher.config-reloaded',
          payload: badPayload,
        }),
      ).toThrow(/invalid payload/)
    }
  })

  test('dispatch status facts are run-correlated, strict, and dispatcher-owned', () => {
    const payload = {
      run: 'dispatch-1',
      pid: 123,
      effectiveConfig: { kind: 'dispatcher-effective-config', rev: 0 },
      roleWarnings: ['roles.old is not consumed'],
    }
    expect(
      validateRepositoryEventWrite({
        actor: DISPATCHER,
        type: 'dispatcher.run-started',
        payload,
      }),
    ).toEqual({ actor: DISPATCHER, type: 'dispatcher.run-started', payload })
    expect(() =>
      validateRepositoryEventWrite({
        actor: humanActor('operator'),
        type: 'dispatcher.run-started',
        payload,
      }),
    ).toThrow(/may not emit/)
    for (const bad of [
      { ...payload, run: '' },
      { ...payload, extra: true },
    ]) {
      expect(() =>
        validateRepositoryEventWrite({
          actor: DISPATCHER,
          type: 'dispatcher.run-started',
          payload: bad,
        }),
      ).toThrow(/invalid payload/)
    }

    const historicalCounters = {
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
    const historicalTick = {
      run: 'dispatch-1',
      queued: 1,
      observations: 0,
      counters: { ...historicalCounters, orchestratorSandboxFailures: 2 },
      janitorDiagnostics: [],
      ticketDiagnostics: [],
      dependencyDiagnostics: [],
    }
    expect(
      validateRepositoryEventWrite({
        actor: DISPATCHER,
        type: 'dispatcher.tick-completed',
        payload: historicalTick,
      }),
    ).toEqual({ actor: DISPATCHER, type: 'dispatcher.tick-completed', payload: historicalTick })
    const currentTick = {
      ...historicalTick,
      counters: { ...historicalCounters, creationWithheld: 1, recoveryDeferred: 2 },
      creationDiagnostics: ['ticket AUT-1: creation withheld'],
    }
    expect(
      validateRepositoryEventWrite({
        actor: DISPATCHER,
        type: 'dispatcher.tick-completed',
        payload: currentTick,
      }),
    ).toEqual({ actor: DISPATCHER, type: 'dispatcher.tick-completed', payload: currentTick })

    const upgrade = { run: 'dispatch-1', version: '0.5.0' }
    expect(
      validateRepositoryEventWrite({
        actor: DISPATCHER,
        type: 'dispatcher.upgrade-available',
        payload: upgrade,
      }),
    ).toEqual({ actor: DISPATCHER, type: 'dispatcher.upgrade-available', payload: upgrade })
    expect(() =>
      validateRepositoryEventWrite({
        actor: humanActor('operator'),
        type: 'dispatcher.upgrade-available',
        payload: upgrade,
      }),
    ).toThrow(/may not emit/)
    expect(() =>
      validateRepositoryEventWrite({
        actor: DISPATCHER,
        type: 'dispatcher.upgrade-available',
        payload: { ...upgrade, extra: true },
      }),
    ).toThrow(/invalid payload/)
  })

  test('current tick facts omit display pressure while the legacy field remains replayable', () => {
    const current = {
      run: 'dispatch-1',
      queued: 2,
      counters: tickCounters,
      janitorDiagnostics: [],
      ticketDiagnostics: [],
      dependencyDiagnostics: [],
    }
    expect(
      validateRepositoryEventWrite({
        actor: DISPATCHER,
        type: 'dispatcher.tick-completed',
        payload: current,
      }).payload,
    ).toEqual(current)
    expect(
      validateRepositoryEventWrite({
        actor: DISPATCHER,
        type: 'dispatcher.tick-completed',
        payload: { ...current, observations: 9 },
      }).payload,
    ).toEqual({ ...current, observations: 9 })
    expect(() =>
      validateRepositoryEventWrite({
        actor: DISPATCHER,
        type: 'dispatcher.tick-completed',
        payload: { ...current, displayCount: 9 },
      }),
    ).toThrow(/invalid payload/)
  })

  test('dispatcher setting facts require strict booleans and human actors', () => {
    for (const type of [
      'dispatcher.intake-set',
      'dispatcher.pause-set',
      'dispatcher.auto-merge-default-set',
    ] as const) {
      expect(
        validateRepositoryEventWrite({
          actor: humanActor('operator'),
          type,
          payload: { enabled: true },
        }),
      ).toEqual({
        actor: humanActor('operator'),
        type,
        payload: { enabled: true },
      })

      for (const actor of [KERNEL, DISPATCHER, agentActor('harvest', 'hs_1')]) {
        expect(() =>
          validateRepositoryEventWrite({
            actor,
            type,
            payload: { enabled: false },
          }),
        ).toThrow(/may not emit/)
      }
      for (const payload of [
        { enabled: 'true' },
        { enabled: 1 },
        {},
        { enabled: true, stale: false },
      ]) {
        expect(() =>
          validateRepositoryEventWrite({
            actor: humanActor('operator'),
            type,
            payload,
          }),
        ).toThrow(/invalid payload/)
      }
    }

    // Launch-flag settings may record which dispatcher invocation performed
    // the write; the operator-only pause gate has no dispatcher writer. The
    // field is optional, so historical journals replay unchanged, and the
    // human actor kind is unchanged either way.
    for (const type of ['dispatcher.intake-set', 'dispatcher.auto-merge-default-set'] as const) {
      expect(
        validateRepositoryEventWrite({
          actor: humanActor('operator'),
          type,
          payload: { enabled: true, run: 'host-run_1' },
        }).payload,
      ).toEqual({ enabled: true, run: 'host-run_1' })
      for (const payload of [
        { enabled: true, run: '' },
        { enabled: true, run: 7 },
      ]) {
        expect(() =>
          validateRepositoryEventWrite({
            actor: humanActor('operator'),
            type,
            payload,
          }),
        ).toThrow(/invalid payload/)
      }
    }
    expect(() =>
      validateRepositoryEventWrite({
        actor: humanActor('operator'),
        type: 'dispatcher.pause-set',
        payload: { enabled: true, run: 'host-run_1' },
      }),
    ).toThrow(/invalid payload/)
  })

  test('webhook delivery facts are strict and ingester-authored', () => {
    const write = (actor: unknown, payload: unknown) =>
      validateRepositoryEventWrite({ actor, type: 'forge.webhook-received', payload } as never)
    const payload = { forge: 'github', event: 'ping', deliveryId: 'd-1' }
    expect(() => write({ kind: 'ingester', source: 'github-webhook' }, payload)).not.toThrow()
    expect(() => write(DISPATCHER, payload)).toThrow()
    expect(() =>
      write({ kind: 'ingester', source: 'github-webhook' }, { ...payload, extra: true }),
    ).toThrow()
  })

  test('webhook delivery health facts are strict and dispatcher-authored (#1509)', () => {
    const write = (type: string, payload: unknown, actor: unknown = DISPATCHER) =>
      validateRepositoryEventWrite({ actor, type, payload } as never)
    const change = { slug: 'leaf', changes: ['merge', 'target'], at: '2026-12-01T00:00:00.000Z' }
    const valid = [
      ['forge.webhook-unannounced', { forge: 'github', slug: 'leaf', changes: ['merge'] }],
      ['forge.webhook-degraded', { forge: 'github', unannounced: [change, change, change] }],
      ['forge.webhook-recovered', { forge: 'github', deliveryId: 'd-1', event: 'ping' }],
    ] as const
    for (const [type, payload] of valid) {
      expect(() => write(type, payload)).not.toThrow()
      expect(() => write(type, { ...payload, extra: true })).toThrow()
      expect(() => write(type, payload, { kind: 'ingester', source: 'github-webhook' })).toThrow()
    }
    expect(() =>
      write('forge.webhook-unannounced', { forge: 'github', slug: 'leaf', changes: ['mergeable'] }),
    ).toThrow()
    expect(() =>
      write('forge.webhook-degraded', {
        forge: 'github',
        unannounced: [change, change, change, change],
      }),
    ).toThrow()
  })

  test('rejects unknown repository facts and identifies the harvest subset', () => {
    expect(() =>
      validateRepositoryEventWrite({
        actor: humanActor('operator'),
        type: 'dispatcher.unknown-set',
        payload: { enabled: true },
      }),
    ).toThrow(/unknown repository event type/)

    const events: RepositoryEvent[] = [
      {
        repo: 'acme/repo',
        seq: 1,
        ts: '2026-07-20T00:00:00.000Z',
        actor: humanActor('operator'),
        type: 'dispatcher.intake-set',
        payload: { enabled: false },
      },
      {
        repo: 'acme/repo',
        seq: 2,
        ts: '2026-07-20T00:00:01.000Z',
        actor: humanActor('operator'),
        type: 'harvest.pause-requested',
        payload: {},
      },
    ]
    expect(events.filter(isHarvestEvent).map((event) => event.type)).toEqual([
      'harvest.pause-requested',
    ])
  })
})

describe('operator sandbox facts (AUT-340)', () => {
  test('tick counters replay with and carry the optional sandbox counters', () => {
    const tick = {
      run: 'dispatch-1',
      queued: 0,
      counters: { ...tickCounters, sandboxIdleStops: 2, sandboxSettleFailures: 1 },
      janitorDiagnostics: [],
      ticketDiagnostics: [],
      dependencyDiagnostics: [],
    }
    expect(
      validateRepositoryEventWrite({
        actor: DISPATCHER,
        type: 'dispatcher.tick-completed',
        payload: tick,
      }).payload,
    ).toEqual(tick)
  })

  test('open/close/refresh lifecycle facts validate, reject a bad stage, and are human-only (#1223)', () => {
    const env = { operator: 'ops', environmentId: 'env-1' }
    const sha = 'c'.repeat(40)
    const valid = [
      ['orchestrator.sandbox.provisioning', { ...env, provider: 'git-worktree', kind: 'resume' }],
      ['orchestrator.sandbox.provision-failed', { ...env, stage: 'setup', message: 'boom' }],
      ['orchestrator.sandbox.closed', env],
      ['orchestrator.sandbox.refreshed', { ...env, baseSha: sha, headSha: sha }],
    ] as const
    for (const [type, payload] of valid) {
      expect(
        validateRepositoryEventWrite({ actor: humanActor('ops'), type, payload } as never).payload,
      ).toEqual(payload)
      expect(() =>
        validateRepositoryEventWrite({ actor: DISPATCHER, type, payload } as never),
      ).toThrow(/may not emit/)
    }
    expect(() =>
      validateRepositoryEventWrite({
        actor: humanActor('ops'),
        type: 'orchestrator.sandbox.provision-failed',
        payload: { ...env, stage: 'network', message: 'boom' },
      } as never),
    ).toThrow()
  })

  test('lifecycle facts are human-attributed and carry strict payloads', () => {
    const provisioned = {
      operator: 'ops',
      environmentId: 'autobuild-sandbox-abc123',
      provider: 'vercel-sandbox',
      workspacePath: '/vercel/sandbox/workspace',
    }
    expect(
      validateRepositoryEventWrite({
        actor: humanActor('ops'),
        type: 'orchestrator.sandbox.provisioned',
        payload: provisioned,
      }).payload,
    ).toEqual(provisioned)
    // A dispatcher may not provision on an operator's behalf.
    expect(() =>
      validateRepositoryEventWrite({
        actor: DISPATCHER,
        type: 'orchestrator.sandbox.provisioned',
        payload: provisioned,
      }),
    ).toThrow(/may not emit/)
    expect(() =>
      validateRepositoryEventWrite({
        actor: humanActor('ops'),
        type: 'orchestrator.sandbox.activity',
        payload: { operator: 'ops', environmentId: 'autobuild-sandbox-abc123', extra: 1 },
      }),
    ).toThrow(/invalid payload/)
  })

  test('stopped is dispatcher-authored; released admits human and dispatcher; reset is human', () => {
    const operator = { operator: 'ops', environmentId: 'autobuild-sandbox-abc123' }
    expect(
      validateRepositoryEventWrite({
        actor: DISPATCHER,
        type: 'orchestrator.sandbox.stopped',
        payload: { ...operator, reason: 'idle' },
      }).payload,
    ).toEqual({ ...operator, reason: 'idle' })
    expect(() =>
      validateRepositoryEventWrite({
        actor: humanActor('ops'),
        type: 'orchestrator.sandbox.stopped',
        payload: { ...operator, reason: 'idle' },
      }),
    ).toThrow(/may not emit/)
    const released = { ...operator, snapshots: { outcome: 'confirmed' as const, deleted: 2 } }
    for (const actor of [humanActor('ops'), DISPATCHER]) {
      expect(
        validateRepositoryEventWrite({
          actor,
          type: 'orchestrator.sandbox.released',
          payload: released,
        }).payload,
      ).toEqual(released)
    }
    expect(
      validateRepositoryEventWrite({
        actor: humanActor('ops'),
        type: 'orchestrator.sandbox.reset',
        payload: operator,
      }).payload,
    ).toEqual(operator)
    expect(() =>
      validateRepositoryEventWrite({
        actor: DISPATCHER,
        type: 'orchestrator.sandbox.reset',
        payload: operator,
      }),
    ).toThrow(/may not emit/)
  })

  test('publication facts are human-attributed; provisioned admits optional baseSha', () => {
    const sha = 'a'.repeat(40)
    // baseSha is optional and shape-checked.
    expect(
      validateRepositoryEventWrite({
        actor: humanActor('ops'),
        type: 'orchestrator.sandbox.provisioned',
        payload: {
          operator: 'ops',
          environmentId: 'autobuild-sandbox-abc123',
          provider: 'vercel-sandbox',
          workspacePath: '/vercel/sandbox/workspace',
          baseSha: sha,
        },
      }).payload,
    ).toMatchObject({ baseSha: sha })
    expect(() =>
      validateRepositoryEventWrite({
        actor: humanActor('ops'),
        type: 'orchestrator.sandbox.provisioned',
        payload: {
          operator: 'ops',
          environmentId: 'autobuild-sandbox-abc123',
          provider: 'vercel-sandbox',
          workspacePath: '/vercel/sandbox/workspace',
          baseSha: 'nothash',
        },
      }),
    ).toThrow(/invalid payload/)

    const published = {
      operator: 'ops',
      environmentId: 'autobuild-sandbox-abc123',
      branch: 'ab/orch-ops-abc12345',
      sha,
      session: 'sess-1',
      pr: { number: 7, url: 'https://github.com/acme/widgets/pull/7', headSha: sha },
    }
    expect(
      validateRepositoryEventWrite({
        actor: humanActor('ops'),
        type: 'orchestrator.sandbox.published',
        payload: published,
      }).payload,
    ).toEqual(published)
    for (const actor of [DISPATCHER, { kind: 'agent', role: 'implement', session: 's' }]) {
      expect(() =>
        validateRepositoryEventWrite({
          actor: actor as never,
          type: 'orchestrator.sandbox.published',
          payload: published,
        }),
      ).toThrow(/may not emit/)
    }

    const failed = {
      operator: 'ops',
      environmentId: 'autobuild-sandbox-abc123',
      stage: 'push' as const,
      message: 'push rejected',
    }
    expect(
      validateRepositoryEventWrite({
        actor: humanActor('ops'),
        type: 'orchestrator.sandbox.publish-failed',
        payload: failed,
      }).payload,
    ).toEqual(failed)
    expect(() =>
      validateRepositoryEventWrite({
        actor: humanActor('ops'),
        type: 'orchestrator.sandbox.publish-failed',
        payload: { ...failed, stage: 'unknown-stage' },
      }),
    ).toThrow(/invalid payload/)
    expect(() =>
      validateRepositoryEventWrite({
        actor: DISPATCHER,
        type: 'orchestrator.sandbox.publish-failed',
        payload: failed,
      }),
    ).toThrow(/may not emit/)
  })
})

test('ticket scan measurements validate counters and dispatcher ownership', () => {
  const payload = {
    startedAt: '2026-10-14T00:00:00.000Z',
    mode: 'admission' as const,
    queued: 4,
    readinessFingerprint: 'r',
    criteriaFingerprint: 'c',
    invalidTickets: 0,
    ticketDiagnostics: [],
    dependencyBlocked: 0,
    dependencyDiagnostics: [],
    creationWithheld: 0,
    creationDiagnostics: [],
  }
  expect(
    validateRepositoryEventWrite({
      actor: DISPATCHER,
      type: 'dispatcher.ticket-scan-completed',
      payload,
    }).payload,
  ).toEqual(payload)
  expect(() =>
    validateRepositoryEventWrite({
      actor: KERNEL,
      type: 'dispatcher.ticket-scan-completed',
      payload,
    }),
  ).toThrow()
  expect(() =>
    validateRepositoryEventWrite({
      actor: DISPATCHER,
      type: 'dispatcher.ticket-scan-completed',
      payload: { ...payload, queued: -1 },
    }),
  ).toThrow()
  // Urgent claim demand is a positive count, omitted when none.
  expect(
    validateRepositoryEventWrite({
      actor: DISPATCHER,
      type: 'dispatcher.ticket-scan-completed',
      payload: { ...payload, urgentWaiting: 2 },
    }).payload,
  ).toEqual({ ...payload, urgentWaiting: 2 })
  for (const urgentWaiting of [0, -1, 1.5])
    expect(() =>
      validateRepositoryEventWrite({
        actor: DISPATCHER,
        type: 'dispatcher.ticket-scan-completed',
        payload: { ...payload, urgentWaiting },
      }),
    ).toThrow()
})

test('the deferred-work hint is a bounded dispatcher fact naming known steps', () => {
  const builds = [
    { slug: 'a', step: 'provision' as const },
    { slug: 'b', step: 'resume' as const },
    { slug: 'c', step: 'launch' as const },
    { slug: 'd', step: 'fence' as const, instance: 'host-d-inst_1' },
  ]
  const write =
    (payload: unknown, actor = DISPATCHER) =>
    () =>
      validateRepositoryEventWrite({ actor, type: 'dispatcher.work-deferred', payload })
  expect(write({ builds })().payload).toEqual({ builds })
  expect(write({ builds: [] })().payload).toEqual({ builds: [] })
  expect(write({ builds }, KERNEL)).toThrow()
  expect(write({ builds: [{ slug: 'a', step: 'start' }] })).toThrow()
  expect(write({ builds: [{ slug: 'a', step: 'launch', instance: '' }] })).toThrow()
  expect(write({ builds: [{ slug: 'a', step: 'launch', extra: 1 }] })).toThrow()
  expect(
    write({ builds: Array.from({ length: 65 }, (_, i) => ({ slug: `b${i}`, step: 'resume' })) }),
  ).toThrow()
  // An older reader's entry schema drops the cut instance and keeps the step.
  const older = z.strictObject({
    builds: z.array(z.strictObject({ slug: z.string(), step: z.string() })),
  })
  expect(projectPayload(older, { builds: [builds[3]] })).toEqual({
    builds: [{ slug: 'd', step: 'fence' }],
  })
  // Carried ticket preparations (#1431): bounded, strict, and dropped by an
  // older reader.
  const ticket = { source: 'fake', id: 'T-1' }
  const tickets = [{ ticket, attempt: 'prep_1' }]
  expect(write({ builds: [], tickets })().payload).toEqual({ builds: [], tickets })
  expect(write({ builds: [], tickets: [{ ticket, attempt: '' }] })).toThrow()
  expect(write({ builds: [], tickets: [{ ticket }] })).toThrow()
  expect(write({ builds: [], tickets: [{ ticket, attempt: 'p', extra: 1 }] })).toThrow()
  expect(
    write({
      builds: [],
      tickets: Array.from({ length: 9 }, (_, i) => ({ ticket, attempt: `p${i}` })),
    }),
  ).toThrow()
  expect(projectPayload(older, { builds: [], tickets })).toEqual({ builds: [] })
  // Carried parked admissions (#1435), with or without a witness; bounded,
  // strict, and dropped by an older reader.
  const witness = {
    position: '45',
    holders: ['a'],
    waiters: [{ slug: 'w', level: 'high' as const }],
    volatile: ['n'],
  }
  for (const parked of [{ slugs: ['w'] }, { slugs: ['w'], witness }])
    expect(write({ builds: [], parked })().payload).toEqual({ builds: [], parked })
  const many = (n: number) => Array.from({ length: n }, (_, i) => `s${i}`)
  for (const parked of [
    { slugs: [] },
    { slugs: [''] },
    { slugs: many(65) },
    { slugs: ['w'], witness: { ...witness, holders: many(257) } },
    {
      slugs: ['w'],
      witness: { ...witness, waiters: many(65).map((slug) => ({ slug, level: 'low' })) },
    },
    { slugs: ['w'], witness: { ...witness, volatile: many(65) } },
    { slugs: ['w'], witness: { ...witness, waiters: [{ slug: 'w', level: 'top' }] } },
    { slugs: ['w'], extra: 1 },
  ])
    expect(write({ builds: [], parked })).toThrow()
  expect(projectPayload(older, { builds: [], parked: { slugs: ['w'] } })).toEqual({ builds: [] })
  // Carried start requests (#1460): one to eight positive seqs.
  expect(write({ builds: [], starts: [3, 1] })().payload).toEqual({ builds: [], starts: [3, 1] })
  for (const starts of [[], [0], [1.5], Array.from({ length: 9 }, (_, i) => i + 1)])
    expect(write({ builds: [], starts })).toThrow()
  expect(projectPayload(older, { builds: [], starts: [1] })).toEqual({ builds: [] })
})

test('an intended preparation may carry a work-deadline stamp and a deferred claim', () => {
  const base = {
    attempt: 'prep_1',
    ticket: { source: 'fake', id: 'T-1' },
    readyState: 'Ready',
    claimedState: 'Doing',
  }
  const write = (payload: unknown) => () =>
    validateRepositoryEventWrite({
      actor: DISPATCHER,
      type: 'ticket-preparation.intended',
      payload,
    })
  const stamped = {
    ...base,
    workDeadlineAt: '2026-12-02T01:01:13.000Z',
    claimDeferred: true,
    level: 'urgent',
  }
  expect(write(stamped)().payload).toEqual(stamped)
  expect(write({ ...base, workDeadlineAt: 'soon' })).toThrow()
  expect(write({ ...base, level: 'manual' })).toThrow()
  expect(write({ ...base, claimDeferred: false })).toThrow()
  const older = z.strictObject({
    attempt: z.string(),
    ticket: z.strictObject({ source: z.string(), id: z.string() }),
    readyState: z.string(),
    claimedState: z.string(),
  })
  expect(projectPayload(older, stamped)).toEqual(base)
})

test('pass state is a bounded dispatcher fact whose loop positions exclude the janitor (#1493)', () => {
  const write =
    (payload: unknown, actor = DISPATCHER) =>
    () =>
      validateRepositoryEventWrite({ actor, type: 'dispatcher.pass-state', payload })
  const state = {
    watermark: '42',
    repositoryWakeSeq: 7,
    backstopAt: '2026-12-02T12:00:00.000Z',
    pending: ['a', 'b'],
    sweep: { after: 'a' },
    safetyPolls: [{ slug: 'pr', at: '2026-12-02T12:01:00.000Z' }],
    deferred: { builds: [{ slug: 'x', step: 'launch' }], starts: [3] },
    cursors: { sweep: 'parked' },
  }
  expect(write(state)().payload).toEqual(state)
  expect(write({ pending: [], deferred: { builds: [] }, cursors: {} })().payload).toEqual({
    pending: [],
    deferred: { builds: [] },
    cursors: {},
  })
  expect(write(state, KERNEL)).toThrow()
  expect(write({ ...state, cursors: { janitor: 'a' } })).toThrow()
  expect(write({ ...state, watermark: '-1' })).toThrow()
  expect(write({ ...state, watermark: '01' })).toThrow()
  expect(write({ ...state, pending: [''] })).toThrow()
  const over = Array.from({ length: MAX_PASS_STATE_PENDING + 1 }, (_, i) => `b-${i}`)
  expect(write({ ...state, pending: over })).toThrow()
  expect(write({ ...state, pending: over.slice(1) })().payload).toBeDefined()
  // The owed loops' unreached items (#1510): nonempty, bounded lists.
  const owed = { ...state, owed: { executions: ['e'], sweep: ['s', 't'] } }
  expect(write(owed)().payload).toEqual(owed)
  expect(write({ ...state, owed: { sweep: [] } })).toThrow()
  expect(write({ ...state, owed: { janitor: ['a'] } })).toThrow()
  expect(write({ ...state, owed: { sweep: over } })).toThrow()
  // An older reader projects the field away and keeps the rest.
  const older = dispatcherStatusEventPayloadSchemas['dispatcher.pass-state'].omit({ owed: true })
  expect(projectPayload(older, owed)).toEqual(state)
  // Hosted identity coverage (#1520): additive, strict, and stripped for an
  // older reader's schema.
  const identity = { source: 'hosted', migrations: 2, covered: true as const }
  expect(write({ ...state, identity })().payload).toEqual({ ...state, identity })
  expect(write({ ...state, identity: { ...identity, extra: 1 } })).toThrow()
  expect(write({ ...state, identity: { ...identity, covered: false } })).toThrow()
  const olderIdentity = dispatcherStatusEventPayloadSchemas['dispatcher.pass-state'].omit({
    identity: true,
  })
  expect(projectPayload(olderIdentity, { ...state, identity })).toEqual(state)
  // Unified place-pending pass-state (#1495): canonical state omits deferred/cursors/owed.
  const unified = {
    watermark: '42',
    repositoryWakeSeq: 7,
    waitsCheckedAt: '2026-12-03T12:00:00.000Z',
    pending: ['b-due'],
    placePending: {
      storeSettlement: [{ slug: 'b-cut', instance: 'inst-1' }],
      continuations: [{ slug: 'b-cont', step: 'provision' as const }],
      settlement: [{ kind: 'execution' as const, id: 'b-open', step: 'resume' as const }],
      waits: ['b-wait'],
      woken: ['b-woken'],
    },
    tickets: [{ ticket: { source: 'file', id: 'T-1' }, attempt: 'prep-1' }],
    starts: [7],
  }
  expect(write(unified)().payload).toEqual(unified)
  const validated = validateRepositoryEventWrite({
    actor: DISPATCHER,
    type: 'dispatcher.tick-completed',
    payload: {
      run: 'r',
      queued: 0,
      janitorDiagnostics: [],
      ticketDiagnostics: [],
      dependencyDiagnostics: [],
      counters: {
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
        places: [
          { place: 'continuations', ms: 100, started: 2, finished: 2, carried: 0 },
          { place: 'settlement', ms: 500, started: 1, finished: 0, carried: 1, stopped: 'limit' },
        ],
      },
    },
  })
  expect((validated.payload as { counters: { places?: unknown } }).counters.places).toEqual([
    { place: 'continuations', ms: 100, started: 2, finished: 2, carried: 0 },
    { place: 'settlement', ms: 500, started: 1, finished: 0, carried: 1, stopped: 'limit' },
  ])
})

test('a webhook ping reservation is a dispatcher-only fact naming its forge (#1508)', () => {
  const write = (payload: unknown, actor = DISPATCHER) =>
    validateRepositoryEventWrite({ actor, type: 'dispatcher.webhook-ping-reserved', payload })
  expect(write({ forge: 'github' }).payload).toEqual({ forge: 'github' })
  expect(() => write({ forge: '' })).toThrow()
  expect(() => write({ forge: 'github', at: 'now' })).toThrow()
  expect(() => write({ forge: 'github' }, KERNEL)).toThrow()
})

test('pass positions are a dispatcher fact over rotated loops; stage records are bounded', () => {
  const write =
    (payload: unknown, actor = DISPATCHER) =>
    () =>
      validateRepositoryEventWrite({ actor, type: 'dispatcher.pass-cursors', payload })
  const cursors = { janitor: 'busy-03', sweep: 'parked' }
  expect(write({ cursors })().payload).toEqual({ cursors })
  // An empty object clears every position.
  expect(write({ cursors: {} })().payload).toEqual({ cursors: {} })
  expect(write({ cursors }, KERNEL)).toThrow()
  expect(write({ cursors: { tickets: 'T-1' } })).toThrow()
  expect(write({ cursors: { janitor: '' } })).toThrow()

  const zero = Object.fromEntries(
    [
      'merged',
      'closed',
      'conflicted',
      'abandoned',
      'discarded',
      'janitorFailed',
      'recovered',
      'dispatchFailed',
      'resumed',
      'swept',
      'dispatched',
      'authored',
      'bounced',
      'claimRaces',
      'invalidTickets',
      'dependencyBlocked',
      'harvestStarted',
      'harvestResumed',
      'harvestCompleted',
      'harvestEscalated',
      'harvestFailed',
    ].map((key) => [key, 0]),
  )
  const completed = (stages: unknown) => () =>
    validateRepositoryEventWrite({
      actor: DISPATCHER,
      type: 'dispatcher.tick-completed',
      payload: {
        run: 'r',
        queued: 0,
        janitorDiagnostics: [],
        ticketDiagnostics: [],
        dependencyDiagnostics: [],
        counters: { ...zero, stages },
      },
    })
  const recovery = {
    stage: 'recovery',
    ms: 1200,
    items: 4,
    total: 6,
    stopped: 'deadline',
    parts: [
      { part: 'handbacks', items: 0, total: 0 },
      { part: 'resume', items: 4, total: 6, stopped: 'deadline' },
    ],
  }
  expect(completed([recovery])).not.toThrow()
  expect(completed([{ ...recovery, stage: 'cleanup' }])).toThrow()
  expect(completed([{ ...recovery, parts: [{ part: 'janitor-ish', items: 0 }] }])).toThrow()
  expect(completed(Array.from({ length: 17 }, () => recovery))).toThrow()
  // Parked admissions (#1435): bounded, with an explicit omitted count.
  const admission = { slug: 'w', level: 'normal', outcome: 'carried', part: 'parked' }
  const admissions = (n: number) =>
    Array.from({ length: n }, (_, i) => ({ ...admission, slug: `w${i}` }))
  expect(
    completed([{ ...recovery, admissions: admissions(1000), admissionsOmitted: 3 }]),
  ).not.toThrow()
  expect(completed([{ ...recovery, admissions: admissions(1001) }])).toThrow()
  expect(completed([{ ...recovery, admissions: [{ ...admission, outcome: 'won' }] }])).toThrow()
  // Continuations (#1491): their stage, part and display counts.
  const continuations = {
    stage: 'continuations',
    ms: 40_000,
    items: 2,
    total: 3,
    stopped: 'share',
    continuations: { launched: 2, carried: 1 },
  }
  expect(completed([continuations])).not.toThrow()
  expect(
    completed([{ ...recovery, parts: [{ part: 'continuations', items: 1, total: 1 }] }]),
  ).not.toThrow()
  expect(completed([{ ...continuations, continuations: { launched: -1, carried: 0 } }])).toThrow()
  expect(
    completed([{ ...continuations, continuations: { launched: 1, carried: 0, lost: 1 } }]),
  ).toThrow()
  // The janitor breakdown per operation (#1481), bounded by the operation enum.
  const withJanitor = (janitor: unknown) => () =>
    validateRepositoryEventWrite({
      actor: DISPATCHER,
      type: 'dispatcher.tick-completed',
      payload: {
        run: 'r',
        queued: 0,
        janitorDiagnostics: [],
        ticketDiagnostics: [],
        dependencyDiagnostics: [],
        counters: { ...zero, janitor },
      },
    })
  const op = { op: 'PR check', ms: 62_000, visits: 4, changed: 1, calls: { forge: 18, store: 22 } }
  const record = (operations: unknown[]) => ({ visits: 4, ms: 131_400, failed: 1, operations })
  expect(withJanitor(record([op]))).not.toThrow()
  expect(withJanitor(record([{ ...op, op: 'coffee break' }]))).toThrow()
  expect(withJanitor(record([{ ...op, calls: { telepathy: 1 } }]))).toThrow()
  expect(withJanitor(record([{ ...op, changed: -1 }]))).toThrow()
  expect(
    completed(record(Array.from({ length: JANITOR_OPERATION_NAMES.length + 1 }, () => op))),
  ).toThrow()
  const visit = { slug: 'a', at: '2026-12-02T10:00:00.000Z', ms: 1, operations: [] }
  const artifact = (n: number) =>
    janitorVisitsArtifactSchema.safeParse({
      at: visit.at,
      bounded: true,
      visits: Array.from({ length: n }, () => visit),
    }).success
  expect(artifact(32)).toBe(true)
  expect(artifact(33)).toBe(false)
})

test('source degradation requires strict cause-specific reset evidence', () => {
  const payload = {
    source: 'fake',
    cause: 'rate-limited',
    operation: 'ready-scan',
    message: 'quota exhausted',
    resetAt: '2026-10-14T12:00:00.000Z',
  }
  const write = { actor: DISPATCHER, type: 'dispatcher.ticket-source-degraded', payload }
  expect(() => validateRepositoryEventWrite(write)).not.toThrow()
  for (const patch of [
    { resetAt: undefined },
    { resetAt: 'tomorrow' },
    { source: '' },
    { message: '' },
    { operation: 'claim' },
    { extra: true },
  ]) {
    expect(() =>
      validateRepositoryEventWrite({ ...write, payload: { ...payload, ...patch } }),
    ).toThrow()
  }
  const { resetAt: _, ...generic } = payload
  expect(() =>
    validateRepositoryEventWrite({ ...write, payload: { ...generic, cause: 'ready-scan-failed' } }),
  ).not.toThrow()
})

test('forge readiness notices only accept hard check keys and dispatcher authors', () => {
  const notice = {
    actor: DISPATCHER,
    type: 'dispatcher.forge-readiness-failed' as const,
    payload: {
      run: 'r1',
      forge: 'github',
      rootBranch: 'main',
      check: 'squash',
      detail: 'disabled',
      remediation: 'Enable squash merging',
    },
  }
  expect(validateRepositoryEventWrite(notice)).toEqual(notice)
  for (const field of ['run', 'check', 'remediation']) {
    const payload = { ...notice.payload } as Record<string, unknown>
    delete payload[field]
    expect(() => validateRepositoryEventWrite({ ...notice, payload })).toThrow()
  }
  expect(() =>
    validateRepositoryEventWrite({
      ...notice,
      payload: { ...notice.payload, check: 'linear-history' },
    }),
  ).toThrow()
  // Recorded while archive refs were a hard requirement; still decodes.
  expect(() =>
    validateRepositoryEventWrite({
      ...notice,
      payload: { ...notice.payload, check: 'archive-refs' },
    }),
  ).not.toThrow()
  expect(() => validateRepositoryEventWrite({ ...notice, actor: humanActor('user') })).toThrow()
})

test('hook delivery health events are bounded and dispatcher-authored', () => {
  const since = '2026-11-17T00:00:00.000Z'
  const writes = [
    {
      actor: DISPATCHER,
      type: 'hook.failing' as const,
      payload: { hook: 'notify', since, attempts: 4, error: 'exit status 1', record: 'repo:3' },
    },
    {
      actor: DISPATCHER,
      type: 'hook.recovered' as const,
      payload: { hook: 'notify', since, attempts: 4 },
    },
    {
      actor: DISPATCHER,
      type: 'hook.skipped' as const,
      payload: {
        hook: 'notify',
        reason: 'cursor too old',
        ranges: [{ stream: '#repo', after: 3, through: 1200 }],
      },
    },
  ]
  for (const write of writes) {
    expect(validateRepositoryEventWrite(write)).toEqual(write)
    expect(() => validateRepositoryEventWrite({ ...write, actor: KERNEL })).toThrow()
    expect(() =>
      validateRepositoryEventWrite({ ...write, payload: { ...write.payload, extra: true } }),
    ).toThrow()
    expect(() =>
      validateRepositoryEventWrite({ ...write, payload: { ...write.payload, hook: 'a b' } }),
    ).toThrow()
  }
  expect(() =>
    validateRepositoryEventWrite({
      ...writes[0]!,
      payload: { ...writes[0]!.payload, error: 'x'.repeat(1_001) },
    }),
  ).toThrow()
  expect(() =>
    validateRepositoryEventWrite({
      ...writes[2]!,
      payload: {
        ...writes[2]!.payload,
        ranges: Array.from({ length: 1_001 }, () => ({ stream: 'b', after: 0, through: 1 })),
      },
    }),
  ).toThrow()
})

test('kernel Git condition events are bounded and dispatcher-authored', () => {
  const unavailable = {
    actor: DISPATCHER,
    type: 'dispatcher.kernel-git-unavailable' as const,
    payload: { executable: 'git', detail: 'Executable not found in $PATH: "git"' },
  }
  expect(validateRepositoryEventWrite(unavailable)).toEqual(unavailable)
  const recovered = {
    actor: DISPATCHER,
    type: 'dispatcher.kernel-git-recovered' as const,
    payload: { executable: 'git' },
  }
  expect(validateRepositoryEventWrite(recovered)).toEqual(recovered)
  for (const payload of [
    { executable: '', detail: 'x' },
    { executable: 'git', detail: '' },
    { executable: 'git', detail: 'x'.repeat(1_001) },
    { executable: 'git', detail: 'x', extra: true },
  ])
    expect(() => validateRepositoryEventWrite({ ...unavailable, payload })).toThrow()
  expect(() => validateRepositoryEventWrite({ ...unavailable, actor: KERNEL })).toThrow()
  expect(() => validateRepositoryEventWrite({ ...recovered, actor: humanActor('user') })).toThrow()
})

test('harvest provider evidence retains configured indexes after native alternate reordering', () => {
  const failed = {
    index: 2,
    session: 'alt',
    runner: 'scripted',
    error: 'unavailable',
    cause: 'availability' as const,
  }
  const start = {
    run: 'h',
    session: 'primary',
    role: 'harvest' as const,
    runner: 'scripted',
    step: 'synthesize' as const,
    round: 1,
  }
  expect(
    validateRepositoryEventWrite({
      actor: KERNEL,
      type: 'harvest.session.started',
      payload: {
        ...start,
        substitution: { failed, selectedIndex: 0 },
      },
    }).payload,
  ).toMatchObject({ substitution: { failed, selectedIndex: 0 } })
  expect(() =>
    validateRepositoryEventWrite({
      actor: KERNEL,
      type: 'harvest.session.started',
      payload: {
        ...start,
        substitution: { failed, selectedIndex: 2 },
      },
    }),
  ).toThrow('different configured target')
  const failure = {
    run: 'h',
    step: 'synthesize' as const,
    round: 1,
    attempt: 1,
    error: 'unavailable',
    willRetry: true,
  }
  const attempts = [failed, { ...failed, index: 0, session: 'primary' }]
  expect(
    validateRepositoryEventWrite({
      actor: KERNEL,
      type: 'harvest.failed',
      payload: {
        ...failure,
        providerAttempts: attempts,
      },
    }).payload,
  ).toMatchObject({ providerAttempts: attempts })
  expect(() =>
    validateRepositoryEventWrite({
      actor: KERNEL,
      type: 'harvest.failed',
      payload: {
        ...failure,
        providerAttempts: [failed, failed],
      },
    }),
  ).toThrow('distinct configured targets')
})

test('preparation facts require dispatcher authority and bounded diagnostic text', () => {
  const payload = {
    attempt: 'prep',
    ticket: { source: 'fake', id: 'T-1' },
    stage: 'assets',
    claimed: true,
    handback: 'Ready',
    error: 'offline',
  }
  expect(
    validateRepositoryEventWrite({ actor: DISPATCHER, type: 'ticket-preparation.failed', payload })
      .payload,
  ).toEqual(payload)
  expect(() =>
    validateRepositoryEventWrite({
      actor: humanActor('operator'),
      type: 'ticket-preparation.failed',
      payload,
    }),
  ).toThrow('may not emit')
  expect(() =>
    validateRepositoryEventWrite({
      actor: DISPATCHER,
      type: 'ticket-preparation.failed',
      payload: { ...payload, error: 'x'.repeat(4001) },
    }),
  ).toThrow('invalid payload')
})

test('account credential conditions validate only nonsecret diagnostics', () => {
  const event = {
    actor: DISPATCHER,
    type: 'account.credentials-unavailable',
    payload: {
      name: 'billing',
      descriptor: { kind: 'claude-subscription', credentialEnv: 'BILLING_TOKEN' },
      source: 'project-secrets',
      remedy: 'ab secrets set BILLING_TOKEN',
    },
  } as const
  expect(validateRepositoryEventWrite(event).payload).toEqual(event.payload)
  expect(() =>
    validateRepositoryEventWrite({ ...event, payload: { ...event.payload, token: 'forbidden' } }),
  ).toThrow()
  expect(
    validateRepositoryEventWrite({
      actor: DISPATCHER,
      type: 'account.credentials-recovered',
      payload: { name: 'billing' },
    }).type,
  ).toBe('account.credentials-recovered')
})

describe('ticket hand-back events', () => {
  const ticket = { source: 'fake', id: 'T-1' }
  const base = { ticket, cause: 'abort', state: 'Ready', role: 'ready' }
  test.each(['abort', 'spec-bounce', 'preparation-failed', 'pr-closed', 'discard'])(
    'accepts cause %s',
    (cause) => {
      expect(
        validateRepositoryEventWrite({
          actor: DISPATCHER,
          type: 'ticket.handed-back',
          payload: { ...base, cause, build: 'b' },
        }).payload,
      ).toMatchObject({ cause })
    },
  )
  test('requires exactly one identity, a nonempty missing list and a dispatcher actor', () => {
    const write =
      (payload: unknown, actor: unknown = DISPATCHER) =>
      () =>
        validateRepositoryEventWrite({ actor, type: 'ticket.handed-back', payload })
    expect(write({ ...base })).toThrow(EventValidationError)
    expect(write({ ...base, build: 'b', attempt: 'prep' })).toThrow(EventValidationError)
    expect(write({ ...base, build: 'b', missing: [] })).toThrow(EventValidationError)
    expect(write({ ...base, build: 'b', role: 'backlog' })).toThrow(EventValidationError)
    expect(write({ ...base, build: 'b' }, humanActor('alice'))).toThrow(EventValidationError)
    expect(
      write({
        ...base,
        attempt: 'prep',
        requested: 'ready',
        role: 'triage',
        reason: 'waiting on T-2',
        missing: ['a'],
      })(),
    ).toMatchObject({ type: 'ticket.handed-back' })
  })
  test('settlement round-trips and is dispatcher-only', () => {
    expect(
      validateRepositoryEventWrite({
        actor: DISPATCHER,
        type: 'ticket.handback-settled',
        payload: { build: 'b' },
      }).payload,
    ).toEqual({ build: 'b' })
    expect(() =>
      validateRepositoryEventWrite({
        actor: KERNEL,
        type: 'ticket.handback-settled',
        payload: { build: 'b' },
      }),
    ).toThrow(EventValidationError)
  })
})

describe('ticket start request events', () => {
  const ticket = { source: 'fake', id: 'T-1' }
  const write = (type: string, payload: unknown, actor: unknown) => () =>
    validateRepositoryEventWrite({ actor, type, payload } as never)
  test('requests and cancellations are human-only', () => {
    expect(
      write('ticket.start-requested', { ticket, priority: 'manual' }, humanActor('alice'))(),
    ).toMatchObject({ type: 'ticket.start-requested' })
    expect(write('ticket.start-requested', { ticket, priority: 'manual' }, DISPATCHER)).toThrow(
      EventValidationError,
    )
    expect(
      write('ticket.start-cancelled', { request: 3, ticket }, humanActor('alice'))(),
    ).toMatchObject({ type: 'ticket.start-cancelled' })
    expect(write('ticket.start-cancelled', { request: 0, ticket }, humanActor('a'))).toThrow(
      EventValidationError,
    )
  })
  test('requests name one known priority', () => {
    for (const priority of ['manual', 'urgent', 'normal'])
      expect(
        write('ticket.start-requested', { ticket, priority }, humanActor('alice'))(),
      ).toMatchObject({ payload: { priority } })
    expect(write('ticket.start-requested', { ticket }, humanActor('alice'))).toThrow(
      EventValidationError,
    )
    expect(
      write('ticket.start-requested', { ticket, priority: 'high' }, humanActor('alice')),
    ).toThrow(EventValidationError)
    expect(
      write(
        'ticket.start-settled',
        { request: 3, ticket, outcome: 'invalid', detail: 'x' },
        DISPATCHER,
      ),
    ).toThrow(EventValidationError)
  })
  test('settlements are dispatcher-only with a known outcome and nonblank detail', () => {
    const base = { request: 3, ticket, priority: 'manual' }
    expect(
      write('ticket.start-settled', { ...base, outcome: 'started', slug: 'b' }, DISPATCHER)(),
    ).toMatchObject({ type: 'ticket.start-settled' })
    expect(
      write('ticket.start-settled', { ...base, outcome: 'blocked', detail: 'T-2' }, DISPATCHER)(),
    ).toMatchObject({ type: 'ticket.start-settled' })
    expect(
      write('ticket.start-settled', { ...base, outcome: 'blocked' }, humanActor('alice')),
    ).toThrow(EventValidationError)
    expect(
      write('ticket.start-settled', { ...base, outcome: 'blocked', detail: '  ' }, DISPATCHER),
    ).toThrow(EventValidationError)
    expect(write('ticket.start-settled', { ...base, outcome: 'gone' }, DISPATCHER)).toThrow(
      EventValidationError,
    )
    expect(write('ticket.start-settled', { ...base, outcome: 'started' }, DISPATCHER)).toThrow(
      EventValidationError,
    )
    expect(
      write('ticket.start-settled', { ...base, outcome: 'missing', slug: 'b' }, DISPATCHER),
    ).toThrow(EventValidationError)
  })
  test('identity records need a nonempty side and are bounded', () => {
    const entry = { build: 'b', recorded: 'ticket-1', canonical: 'AB-1' }
    expect(write('ticket.identity-recorded', { identities: [entry] }, DISPATCHER)()).toMatchObject({
      type: 'ticket.identity-recorded',
    })
    expect(
      write('ticket.identity-recorded', { identities: [], released: ['b'] }, DISPATCHER)(),
    ).toMatchObject({ type: 'ticket.identity-recorded' })
    expect(write('ticket.identity-recorded', { identities: [] }, DISPATCHER)).toThrow(
      EventValidationError,
    )
    expect(
      write('ticket.identity-recorded', { identities: Array(17).fill(entry) }, DISPATCHER),
    ).toThrow(EventValidationError)
    expect(write('ticket.identity-recorded', { identities: [entry] }, humanActor('alice'))).toThrow(
      EventValidationError,
    )
  })
})
