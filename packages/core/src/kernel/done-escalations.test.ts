import { describe, expect, test } from 'bun:test'
import type { AbEvent } from '../events/catalog'
import {
  doneEscalationEntryReducer as entryReducer,
  doneEscalationsRollup as rollup,
} from './done-escalations'
import { randomBuildLog } from './generators/build-log'
import { checkIncremental } from './incremental-contract'
import { reduceBuild } from './reducer'
import { REDUCERS, ROLLUPS } from './reducer-registry'

const NOW = new Date('2026-11-30T00:00:00.000Z')
type Actor = AbEvent['actor']
const KERNEL: Actor = { kind: 'kernel' }
const DISPATCHER: Actor = { kind: 'dispatcher' }
const HUMAN: Actor = { kind: 'human', user: 'op' }
const agent = (session: string): Actor => ({ kind: 'agent', role: 'r', session })
const SHA = 'a'.repeat(40)

type Write = [type: string, payload: Record<string, unknown>, actor?: Actor]
function log(...writes: Write[]): AbEvent[] {
  return [
    [
      'build.created',
      { ticket: { source: 'file', id: 'T-1', title: 't' }, repo: 'o/r', baseBranch: 'main' },
    ],
    ...writes,
  ].map(
    ([type, payload, actor], index) =>
      ({
        build: 'b',
        seq: index + 1,
        ts: new Date(Date.parse('2026-11-01T00:00:00.000Z') + index * 1000).toISOString(),
        actor: actor ?? KERNEL,
        type,
        payload,
      }) as AbEvent,
  )
}

const raised = (id: string, actor: Actor = KERNEL, extra: Record<string, unknown> = {}): Write => [
  'escalation.raised',
  {
    id,
    phase: 'implement',
    source: actor.kind === 'agent' ? 'agent' : 'policy',
    question: `q ${id}`,
    ...extra,
  },
  actor,
]
const answered = (id: string): Write => [
  'escalation.answered',
  { id, answer: 'a', resolution: 'retry' },
  HUMAN,
]
const completed: Write = ['build.completed', { outcome: 'merged' }]
const aborted: Write = ['build.aborted', {}]
const waitRequested = (id: string, session: string): Write => [
  'wait.requested',
  { id, phase: 'implement', round: 1, tickets: ['T-2'], reason: 'needs T-2' },
  agent(session),
]
const waitEntered = (id: string, escalation: string): Write => [
  'wait.entered',
  {
    id,
    escalation,
    tickets: [{ source: 'file', id: 'T-2', title: 'other' }],
    reason: 'needs T-2',
    question: 'waiting on T-2',
  },
  DISPATCHER,
]
const waitEnded = (id: string): Write => [
  'wait.ended',
  { id, cause: 'automatic', message: 'T-2 completed' },
  DISPATCHER,
]
const waitRefused = (id: string): Write => [
  'wait.refused',
  { id, cause: 'unknown-ticket', tickets: ['T-2'], message: 'no such ticket' },
  DISPATCHER,
]
const unresolvable = (id: string): Write => raised(id, KERNEL, { policyCause: 'wait-unresolvable' })
const janitorEscalated = (id: string): Write => [
  'build.janitor-escalated',
  {
    id,
    operation: 'PR check',
    message: 'forge unavailable',
    attempt: 3,
    firstFailureAt: '2026-01-01T00:00:00.000Z',
    question: 'Janitor PR check has failed.',
  },
  DISPATCHER,
]
const janitorRecovered: Write = ['build.janitor-recovered', {}, DISPATCHER]
const deferral = (id: string): Write => [
  'phase.deferral-escalated',
  {
    session: 's_x',
    phase: 'implement',
    round: 1,
    id,
    evidenceSeq: 1,
    question: 'deferred',
    refs: [],
  },
]
const verifyStarted = (step: string): Write => [
  'verify.started',
  { step, attempt: 1, baseSha: SHA, headSha: SHA },
]
const verifySession = (session: string, step: string): Write => [
  'session.started',
  { session, role: 'verify', runner: 'claude', phase: `verify:${step}`, round: 1 },
]
const verifyCancelled = (step: string): Write => [
  'verify.cancelled',
  { step, attempt: 1, baseSha: SHA, headSha: SHA, cause: { step: 'unit' } },
]

/** At every prefix the entry agrees with the build reducer, and folding in
 * pieces equals one fold. */
function parity(events: AbEvent[]): void {
  for (let k = 1; k <= events.length; k++) {
    const prefix = events.slice(0, k)
    const state = reduceBuild(prefix)
    const entry = entryReducer.reduce(prefix)
    expect(entry.open).toEqual(state.openEscalations.map((open) => open.id))
    expect(entry.terminal).toBe(
      state.status === 'done' || state.status === 'aborted' ? state.status : undefined,
    )
  }
  checkIncremental(entryReducer, events)
}

