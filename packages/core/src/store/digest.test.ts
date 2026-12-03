/**
 * Unit coverage for the shared build-digest derivation (AUT-487, extended by
 * AUT-521). The contract suite pins each adapter's `getRepoBuildDigests`
 * against the full-log ground truth; these tests pin the shared derivation
 * itself — in particular that its terminal rule is exactly `reduceBuild`'s —
 * over tricky logs the adapters then inherit for free.
 */
import { describe, expect, test } from 'bun:test'
import type { AbEvent } from '../events/catalog'
import { agentActor, DISPATCHER, KERNEL } from '../events/envelope'
import { pendingPrAttachmentReclaims } from '../kernel/pr-attachments'
import { reduceBuild } from '../kernel/reducer'
import { REDUCERS } from '../kernel/reducer-registry'
import { checkIncremental } from '../kernel/incremental-contract'
import { openExecution } from '../processes/execution-settlement'
import { deriveReducerVersion } from '../kernel/reducer-identity'
import { REDUCER_REVISIONS } from '../kernel/reducer-revisions'
import {
  BuildDigestCapabilityError,
  buildDigestReducer,
  digestNodeTargets,
  type DigestEvent,
  type DigestEventRow,
  reduceBuildDigest as reduceBuildDigestWhole,
} from './digest'

/** Minimal digest-relevant envelopes — the derivation reads only type/seq/ts. */
function event(
  type: AbEvent['type'],
  seq: number,
  ts?: string,
): Pick<AbEvent, 'type' | 'seq' | 'ts'> {
  return {
    type,
    seq,
    ts: ts ?? new Date(Date.parse('2026-07-15T12:00:00.000Z') + seq).toISOString(),
  }
}

/** A full valid log over the digest-relevant skeletons, so the terminal rule
 * can be pinned against `reduceBuild` itself. */
function fullLog(log: ReturnType<typeof event>[]): AbEvent[] {
  return log.map((item, index) => {
    const actor =
      item.type === 'build.completed'
        ? DISPATCHER
        : item.type === 'build.aborted'
          ? KERNEL
          : item.type === 'observation.recorded'
            ? agentActor('implement', 's_digest')
            : KERNEL
    const payload =
      item.type === 'build.completed'
        ? { outcome: 'merged' }
        : item.type === 'observation.recorded'
          ? { id: `o_${item.seq}`, kind: 'followup', summary: 's' }
          : item.type === 'runner.attached'
            ? { instance: 'digest-fixture', host: 'test' }
            : {}
    return {
      build: 'b',
      seq: item.seq,
      ts: new Date(Date.parse('2026-07-15T12:00:00.000Z') + index).toISOString(),
      actor,
      type: item.type,
      payload,
    } as AbEvent
  })
}

/** Every fixture log reduced here is also held to the incremental contract
 * (every split point, JSON round trip), once per distinct log array. */
const checkedLogs = new WeakSet<object>()
function reduceBuildDigest(events: DigestEvent[]): ReturnType<typeof reduceBuildDigestWhole> {
  if (!checkedLogs.has(events)) {
    checkedLogs.add(events)
    checkIncremental(buildDigestReducer, events, { stepwise: false })
  }
  return reduceBuildDigestWhole(events)
}

