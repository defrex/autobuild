import { describe, expect, test } from 'bun:test'
import { z } from 'zod'
import { projectPayload } from './compatibility'
import { validateEventWrite, type EventWrite } from './catalog'
import { DISPATCHER, KERNEL, agentActor, humanActor } from './envelope'
import { eventPayloadSchemas, normalizeVerifyCompletion, REOPEN_FEEDBACK_LIMIT } from './payloads'
import { buildEventPolicy } from './policy'

function plan(payload: unknown): EventWrite<'plan.completed'> {
  return validateEventWrite({
    actor: agentActor('plan', 's_plan'),
    type: 'plan.completed',
    payload,
  }) as EventWrite<'plan.completed'>
}

function verify(payload: unknown): EventWrite<'verify.completed'> {
  return validateEventWrite({
    actor: KERNEL,
    type: 'verify.completed',
    payload,
  }) as EventWrite<'verify.completed'>
}

function finalizeStep(payload: unknown): EventWrite<'finalize.step-completed'> {
  return validateEventWrite({
    actor: agentActor('release-notes', 's_finalize'),
    type: 'finalize.step-completed',
    payload,
  }) as EventWrite<'finalize.step-completed'>
}

describe('forge signals', () => {
  const INGESTER = { kind: 'ingester', source: 'github-webhook' } as const
  const signal = (payload: Record<string, unknown>, actor: unknown = INGESTER) =>
    validateEventWrite({
      actor,
      type: 'forge.signaled',
      payload: { forge: 'github', deliveryId: 'd-1', event: 'push', ...payload },
    } as never)

  test('every subject validates from an ingester', () => {
    for (const subject of [
      { kind: 'pull-request', number: 7 },
      { kind: 'commit', sha: 'a'.repeat(40) },
      { kind: 'branch', branch: 'main', sha: 'b'.repeat(64) },
      { kind: 'branch', branch: 'main' },
      { kind: 'merge-group', baseBranch: 'main', headSha: 'c'.repeat(40) },
      { kind: 'ticket', source: 'github', id: '42' },
    ])
      expect(() => signal({ subject, action: 'closed' })).not.toThrow()
  })

  test('unknown keys, a bad SHA and a non-ingester actor reject', () => {
    const subject = { kind: 'commit', sha: 'a'.repeat(40) }
    expect(() => signal({ subject, extra: 1 })).toThrow()
    expect(() => signal({ subject: { ...subject, sha: 'xyz' } })).toThrow()
    expect(() => signal({ subject }, DISPATCHER)).toThrow()
  })
})

describe('dispatch recovery event protocol', () => {
  test('dispatch failures are strict, positive-attempt dispatcher facts', () => {
    expect(
      validateEventWrite({
        actor: DISPATCHER,
        type: 'dispatch.failed',
        payload: { stage: 'workspace', attempt: 2, error: 'forge unavailable' },
      }),
    ).toMatchObject({ type: 'dispatch.failed' })
    expect(() =>
      validateEventWrite({
        actor: humanActor('operator'),
        type: 'dispatch.failed',
        payload: { stage: 'workspace', attempt: 1, error: 'nope' },
      }),
    ).toThrow(/may not emit/)
    expect(() =>
      validateEventWrite({
        actor: DISPATCHER,
        type: 'dispatch.failed',
        payload: { stage: 'unknown', attempt: 0, error: '', extra: true },
      }),
    ).toThrow(/invalid payload/)
  })

  test('comment completion is a strict dispatcher boundary fact', () => {
    expect(
      validateEventWrite({ actor: DISPATCHER, type: 'dispatch.comment-posted', payload: {} }),
    ).toMatchObject({ type: 'dispatch.comment-posted' })
    expect(() =>
      validateEventWrite({
        actor: humanActor('operator'),
        type: 'dispatch.comment-posted',
        payload: {},
      }),
    ).toThrow(/may not emit/)
    expect(() =>
      validateEventWrite({
        actor: DISPATCHER,
        type: 'dispatch.comment-posted',
        payload: { extra: true },
      }),
    ).toThrow(/invalid payload/)
  })

  test('build creation can retain claim-time auto-merge attribution', () => {
    const base = {
      ticket: { source: 'linear', id: 'AUT-1' },
      repo: 'acme/app',
      baseBranch: 'main',
    }
    expect(
      validateEventWrite({
        actor: DISPATCHER,
        type: 'build.created',
        payload: { ...base, autoMergeRequestedBy: 'dispatch-op' },
      }).payload,
    ).toEqual({ ...base, autoMergeRequestedBy: 'dispatch-op' })
    expect(() =>
      validateEventWrite({
        actor: DISPATCHER,
        type: 'build.created',
        payload: { ...base, autoMergeRequestedBy: '' },
      }),
    ).toThrow(/invalid payload/)
  })

  test('build creation retains the claim-time default provenance', () => {
    const base = {
      ticket: { source: 'linear', id: 'AUT-1' },
      repo: 'acme/app',
      baseBranch: 'main',
    }
    expect(
      validateEventWrite({
        actor: DISPATCHER,
        type: 'build.created',
        payload: { ...base, autoMergeDefaultSeq: 4 },
      }).payload,
    ).toEqual({ ...base, autoMergeDefaultSeq: 4 })
    expect(() =>
      validateEventWrite({
        actor: DISPATCHER,
        type: 'build.created',
        payload: { ...base, autoMergeDefaultSeq: 0 },
      }),
    ).toThrow(/invalid payload/)
  })

  test('auto-merge commands accept bare and provenance-bearing payloads, strictly', () => {
    const command = (payload: unknown): EventWrite<'build.auto-merge-requested'> =>
      validateEventWrite({
        actor: humanActor('operator'),
        type: 'build.auto-merge-requested',
        payload,
      }) as EventWrite<'build.auto-merge-requested'>
    expect(command({}).payload).toEqual({})
    expect(command({ defaultSeq: 12 }).payload).toEqual({ defaultSeq: 12 })
    expect(() => command({ defaultSeq: 0 })).toThrow(/invalid payload/)
    expect(() => command({ defaultSeq: -3 })).toThrow(/invalid payload/)
    expect(() => command({ defaultSeq: 1.5 })).toThrow(/invalid payload/)
    expect(() => command({ enabled: true })).toThrow(/invalid payload/)
    expect(() =>
      validateEventWrite({
        actor: humanActor('operator'),
        type: 'build.auto-merge-cancelled',
        payload: { defaultSeq: 3 },
      }),
    ).not.toThrow()
  })

  test('the default-observed cursor is a strict dispatcher fact', () => {
    expect(
      validateEventWrite({
        actor: DISPATCHER,
        type: 'build.auto-merge-default-observed',
        payload: { defaultSeq: 4 },
      }).payload,
    ).toEqual({ defaultSeq: 4 })
    expect(() =>
      validateEventWrite({
        actor: DISPATCHER,
        type: 'build.auto-merge-default-observed',
        payload: { defaultSeq: 0 },
      }),
    ).toThrow(/invalid payload/)
    expect(() =>
      validateEventWrite({
        actor: humanActor('operator'),
        type: 'build.auto-merge-default-observed',
        payload: { defaultSeq: 4 },
      }),
    ).toThrow(/may not emit/)
  })

  test('discard requests are strict human facts', () => {
    expect(
      validateEventWrite({
        actor: humanActor('operator'),
        type: 'build.discard-requested',
        payload: {},
      }),
    ).toMatchObject({ type: 'build.discard-requested' })
    expect(() =>
      validateEventWrite({ actor: DISPATCHER, type: 'build.discard-requested', payload: {} }),
    ).toThrow(/may not emit/)
  })
})

describe('remote infrastructure lifecycle protocol', () => {
  test('records strict execution identities, retry diagnostics, and historical release payloads', () => {
    expect(
      validateEventWrite({
        actor: DISPATCHER,
        type: 'execution.started',
        payload: {
          provider: 'vercel-sandbox',
          workspaceRef: 'sandbox-g1',
          instance: 'instance-1',
          environmentId: 'sandbox-g1',
          sessionId: 'session-1',
        },
      }),
    ).toMatchObject({ type: 'execution.started' })
    expect(
      validateEventWrite({
        actor: DISPATCHER,
        type: 'execution.ended',
        payload: {
          instance: 'instance-1',
          workspaceRef: 'sandbox-g1',
          outcome: 'completed',
          exitCode: 0,
        },
      }),
    ).toMatchObject({ type: 'execution.ended' })
    expect(
      validateEventWrite({
        actor: DISPATCHER,
        type: 'infrastructure.failed',
        payload: {
          provider: 'vercel-sandbox',
          workspaceRef: 'sandbox-g1',
          instance: 'instance-1',
          operation: 'wait',
          cause: 'session-expired',
          attempt: 1,
          retryable: true,
          cleanupPending: true,
          error: 'session expired',
        },
      }),
    ).toMatchObject({ type: 'infrastructure.failed' })
    expect(eventPayloadSchemas['workspace.released'].safeParse({}).success).toBe(true)
    expect(
      eventPayloadSchemas['workspace.released'].safeParse({
        ref: 'sandbox-g1',
        reason: 'replacement',
      }).success,
    ).toBe(true)
    expect(
      eventPayloadSchemas['infrastructure.failed'].safeParse({
        provider: 'vercel-sandbox',
        workspaceRef: 'x',
        instance: 'i',
        operation: 'wait',
        cause: 'unknown',
        attempt: 1,
        retryable: true,
        cleanupPending: true,
        error: 'x',
      }).success,
    ).toBe(false)
  })

  test('cleanup facts may carry snapshot purge evidence and stay parseable without it', () => {
    const base = {
      provider: 'vercel-sandbox',
      workspaceRef: 'sandbox-g1',
      operation: 'delete',
      attempt: 1,
      outcome: 'confirmed',
    }
    expect(eventPayloadSchemas['infrastructure.cleanup-attempted'].safeParse(base).success).toBe(
      true,
    )
    expect(
      eventPayloadSchemas['infrastructure.cleanup-attempted'].safeParse({
        ...base,
        snapshots: { outcome: 'confirmed', deleted: 3 },
      }).success,
    ).toBe(true)
    expect(
      eventPayloadSchemas['infrastructure.cleanup-attempted'].safeParse({
        ...base,
        snapshots: { outcome: 'unknown', error: 'snapshot delete denied' },
      }).success,
    ).toBe(true)
    expect(
      eventPayloadSchemas['infrastructure.cleanup-attempted'].safeParse({
        ...base,
        snapshots: { outcome: 'confirmed', deleted: -1 },
      }).success,
    ).toBe(false)
    // Snapshot evidence is strict, so historical and non-Vercel emitters
    // without the field keep parsing unchanged.
    expect(
      eventPayloadSchemas['infrastructure.cleanup-attempted'].safeParse({
        ...base,
        snapshots: { outcome: 'confirmed', deleted: 1, extra: true },
      }).success,
    ).toBe(false)
    expect(
      validateEventWrite({
        actor: DISPATCHER,
        type: 'infrastructure.cleanup-attempted',
        payload: {
          ...base,
          snapshots: { outcome: 'confirmed', deleted: 3 },
        },
      }).type,
    ).toBe('infrastructure.cleanup-attempted')
  })

  test('permits only supervised infrastructure, dispatch and no-progress causes from a dispatcher', () => {
    expect(
      validateEventWrite({
        actor: DISPATCHER,
        type: 'escalation.raised',
        payload: {
          id: 'esc-dispatch',
          phase: 'setup',
          source: 'policy',
          policyCause: 'dispatch-failure-limit',
          question: 'retry dispatch?',
        },
      }),
    ).toMatchObject({ type: 'escalation.raised' })
    expect(
      validateEventWrite({
        actor: DISPATCHER,
        type: 'escalation.raised',
        payload: {
          id: 'esc-infra',
          phase: 'setup',
          source: 'policy',
          policyCause: 'infrastructure-failure-limit',
          question: 'retry cleanup?',
        },
      }),
    ).toMatchObject({ type: 'escalation.raised' })
    expect(
      validateEventWrite({
        actor: DISPATCHER,
        type: 'escalation.raised',
        payload: {
          id: 'esc-empty',
          phase: 'setup',
          source: 'policy',
          policyCause: 'execution-no-progress',
          question: '3 empty executions; expected verify:unit',
        },
      }),
    ).toMatchObject({ type: 'escalation.raised' })
    expect(() =>
      validateEventWrite({
        actor: DISPATCHER,
        type: 'escalation.raised',
        payload: {
          id: 'esc-empty',
          phase: 'setup',
          source: 'agent',
          policyCause: 'execution-no-progress',
          question: 'invalid source',
        },
      }),
    ).toThrow()
    expect(() =>
      validateEventWrite({
        actor: DISPATCHER,
        type: 'escalation.raised',
        payload: {
          id: 'esc-other',
          phase: 'setup',
          source: 'policy',
          policyCause: 'setup-failure-limit',
          question: 'not dispatcher-owned',
        },
      }),
    ).toThrow(/only policy\/infrastructure-failure-limit/)
  })
})

