import { expect, test } from 'bun:test'
import type { AbEvent } from '../events/catalog'
import { DISPATCHER } from '../events/envelope'
import { confirmedLandings } from '../kernel/change-presence'
import { REDUCERS } from '../kernel/reducer-registry'
import { reduceBuildDigest, type DigestEvent } from './digest'
import {
  confirmedLanding,
  foldLandingEvent,
  initialLandingFacts,
  unrecordedNode,
} from './landing-facts'
import type { BuildRecord } from './types'

const SHA = (char: string) => char.repeat(40)
const adapt = (
  REDUCERS.buildDigest!.valueRead as unknown as {
    adapt: (events: AbEvent[]) => DigestEvent[]
  }
).adapt

type Fact = [AbEvent['type'], object]
const created = (kind: 'work' | 'node'): Fact => [
  'build.created',
  { repo: 'r', baseBranch: 'main', ticket: { source: 'file', id: 'T' }, kind },
]
const merged = (sha: string): Fact => ['pr.merged', { sha }]
const contribution = (landing: string, identities: string[]): Fact => [
  'node.contribution-recorded',
  { landing, head: SHA('e'), base: SHA('f'), identities },
]
const aborted: Fact = ['build.aborted', {}]
const completed: Fact = ['build.completed', { outcome: 'merged' }]
const closed: Fact = ['pr.closed', {}]

// The index rule must never drift from `confirmedLandings` over the build
// digest's fold, which the presence code consumed before the index existed.
test('the landing fold confirms exactly what confirmedLandings confirms from the digest', () => {
  const histories: Record<string, Fact[]> = {
    leaf: [created('work'), merged(SHA('1'))],
    'leaf-unmerged': [created('work')],
    'abort-after-merge': [created('work'), merged(SHA('1')), aborted],
    'complete-after-abort': [created('work'), merged(SHA('1')), aborted, completed],
    'pr-closed': [created('work'), merged(SHA('1')), closed, completed],
    'node-unrecorded': [created('node'), merged(SHA('1'))],
    'node-recorded': [created('node'), merged(SHA('1')), contribution(SHA('1'), ['build:a'])],
    'node-elsewhere': [created('node'), merged(SHA('1')), contribution(SHA('2'), ['build:a'])],
    'node-before-merge': [created('node'), contribution(SHA('1'), []), merged(SHA('1'))],
    'node-remerged': [
      created('node'),
      merged(SHA('1')),
      contribution(SHA('1'), ['build:a']),
      merged(SHA('2')),
    ],
    'leaf-remerged': [created('work'), merged(SHA('1')), merged(SHA('2'))],
    kindless: [
      ['build.created', { repo: 'r', baseBranch: 'main', ticket: { source: 'file', id: 'T' } }],
      merged(SHA('1')),
    ],
  }
  for (const [slug, history] of Object.entries(histories)) {
    const events = history.map(
      ([type, payload], index) =>
        ({
          build: slug,
          seq: index + 1,
          ts: '2026-12-01T00:00:00.000Z',
          actor: DISPATCHER,
          type,
          payload,
        }) as AbEvent,
    )
    const facts = initialLandingFacts()
    for (const event of events) foldLandingEvent(facts, event)
    const digest = { slug, ...reduceBuildDigest(adapt(events)) }
    const record = { slug } as BuildRecord
    expect({ slug, landing: confirmedLanding(slug, facts) }).toEqual({
      slug,
      landing: confirmedLandings([{ record, digest }])[0],
    })
    // The recovery candidates: merged nodes not recorded at their merge.
    expect({ slug, unrecorded: unrecordedNode(facts) }).toEqual({
      slug,
      unrecorded:
        digest.kind === 'node' &&
        !!digest.mergedSha &&
        digest.nodeContribution?.landing !== digest.mergedSha,
    })
  }
})