describe('reduceBuildDigest', () => {
  test('an empty log derives an empty, terminal-less digest', () => {
    expect(reduceBuildDigest([])).toEqual({ observations: [], executionFacts: 0, nodeTargets: [] })
  })

  test('terminal is the latest terminal fact, in-order overwrite, exactly reduceBuild', () => {
    const logs: ReturnType<typeof event>[][] = [
      // completed → aborted → completed
      [event('build.completed', 1), event('build.aborted', 2), event('build.completed', 3)],
      // aborted → completed (the abort cleanup saga's shape)
      [event('build.aborted', 1), event('build.completed', 2)],
      // completed → aborted (mid-cleanup)
      [event('build.completed', 1), event('build.aborted', 2)],
      // aborted alone
      [event('build.aborted', 1)],
      // completed alone
      [event('build.completed', 1)],
      // terminal surrounded by unrelated facts and later observations
      [
        event('runner.attached', 1),
        event('observation.recorded', 2),
        event('build.completed', 3),
        event('observation.recorded', 4),
      ],
    ]
    for (const log of logs) {
      const status = reduceBuild(fullLog(log)).status
      expect(reduceBuildDigest(log).terminal).toBe(
        status === 'done' ? 'done' : status === 'aborted' ? 'aborted' : undefined,
      )
    }
    // Explicit shape pins for the nontrivial orderings.
    expect(reduceBuildDigest(logs[0]!)).toEqual({
      executionFacts: 0,
      nodeTargets: [],
      observations: [],
      terminal: 'done',
      readinessChangeSeq: 3,
    })
    expect(reduceBuildDigest(logs[1]!)).toEqual({
      executionFacts: 0,
      nodeTargets: [],
      observations: [],
      terminal: 'done',
      readinessChangeSeq: 2,
    })
    expect(reduceBuildDigest(logs[2]!)).toEqual({
      executionFacts: 0,
      nodeTargets: [],
      observations: [],
      terminal: 'aborted',
      readinessChangeSeq: 2,
    })
    expect(reduceBuildDigest(logs[5]!)).toEqual({
      executionFacts: 0,
      nodeTargets: [],
      observations: [
        { seq: 2, ts: event('observation.recorded', 2).ts },
        { seq: 4, ts: event('observation.recorded', 4).ts },
      ],
      terminal: 'done',
      readinessChangeSeq: 3,
    })
  })

  test('observation seq/ts pairs are collected in log order, including after completion', () => {
    const first = event('observation.recorded', 3)
    const second = event('observation.recorded', 7)
    const third = event('observation.recorded', 9)
    expect(reduceBuildDigest([first, event('build.completed', 4), second, third])).toEqual({
      executionFacts: 0,
      nodeTargets: [],
      observations: [
        { seq: 3, ts: first.ts },
        { seq: 7, ts: second.ts },
        { seq: 9, ts: third.ts },
      ],
      terminal: 'done',
      readinessChangeSeq: 4,
    })
  })

  test('merged is the latest pr.merged ts, in-order overwrite, absent without one', () => {
    expect(reduceBuildDigest([event('build.completed', 1)])).toEqual({
      executionFacts: 0,
      nodeTargets: [],
      observations: [],
      terminal: 'done',
      readinessChangeSeq: 1,
    })
    const first = event('pr.merged', 2, '2026-07-15T12:00:01.000Z')
    const second = event('pr.merged', 5, '2026-07-15T12:00:05.000Z')
    // Multiple merges: the log's latest wins (in-order overwrite, the
    // terminal-fact pattern).
    expect(reduceBuildDigest([event('observation.recorded', 1), first, second])).toEqual({
      executionFacts: 0,
      nodeTargets: [],
      observations: [{ seq: 1, ts: event('observation.recorded', 1).ts }],
      merged: second.ts,
      readinessChangeSeq: 5,
    })
    // A single merge carries its own ts.
    expect(reduceBuildDigest([first])).toEqual({
      executionFacts: 0,
      nodeTargets: [],
      observations: [],
      merged: first.ts,
      readinessChangeSeq: 2,
    })
    // Interleaved with terminal facts, both overwrite independently.
    expect(
      reduceBuildDigest([
        event('pr.merged', 1, '2026-07-15T12:00:01.000Z'),
        event('build.aborted', 2),
        event('pr.merged', 3, '2026-07-15T12:00:03.000Z'),
        event('build.completed', 4),
      ]),
    ).toEqual({
      executionFacts: 0,
      nodeTargets: [],
      observations: [],
      merged: '2026-07-15T12:00:03.000Z',
      terminal: 'done',
      readinessChangeSeq: 4,
    })
  })
})

/** Full envelopes for the pending-work facts, with the digest-row projection
 * an adapter would ship, so both derivations run over the same log. */