describe('reconcile progress event protocol', () => {
  test('progress checks are strict kernel facts tied to one conflict and completed attempt', () => {
    expect(
      validateEventWrite({
        actor: KERNEL,
        type: 'reconcile.progress-checked',
        payload: { conflictSeq: 42, attempt: 3, baseSha: 'abc123' },
      }),
    ).toMatchObject({ type: 'reconcile.progress-checked' })
    expect(() =>
      validateEventWrite({
        actor: DISPATCHER,
        type: 'reconcile.progress-checked',
        payload: { conflictSeq: 42, attempt: 3, baseSha: 'abc123' },
      }),
    ).toThrow(/may not emit/)
    expect(() =>
      validateEventWrite({
        actor: KERNEL,
        type: 'reconcile.progress-checked',
        payload: { conflictSeq: 0, attempt: 0, baseSha: '', extra: true },
      }),
    ).toThrow(/invalid payload/)
  })
})

describe('escalation policy-cause protocol', () => {
  const base = {
    id: 'esc_policy',
    phase: 'reconcile',
    source: 'policy',
    question: 'policy exhausted',
  } as const

  test('current policy writes require a recognized cause', () => {
    expect(
      validateEventWrite({
        actor: KERNEL,
        type: 'escalation.raised',
        payload: { ...base, policyCause: 'reconcile-no-progress' },
      }).payload,
    ).toMatchObject({ policyCause: 'reconcile-no-progress' })
    expect(() =>
      validateEventWrite({ actor: KERNEL, type: 'escalation.raised', payload: base }),
    ).toThrow(/policyCause/)
    expect(() =>
      validateEventWrite({
        actor: KERNEL,
        type: 'escalation.raised',
        payload: { ...base, policyCause: 'future-unclassified-condition' },
      }),
    ).toThrow(/invalid payload/)
  })

  test('non-policy raises forbid policyCause', () => {
    expect(() =>
      validateEventWrite({
        actor: KERNEL,
        type: 'escalation.raised',
        payload: {
          ...base,
          source: 'stall',
          policyCause: 'reconcile-no-progress',
        },
      }),
    ).toThrow(/only allowed when source is "policy"/)
  })

  test('persisted payload decoding still accepts a cause-less historical policy raise', () => {
    expect(eventPayloadSchemas['escalation.raised'].parse(base)).toEqual(base)
  })
})

describe('escalation answer protocol', () => {
  test('dispatcher-authored guidance and retry answers are rejected', () => {
    for (const resolution of ['guidance', 'retry'] as const) {
      expect(() =>
        validateEventWrite({
          actor: DISPATCHER,
          type: 'escalation.answered',
          payload: { id: 'esc-policy', answer: resolution, resolution },
        }),
      ).toThrow(/actor kind "dispatcher" may not emit "escalation.answered"/)
    }
  })

  test('review round ceilings are optional positive integers on human answers', () => {
    expect(
      validateEventWrite({
        actor: humanActor('operator'),
        type: 'escalation.answered',
        payload: {
          id: 'esc-rounds',
          answer: 'continue',
          resolution: 'retry',
          reviewRoundCeiling: 12,
        },
      }).payload,
    ).toMatchObject({ reviewRoundCeiling: 12 })
    for (const reviewRoundCeiling of [0, -1, 1.5]) {
      expect(() =>
        validateEventWrite({
          actor: humanActor('operator'),
          type: 'escalation.answered',
          payload: {
            id: 'esc-rounds',
            answer: 'continue',
            resolution: 'retry',
            reviewRoundCeiling,
          },
        }),
      ).toThrow(/invalid payload/)
    }
  })

  test('a human revise-spec answer may authorize an exact artifact revision', () => {
    expect(
      validateEventWrite({
        actor: humanActor('operator'),
        type: 'escalation.answered',
        payload: {
          id: 'esc-spec',
          answer: 'replace the contract',
          resolution: 'revise-spec',
          artifact: { kind: 'spec', rev: 2 },
        },
      }).payload,
    ).toEqual({
      id: 'esc-spec',
      answer: 'replace the contract',
      resolution: 'revise-spec',
      artifact: { kind: 'spec', rev: 2 },
    })
    expect(
      validateEventWrite({
        actor: humanActor('operator'),
        type: 'escalation.answered',
        payload: { id: 'esc-retry', answer: 'retry', resolution: 'retry' },
      }).payload,
    ).not.toHaveProperty('artifact')
  })
})

describe('session ending protocol', () => {
  test('keeps historical transcript endings and accepts strict transcriptless reclamation', () => {
    const completed = {
      session: 's_done',
      transcript: { kind: 'transcript', rev: 2 },
      usage: { inputTokens: 10, outputTokens: 4, turns: 1 },
    }
    expect(
      validateEventWrite({ actor: KERNEL, type: 'session.ended', payload: completed }).payload,
    ).toEqual(completed)

    const reclaimed = {
      session: 's_orphan',
      outcome: 'reclaimed' as const,
      reclaimedBy: { instance: 'runner-2', resumedFromSeq: 41 },
    }
    expect(
      validateEventWrite({ actor: KERNEL, type: 'session.ended', payload: reclaimed }).payload,
    ).toEqual(reclaimed)
  })

  test('reclamation requires takeover evidence and cannot fabricate transcript or usage', () => {
    for (const payload of [
      { session: 's', outcome: 'reclaimed', reclaimedBy: { instance: '', resumedFromSeq: 1 } },
      {
        session: 's',
        outcome: 'reclaimed',
        reclaimedBy: { instance: 'runner-2', resumedFromSeq: -1 },
      },
      {
        session: 's',
        outcome: 'reclaimed',
        reclaimedBy: { instance: 'runner-2', resumedFromSeq: 1 },
        transcript: { kind: 'transcript', rev: 0 },
      },
      {
        session: 's',
        outcome: 'reclaimed',
        reclaimedBy: { instance: 'runner-2', resumedFromSeq: 1 },
        usage: { inputTokens: 0, outputTokens: 0, turns: 0 },
      },
    ]) {
      expect(() => validateEventWrite({ actor: KERNEL, type: 'session.ended', payload })).toThrow(
        /invalid payload/,
      )
    }
  })
})

describe('runner setup failure protocol', () => {
  test('setup failures are strict kernel facts with an explicit unavailable status', () => {
    expect(
      validateEventWrite({
        actor: KERNEL,
        type: 'runner.setup-failed',
        payload: { command: 'bun install', attempt: 2, exitStatus: 1, output: 'missing package' },
      }).payload,
    ).toEqual({ command: 'bun install', attempt: 2, exitStatus: 1, output: 'missing package' })
    expect(
      validateEventWrite({
        actor: KERNEL,
        type: 'runner.setup-failed',
        payload: { command: 'bun install', attempt: 1, exitStatus: null, output: 'spawn failed' },
      }).payload,
    ).toMatchObject({ exitStatus: null })
    expect(() =>
      validateEventWrite({
        actor: DISPATCHER,
        type: 'runner.setup-failed',
        payload: { command: 'bun install', attempt: 1, exitStatus: 1, output: '' },
      }),
    ).toThrow(/may not emit/)
    expect(() =>
      validateEventWrite({
        actor: KERNEL,
        type: 'runner.setup-failed',
        payload: { command: '', attempt: 0, exitStatus: 'unknown', output: '', extra: true },
      }),
    ).toThrow(/invalid payload/)
  })

  test('setup is accepted only as escalation metadata, not as a phase', () => {
    expect(
      validateEventWrite({
        actor: KERNEL,
        type: 'escalation.raised',
        payload: {
          id: 'esc_setup',
          phase: 'setup',
          source: 'policy',
          policyCause: 'setup-failure-limit',
          question: 'setup is still failing',
        },
      }).payload,
    ).toMatchObject({ phase: 'setup' })
    expect(() =>
      validateEventWrite({
        actor: KERNEL,
        type: 'phase.failed',
        payload: { phase: 'setup', attempt: 1, error: 'nope', willRetry: false },
      }),
    ).toThrow(/invalid payload/)
  })
})

