/**
 * The landing index's per-build projection (SPEC §7.2): the merge, terminal,
 * PR-closure and node-contribution facts that decide whether a build is a
 * confirmed landing, folded from its events with O(1) work per event. The
 * memory store folds it live; the SQLite and Postgres stores keep the same
 * facts with triggers and use this fold for their one-time backfill. The
 * rule is `confirmedLandings` (`kernel/change-presence.ts`) over the build
 * digest's fold, which a parity unit test holds this fold to.
 *
 * Deliberately light, like `dispatch-facts.ts`: no event catalog and no
 * reducer module, because the SQLite store builds its trigger DDL at load.
 */
import type { LandingEntry } from './landing-index'

/** Event types the landing fold reads: the backfills select exactly these. */
export const LANDING_FACT_EVENT_TYPES = [
  'build.created',
  'pr.merged',
  'pr.closed',
  'build.completed',
  'build.aborted',
  'node.contribution-recorded',
] as const

export interface LandingFacts {
  node: boolean
  /** The latest `pr.merged` SHA; null before any or for an empty one. */
  mergedSha: string | null
  /** The latest terminal fact is `build.aborted`. */
  aborted: boolean
  /** A `pr.closed` was ever recorded. */
  prClosed: boolean
  /** The latest `node.contribution-recorded` landing and identities. */
  contributionLanding: string | null
  contribution: string[] | null
}

export function initialLandingFacts(): LandingFacts {
  return {
    node: false,
    mergedSha: null,
    aborted: false,
    prClosed: false,
    contributionLanding: null,
    contribution: null,
  }
}

const field = (payload: unknown, key: string): unknown =>
  payload !== null && typeof payload === 'object'
    ? (payload as Record<string, unknown>)[key]
    : undefined

const text = (value: unknown): string | null =>
  typeof value === 'string' && value !== '' ? value : null

/** Fold one event; answers whether it was a landing fact. */
export function foldLandingEvent(
  facts: LandingFacts,
  event: { type: string; payload: unknown },
): boolean {
  switch (event.type) {
    case 'build.created':
      facts.node = field(event.payload, 'kind') === 'node'
      return true
    case 'pr.merged':
      facts.mergedSha = text(field(event.payload, 'sha'))
      return true
    case 'pr.closed':
      facts.prClosed = true
      return true
    case 'build.completed':
      facts.aborted = false
      return true
    case 'build.aborted':
      facts.aborted = true
      return true
    case 'node.contribution-recorded': {
      const identities = field(event.payload, 'identities')
      facts.contributionLanding = text(field(event.payload, 'landing'))
      facts.contribution = Array.isArray(identities)
        ? identities.filter((id): id is string => typeof id === 'string')
        : []
      return true
    }
    default:
      return false
  }
}

/** The build's confirmed landing, or undefined: merged, its latest terminal
 * fact not an abort, its PR never closed, and a node only once its
 * contribution is recorded at its merged SHA. */
export function confirmedLanding(slug: string, facts: LandingFacts): LandingEntry | undefined {
  if (facts.mergedSha === null || facts.aborted || facts.prClosed) return undefined
  if (!facts.node) return { slug, sha: facts.mergedSha }
  if (facts.contributionLanding !== facts.mergedSha) return undefined
  return { slug, sha: facts.mergedSha, contribution: [...(facts.contribution ?? [])] }
}

/** A merged node whose contribution is not recorded at its merged SHA. */
export function unrecordedNode(facts: LandingFacts): boolean {
  return facts.node && facts.mergedSha !== null && facts.contributionLanding !== facts.mergedSha
}

/** The identities a landing transports: a node's contribution, a leaf's own
 * build identity. */
export function transportedBy(landing: LandingEntry): string[] {
  return [...new Set(landing.contribution ?? [`build:${landing.slug}`])]
}

/** Whether two confirmed-landing answers differ (the revision rule). */
export function landingChanged(
  previous: LandingEntry | undefined,
  next: LandingEntry | undefined,
): boolean {
  if (previous === undefined || next === undefined) return previous !== next
  return (
    previous.sha !== next.sha ||
    JSON.stringify(previous.contribution ?? null) !== JSON.stringify(next.contribution ?? null)
  )
}