function workLog(
  items: (
    | { type: 'execution.started' | 'execution.ended'; instance: string }
    | { type: 'pr-attachment.hosted' }
    | { type: 'pr-attachment.reclaimed'; hostedSeq: number }
  )[],
): { events: AbEvent[]; rows: DigestEventRow[] } {
  const events = items.map((item, index) => {
    const seq = index + 1
    const payload =
      item.type === 'execution.started'
        ? { provider: 'p', workspaceRef: 'w', instance: item.instance }
        : item.type === 'execution.ended'
          ? { instance: item.instance, workspaceRef: 'w', outcome: 'completed' }
          : item.type === 'pr-attachment.reclaimed'
            ? { hostedSeq: item.hostedSeq }
            : { designationSeq: 1, asset: {} }
    return {
      build: 'b',
      seq,
      ts: new Date(Date.parse('2026-07-15T12:00:00.000Z') + seq).toISOString(),
      actor: DISPATCHER,
      type: item.type,
      payload,
    } as AbEvent
  })
  const rows = items.map((item, index) => ({
    type: item.type,
    seq: index + 1,
    ts: events[index]!.ts,
    ...('instance' in item ? { instance: item.instance } : {}),
    ...(item.type === 'pr-attachment.reclaimed' ? { hostedSeq: item.hostedSeq } : {}),
  }))
  return { events, rows }
}

describe('reduceBuildDigest pending-work flags', () => {
  test('executionOpen follows openExecution over matched, mismatched, repeated, and reopened logs', () => {
    const logs = [
      [{ type: 'execution.started', instance: 'a' }],
      [
        { type: 'execution.started', instance: 'a' },
        { type: 'execution.ended', instance: 'a' },
      ],
      [
        { type: 'execution.started', instance: 'a' },
        { type: 'execution.ended', instance: 'other' },
      ],
      [
        { type: 'execution.ended', instance: 'a' },
        { type: 'execution.started', instance: 'a' },
      ],
      [
        { type: 'execution.started', instance: 'a' },
        { type: 'execution.ended', instance: 'a' },
        { type: 'execution.ended', instance: 'a' },
        { type: 'execution.started', instance: 'b' },
      ],
      [
        { type: 'execution.started', instance: 'a' },
        { type: 'execution.started', instance: 'b' },
        { type: 'execution.ended', instance: 'a' },
      ],
      [],
    ] as Parameters<typeof workLog>[0][]
    const open = logs.map((log) => {
      const { events, rows } = workLog(log)
      const digest = reduceBuildDigest(rows)
      expect(digest.executionOpen === true).toBe(openExecution(events) !== null)
      return digest.executionOpen === true
    })
    expect(open).toEqual([true, false, true, true, true, true, false])
  })

  test('reclaimPending follows pendingPrAttachmentReclaims over acked, unacked, backwards, and unknown acks', () => {
    const logs = [
      [{ type: 'pr-attachment.hosted' }],
      [{ type: 'pr-attachment.hosted' }, { type: 'pr-attachment.reclaimed', hostedSeq: 1 }],
      // Backwards ack: the reclaimed event precedes the hosted seq it names.
      [{ type: 'pr-attachment.reclaimed', hostedSeq: 2 }, { type: 'pr-attachment.hosted' }],
      // Unknown ack names a seq that is no hosted event.
      [{ type: 'pr-attachment.hosted' }, { type: 'pr-attachment.reclaimed', hostedSeq: 9 }],
      [
        { type: 'pr-attachment.hosted' },
        { type: 'pr-attachment.hosted' },
        { type: 'pr-attachment.reclaimed', hostedSeq: 2 },
      ],
      [],
    ] as Parameters<typeof workLog>[0][]
    const pending = logs.map((log) => {
      const { events, rows } = workLog(log)
      const digest = reduceBuildDigest(rows)
      expect(digest.reclaimPending === true).toBe(pendingPrAttachmentReclaims(events).length > 0)
      return digest.reclaimPending === true
    })
    expect(pending).toEqual([true, false, true, true, true, false])
  })

  test('rejectionsPending follows non-accepted settlements until their ticket moves', () => {
    const row = (
      type: 'attempt.settled' | 'attempt.ticket-rejected' | 'build.completed',
      seq: number,
      attemptProposal?: string,
      attemptOutcome?: DigestEventRow['attemptOutcome'],
    ): DigestEventRow => ({
      ...event(type, seq),
      ...(attemptProposal !== undefined ? { attemptProposal } : {}),
      ...(attemptOutcome !== undefined ? { attemptOutcome } : {}),
    })
    expect(reduceBuildDigest([row('attempt.settled', 1, 'a', 'accepted')]).rejectionsPending).toBe(
      undefined,
    )
    const settled = [
      row('attempt.settled', 1, 'a', 'declined'),
      row('attempt.settled', 2, 'b', 'stopped'),
    ]
    expect(reduceBuildDigest(settled).rejectionsPending).toBe(true)
    // Present on a completed node: a post-terminal duty.
    const done = [...settled, row('build.completed', 3)]
    expect(reduceBuildDigest(done)).toMatchObject({ terminal: 'done', rejectionsPending: true })
    const one = [...done, row('attempt.ticket-rejected', 4, 'a')]
    expect(reduceBuildDigest(one).rejectionsPending).toBe(true)
    const both = [...one, row('attempt.ticket-rejected', 5, 'b')]
    expect(reduceBuildDigest(both).rejectionsPending).toBeUndefined()
    // A duplicate settlement never re-arms a moved ticket twice.
    expect(
      reduceBuildDigest([
        ...settled.slice(0, 1),
        row('attempt.settled', 2, 'a', 'aborted'),
        row('attempt.ticket-rejected', 3, 'a'),
      ]).rejectionsPending,
    ).toBeUndefined()
  })

  test('neither flag is present for a log without those facts', () => {
    expect(reduceBuildDigest([event('build.completed', 1)])).toEqual({
      executionFacts: 0,
      nodeTargets: [],
      observations: [],
      terminal: 'done',
      readinessChangeSeq: 1,
    })
  })
})