describe('PR attachment event protocol', () => {
  const target = {
    provider: 'github-release' as const,
    repository: 'acme/review-assets',
    releaseId: 42,
  }
  const asset = {
    ...target,
    assetId: 7,
    url: 'https://github.com/acme/review-assets/releases/download/review/screenshot.png',
  }

  test('build.created remains backwards-readable and may freeze a strict target', () => {
    const base = {
      ticket: { source: 'linear', id: 'AUT-1' },
      repo: 'acme/app',
      baseBranch: 'main',
    }
    expect(
      validateEventWrite({ actor: DISPATCHER, type: 'build.created', payload: base }).payload,
    ).toEqual(base)
    expect(
      validateEventWrite({
        actor: DISPATCHER,
        type: 'build.created',
        payload: { ...base, pr: { imageHost: target } },
      }).payload,
    ).toEqual({ ...base, pr: { imageHost: target } })
    expect(() =>
      validateEventWrite({
        actor: DISPATCHER,
        type: 'build.created',
        payload: { ...base, pr: { imageHost: { ...target, releaseId: 0 } } },
      }),
    ).toThrow(/invalid payload for "build\.created"/)
    expect(() =>
      validateEventWrite({
        actor: DISPATCHER,
        type: 'build.created',
        payload: { ...base, dashboardFrames: target },
      }),
    ).toThrow(/invalid payload for "build\.created"/)
  })

  test('designation, upload, and cleanup facts are strict and actor-owned', () => {
    const designated = validateEventWrite({
      actor: agentActor('verify:visual', 's_visual'),
      type: 'pr-attachment.designated',
      payload: {
        artifact: { kind: 'visual:screenshot', rev: 2 },
        filename: 'screenshot.png',
        mediaType: 'image/png',
      },
    })
    expect(() =>
      validateEventWrite({
        actor: KERNEL,
        type: 'pr-attachment.designated',
        payload: designated.payload,
      }),
    ).toThrow(/may not emit "pr-attachment\.designated"/)

    const hosted = validateEventWrite({
      actor: KERNEL,
      type: 'pr-attachment.hosted',
      payload: { designationSeq: 8, asset },
    })
    expect(hosted.payload).toEqual({ designationSeq: 8, asset })
    expect(() =>
      validateEventWrite({
        actor: agentActor('finalize', 's_bad'),
        type: 'pr-attachment.hosted',
        payload: hosted.payload,
      }),
    ).toThrow(/may not emit "pr-attachment\.hosted"/)

    expect(
      validateEventWrite({
        actor: DISPATCHER,
        type: 'pr-attachment.reclaimed',
        payload: { hostedSeq: 9 },
      }).payload,
    ).toEqual({ hostedSeq: 9 })
    expect(
      validateEventWrite({
        actor: DISPATCHER,
        type: 'pr-attachment.reclaim-failed',
        payload: { hostedSeq: 9, attempt: 2, error: 'timeout' },
      }).payload,
    ).toEqual({ hostedSeq: 9, attempt: 2, error: 'timeout' })
    expect(() =>
      validateEventWrite({
        actor: DISPATCHER,
        type: 'pr-attachment.reclaimed',
        payload: { hostedSeq: 9, extra: true },
      }),
    ).toThrow(/invalid payload for "pr-attachment\.reclaimed"/)
  })
})

describe('finalize outcome attribution', () => {
  test('deterministic checks and agent steps may emit the existing completion and observation facts', () => {
    for (const actor of [KERNEL, agentActor('release-notes', 's_notes')]) {
      expect(
        validateEventWrite({
          actor,
          type: 'finalize.step-completed',
          payload: { step: 'publish', ok: false, note: 'exited 1' },
        }).actor,
      ).toEqual(actor)
      expect(
        validateEventWrite({
          actor,
          type: 'observation.recorded',
          payload: { id: 'o_1', kind: 'followup', summary: 'publish failed' },
        }).actor,
      ).toEqual(actor)
    }

    for (const type of ['finalize.step-completed', 'observation.recorded'] as const) {
      expect(() =>
        validateEventWrite({
          actor: DISPATCHER,
          type,
          payload:
            type === 'finalize.step-completed'
              ? { step: 'publish', ok: true }
              : { id: 'o_1', kind: 'followup', summary: 'publish failed' },
        }),
      ).toThrow(new RegExp(`may not emit "${type.replace('.', '\\.')}`))
    }
  })
})

describe('plan.completed verify selection compatibility', () => {
  const base = { round: 1, artifact: { kind: 'plan', rev: 0 } }

  test('historical payloads without verifySteps remain valid', () => {
    expect(plan(base).payload).toEqual(base)
  })

  test('accepts a canonical list, including an explicit empty selection', () => {
    expect(plan({ ...base, verifySteps: ['types', 'unit'] }).payload).toEqual({
      ...base,
      verifySteps: ['types', 'unit'],
    })
    expect(plan({ ...base, verifySteps: [] }).payload).toEqual({
      ...base,
      verifySteps: [],
    })
  })

  test('rejects malformed and duplicate lists', () => {
    for (const verifySteps of ['types', [1], [''], ['   '], ['types', 'types']]) {
      expect(() => plan({ ...base, verifySteps })).toThrow(/invalid payload for "plan\.completed"/)
    }
  })
})

describe('finalize.step-completed publication checkpoint', () => {
  test('keeps historical/no-op and failed payloads valid', () => {
    expect(finalizeStep({ step: 'release-notes', ok: true }).payload).toEqual({
      step: 'release-notes',
      ok: true,
    })
    expect(finalizeStep({ step: 'release-notes', ok: false, note: 'push failed' }).payload).toEqual(
      { step: 'release-notes', ok: false, note: 'push failed' },
    )
  })

  test('accepts a non-blank pushed head only on success', () => {
    expect(
      finalizeStep({ step: 'release-notes', ok: true, headSha: '  abc123  ' }).payload,
    ).toEqual({ step: 'release-notes', ok: true, headSha: 'abc123' })

    for (const payload of [
      { step: 'release-notes', ok: true, headSha: '' },
      { step: 'release-notes', ok: true, headSha: '   ' },
      { step: 'release-notes', ok: false, headSha: 'abc123' },
    ]) {
      expect(() => finalizeStep(payload)).toThrow(/invalid payload for "finalize\.step-completed"/)
    }
  })
})

describe('provider alternate evidence', () => {
  const failed = {
    index: 0,
    session: 's_primary',
    runner: 'pi',
    model: 'provider/primary',
    error: 'quota reached',
    cause: 'exhaustion' as const,
  }

  test('accepts substitution starts and exhausted ordered attempts while old payloads stay valid', () => {
    expect(
      validateEventWrite({
        actor: KERNEL,
        type: 'session.started',
        payload: {
          session: 's_alt',
          role: 'implement',
          runner: 'claude',
          model: 'claude-opus',
          args: ['--effort', 'high'],
          phase: 'implement',
          round: 1,
          substitution: { failed, selectedIndex: 1 },
        },
      }).payload,
    ).toMatchObject({ args: ['--effort', 'high'], substitution: { failed, selectedIndex: 1 } })
    expect(
      validateEventWrite({
        actor: KERNEL,
        type: 'phase.failed',
        payload: {
          phase: 'implement',
          round: 1,
          attempt: 1,
          error: 'also unavailable',
          willRetry: true,
          providerAttempts: [
            failed,
            {
              index: 1,
              session: 's_alt',
              runner: 'claude',
              error: 'also unavailable',
              cause: 'availability',
            },
          ],
        },
      }).payload,
    ).toMatchObject({ providerAttempts: [failed, { index: 1 }] })
    expect(() =>
      validateEventWrite({
        actor: KERNEL,
        type: 'phase.failed',
        payload: {
          phase: 'implement',
          round: 1,
          attempt: 1,
          error: 'bad evidence',
          willRetry: true,
          providerAttempts: [{ ...failed, index: 1 }],
        },
      }),
    ).toThrow(/provider attempt index/)
    expect(() =>
      validateEventWrite({
        actor: KERNEL,
        type: 'session.started',
        payload: {
          session: 's_alt',
          role: 'implement',
          runner: 'claude',
          phase: 'implement',
          round: 1,
          substitution: { failed, selectedIndex: 2 },
        },
      }),
    ).toThrow(/selectedIndex/)
  })
})

describe('verify.completed payload compatibility', () => {
  test('accepts canonical pass and fail outcomes', () => {
    expect(verify({ step: 'types', attempt: 1, outcome: 'pass' }).payload).toEqual({
      step: 'types',
      attempt: 1,
      outcome: 'pass',
    })
    expect(
      verify({
        step: 'unit',
        attempt: 2,
        outcome: 'fail',
        report: { kind: 'verify-report:unit', rev: 0 },
      }).payload,
    ).toEqual({
      step: 'unit',
      attempt: 2,
      outcome: 'fail',
      report: { kind: 'verify-report:unit', rev: 0 },
    })
  })

  test('accepts skipped only with a trimmed, non-blank reason', () => {
    expect(
      verify({ step: 'e2e', attempt: 1, outcome: 'skipped', reason: '  no UI changes  ' }).payload,
    ).toEqual({
      step: 'e2e',
      attempt: 1,
      outcome: 'skipped',
      reason: 'no UI changes',
    })

    for (const reason of [undefined, '', '   ']) {
      expect(() => verify({ step: 'e2e', attempt: 1, outcome: 'skipped', reason })).toThrow(
        /invalid payload for "verify\.completed"/,
      )
    }
  })

  test('strict branches reject mixed or contradictory outcome shapes', () => {
    for (const payload of [
      { step: 'e2e', attempt: 1, outcome: 'skipped', reason: 'not applicable', pass: true },
      { step: 'e2e', attempt: 1, outcome: 'pass', pass: true },
      { step: 'e2e', attempt: 1, outcome: 'fail', reason: 'not applicable' },
      {
        step: 'e2e',
        attempt: 1,
        outcome: 'skipped',
        reason: 'not applicable',
        report: { kind: 'verify-report:e2e', rev: 0 },
      },
    ]) {
      expect(() => verify(payload)).toThrow(/invalid payload for "verify\.completed"/)
    }
  })

  test('historical booleans remain valid and normalize without reinterpretation', () => {
    const pass = verify({ step: 'types', attempt: 1, pass: true }).payload
    const fail = verify({
      step: 'unit',
      attempt: 2,
      pass: false,
      report: { kind: 'verify-report:unit', rev: 3 },
    }).payload

    expect(normalizeVerifyCompletion(pass)).toEqual({
      step: 'types',
      attempt: 1,
      outcome: 'pass',
    })
    expect(normalizeVerifyCompletion(fail)).toEqual({
      step: 'unit',
      attempt: 2,
      outcome: 'fail',
      report: { kind: 'verify-report:unit', rev: 3 },
    })
  })
})

