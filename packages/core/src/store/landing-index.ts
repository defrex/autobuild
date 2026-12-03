/**
 * The landing index's shared vocabulary (SPEC §7.2): the answer shape every
 * BuildStore adapter returns from `listLandings`, its query validation and
 * its remote body codec, and the landing revision's canonical form.
 *
 * Browser-safe: no `Buffer` and no Bun APIs, because the operator web app
 * bundles the store contract and the remote protocol.
 */
import { BuildFeedValidationError, parseChangePosition } from './build-feed'

/** The most keys one `listLandings` key query may carry, all arrays
 * together. Callers with more chunk their lookups. */
export const LANDING_QUERY_MAX_KEYS = 1000

/** One entry of `listLandings`. */
export interface LandingEntry {
  slug: string
  /** The build's merged SHA. */
  sha: string
  /** A confirmed node landing's recorded contribution identities; absent for
   * a leaf and on `unrecordedNodes` answers. */
  contribution?: string[]
}

/** Confirmed landings matching any key — by build slug, by merged SHA, or
 * transporting an identity — or the merged nodes whose contribution is not
 * recorded at their merged SHA. */
export type LandingQuery =
  | { slugs?: string[]; shas?: string[]; transports?: string[] }
  | { unrecordedNodes: true }

export type ResolvedLandingQuery =
  | { kind: 'keys'; slugs: string[]; shas: string[]; transports: string[] }
  | { kind: 'unrecordedNodes' }

const KEY_ARRAYS = ['slugs', 'shas', 'transports'] as const

const keys = (name: string, value: unknown): string[] => {
  if (value === undefined) return []
  if (!Array.isArray(value))
    throw new BuildFeedValidationError(`landing query ${name} must be an array of strings`)
  for (const key of value)
    if (typeof key !== 'string' || key.trim() === '')
      throw new BuildFeedValidationError(
        `landing query ${name} must hold nonblank strings, got ${JSON.stringify(key)}`,
      )
  return [...new Set(value as string[])].sort()
}

/** Validate a landing query. Key arrays are deduplicated and sorted; at least
 * one key and at most `LANDING_QUERY_MAX_KEYS` in total. A mixed form, an
 * unknown key or an invalid value rejects with `BuildFeedValidationError`. */
export function resolveLandingQuery(query: unknown): ResolvedLandingQuery {
  if (query === null || typeof query !== 'object' || Array.isArray(query))
    throw new BuildFeedValidationError('landing query must be an object')
  const entries = Object.entries(query).filter(([, value]) => value !== undefined)
  for (const [key] of entries)
    if (key !== 'unrecordedNodes' && !(KEY_ARRAYS as readonly string[]).includes(key))
      throw new BuildFeedValidationError(`unknown landing query key ${JSON.stringify(key)}`)
  const raw = query as Record<string, unknown>
  if (raw.unrecordedNodes !== undefined) {
    if (raw.unrecordedNodes !== true)
      throw new BuildFeedValidationError(
        `landing query unrecordedNodes must be true, got ${JSON.stringify(raw.unrecordedNodes)}`,
      )
    if (entries.length > 1)
      throw new BuildFeedValidationError('landing query unrecordedNodes takes no keys')
    return { kind: 'unrecordedNodes' }
  }
  const slugs = keys('slugs', raw.slugs)
  const shas = keys('shas', raw.shas)
  const transports = keys('transports', raw.transports)
  const total = slugs.length + shas.length + transports.length
  if (total === 0) throw new BuildFeedValidationError('landing query needs at least one key')
  if (total > LANDING_QUERY_MAX_KEYS)
    throw new BuildFeedValidationError(
      `landing query carries ${total} keys, more than ${LANDING_QUERY_MAX_KEYS}`,
    )
  return { kind: 'keys', slugs, shas, transports }
}

/** The remote POST body for a resolved query. */
export function landingQueryBody(query: ResolvedLandingQuery): LandingQuery {
  return query.kind === 'unrecordedNodes'
    ? { unrecordedNodes: true }
    : { slugs: query.slugs, shas: query.shas, transports: query.transports }
}

/** Parse a landing revision: a canonical unsigned decimal. */
export function parseLandingRevision(value: unknown): string {
  parseChangePosition(value)
  return value as string
}

/** Rebuild an entry field by field, so no extra member ever crosses. */
export function landingEntry(entry: LandingEntry): LandingEntry {
  return {
    slug: entry.slug,
    sha: entry.sha,
    ...(entry.contribution !== undefined ? { contribution: [...entry.contribution] } : {}),
  }
}

const bySlug = (a: LandingEntry, b: LandingEntry) =>
  a.slug < b.slug ? -1 : a.slug > b.slug ? 1 : 0

/** Deduplicate by slug and order by slug, the answer order every adapter
 * returns. */
export function orderLandings(entries: Iterable<LandingEntry>): LandingEntry[] {
  const unique = new Map<string, LandingEntry>()
  for (const entry of entries) if (!unique.has(entry.slug)) unique.set(entry.slug, entry)
  return [...unique.values()].sort(bySlug)
}