describe('reduceBuildDigest node targets', () => {
  const row = (type: AbEvent['type'], seq: number, nodeTargets?: string[]): DigestEventRow => ({
    ...event(type, seq),
    ...(nodeTargets ? { nodeTargets } : {}),
  })

  test('a shape revision re-reduces saved digests under a different version', () => {
    const revised = { ...REDUCER_REVISIONS, 'buildDigest/shape/nodetarget': 'node targets' }
    expect(deriveReducerVersion({ identity: 'buildDigest', ledger: revised })).toBe(
      buildDigestReducer.version + 1,
    )
  })

  test('collects every named node as a sorted unique set that only grows', () => {
    const log = [
      row('build.created', 1, ['n2']),
      row('node.parent-requested', 2, ['n2', 'n1']),
      row('node.parent-accepted', 3, ['n2', 'n1']),
      row('node.parent-requested', 4, ['n1', 'n3']),
    ]
    expect(reduceBuildDigest(log).nodeTargets).toEqual(['n1', 'n2', 'n3'])
    expect(reduceBuildDigest([row('build.created', 1)]).nodeTargets).toEqual([])
  })

  test('digestNodeTargets fails typed on an answer without the field', () => {
    expect(digestNodeTargets({ slug: 'b', nodeTargets: ['n'] })).toEqual(['n'])
    expect(() => digestNodeTargets({ slug: 'old' })).toThrow(BuildDigestCapabilityError)
  })
})