describe('publication.lost loss-record protocol', () => {
  const base = {
    request: 12,
    operation: 'implement' as const,
    branch: 'ab/rate-limit',
    sha: 'a'.repeat(40),
    reason: 'replacement',
  }

  test('accepts a valid dispatcher loss record naming the lost request', () => {
    expect(
      validateEventWrite({ actor: DISPATCHER, type: 'publication.lost', payload: base }),
    ).toMatchObject({ type: 'publication.lost', payload: base })
  })

  test('only the dispatcher may record a loss', () => {
    for (const actor of [KERNEL, agentActor('implement', 's_1'), humanActor('aron')]) {
      expect(() => validateEventWrite({ actor, type: 'publication.lost', payload: base })).toThrow(
        /may not emit/,
      )
    }
  })

  test('rejects blank reasons, unknown operations, and non-positive request seqs', () => {
    for (const payload of [
      { ...base, reason: '' },
      { ...base, reason: '   ' },
      { ...base, operation: 'plan' },
      { ...base, request: 0 },
      { ...base, request: -1 },
      { ...base, sha: 'a'.repeat(39) },
      { ...base, extra: true },
    ]) {
      expect(() =>
        validateEventWrite({ actor: DISPATCHER, type: 'publication.lost', payload }),
      ).toThrow(/invalid payload for "publication\.lost"/)
    }
  })
})

describe('role profile fields', () => {
  const created = { ticket: { source: 'file', id: 'T-1' }, repo: 'o/r', baseBranch: 'main' }
  const started = { session: 's_profiled', role: 'plan', runner: 'claude', phase: 'plan', round: 1 }

  test('build.created accepts an optional nonblank profile name', () => {
    expect(
      validateEventWrite({
        actor: DISPATCHER,
        type: 'build.created',
        payload: { ...created, profile: 'deep' },
      }).payload,
    ).toMatchObject({ profile: 'deep' })
    expect(
      validateEventWrite({ actor: DISPATCHER, type: 'build.created', payload: created }).payload,
    ).not.toHaveProperty('profile')
    expect(() =>
      validateEventWrite({
        actor: DISPATCHER,
        type: 'build.created',
        payload: { ...created, profile: '' },
      }),
    ).toThrow(/profile/)
  })

  test('session.started accepts an optional strict profile observation', () => {
    expect(
      validateEventWrite({
        actor: KERNEL,
        type: 'session.started',
        payload: { ...started, profile: { name: 'deep', configured: false } },
      }).payload,
    ).toMatchObject({ profile: { name: 'deep', configured: false } })
    expect(
      validateEventWrite({ actor: KERNEL, type: 'session.started', payload: started }).payload,
    ).not.toHaveProperty('profile')
    expect(() =>
      validateEventWrite({
        actor: KERNEL,
        type: 'session.started',
        payload: { ...started, profile: { name: 'deep' } },
      }),
    ).toThrow(/profile/)
  })
})

describe('session.started prompt field', () => {
  const base = { session: 's_prompted', role: 'plan', runner: 'claude', phase: 'plan', round: 1 }

  test('accepts an optional non-empty prompt and replays payloads without one', () => {
    expect(
      validateEventWrite({
        actor: KERNEL,
        type: 'session.started',
        payload: { ...base, prompt: '/ab-plan Run this skill' },
      }).payload,
    ).toMatchObject({ prompt: '/ab-plan Run this skill' })
    expect(
      validateEventWrite({ actor: KERNEL, type: 'session.started', payload: base }).payload,
    ).not.toHaveProperty('prompt')
    expect(() =>
      validateEventWrite({
        actor: KERNEL,
        type: 'session.started',
        payload: { ...base, prompt: '' },
      }),
    ).toThrow(/prompt/)
  })
})

describe('session.started stream field (SPEC §9)', () => {
  const base = {
    session: 's_streamed',
    role: 'plan',
    runner: 'claude',
    phase: 'plan',
    round: 1,
  }

  test('accepts an optional stream id', () => {
    expect(
      validateEventWrite({
        actor: KERNEL,
        type: 'session.started',
        payload: { ...base, stream: 'st_123' },
      }).payload,
    ).toMatchObject({ stream: 'st_123' })
  })

  test('historical payloads without a stream replay unchanged, and unknown keys stay rejected', () => {
    expect(
      validateEventWrite({ actor: KERNEL, type: 'session.started', payload: base }).payload,
    ).not.toHaveProperty('stream')
    expect(() =>
      validateEventWrite({
        actor: KERNEL,
        type: 'session.started',
        payload: { ...base, stream: 42 },
      }),
    ).toThrow(/stream/)
    expect(() =>
      validateEventWrite({
        actor: KERNEL,
        type: 'session.started',
        payload: { ...base, extra: true },
      }),
    ).toThrow()
  })
})

describe('workspace.provisioned remote marker', () => {
  const provisioned = {
    provider: 'vercel-sandbox',
    ref: 'ws_1',
    path: '/workspace',
    branch: 'ab/slug',
    base: { source: 'existing', sha: 'b'.repeat(40) },
  }

  function provisionedWrite(payload: unknown): EventWrite<'workspace.provisioned'> {
    return validateEventWrite({
      actor: DISPATCHER,
      type: 'workspace.provisioned',
      payload,
    }) as EventWrite<'workspace.provisioned'>
  }

  test('accepts the remote marker true and false', () => {
    expect(provisionedWrite({ ...provisioned, remote: true }).payload).toMatchObject({
      remote: true,
    })
    expect(provisionedWrite({ ...provisioned, remote: false }).payload).toMatchObject({
      remote: false,
    })
  })

  test('historical payloads without the marker stay valid', () => {
    expect(provisionedWrite(provisioned).payload).not.toHaveProperty('remote')
  })

  test('rejects a non-boolean marker', () => {
    expect(() => provisionedWrite({ ...provisioned, remote: 'yes' })).toThrow(/remote/)
  })
})

describe('pinned ticket assets (SPEC §6.3)', () => {
  const pin = {
    kind: 'mock',
    name: 'home.png',
    revision: 2,
    layout: 'file',
    size: 10,
    fileCount: 1,
    dirCount: 0,
  }
  const created = { ticket: { source: 'linear', id: 'T-1' }, repo: 'r', baseBranch: 'main' }

  test('build.created, spec.revised, and escalation.answered accept an optional assets list', () => {
    expect(eventPayloadSchemas['build.created'].safeParse(created).success).toBe(true)
    expect(
      eventPayloadSchemas['build.created'].safeParse({ ...created, assets: [pin] }).success,
    ).toBe(true)
    expect(
      eventPayloadSchemas['spec.revised'].safeParse({
        artifact: { kind: 'spec', rev: 1 },
        escalation: 3,
        assets: [],
      }).success,
    ).toBe(true)
    expect(
      eventPayloadSchemas['escalation.answered'].safeParse({
        id: 'e_1',
        answer: 'a',
        resolution: 'revise-spec',
        assets: [pin],
      }).success,
    ).toBe(true)
  })

  test('a pinned asset is strict and its revision is a nonnegative integer', () => {
    const parse = (assets: unknown) =>
      eventPayloadSchemas['build.created'].safeParse({ ...created, assets }).success
    expect(parse([{ ...pin, extra: 1 }])).toBe(false)
    expect(parse([{ ...pin, revision: -1 }])).toBe(false)
    expect(parse([{ ...pin, layout: 'zip' }])).toBe(false)
    expect(parse([{ ...pin, name: '' }])).toBe(false)
  })
})

describe('post-reconcile policy facts', () => {
  test('validates setting sources, unique steps, booleans and boundary', () => {
    const schema = eventPayloadSchemas['verify.reconcile-policy-captured']
    const step = { step: 'types', enabled: false, source: 'verify.types.afterReconcile' }
    expect(schema.safeParse({ reconcileSeq: 42, steps: [step] }).success).toBe(true)
    for (const payload of [
      { reconcileSeq: 0, steps: [] },
      { reconcileSeq: 42, steps: [step, step] },
      { reconcileSeq: 42, steps: [{ ...step, enabled: 'false' }] },
      { reconcileSeq: 42, steps: [{ ...step, source: 'verify.unit.afterReconcile' }] },
      { reconcileSeq: 42, steps: [{ ...step, step: '' }] },
    ])
      expect(schema.safeParse(payload).success).toBe(false)
  })
  test('classification survives normalization and cannot be attached to a pass', () => {
    const payload = {
      step: 'types',
      attempt: 2,
      outcome: 'skipped',
      reason: 'skipped by post-reconcile policy: verify.afterReconcile = false',
      skipCause: 'post-reconcile-policy',
    } as const
    expect(normalizeVerifyCompletion(verify(payload).payload)).toEqual(payload)
    expect(() => verify({ ...payload, outcome: 'pass' })).toThrow()
  })
})

describe('clean-restack policy facts', () => {
  const sha = 'a'.repeat(40)
  const intent = {
    id: 'restack-1',
    branch: 'ab/x',
    oldHead: sha,
    oldBase: sha,
    targetBase: sha,
    changeSha: sha,
    workspaceHead: sha,
    localBranchHead: sha,
    trigger: 'awaiting-landing',
    cycle: 4,
    observation: 9,
    message: 'm',
    headSha: sha,
  } as const
  const lint = { step: 'lint', enabled: true, source: 'verify.lint.afterCleanRestack' }
  const unit = { step: 'unit', enabled: false, source: 'verify.afterCleanRestack' }
  const cleanRestackPolicy = { steps: [lint, unit] }
  const schemas = [
    eventPayloadSchemas['restack.publish-intended'],
    eventPayloadSchemas['restack.completed'],
    {
      safeParse: (v: object) =>
        eventPayloadSchemas['restack.rewritten'].safeParse({ ...v, archives: [] }),
    },
    {
      safeParse: (rewrite: object) =>
        eventPayloadSchemas['publication.requested'].safeParse({
          operation: 'restack',
          branch: 'ab/x',
          sha,
          rewrite,
        }),
    },
  ]
  test('an awaiting-landing intent and its facts carry a valid frozen policy', () => {
    for (const schema of schemas) {
      expect(schema.safeParse(intent).success).toBe(true)
      expect(schema.safeParse({ ...intent, cleanRestackPolicy }).success).toBe(true)
      for (const invalid of [
        { ...intent, trigger: 'verify-entry', cleanRestackPolicy },
        { ...intent, trigger: 'wait-resume', cleanRestackPolicy },
        { ...intent, cleanRestackPolicy: { steps: [lint, lint] } },
        {
          ...intent,
          cleanRestackPolicy: { steps: [{ ...lint, source: 'verify.unit.afterCleanRestack' }] },
        },
        { ...intent, cleanRestackPolicy: { steps: [unit] } },
        { ...intent, cleanRestackPolicy: { steps: [] } },
      ])
        expect(schema.safeParse(invalid).success).toBe(false)
    }
    expect(
      eventPayloadSchemas['restack.prepared'].safeParse({ ...intent, cleanRestackPolicy }).success,
    ).toBe(false)
  })
  test('a clean-restack skip classification survives normalization', () => {
    const payload = {
      step: 'unit',
      attempt: 3,
      outcome: 'skipped',
      reason: 'skipped by clean-restack policy: verify.afterCleanRestack = false',
      skipCause: 'clean-restack-policy',
    } as const
    expect(normalizeVerifyCompletion(verify(payload).payload)).toEqual(payload)
  })
})