describe('doneEscalationEntry', () => {
  test('agrees with the build reducer on every opening and closing path', () => {
    const journals: Write[][] = [
      [raised('e1', agent('s1')), answered('e1'), raised('e2', agent('s1'))],
      // Completion while blocked, then a post-completion raise acknowledged.
      [raised('e1'), completed, raised('audit'), answered('e1'), answered('audit')],
      [completed, raised('audit'), raised('audit'), answered('audit')],
      // The first abort closes every open escalation, janitor ones included;
      // later aborts and post-abort raises close nothing (#1387).
      [raised('e1'), aborted, raised('e2')],
      [janitorEscalated('j1'), raised('e1'), aborted, janitorEscalated('j2'), janitorRecovered],
      [aborted, raised('e2'), aborted, ['build.completed', { outcome: 'abandoned' }]],
      [completed, raised('audit'), aborted],
      [raised('e1'), aborted, answered('e1'), raised('e1')],
      // Ticket waits: entered/ended, refused, unresolvable, answered.
      [waitRequested('w1', 's1'), waitEntered('w1', 'we1'), waitEnded('w1'), waitEnded('w1')],
      [waitRequested('w1', 's1'), waitRefused('w1'), waitEntered('w1', 'we1')],
      [waitRequested('w1', 's1'), waitEntered('w1', 'we1'), unresolvable('u1'), answered('u1')],
      [waitRequested('w1', 's1'), waitEntered('w1', 'we1'), answered('we1'), unresolvable('u1')],
      [
        [
          'wait.requested',
          { id: 'w1', phase: 'implement', round: 1, tickets: ['T-2'], reason: 'r' },
          HUMAN,
        ],
        waitEntered('w1', 'we1'),
      ],
      // Janitor escalations and recovery; a raise over a janitor id.
      [janitorEscalated('j1'), janitorEscalated('j1'), raised('e1'), janitorRecovered],
      [janitorEscalated('j1'), raised('j1'), janitorRecovered, completed],
      [raised('j1'), janitorEscalated('j1'), janitorRecovered],
      [deferral('d1'), raised('e1'), deferral('d1'), answered('d1')],
      // Verify supersession in both orders, and a completed member.
      [
        verifyStarted('unit'),
        verifySession('s_v', 'unit'),
        raised('v1', agent('s_v')),
        raised('o1'),
        verifyCancelled('unit'),
      ],
      [
        verifyStarted('unit'),
        verifySession('s_v', 'unit'),
        verifyCancelled('unit'),
        raised('v1', agent('s_v')),
      ],
      [
        verifyStarted('unit'),
        verifySession('s_v', 'unit'),
        [
          'verify.completed',
          { step: 'unit', attempt: 1, baseSha: SHA, headSha: SHA, outcome: 'pass' },
        ],
        verifyCancelled('unit'),
        raised('v1', agent('s_v')),
      ],
      [
        verifySession('s_v', 'unit'),
        verifyStarted('unit'),
        verifyCancelled('unit'),
        raised('v1', agent('s_v')),
      ],
      [
        waitRequested('w1', 's_v'),
        verifyStarted('unit'),
        verifySession('s_v', 'unit'),
        waitEntered('w1', 'we1'),
        verifyCancelled('unit'),
      ],
    ]
    for (const writes of journals) parity(log(...writes))
    for (const seed of [1, 2, 3, 4, 5, 6, 7, 8]) parity(randomBuildLog(seed, 60))
  })
})

describe('doneEscalations', () => {
  test('is registered over a registered build-scope reducer', () => {
    expect(ROLLUPS.doneEscalations).toBe(rollup)
    const entry = REDUCERS[rollup.buildReducer]!.valueRead
    expect('scope' in entry && entry.scope).toBe('build')
  })

  test('lists only done builds with an open escalation, by slug', () => {
    const contribution = (events: AbEvent[], slug: string) =>
      rollup.contribute(entryReducer.reduce(events), {}, NOW, slug)
    expect(contribution(log(raised('e1')), 'active')).toBeNull()
    expect(contribution(log(raised('e1'), aborted), 'aborted')).toBeNull()
    expect(contribution(log(completed), 'plain')).toBeNull()
    // Completion closes nothing, but the first abort closes every escalation
    // open then, a janitor one included. Escalations raised after it, by
    // abort or discard cleanup or later, stay listed until closed.
    const abandoned: Write = ['build.completed', { outcome: 'abandoned' }]
    const listed = (slug: string) => ({ slug, kind: 'work' as const })
    expect(contribution(log(raised('e1'), aborted, abandoned), 'abandoned')).toBeNull()
    expect(
      contribution(log(janitorEscalated('j1'), raised('e1'), aborted, abandoned), 'janitor'),
    ).toBeNull()
    expect(contribution(log(aborted, abandoned, raised('e1')), 'late')).toEqual(listed('late'))
    expect(contribution(log(aborted, raised('e2'), aborted, abandoned), 'retry')).toEqual(
      listed('retry'),
    )
    const cleanup = [raised('e1'), aborted, janitorEscalated('j2'), abandoned]
    expect(contribution(log(...cleanup), 'cleanup')).toEqual(listed('cleanup'))
    expect(contribution(log(...cleanup, janitorRecovered), 'recovered')).toBeNull()
    const discard: Write[] = [
      ['build.discard-requested', {}, HUMAN],
      janitorEscalated('j1'),
      ['build.completed', { outcome: 'discarded' }],
    ]
    expect(contribution(log(...discard), 'discard')).toEqual(listed('discard'))
    expect(contribution(log(...discard, janitorRecovered), 'discarded')).toBeNull()
    expect(contribution(log(completed, raised('a'), answered('a')), 'acked')).toBeNull()
    const acc = rollup.initial()
    const late = contribution(log(completed, raised('a')), 'z-late')!
    const early = contribution(log(raised('e1'), completed), 'a-early')!
    rollup.add(acc, late)
    rollup.add(acc, early)
    expect(rollup.finish(acc, {}, NOW, '7')).toEqual({
      position: '7',
      builds: [
        { slug: 'a-early', kind: 'work' },
        { slug: 'z-late', kind: 'work' },
      ],
    })
    rollup.subtract(acc, late)
    expect(rollup.finish(acc, {}, NOW, '8').builds).toEqual([{ slug: 'a-early', kind: 'work' }])
  })
})