describe('reduceBuildDigest ticket wait', () => {
  const tickets = [{ source: 'linear', id: 'AUT-2' }]
  const entered = (seq: number, id = 'w1', escalation = 'esc_w1'): DigestEventRow => ({
    ...event('wait.entered', seq),
    waitId: id,
    escalation,
    waitTickets: tickets,
  })
  const open = { id: 'w1', escalation: 'esc_w1', tickets }

  test('wait.entered opens it until a matching end, answer, or unresolvable raise', () => {
    const requested = event('wait.requested', 1)
    const enteredLog = [requested, entered(2)]
    expect(reduceBuildDigest(enteredLog).ticketWait).toEqual(open)
    expect(reduceBuildDigest(enteredLog).waitPending).toBeUndefined()
    const ended = [...enteredLog, { ...event('wait.ended', 3), waitId: 'w1' }]
    expect(reduceBuildDigest(ended).ticketWait).toBeUndefined()
    const answered = [...enteredLog, { ...event('escalation.answered', 3), escalation: 'esc_w1' }]
    expect(reduceBuildDigest(answered).ticketWait).toBeUndefined()
    const raised: DigestEventRow[] = [
      ...enteredLog,
      { ...event('escalation.raised', 3), policyCause: 'wait-unresolvable' },
    ]
    expect(reduceBuildDigest(raised).ticketWait).toBeUndefined()
  })

  test('unrelated answers, raises and ends keep it open', () => {
    const log: DigestEventRow[] = [
      event('wait.requested', 1),
      entered(2),
      { ...event('escalation.answered', 3), escalation: 'esc_other' },
      { ...event('wait.ended', 4), waitId: 'w0' },
      { ...event('escalation.raised', 5), policyCause: 'execution-no-progress' },
      event('escalation.raised', 6),
    ]
    expect(reduceBuildDigest(log).ticketWait).toEqual(open)
  })

  test('a later wait replaces an ended one', () => {
    const log: DigestEventRow[] = [
      entered(1),
      { ...event('wait.ended', 2), waitId: 'w1' },
      entered(3, 'w2', 'esc_w2'),
    ]
    expect(reduceBuildDigest(log).ticketWait).toEqual({ id: 'w2', escalation: 'esc_w2', tickets })
  })

  test('the registered value read projects only the ticket-wait fields it folds', () => {
    const adapt = REDUCERS.buildDigest!.valueRead as unknown as {
      adapt: (events: AbEvent[]) => unknown[]
    }
    const envelope = (seq: number, type: AbEvent['type'], payload: object) =>
      ({ build: 'b', seq, ts: event(type, seq).ts, actor: DISPATCHER, type, payload }) as AbEvent
    const rows = adapt.adapt([
      envelope(1, 'wait.entered', {
        id: 'w1',
        escalation: 'esc_w1',
        tickets,
        reason: 'r',
        question: 'q',
      }),
      envelope(2, 'escalation.raised', {
        id: 'esc_2',
        phase: 'plan',
        source: 'policy',
        policyCause: 'wait-unresolvable',
        question: 'q',
      }),
      envelope(3, 'escalation.answered', { id: 'esc_2', answer: 'a', resolution: 'guidance' }),
      envelope(4, 'wait.ended', { id: 'w1', cause: 'automatic', message: 'm' }),
    ])
    expect(rows).toEqual([
      { ...event('wait.entered', 1), waitId: 'w1', escalation: 'esc_w1', waitTickets: tickets },
      { ...event('escalation.raised', 2), policyCause: 'wait-unresolvable' },
      { ...event('escalation.answered', 3), escalation: 'esc_2' },
      { ...event('wait.ended', 4), waitId: 'w1' },
    ])
  })
})

describe('reduceBuildDigest priority (#1495)', () => {
  test('projects non-normal priority from build.created and build.priority-set and omits normal', () => {
    const adapt = REDUCERS.buildDigest!.valueRead as unknown as {
      adapt: (events: AbEvent[]) => DigestEventRow[]
    }
    const env = (seq: number, type: AbEvent['type'], payload: object) =>
      ({ build: 'b', seq, ts: event(type, seq).ts, actor: DISPATCHER, type, payload }) as AbEvent

    const base = { ticket: { source: 'file', id: 'T-1' }, repo: 'r', baseBranch: 'main' }
    const createdNormal = adapt.adapt([env(1, 'build.created', base)])
    expect(reduceBuildDigest(createdNormal).priority).toBeUndefined()

    const createdUrgent = adapt.adapt([env(1, 'build.created', { ...base, priority: 'urgent' })])
    expect(reduceBuildDigest(createdUrgent).priority).toBe('urgent')

    const createdHigh = adapt.adapt([env(1, 'build.created', { ...base, level: 'high' })])
    expect(reduceBuildDigest(createdHigh).priority).toBe('high')

    const changed = adapt.adapt([
      env(1, 'build.created', { ...base, priority: 'urgent' }),
      env(2, 'build.priority-set', { priority: 'normal', level: 'low' }),
      env(3, 'build.priority-set', { priority: 'normal' }),
      env(4, 'build.priority-set', { priority: 'normal', level: 'high' }),
    ])
    expect(reduceBuildDigest(changed.slice(0, 2)).priority).toBe('low')
    expect(reduceBuildDigest(changed.slice(0, 3)).priority).toBeUndefined()
    expect(reduceBuildDigest(changed).priority).toBe('high')
  })
})