test('merged evidence is additive: historical unknown, inspected true and inspected false', () => {
  const schema = eventPayloadSchemas['pr.merged']
  expect(schema.parse({ sha: 'historical' })).toEqual({ sha: 'historical' })
  for (const buildTrailerPresent of [true, false]) {
    expect(schema.parse({ sha: 'landed', buildTrailerPresent })).toEqual({
      sha: 'landed',
      buildTrailerPresent,
    })
  }
  expect(schema.safeParse({ sha: 'landed', buildTrailerPresent: null }).success).toBe(false)
})

describe('reconcile rewrite protocol', () => {
  const sha = 'a'.repeat(40)
  const transaction = {
    id: 'rewrite-1',
    attempt: 1,
    branch: 'ab/example',
    oldHead: sha,
    oldBase: sha,
    targetBase: sha,
    changeSha: sha,
    workspaceHead: sha,
    localBranchHead: sha,
  }
  test('additive facts validate exact object ids and kernel authority', () => {
    expect(
      validateEventWrite({ actor: KERNEL, type: 'reconcile.prepared', payload: transaction })
        .payload,
    ).toEqual(transaction)
    expect(() =>
      validateEventWrite({
        actor: agentActor('reconcile', 's1'),
        type: 'reconcile.prepared',
        payload: transaction,
      }),
    ).toThrow()
    expect(() =>
      validateEventWrite({
        actor: KERNEL,
        type: 'reconcile.prepared',
        payload: { ...transaction, oldHead: 'HEAD' },
      }),
    ).toThrow()
    expect(
      validateEventWrite({
        actor: DISPATCHER,
        type: 'reconcile.rewritten',
        payload: {
          ...transaction,
          headSha: sha,
          conflicted: true,
          archives: [{ ref: `refs/autobuild/archive/example/${sha}`, sha }],
        },
      }).type,
    ).toBe('reconcile.rewritten')
  })
  test('historical and restacked completions remain distinct valid shapes', () => {
    const artifact = { kind: 'reconcile-notes', rev: 0 }
    for (const payload of [
      { mergeCommit: 'historical', artifact },
      { headSha: sha, rewriteId: 'rewrite-1', artifact },
    ])
      expect(eventPayloadSchemas['reconcile.completed'].parse(payload)).toEqual(payload)
    expect(() =>
      eventPayloadSchemas['reconcile.completed'].parse({
        mergeCommit: 'historical',
        headSha: sha,
        rewriteId: 'rewrite-1',
        artifact,
      }),
    ).toThrow()
  })
})

describe('native session handle facts', () => {
  const handle = {
    version: 1,
    runner: 'codex',
    nativeId: 'thread',
    host: 'worker',
    workspacePath: '/repo',
  }
  const payload = { session: 's_1', phase: 'implement', round: 1, handle }
  test('strict, versioned, kernel-only facts', () => {
    expect(
      validateEventWrite({ actor: KERNEL, type: 'session.native-handle-recorded', payload }),
    ).toMatchObject({ payload })
    expect(() =>
      validateEventWrite({
        actor: agentActor('implement', 's_1'),
        type: 'session.native-handle-recorded',
        payload,
      }),
    ).toThrow(/may not emit/)
    for (const invalid of [
      { ...handle, version: 2 },
      { ...handle, nativeId: ' ' },
      { ...handle, host: '' },
      { ...handle, workspacePath: 'relative' },
      { ...handle, statePath: 'relative' },
      { ...handle, token: 'secret' },
    ]) {
      expect(
        eventPayloadSchemas['session.native-handle-recorded'].safeParse({
          ...payload,
          handle: invalid,
        }).success,
      ).toBe(false)
    }
    for (const invalid of [
      { ...payload, phase: 'unknown' },
      { ...payload, round: 0 },
      { ...payload, session: '' },
    ])
      expect(eventPayloadSchemas['session.native-handle-recorded'].safeParse(invalid).success).toBe(
        false,
      )
  })
})

test('spec revisions require exactly one strict durable origin and stay kernel-owned', () => {
  const schema = eventPayloadSchemas['spec.revised']
  const artifact = { kind: 'spec', rev: 1 }
  expect(schema.safeParse({ artifact, escalation: 1 }).success).toBe(true)
  expect(
    schema.safeParse({
      artifact,
      operator: { user: 'operator', via: { kind: 'mcp', client: 'client' } },
    }).success,
  ).toBe(true)
  for (const origin of [
    {},
    { escalation: 0 },
    { operator: { user: '' } },
    { escalation: 1, operator: { user: 'operator' } },
  ]) {
    expect(schema.safeParse({ artifact, ...origin }).success).toBe(false)
  }
  expect(() =>
    validateEventWrite({
      actor: humanActor('operator'),
      type: 'spec.revised',
      payload: { artifact, operator: { user: 'operator' } },
    }),
  ).toThrow()
})

test('publication retry scheduling is a decisive, trusted, bounded protocol', async () => {
  const { buildEventPolicy } = await import('./policy')
  const common = { operation: 'restack', rewriteId: 'r', round: 1, anchor: 0, error: 'HTTP 503' }
  for (const actor of [KERNEL, DISPATCHER]) {
    for (const type of ['publication.retry-scheduled', 'publication.retry-exhausted'] as const) {
      const payload =
        type === 'publication.retry-scheduled'
          ? { ...common, failure: 1, retryAt: '2026-07-15T12:00:30.000Z' }
          : { ...common, failure: 7 }
      expect(validateEventWrite({ actor, type, payload }).type).toBe(type)
      expect(buildEventPolicy[type]).toBe('decisive')
      expect(() =>
        validateEventWrite({ actor: agentActor('reconcile', 's'), type, payload }),
      ).toThrow(/may not emit/)
      expect(() =>
        validateEventWrite({ actor, type, payload: { ...payload, failure: 8 } }),
      ).toThrow(/invalid payload/)
    }
  }
  expect(
    validateEventWrite({
      actor: DISPATCHER,
      type: 'escalation.raised',
      payload: {
        id: 'publication:restack:r:0',
        phase: 'reconcile',
        round: 1,
        source: 'policy',
        policyCause: 'publication-retry-limit',
        question: 'HTTP 503 after 6 retries',
      },
    }).type,
  ).toBe('escalation.raised')
})

describe('forge issue link facts', () => {
  const base = { ticket: { source: 'file', id: 'file-1' }, repo: 'acme/app', baseBranch: 'main' }
  const created = (issueLinks: unknown) =>
    validateEventWrite({
      actor: DISPATCHER,
      type: 'build.created',
      payload: { ...base, issueLinks },
    })

  test('build.created may freeze unique, fully specified links', () => {
    const issueLinks = [
      { issue: 820, intent: 'closes' as const },
      { issue: 824, intent: 'refs' as const },
    ]
    expect(created(issueLinks).payload).toEqual({ ...base, issueLinks })
    expect(() =>
      created([
        { issue: 820, intent: 'closes' },
        { issue: 820, intent: 'refs' },
      ]),
    ).toThrow(/duplicate issue #820/)
    expect(() => created([{ issue: 820 }])).toThrow(/invalid payload for "build\.created"/)
    expect(() => created([{ issue: 0, intent: 'closes' }])).toThrow(/invalid payload/)
  })

  test('a downgrade is agent-authored and needs a non-blank reason', () => {
    const actor = agentActor('implement', 's_1')
    expect(
      validateEventWrite({
        actor,
        type: 'issue-link.downgraded',
        payload: { issue: 824, reason: 'only the API half' },
      }).payload,
    ).toEqual({ issue: 824, reason: 'only the API half' })
    expect(() =>
      validateEventWrite({
        actor,
        type: 'issue-link.downgraded',
        payload: { issue: 824, reason: '  ' },
      }),
    ).toThrow(/invalid payload/)
    expect(() =>
      validateEventWrite({
        actor: KERNEL,
        type: 'issue-link.downgraded',
        payload: { issue: 824, reason: 'r' },
      }),
    ).toThrow(/may not emit/)
    // There is no intent field, so no fact can express an upgrade.
    expect(() =>
      validateEventWrite({
        actor,
        type: 'issue-link.downgraded',
        payload: { issue: 824, reason: 'r', intent: 'closes' },
      }),
    ).toThrow(/invalid payload/)
  })

  test('the seal is a kernel fact with no payload', () => {
    expect(
      validateEventWrite({ actor: KERNEL, type: 'issue-links.sealed', payload: {} }).payload,
    ).toEqual({})
    expect(() =>
      validateEventWrite({
        actor: agentActor('finalize', 's_1'),
        type: 'issue-links.sealed',
        payload: {},
      }),
    ).toThrow(/may not emit/)
  })
})

describe('node issue link facts', () => {
  const recorded = (payload: unknown) =>
    validateEventWrite({ actor: DISPATCHER, type: 'node.issue-links-recorded', payload })
  const published = (payload: unknown) =>
    validateEventWrite({ actor: KERNEL, type: 'node.issue-links-published', payload })

  test('a recorded contribution names its child and nonempty unique links', () => {
    const payload = {
      build: 'child-a',
      issueLinks: [
        { issue: 820, intent: 'closes' as const },
        { issue: 824, intent: 'refs' as const, downgraded: true as const },
      ],
    }
    expect(recorded(payload).payload).toEqual(payload)
    expect(() => recorded({ build: 'child-a', issueLinks: [] })).toThrow(/invalid payload/)
    expect(() =>
      recorded({
        build: 'child-a',
        issueLinks: [
          { issue: 820, intent: 'closes' },
          { issue: 820, intent: 'refs' },
        ],
      }),
    ).toThrow(/duplicate issue #820/)
    expect(() =>
      recorded({ build: 'child-a', issueLinks: [{ issue: 1, intent: 'refs', downgraded: false }] }),
    ).toThrow(/invalid payload/)
    expect(() => recorded({ ...payload, extra: true })).toThrow(/invalid payload/)
    expect(() =>
      validateEventWrite({
        actor: agentActor('implement', 's_1'),
        type: 'node.issue-links-recorded',
        payload,
      }),
    ).toThrow(/may not emit/)
  })

  test('a publication names a positive PR and its confirmed lines', () => {
    const payload = { pr: 7, issueLinks: [{ issue: 820, intent: 'closes' as const }] }
    expect(published(payload).payload).toEqual(payload)
    expect(() => published({ ...payload, pr: 0 })).toThrow(/invalid payload/)
    expect(() =>
      published({ pr: 7, issueLinks: [{ issue: 820, intent: 'refs', downgraded: true }] }),
    ).toThrow(/invalid payload/)
  })
})

test('an abort request carries an optional triage or ready destination', () => {
  const write = (payload: unknown) =>
    validateEventWrite({ actor: humanActor('alice'), type: 'build.abort-requested', payload })
  expect(write({ to: 'ready', reason: 'waiting on T-2' }).payload).toEqual({
    to: 'ready',
    reason: 'waiting on T-2',
  })
  expect(write({}).payload).toEqual({})
  expect(() => write({ to: 'backlog' })).toThrow()
})

test('a hold request carries an optional bounded reason; historical holds have none', () => {
  const write = (payload: unknown) =>
    validateEventWrite({ actor: humanActor('alice'), type: 'build.hold-requested', payload })
  expect(write({}).payload).toEqual({})
  expect(write({ reason: 'waiting on T-2' }).payload).toEqual({ reason: 'waiting on T-2' })
  expect(() => write({ reason: '' })).toThrow()
  expect(() => write({ reason: 'x'.repeat(2001) })).toThrow()
  expect(() => write({ note: 'x' })).toThrow()
})

test('a reopen carries bounded feedback, a spec, or both, and never neither', () => {
  const write = (payload: unknown) =>
    validateEventWrite({ actor: humanActor('alice'), type: 'build.reopened', payload })
  const spec = { artifact: { kind: 'spec', rev: 2 } }
  expect(write({ feedback: 'rename it' }).payload).toEqual({ feedback: 'rename it' })
  expect(write({ spec }).payload).toEqual({ spec })
  expect(write({ feedback: 'x', spec: { ...spec, assets: [] } }).payload).toEqual({
    feedback: 'x',
    spec: { ...spec, assets: [] },
  })
  expect(() => write({})).toThrow()
  expect(() => write({ feedback: '' })).toThrow()
  expect(() => write({ feedback: '   ' })).toThrow()
  expect(() => write({ feedback: 'x'.repeat(REOPEN_FEEDBACK_LIMIT + 1) })).toThrow()
  expect(() => write({ feedback: 'x', note: 'y' })).toThrow()
  expect(() =>
    validateEventWrite({ actor: KERNEL, type: 'build.reopened', payload: { feedback: 'x' } }),
  ).toThrow()
})

test('a build priority keeps its two-level field, a level refines it, and only a human sets it', () => {
  const write = (payload: unknown, actor = humanActor('alice')) =>
    validateEventWrite({ actor, type: 'build.priority-set', payload })
  expect(write({ priority: 'urgent' }).payload).toEqual({ priority: 'urgent' })
  expect(write({ priority: 'normal' }).payload).toEqual({ priority: 'normal' })
  expect(write({ priority: 'normal', level: 'low' }).payload).toEqual({
    priority: 'normal',
    level: 'low',
  })
  expect(() => write({})).toThrow()
  // The persisted field never widens: older readers would fail on it.
  expect(() => write({ priority: 'high' })).toThrow()
  expect(() => write({ priority: 'normal', level: 'normal' })).toThrow()
  // An older reader's strict schema drops the level and reads normal.
  expect(
    projectPayload(z.strictObject({ priority: z.enum(['urgent', 'normal']) }), {
      priority: 'normal',
      level: 'high',
    }),
  ).toEqual({ priority: 'normal' })
  expect(() => write({ priority: 'urgent', reason: 'x' })).toThrow()
  expect(() => write({ priority: 'urgent' }, DISPATCHER)).toThrow()
  const created = (extra: object) =>
    validateEventWrite({
      actor: DISPATCHER,
      type: 'build.created',
      payload: { ticket: { source: 'fake', id: 'T-1' }, repo: 'o/r', baseBranch: 'main', ...extra },
    })
  expect(created({ priority: 'urgent' }).payload).toMatchObject({ priority: 'urgent' })
  expect(created({ level: 'high' }).payload).toMatchObject({ level: 'high' })
  expect(() => created({ level: 'urgent' })).toThrow()
  // Normal is omitted, never written.
  expect(() => created({ priority: 'normal' })).toThrow()
})

test('hand-back checkpoints round-trip, and a legacy abort checkpoint still validates', () => {
  const ticket = { source: 'fake', id: 'T-1' }
  expect(
    validateEventWrite({
      actor: DISPATCHER,
      type: 'abort.ticket-returned',
      payload: { ticket, state: 'Triage', label: 'autobuild:aborted' },
    }).payload,
  ).toEqual({ ticket, state: 'Triage', label: 'autobuild:aborted' })
  expect(
    validateEventWrite({
      actor: DISPATCHER,
      type: 'abort.ticket-returned',
      payload: {
        ticket,
        state: 'Triage',
        label: 'autobuild:aborted',
        role: 'triage',
        requested: 'ready',
        missing: ['a'],
      },
    }).payload,
  ).toMatchObject({ role: 'triage', requested: 'ready' })
  expect(
    validateEventWrite({
      actor: DISPATCHER,
      type: 'build.ticket-returned',
      payload: { ticket, state: 'Ready', cause: 'discard', role: 'ready' },
    }).payload,
  ).toEqual({ ticket, state: 'Ready', cause: 'discard', role: 'ready' })
})

describe('optimization event protocol', () => {
  const objective = {
    purpose: 'faster search',
    metric: {
      kind: 'command',
      command: 'bun bench.ts',
      direction: 'minimize',
      samples: 3,
      harness: ['bench/**'],
    },
    target: { epsilon: { absolute: 2 } },
    budget: { maxAttempts: 5 },
    stop: { mode: 'abort' },
    proposer: { concurrency: 1 },
  }
  const ticket = { source: 'local', id: 'T-1' }
  const sha = 'a'.repeat(40)
  const valid = (type: string, payload: unknown, actor: unknown = DISPATCHER) =>
    validateEventWrite({ actor, type, payload } as never)
  const invalid = (type: string, payload: unknown, actor: unknown = DISPATCHER) =>
    expect(() => valid(type, payload, actor)).toThrow()

  test('every optimization event validates its strict payload', () => {
    const cases: [string, unknown, unknown, unknown?][] = [
      [
        'optimization.objective-accepted',
        { objective, revision: 1, harnessPin: sha, specRev: 0 },
        { objective: { ...objective, budget: {} }, revision: 1, harnessPin: sha, specRev: 0 },
      ],
      [
        'optimization.objective-revised',
        { changes: { threshold: 30, epsilon: { relative: 0.05 } }, revision: 2 },
        { changes: {}, revision: 2 },
        humanActor('ada'),
      ],
      [
        'optimization.baseline-measured',
        { revision: 1, head: sha, harnessPin: sha, samples: 3, median: 41, spread: 1.5 },
        { revision: 1, head: sha, harnessPin: sha, samples: 3, median: 41, spread: -1 },
        KERNEL,
      ],
      [
        'optimization.proposal-requested',
        { id: 'p1', head: sha, room: 2, budgetUsed: { attempts: 3, hours: 1.5 } },
        { id: 'p1', head: sha, room: -1, budgetUsed: { attempts: 3, hours: 1.5 } },
      ],
      [
        'optimization.attempts-proposed',
        {
          request: 'p1',
          proposals: [{ id: 'a1', ticket, title: 'Cache plans', strategy: 'cache query plans' }],
        },
        { request: 'p1', proposals: [] },
      ],
      [
        'attempt.measurement-requested',
        {
          id: 'm1',
          node: 'node-slug',
          candidate: sha,
          baseline: sha,
          harnessPin: sha,
          revision: 1,
        },
        {
          id: 'm1',
          node: 'node-slug',
          candidate: sha,
          baseline: sha,
          harnessPin: sha,
          revision: 0,
        },
      ],
      [
        'attempt.measured',
        {
          request: 'm1',
          candidate: sha,
          baseline: sha,
          harnessPin: sha,
          revision: 1,
          samples: 3,
          medians: { candidate: 38, baseline: 41 },
          delta: 3,
          decision: 'improved',
        },
        {
          request: 'm1',
          candidate: sha,
          baseline: sha,
          harnessPin: sha,
          revision: 1,
          samples: 3,
          medians: { candidate: 38, baseline: 41 },
          winRate: 0.7,
          delta: 3,
          decision: 'improved',
        },
        KERNEL,
      ],
      [
        'optimization.progress-measured',
        { revision: 1, head: sha, start: sha, winRate: 0.7, judges: 5 },
        { revision: 1, head: sha, start: sha, winRate: 1.2, judges: 5 },
        KERNEL,
      ],
      [
        'attempt.settled',
        {
          attempt: { proposal: 'a1', ticket, build: 'attempt-slug' },
          outcome: 'no-improvement',
          measurement: { revision: 1, baseline: 41, candidate: 40.5, delta: 0.5 },
          note: 'within noise',
        },
        { attempt: { proposal: 'a1', ticket }, outcome: 'accepted' },
      ],
      [
        'optimization.stopped',
        { cause: 'plateau', mode: 'drain' },
        { cause: 'bored', mode: 'drain' },
      ],
      [
        'attempt.ticket-rejected',
        { proposal: 'a1', ticket, state: 'Rejected' },
        { proposal: 'a1', ticket, state: '' },
      ],
    ]
    for (const [type, good, bad, actor] of cases) {
      expect(valid(type, good, actor ?? DISPATCHER)).toMatchObject({ type })
      invalid(type, bad, actor ?? DISPATCHER)
      invalid(type, { ...(good as object), extra: true }, actor ?? DISPATCHER)
    }
  })

  test('the settlement outcome is a closed vocabulary and only measured outcomes need a delta', () => {
    for (const outcome of ['declined', 'stopped', 'aborted'])
      expect(
        valid('attempt.settled', { attempt: { proposal: 'a1', ticket }, outcome }),
      ).toMatchObject({ type: 'attempt.settled' })
    invalid('attempt.settled', { attempt: { proposal: 'a1', ticket }, outcome: 'merged' })
    invalid('attempt.settled', { attempt: { proposal: 'a1', ticket }, outcome: 'no-improvement' })
    invalid('attempt.settled', {
      attempt: { proposal: 'a1', ticket },
      outcome: 'declined',
      note: 'x'.repeat(4001),
    })
  })

  test('merged-unmeasured needs a policy and no measurement; branches belong to declined and no-improvement', () => {
    const attempt = { proposal: 'a1', ticket, build: 'attempt-a1' }
    const merged = 'd'.repeat(40)
    const human = { kind: 'human', user: 'ada' } as const
    expect(
      valid(
        'attempt.settled',
        { attempt, outcome: 'merged-unmeasured', policy: 'release-unmeasured', mergedSha: merged },
        human,
      ),
    ).toMatchObject({ type: 'attempt.settled' })
    // An unresolvable merge settles without its head.
    valid(
      'attempt.settled',
      { attempt, outcome: 'merged-unmeasured', policy: 'release-unmeasured' },
      human,
    )
    invalid('attempt.settled', { attempt, outcome: 'merged-unmeasured' }, human)
    invalid('attempt.settled', { attempt, outcome: 'merged-unmeasured', policy: 'accept' }, human)
    invalid(
      'attempt.settled',
      {
        attempt,
        outcome: 'merged-unmeasured',
        policy: 'release-unmeasured',
        measurement: { revision: 1, baseline: 50, candidate: 40, delta: 10 },
      },
      human,
    )
    invalid('attempt.settled', { attempt, outcome: 'aborted', policy: 'release-unmeasured' })
    invalid('attempt.settled', { attempt, outcome: 'aborted', mergedSha: merged })
    const branched = { ...attempt, branch: 'ab/attempt-a1' }
    valid('attempt.settled', { attempt: branched, outcome: 'declined' })
    valid('attempt.settled', {
      attempt: branched,
      outcome: 'no-improvement',
      measurement: { revision: 1, baseline: 50, candidate: 49, delta: 1 },
    })
    for (const outcome of ['stopped', 'aborted'])
      invalid('attempt.settled', { attempt: branched, outcome })
  })

  test('unmeasured-merge and branch-cleanup facts', () => {
    const merged = 'd'.repeat(40)
    const base = { proposal: 'a1', ticket, build: 'attempt-a1' }
    valid('attempt.merged-unmeasured', { ...base, sha: merged, reason: 'absent' })
    valid('attempt.merged-unmeasured', {
      ...base,
      sha: merged,
      reason: 'stale-head',
      measuredCandidate: 'c'.repeat(40),
    })
    valid('attempt.merged-unmeasured', { ...base, reason: 'unresolvable' })
    invalid('attempt.merged-unmeasured', { ...base, reason: 'absent' })
    invalid('attempt.merged-unmeasured', { ...base, sha: merged, reason: 'unresolvable' })
    invalid('attempt.merged-unmeasured', { ...base, sha: merged, reason: 'guessed' })
    invalid(
      'attempt.merged-unmeasured',
      { ...base, sha: merged, reason: 'absent' },
      {
        kind: 'human',
        user: 'ada',
      },
    )
    const cleanup = { proposal: 'a1', build: 'attempt-a1', branch: 'ab/attempt-a1' }
    valid('attempt.branch-deleted', cleanup)
    valid('attempt.branch-cleanup-failed', { ...cleanup, error: 'forge down' })
    invalid('attempt.branch-cleanup-failed', { ...cleanup, error: '' })
    invalid('attempt.branch-cleanup-failed', { ...cleanup, error: 'x'.repeat(2001) })
    invalid('attempt.branch-deleted', { ...cleanup, branch: '' })
  })

  test('only an accepted settlement records the head it landed as', () => {
    const measurement = { revision: 1, baseline: 0.5, candidate: 0.7, delta: 0.2 }
    const head = 'c'.repeat(40)
    const attempt = { proposal: 'a1', ticket }
    expect(
      valid('attempt.settled', { attempt, outcome: 'accepted', measurement, head }),
    ).toMatchObject({ type: 'attempt.settled' })
    // Older accepted facts carry no head.
    expect(valid('attempt.settled', { attempt, outcome: 'accepted', measurement })).toMatchObject({
      type: 'attempt.settled',
    })
    invalid('attempt.settled', { attempt, outcome: 'no-improvement', measurement, head })
    invalid('attempt.settled', { attempt, outcome: 'declined', head })
  })

  test('an attempt implementer declines with a bounded reason', () => {
    const actor = agentActor('implement', 's_1')
    expect(valid('implement.declined', { round: 1, reason: 'no gain' }, actor)).toMatchObject({
      type: 'implement.declined',
    })
    expect(
      valid(
        'implement.declined',
        { round: 2, reason: 'no gain', artifact: { kind: 'implement-notes', rev: 1 } },
        actor,
      ),
    ).toMatchObject({ type: 'implement.declined' })
    invalid('implement.declined', { round: 1, reason: '   ' }, actor)
    invalid('implement.declined', { round: 1, reason: 'x'.repeat(4001) }, actor)
    invalid('implement.declined', { round: 1, reason: 'no gain', extra: true }, actor)
    invalid('implement.declined', { round: 1, reason: 'no gain' }, DISPATCHER)
  })

  test('an empty proposal needs a reason, and a panel measurement carries a win rate alone', () => {
    expect(
      valid('optimization.attempts-proposed', {
        request: 'p1',
        proposals: [],
        reason: 'out of ideas',
      }),
    ).toMatchObject({ type: 'optimization.attempts-proposed' })
    expect(
      valid(
        'attempt.measured',
        {
          request: 'm1',
          candidate: sha,
          baseline: sha,
          harnessPin: sha,
          revision: 1,
          samples: 5,
          winRate: 0.8,
          delta: 0.3,
          decision: 'improved',
        },
        KERNEL,
      ),
    ).toMatchObject({ type: 'attempt.measured' })
    invalid(
      'attempt.measured',
      {
        request: 'm1',
        candidate: sha,
        baseline: sha,
        harnessPin: sha,
        revision: 1,
        samples: 5,
        delta: 0.3,
        decision: 'improved',
      },
      KERNEL,
    )
  })

  test('objective revisions are human facts and acceptance is not', () => {
    invalid(
      'optimization.objective-revised',
      { changes: { threshold: 1 }, revision: 2 },
      DISPATCHER,
    )
    invalid(
      'optimization.objective-accepted',
      { objective, revision: 1, harnessPin: sha, specRev: 0 },
      humanActor('ada'),
    )
    expect(Object.keys(eventPayloadSchemas)).toContain('optimization.stopped')
    expect(Object.keys(eventPayloadSchemas)).toContain('attempt.ticket-rejected')
    invalid('attempt.ticket-rejected', { proposal: 'a1', ticket, state: 'Rejected' }, KERNEL)
  })

  test('measurement facts carry an optional report and spread', () => {
    const report = { kind: 'measurement-samples', rev: 0 }
    expect(
      valid(
        'optimization.baseline-measured',
        { revision: 1, head: sha, harnessPin: sha, samples: 3, median: 41, spread: 1.5, report },
        KERNEL,
      ),
    ).toMatchObject({ payload: { report } })
    const measured = {
      request: 'm1',
      candidate: sha,
      baseline: sha,
      harnessPin: sha,
      revision: 1,
      samples: 5,
      medians: { candidate: 39, baseline: 41 },
      delta: 2,
      decision: 'improved',
    }
    expect(valid('attempt.measured', { ...measured, spread: 0, report }, KERNEL)).toMatchObject({
      payload: { spread: 0, report },
    })
    invalid('attempt.measured', { ...measured, spread: -0.5 }, KERNEL)
    invalid('attempt.measured', { ...measured, noise: 1 }, KERNEL)
  })

  test('a request may name its command metric; samples are a decisive kernel fact', () => {
    const metric = {
      kind: 'command',
      command: 'bun bench.ts',
      direction: 'minimize',
      samples: 5,
      harness: ['bench/**'],
    }
    const request = {
      id: 'm1',
      node: 'node-slug',
      candidate: sha,
      baseline: sha,
      harnessPin: sha,
      revision: 1,
    }
    expect(
      valid('attempt.measurement-requested', { ...request, metric }, DISPATCHER),
    ).toMatchObject({ payload: { metric } })
    invalid('attempt.measurement-requested', { ...request, metric: { kind: 'panel' } }, DISPATCHER)
    const sampled = {
      request: 'm1',
      candidate: sha,
      baseline: sha,
      harnessPin: sha,
      revision: 1,
      samples: 5,
      medians: { candidate: 39, baseline: 41 },
      report: { kind: 'measurement-samples', rev: 0 },
    }
    expect(valid('attempt.sampled', sampled, KERNEL)).toMatchObject({ type: 'attempt.sampled' })
    expect(buildEventPolicy['attempt.sampled']).toBe('decisive')
    // Samples carry no decision: that is the dispatcher's attempt.measured.
    invalid('attempt.sampled', { ...sampled, decision: 'improved' }, KERNEL)
    invalid('attempt.sampled', { ...sampled, delta: 2 }, KERNEL)
    const { report: _report, ...unreported } = sampled
    invalid('attempt.sampled', unreported, KERNEL)
    invalid('attempt.sampled', sampled, DISPATCHER)
    expect(valid('attempt.measured', { ...measuredFact(), spread: 1 }, DISPATCHER)).toMatchObject({
      actor: DISPATCHER,
    })
  })

  test('a panel request carries its purpose; panel samples carry a win rate', () => {
    const panel = { kind: 'panel', judges: 5, rubric: 'evals/rubric.md', harness: ['evals/**'] }
    const request = {
      id: 'm1',
      node: 'node-slug',
      candidate: sha,
      baseline: sha,
      harnessPin: sha,
      revision: 1,
      metric: panel,
    }
    expect(
      valid('attempt.measurement-requested', { ...request, purpose: 'clearer prose' }, DISPATCHER),
    ).toMatchObject({ payload: { metric: panel, purpose: 'clearer prose' } })
    invalid('attempt.measurement-requested', request, DISPATCHER)
    invalid('attempt.measurement-requested', { ...request, purpose: '' }, DISPATCHER)
    const sampled = {
      request: 'm1',
      candidate: sha,
      baseline: sha,
      harnessPin: sha,
      revision: 1,
      samples: 5,
      winRate: 0.7,
      report: { kind: 'measurement-samples', rev: 0 },
    }
    expect(valid('attempt.sampled', sampled, KERNEL)).toMatchObject({ payload: { winRate: 0.7 } })
    invalid('attempt.sampled', { ...sampled, winRate: 1.5 }, KERNEL)
    invalid('attempt.sampled', { ...sampled, medians: { candidate: 39, baseline: 41 } }, KERNEL)
    const { winRate: _winRate, ...neither } = sampled
    invalid('attempt.sampled', neither, KERNEL)
  })

  test('the noise check is an advisory kernel fact that allows a zero effective epsilon', () => {
    const noise = {
      revision: 1,
      head: sha,
      harnessPin: sha,
      median: 0,
      spread: 2,
      epsilon: { relative: 0.05 },
      effectiveEpsilon: 0,
    }
    expect(valid('optimization.noise-exceeded', noise, KERNEL)).toMatchObject({
      type: 'optimization.noise-exceeded',
    })
    expect(buildEventPolicy['optimization.noise-exceeded']).toBe('advisory')
    invalid('optimization.noise-exceeded', { ...noise, effectiveEpsilon: -1 }, KERNEL)
    invalid('optimization.noise-exceeded', { ...noise, epsilon: {} }, KERNEL)
    invalid('optimization.noise-exceeded', { ...noise, extra: true }, KERNEL)
    invalid('optimization.noise-exceeded', noise, humanActor('ada'))
  })

  test('a measurement escalation targets measurement with its own policy cause', () => {
    expect(
      valid(
        'escalation.raised',
        {
          id: 'esc-1',
          phase: 'measurement',
          source: 'policy',
          policyCause: 'measurement-failed',
          question: 'exited 1 (candidate sample 2/5)',
        },
        KERNEL,
      ),
    ).toMatchObject({ payload: { phase: 'measurement' } })
    // The dispatcher refuses samples taken under a superseded ruler.
    expect(
      valid(
        'escalation.raised',
        {
          id: 'esc-2',
          phase: 'measurement',
          source: 'policy',
          policyCause: 'measurement-failed',
          question: 'superseded ruler',
        },
        DISPATCHER,
      ),
    ).toMatchObject({ actor: DISPATCHER })
    invalid(
      'escalation.raised',
      {
        id: 'esc-1',
        phase: 'measuring',
        source: 'policy',
        policyCause: 'measurement-failed',
        question: 'q',
      },
      KERNEL,
    )
  })
})

function measuredFact() {
  const sha = 'a'.repeat(40)
  return {
    request: 'm1',
    candidate: sha,
    baseline: sha,
    harnessPin: sha,
    revision: 1,
    samples: 5,
    medians: { candidate: 39, baseline: 41 },
    delta: 2,
    decision: 'improved',
  }
}

describe('judge panel facts', () => {
  const preferred = (payload: Record<string, unknown>) =>
    validateEventWrite({
      actor: agentActor('judge', 's_j1'),
      type: 'panel.preferred',
      payload: {
        panel: 'panel-1',
        judge: 1,
        session: 's_j1',
        preference: 'A',
        reason: 'A follows the rubric',
        ...payload,
      },
    })

  test('a judge records a preference with a reason', () => {
    expect(preferred({}).payload).toMatchObject({ preference: 'A', judge: 1 })
    expect(preferred({ preference: 'tie' }).payload).toMatchObject({ preference: 'tie' })
  })

  test('a blank reason, an unknown preference, judge 0 and an order are refused', () => {
    expect(() => preferred({ reason: '   ' })).toThrow()
    expect(() => preferred({ reason: '' })).toThrow()
    expect(() => preferred({ preference: 'C' })).toThrow()
    expect(() => preferred({ judge: 0 })).toThrow()
    expect(() => preferred({ order: 'candidate-first' })).toThrow()
  })

  test('only a judge agent records a preference; the kernel records the rest', () => {
    expect(() =>
      validateEventWrite({
        actor: KERNEL,
        type: 'panel.preferred',
        payload: { panel: 'p', judge: 1, session: 's', preference: 'A', reason: 'r' },
      }),
    ).toThrow()
    expect(() =>
      validateEventWrite({
        actor: agentActor('judge', 's'),
        type: 'panel.judged',
        payload: {
          panel: 'p',
          judge: 1,
          session: 's',
          order: 'candidate-first',
          preference: 'A',
          reason: 'r',
        },
      }),
    ).toThrow()
  })

  test('a run starts with 1 to 20 judges and a harness', () => {
    const started = (payload: Record<string, unknown>) =>
      validateEventWrite({
        actor: KERNEL,
        type: 'panel.started',
        payload: {
          panel: 'p',
          candidate: 'c'.repeat(40),
          baseline: 'b'.repeat(40),
          harnessPin: 'a'.repeat(40),
          purpose: 'clear prose',
          rubric: 'evals/rubric.md',
          harness: ['evals/**'],
          judges: 5,
          ...payload,
        },
      })
    expect(started({}).type).toBe('panel.started')
    expect(() => started({ judges: 0 })).toThrow()
    expect(() => started({ judges: 21 })).toThrow()
    expect(() => started({ harness: [] })).toThrow()
    expect(() => started({ order: 'candidate-first' })).toThrow()
  })

  test('a judge session start may carry its stream and the substitution it makes', () => {
    const started = (payload: Record<string, unknown>) =>
      validateEventWrite({
        actor: KERNEL,
        type: 'panel.judge-started',
        payload: {
          panel: 'p',
          judge: 1,
          session: 's2',
          order: 'baseline-first',
          runner: 'backup',
          ...payload,
        },
      })
    const failed = { index: 0, session: 's1', runner: 'primary', error: 'overloaded' }
    const accepted = started({
      stream: 'st-1',
      substitution: { failed: { ...failed, cause: 'availability' }, selectedIndex: 1 },
    })
    expect(accepted.payload).toMatchObject({
      stream: 'st-1',
      substitution: { failed: { session: 's1', index: 0 }, selectedIndex: 1 },
    })
    expect(started({}).type).toBe('panel.judge-started')
    expect(() => started({ substitution: { failed, selectedIndex: 2 } })).toThrow()
    expect(() => started({ stream: '' })).toThrow()
    expect(() => started({ substituted: true })).toThrow()
  })

  test('every panel fact is decisive', () => {
    for (const type of [
      'panel.started',
      'panel.judge-started',
      'panel.preferred',
      'panel.judged',
      'panel.judge-ended',
    ] as const) {
      expect(eventPayloadSchemas[type]).toBeDefined()
      expect(buildEventPolicy[type]).toBe('decisive')
    }
  })
})

test('forge CI facts bind heads, bound the preview and carry a set digest', () => {
  const check = { name: 'unit', source: 'check-run', conclusion: 'failure' }
  const failed = (payload: Record<string, unknown>) =>
    validateEventWrite({
      actor: DISPATCHER,
      type: 'pr.checks-failed',
      payload: {
        pr: 3,
        head: 'live',
        buildHead: 'build',
        checks: [check],
        total: 1,
        digest: 'f'.repeat(64),
        ...payload,
      },
    })
  expect(failed({}).payload).toMatchObject({ head: 'live', buildHead: 'build', total: 1 })
  expect(() => failed({ checks: [] })).toThrow()
  expect(() => failed({ checks: Array.from({ length: 21 }, () => check) })).toThrow()
  expect(() => failed({ digest: 'not-a-digest' })).toThrow()
  expect(() => failed({ checks: [{ ...check, source: 'other' }] })).toThrow()
  expect(() =>
    validateEventWrite({
      actor: KERNEL,
      type: 'pr.checks-failed',
      payload: failed({}).payload,
    }),
  ).toThrow()
  const cleared = (cause: string) =>
    validateEventWrite({
      actor: DISPATCHER,
      type: 'pr.checks-cleared',
      payload: { pr: 3, head: 'live', cause },
    })
  for (const cause of ['passing', 'pending', 'head-changed'])
    expect(cleared(cause).payload).toMatchObject({ cause })
  expect(() => cleared('green')).toThrow()
  expect(buildEventPolicy['pr.checks-failed']).toBe('advisory')
  expect(buildEventPolicy['pr.checks-cleared']).toBe('advisory')
})

describe('history.retained', () => {
  const sha = 'a'.repeat(40)
  const write = (payload: unknown) =>
    validateEventWrite({ actor: KERNEL, type: 'history.retained', payload })
  const payload = {
    operation: 'restack',
    id: 'restack-1',
    base: 'b'.repeat(40),
    store: [sha],
    target: [],
    unretained: [],
  }
  test('records where displaced leaf history is kept', () => {
    expect(write(payload)).toMatchObject({ type: 'history.retained', payload })
    expect(
      write({ ...payload, operation: 'reconcile', store: [], unretained: [sha] }),
    ).toBeDefined()
    expect(
      validateEventWrite({ actor: DISPATCHER, type: 'history.retained', payload }),
    ).toBeDefined()
  })
  test('names at least one commit, exact ids and a known operation', () => {
    expect(() => write({ ...payload, store: [] })).toThrow()
    expect(() => write({ ...payload, store: ['main'] })).toThrow()
    expect(() => write({ ...payload, operation: 'land' })).toThrow()
    expect(() => write({ ...payload, extra: true })).toThrow()
    expect(() =>
      validateEventWrite({
        actor: agentActor('implement', 's'),
        type: 'history.retained',
        payload,
      }),
    ).toThrow()
  })
  test('is decisive, so an older reader defers instead of fetching absent archive refs', () => {
    expect(buildEventPolicy['history.retained']).toBe('decisive')
  })
})

describe('workspace.commits-retained', () => {
  const sha = 'a'.repeat(40)
  const base = 'b'.repeat(40)
  const metadata = {
    workspace: 1,
    execution: 2,
    ref: 'w',
    branch: 'ab/x',
    phase: 'implement',
    round: 1,
  }
  const forge = {
    sha,
    role: 'producer',
    commits: [sha],
    remoteRef: `refs/autobuild/archive/x/${sha}`,
  }
  const store = { sha, role: 'branch', commits: [sha], storeBase: base }
  const write = (heads: unknown[]) =>
    validateEventWrite({
      actor: DISPATCHER,
      type: 'workspace.commits-retained',
      payload: { ...metadata, heads },
    })
  test('records forge and store heads, each self-describing', () => {
    expect(write([store])).toBeDefined()
    expect(write([forge, store])).toBeDefined()
  })
  test('a head names exactly one location, and some head is store-kept', () => {
    expect(() => write([{ ...store, remoteRef: forge.remoteRef }])).toThrow()
    expect(() => write([{ sha, role: 'branch', commits: [sha] }])).toThrow()
    expect(() => write([forge])).toThrow()
    expect(() => write([{ ...store, storeBase: 'main' }])).toThrow()
    expect(() =>
      validateEventWrite({
        actor: KERNEL,
        type: 'workspace.commits-retained',
        payload: { ...metadata, heads: [store] },
      }),
    ).toThrow()
  })
  test('is decisive, so an older reader defers instead of misreading the receipt', () => {
    expect(buildEventPolicy['workspace.commits-retained']).toBe('decisive')
  })
})

describe('node.history-retained', () => {
  const sha = 'a'.repeat(40)
  const payload = {
    operation: 'landing',
    id: 'reservation-1',
    base: 'b'.repeat(40),
    store: [],
    target: [sha],
    unretained: [],
  }
  const write = (payload: unknown) =>
    validateEventWrite({ actor: KERNEL, type: 'node.history-retained', payload })
  test('records where node write history is kept', () => {
    for (const operation of ['restack', 'landing', 'integration-landing', 'verify'])
      expect(write({ ...payload, operation })).toBeDefined()
    expect(
      validateEventWrite({ actor: DISPATCHER, type: 'node.history-retained', payload }),
    ).toBeDefined()
  })
  test('names at least one commit and a known node operation', () => {
    expect(() => write({ ...payload, target: [] })).toThrow()
    expect(() => write({ ...payload, operation: 'reconcile' })).toThrow()
    expect(() => write({ ...payload, extra: true })).toThrow()
    expect(() =>
      validateEventWrite({
        actor: agentActor('implement', 's'),
        type: 'node.history-retained',
        payload,
      }),
    ).toThrow()
  })
  test('is decisive, so an older reader defers instead of strictly re-archiving', () => {
    expect(buildEventPolicy['node.history-retained']).toBe('decisive')
  })
})
