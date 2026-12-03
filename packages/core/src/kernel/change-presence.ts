import { createHash } from 'node:crypto'
import type { TicketRef } from '../ontology'
import type { BuildRecord, BuildDigest, BuildStore } from '../store/types'
import { LANDING_QUERY_MAX_KEYS } from '../store/landing-index'
import type { CurrentBuildFacts } from '../store/reduced-reads'
import type { BuildState } from './reducer'
import type { NodeGit } from './node-restack'
import { history } from './node-restack'
import { buildTrailers } from './build-identity'

export type ChangeIdentity = `build:${string}` | `foreign:${string}`
export const normalizeIdentities = (ids: Iterable<ChangeIdentity>): ChangeIdentity[] =>
  [...new Set(ids)].sort()
export interface PresenceBuild {
  record: BuildRecord
  digest: BuildDigest
}
/** A tied newest generation is an error, never an invitation to fall back. */
export function blockerBuild(
  entries: PresenceBuild[],
  source: string,
  id: string,
  identity: (ref: TicketRef, build?: string) => string = (ref) =>
    JSON.stringify([ref.source, ref.id]),
): PresenceBuild | string | undefined {
  const generations = entries
    .filter(
      ({ record }) =>
        record.ticket && identity(record.ticket, record.slug) === identity({ source, id }),
    )
    .sort(
      (a, b) =>
        b.record.createdAt.localeCompare(a.record.createdAt) ||
        b.record.slug.localeCompare(a.record.slug),
    )
  if (generations[0] && generations[1]?.record.createdAt === generations[0].record.createdAt)
    return `blocker ${id} has ambiguous build generations at ${generations[0].record.createdAt}`
  return generations[0]
}
export function missingChanges(
  required: readonly ChangeIdentity[],
  present: readonly string[],
): ChangeIdentity[] {
  const available = new Set(present)
  return required.filter((id) => !available.has(id))
}

export function originalForeign(sha: string, aliases: Map<string, string>): string {
  const seen = new Set<string>()
  while (aliases.has(sha) && aliases.get(sha) !== sha) {
    if (seen.has(sha)) throw new Error('cyclic foreign identity evidence')
    seen.add(sha)
    sha = aliases.get(sha)!
  }
  return sha
}

export interface LandingEvidence {
  slug: string
  sha: string
  /** A node landing transports its completed owned contribution. */
  contribution?: ChangeIdentity[]
}
/** Stable identities and confirmed foreign replay aliases survive node rewrites.
 * Expand transported contributions transitively, including older manifests
 * that retained a nested node identity rather than its leaf identities. */
function expandLandings(
  identities: ChangeIdentity[],
  proofs: ChangeIdentity[],
  landings: LandingEvidence[],
): ChangeIdentity[] {
  const byIdentity = new Map<ChangeIdentity, LandingEvidence[]>()
  for (const landing of landings) {
    for (const key of [`build:${landing.slug}`, `foreign:${landing.sha}`] as ChangeIdentity[]) {
      const proofs = byIdentity.get(key) ?? []
      proofs.push(landing)
      byIdentity.set(key, proofs)
    }
  }
  const result = new Set(identities)
  const visited = new Set<ChangeIdentity>()
  const pending = [...identities, ...proofs]
  while (pending.length) {
    const identity = pending.pop()!
    if (visited.has(identity)) continue
    visited.add(identity)
    for (const landing of byIdentity.get(identity) ?? []) {
      const transported = landing.contribution ?? [`build:${landing.slug}` as const]
      for (const item of transported) {
        result.add(item)
        pending.push(item)
      }
    }
  }
  return normalizeIdentities(result)
}

/** Exact Git ancestry plus confirmed landing facts handles trailerless squash
 * commits. No optimistic writer intent or source lifecycle is consulted. A
 * landing source answers with only the landings this head's history can
 * consult (`landingsFor`), which gives the same answer as every landing. */
export async function observePresence(
  git: NodeGit,
  head: string,
  landings: LandingEvidence[] | LandingSource,
  aliases = new Map<string, string>(),
  includeForeign = false,
): Promise<ChangeIdentity[]> {
  const witness = await presenceWitness(git, head)
  return projectPresence(
    witness,
    Array.isArray(landings)
      ? landings
      : await landingsFor(landings, witness, aliases, includeForeign),
    aliases,
    includeForeign,
  )
}

/** Confirmed landing evidence read by key, never listed whole. */
export interface LandingSource {
  /** The confirmed landings whose slug is in `slugs`, whose merged SHA is in
   * `shas`, or that transport an identity in `transports`. */
  lookup(query: {
    slugs?: string[]
    shas?: string[]
    transports?: string[]
  }): Promise<LandingEvidence[]>
}

export interface StoreLandingSource extends LandingSource {
  /** A landing the caller has just established and the store does not yet
   * confirm (a node's contribution recorded before its merge is). It wins
   * over the store's entry for the same slug for the rest of the operation. */
  add(landing: LandingEvidence): void
}

type LandingKeys = { slugs?: string[]; shas?: string[]; transports?: string[] }

const matchesKeys = (landing: LandingEvidence, keys: LandingKeys): boolean =>
  !!keys.slugs?.includes(landing.slug) ||
  !!keys.shas?.includes(landing.sha) ||
  (keys.transports !== undefined &&
    transportedBy(landing).some((id) => keys.transports!.includes(id)))

/**
 * The store's landing index for one operation: one transaction, or one
 * recovery call. Each key is read once and remembered for the operation's
 * life only, never per process or across passes; lookups are chunked at
 * `LANDING_QUERY_MAX_KEYS` and cost what their keys and matches cost.
 */
export function storeLandingSource(
  store: Pick<BuildStore, 'listLandings'>,
  repo: string,
): StoreLandingSource {
  const memo = {
    slugs: new Map<string, LandingEvidence[]>(),
    shas: new Map<string, LandingEvidence[]>(),
    transports: new Map<string, LandingEvidence[]>(),
  }
  const overlay = new Map<string, LandingEvidence>()
  const kinds = ['slugs', 'shas', 'transports'] as const
  return {
    add(landing) {
      overlay.set(landing.slug, landing)
    },
    async lookup(keys) {
      const missing = kinds.flatMap((kind) =>
        [...new Set(keys[kind] ?? [])]
          .filter((key) => !memo[kind].has(key))
          .map((key) => [kind, key] as const),
      )
      for (let start = 0; start < missing.length; start += LANDING_QUERY_MAX_KEYS) {
        const chunk = missing.slice(start, start + LANDING_QUERY_MAX_KEYS)
        const query: Record<(typeof kinds)[number], string[]> = {
          slugs: [],
          shas: [],
          transports: [],
        }
        for (const [kind, key] of chunk) query[kind].push(key)
        const found = (await store.listLandings(repo, query)).map(
          (entry): LandingEvidence => ({
            slug: entry.slug,
            sha: entry.sha,
            ...(entry.contribution !== undefined
              ? { contribution: entry.contribution as ChangeIdentity[] }
              : {}),
          }),
        )
        for (const [kind, key] of chunk)
          memo[kind].set(
            key,
            found.filter((landing) => matchesKeys(landing, { [kind]: [key] })),
          )
      }
      const answer = new Map<string, LandingEvidence>()
      for (const kind of kinds)
        for (const key of keys[kind] ?? [])
          for (const landing of memo[kind].get(key)!)
            if (!overlay.has(landing.slug)) answer.set(landing.slug, landing)
      for (const landing of overlay.values())
        if (matchesKeys(landing, keys)) answer.set(landing.slug, landing)
      return [...answer.values()]
    },
  }
}

/** Every confirmed landing `expandLandings` can consult from `seeds`: those
 * keyed (`build:<slug>`, `foreign:<sha>`) by a seed, then by each identity
 * they transport, to a fixpoint. One lookup per round. */
export async function forwardClosure(
  source: LandingSource,
  seeds: Iterable<ChangeIdentity>,
): Promise<LandingEvidence[]> {
  const visited = new Set<ChangeIdentity>()
  const found = new Map<string, LandingEvidence>()
  let frontier = [...seeds]
  while (frontier.length > 0) {
    const fresh = [...new Set(frontier)].filter((id) => !visited.has(id))
    if (fresh.length === 0) break
    for (const id of fresh) visited.add(id)
    const slugs = fresh.flatMap((id) => (id.startsWith('build:') ? [id.slice(6)] : []))
    const shas = fresh.flatMap((id) => (id.startsWith('foreign:') ? [id.slice(8)] : []))
    frontier = []
    for (const landing of await source.lookup({ slugs, shas })) {
      if (found.has(landing.slug)) continue
      found.set(landing.slug, landing)
      frontier.push(...transportedBy(landing))
    }
  }
  return [...found.values()]
}

/** Reverse transport fixpoint, with one indexed lookup per round. */
export async function reverseClosure(
  source: LandingSource,
  seeds: Iterable<ChangeIdentity>,
): Promise<LandingEvidence[]> {
  const visited = new Set<ChangeIdentity>()
  const found = new Map<string, LandingEvidence>()
  let frontier = [...seeds]
  while (frontier.length > 0) {
    const fresh = [...new Set(frontier)].filter((id) => !visited.has(id))
    if (fresh.length === 0) break
    for (const id of fresh) visited.add(id)
    frontier = []
    for (const landing of await source.lookup({ transports: fresh })) {
      if (found.has(landing.slug)) continue
      found.set(landing.slug, landing)
      frontier.push(`build:${landing.slug}`, `foreign:${landing.sha}`)
    }
  }
  return [...found.values()]
}

/** Evidence for validating old probes and answering the current questions.
 * Validation needs the reverse fixpoint of every stored question; projection
 * additionally follows each probe's positive proofs forward. */
export async function probeLandings(
  source: LandingSource,
  questions: Iterable<ChangeIdentity>,
  probes: readonly PresenceProbe[],
  aliases: Map<string, string>,
): Promise<LandingEvidence[]> {
  const found = new Map(
    (await reverseClosure(source, [...questions, ...probes.flatMap((p) => p.questions)])).map(
      (landing) => [landing.slug, landing],
    ),
  )
  for (const probe of probes)
    for (const landing of await landingsFor(
      source,
      {
        version: 1,
        commits: probe.reachable,
        identities: probe.trailers,
      },
      aliases,
      false,
    ))
      found.set(landing.slug, landing)
  return [...found.values()]
}

/**
 * The confirmed landings `projectPresence(witness, …)` can consult, so that
 * projecting over them answers exactly as projecting over every confirmed
 * landing. `expandLandings` only reads landings keyed by an identity it
 * visits, and its visits start from the witness's trailers and every
 * commit's two foreign proofs: the forward closure of those seeds holds every
 * such landing. Without `includeForeign`, `relevantForeign` is only tested
 * for each commit's original foreign identity, so the landings transporting
 * those identities are added too. Every member is a real confirmed landing,
 * so the extra ones change nothing.
 */
export async function landingsFor(
  source: LandingSource,
  witness: PresenceWitness,
  aliases: Map<string, string>,
  includeForeign: boolean,
): Promise<LandingEvidence[]> {
  const seeds: ChangeIdentity[] = [...witness.identities]
  const tested = new Set<ChangeIdentity>()
  for (const sha of witness.commits) {
    const foreign: ChangeIdentity = `foreign:${originalForeign(sha, aliases)}`
    seeds.push(foreign, `foreign:${sha}`)
    if (!aliases.has(sha)) tested.add(foreign)
  }
  const landings = new Map(
    (await forwardClosure(source, seeds)).map((landing) => [landing.slug, landing]),
  )
  if (!includeForeign && tested.size > 0)
    for (const landing of await source.lookup({ transports: [...tested] }))
      if (!landings.has(landing.slug)) landings.set(landing.slug, landing)
  return [...landings.values()]
}

/** Full reachable history of a sampled head. In-memory only: it is the
 * compaction source for a {@link PresenceProbe} and is never persisted. Older
 * observations may still carry one as historical evidence. */
export interface PresenceWitness {
  version: 1
  commits: string[]
  identities: `build:${string}`[]
}

export async function presenceWitness(git: NodeGit, head: string): Promise<PresenceWitness> {
  const commits = await history(git, [head])
  return {
    version: 1,
    commits: [...new Set(commits.map((commit) => commit.sha))].sort(),
    identities: [
      ...new Set(
        commits.flatMap((commit) =>
          buildTrailers(commit.message).map((slug) => `build:${slug}` as const),
        ),
      ),
    ].sort(),
  }
}

/** Durable, query-scoped presence evidence for one sampled head. It records
 * only the SHAs and direct trailers in the reverse proof closure of
 * `questions`, so its size never depends on the destination's reachable
 * commit count, unrelated landings, or repository history. */
export interface PresenceProbe {
  version: 1
  /** Sorted unique identities this observation answers. */
  questions: ChangeIdentity[]
  /** Sorted unique SHAs whose reachability from head was tested. */
  commits: string[]
  /** Sorted subset of `commits` reachable from head. */
  reachable: string[]
  /** Sorted build identities whose direct trailer was tested. */
  builds: `build:${string}`[]
  /** Sorted subset of `builds` found as trailers in head's history. */
  trailers: `build:${string}`[]
}
export interface PresenceNeeds {
  commits: string[]
  builds: `build:${string}`[]
}

function transportedBy(landing: LandingEvidence): ChangeIdentity[] {
  return landing.contribution ?? [`build:${landing.slug}`]
}

/** The reverse proof closure of `query`: every SHA and direct trailer whose
 * reachability could derive a queried identity. A landing enters only when it
 * transports a closure identity, and contributes only its own two keys. */
export function presenceNeeds(
  query: Iterable<ChangeIdentity>,
  landings: LandingEvidence[],
  aliases: Map<string, string>,
): PresenceNeeds {
  const transporters = new Map<ChangeIdentity, LandingEvidence[]>()
  for (const landing of landings)
    for (const item of new Set(transportedBy(landing))) {
      const entries = transporters.get(item) ?? []
      entries.push(landing)
      transporters.set(item, entries)
    }
  const keysOf = new Map<string, string[]>()
  for (const key of aliases.keys()) {
    const original = originalForeign(key, aliases)
    const keys = keysOf.get(original) ?? []
    keys.push(key)
    keysOf.set(original, keys)
  }
  const commits = new Set<string>()
  const builds = new Set<`build:${string}`>()
  const visited = new Set<ChangeIdentity>()
  const pending = [...query]
  while (pending.length) {
    const identity = pending.pop()!
    if (visited.has(identity)) continue
    visited.add(identity)
    if (identity.startsWith('build:')) builds.add(identity as `build:${string}`)
    else {
      const sha = identity.slice('foreign:'.length)
      commits.add(sha)
      for (const key of keysOf.get(sha) ?? []) commits.add(key)
    }
    for (const landing of transporters.get(identity) ?? [])
      pending.push(`build:${landing.slug}`, `foreign:${landing.sha}`)
  }
  return { commits: [...commits].sort(), builds: [...builds].sort() }
}

export function covers(probe: PresenceProbe, needs: PresenceNeeds): boolean {
  const commits = new Set(probe.commits)
  const builds = new Set(probe.builds)
  return (
    needs.commits.every((sha) => commits.has(sha)) && needs.builds.every((id) => builds.has(id))
  )
}

/** Whether a stored probe can answer `query` under the current landings. The
 * needs of every stored question must be covered, because the persisted
 * answers are recomputed for all of them. */
export function answers(
  probe: PresenceProbe,
  query: Iterable<ChangeIdentity>,
  landings: LandingEvidence[],
  aliases: Map<string, string>,
): boolean {
  const questions = new Set(probe.questions)
  for (const id of query) if (!questions.has(id)) return false
  return covers(probe, presenceNeeds(probe.questions, landings, aliases))
}

export function compactProbe(
  witness: PresenceWitness,
  questions: Iterable<ChangeIdentity>,
  landings: LandingEvidence[],
  aliases: Map<string, string>,
): PresenceProbe {
  const normalized = normalizeIdentities(questions)
  const needs = presenceNeeds(normalized, landings, aliases)
  const reachable = new Set(witness.commits)
  const trailers = new Set(witness.identities)
  return {
    version: 1,
    questions: normalized,
    commits: needs.commits,
    reachable: needs.commits.filter((sha) => reachable.has(sha)),
    builds: needs.builds,
    trailers: needs.builds.filter((id) => trailers.has(id)),
  }
}

/** Presence answers for only the probe's questions. The unrestricted
 * expansion is local: it is never returned, persisted, or hashed. */
export function projectProbe(
  probe: PresenceProbe,
  landings: LandingEvidence[],
  aliases = new Map<string, string>(),
): ChangeIdentity[] {
  const present = new Set(
    projectPresence(
      { version: 1, commits: probe.reachable, identities: probe.trailers },
      landings,
      aliases,
    ),
  )
  return normalizeIdentities(probe.questions.filter((id) => present.has(id)))
}

export function probeEvidence(probe: PresenceProbe, identities: ChangeIdentity[]): string {
  const sorted = <T extends string>(items: Iterable<T>) => [...new Set(items)].sort()
  return `presence-v4:${createHash('sha256')
    .update(
      JSON.stringify([
        probe.version,
        sorted(probe.questions),
        sorted(probe.commits),
        sorted(probe.reachable),
        sorted(probe.builds),
        sorted(probe.trailers),
        sorted(identities),
      ]),
    )
    .digest('hex')}`
}

export function projectPresence(
  witness: PresenceWitness,
  landings: LandingEvidence[],
  aliases = new Map<string, string>(),
  includeForeign = false,
): ChangeIdentity[] {
  const proofs: ChangeIdentity[] = []
  const result: ChangeIdentity[] = [...witness.identities]
  const relevantForeign = new Set(
    landings
      .flatMap((landing) => landing.contribution ?? [])
      .filter((id) => id.startsWith('foreign:')),
  )
  for (const sha of witness.commits) {
    const foreign: ChangeIdentity = `foreign:${originalForeign(sha, aliases)}`
    proofs.push(foreign, `foreign:${sha}`)
    if (includeForeign || aliases.has(sha) || relevantForeign.has(foreign)) result.push(foreign)
  }
  return expandLandings(result, proofs, landings)
}

/** Only aliases belonging to this destination's accepted ancestry are relevant. */
export function destinationAliases(
  inputs: PresenceInputs,
  destination?: string,
): Map<string, string> {
  const aliases = new Map<string, string>()
  const seen = new Set<string>()
  while (destination) {
    if (seen.has(destination)) throw new Error('cyclic destination ancestry')
    seen.add(destination)
    const state = inputs.states.get(destination)
    if (!state) throw new Error('missing destination ancestry')
    for (const [sha, original] of Object.entries(state.nodeRestack?.foreignAliases ?? {}))
      aliases.set(sha, original)
    destination = state.target?.build
  }
  return aliases
}

/** Reconstruct a historical node contribution only from its retained source
 * range. The caller must establish the source head and confirmed landing. */
export async function ownedContribution(
  git: NodeGit,
  base: string,
  head: string,
  landings: LandingEvidence[] | LandingSource,
  aliases: Map<string, string>,
): Promise<ChangeIdentity[]> {
  const check = await git.exec(['git', 'merge-base', '--is-ancestor', base, head], {
    cwd: git.workspacePath,
  })
  if (check.exitCode !== 0) throw new Error('cannot establish node contribution boundary')
  const commits = await history(git, [`${base}..${head}`], ['--first-parent'])
  const proofs: ChangeIdentity[] = []
  const result: ChangeIdentity[] = []
  for (const commit of commits) {
    const trailers = buildTrailers(commit.message)
    if (trailers.length > 1) throw new Error('ambiguous node contribution identity')
    if (trailers.length === 1) result.push(`build:${trailers[0]!}`)
    else result.push(`foreign:${originalForeign(commit.sha, aliases)}`)
    proofs.push(`foreign:${commit.sha}`, `foreign:${originalForeign(commit.sha, aliases)}`)
  }
  return expandLandings(
    result,
    proofs,
    Array.isArray(landings) ? landings : await forwardClosure(landings, [...result, ...proofs]),
  )
}

export interface PresenceInputs {
  entries: PresenceBuild[]
  states: Map<string, BuildState>
  aliases: Map<string, string>
  landings: LandingEvidence[]
  /** Optional indexed evidence source for a claim preflight. */
  landingSource?: LandingSource
}
/** Read full state only for the destinations whose histories are inspected.
 * Confirmed landing/contribution evidence comes from the batched digest read. */
export async function presenceInputs(
  store: { buildFacts(slug: string): Promise<CurrentBuildFacts> },
  entries: PresenceBuild[],
  destinations: Iterable<string> = [],
  landings = confirmedLandings(entries),
): Promise<PresenceInputs> {
  return { entries, ...(await presenceAncestry(store, destinations)), landings }
}

/** The destinations' states and their target ancestry, and the foreign
 * aliases those carry: one facts read per build on the ancestry. */
export async function presenceAncestry(
  store: { buildFacts(slug: string): Promise<CurrentBuildFacts> },
  destinations: Iterable<string>,
): Promise<Pick<PresenceInputs, 'states' | 'aliases'>> {
  const states = new Map<string, BuildState>()
  const aliases = new Map<string, string>()
  const pending = [...destinations]
  while (pending.length) {
    const slug = pending.pop()!
    if (states.has(slug)) continue
    const state = (await store.buildFacts(slug)).state
    states.set(slug, state)
    for (const [sha, original] of Object.entries(state.nodeRestack?.foreignAliases ?? {}))
      aliases.set(sha, original)
    if (state.target) pending.push(state.target.build)
  }
  return { states, aliases }
}

/** The availability fingerprint's landing component: the repository landing
 * revision, one keyed read that moves exactly when a confirmed landing
 * changes. Shared by the dispatcher's shortcut and the node transaction. */
export async function landingRevisionKey(
  store: Pick<BuildStore, 'getRepoLandingRevision'>,
  repo: string,
): Promise<string> {
  return `landings:${await store.getRepoLandingRevision(repo)}`
}

/** Shared once per dispatcher tick from the existing batched digest read. */
export function confirmedLandings(entries: PresenceBuild[]): LandingEvidence[] {
  const landings: LandingEvidence[] = []
  for (const { record, digest } of entries) {
    if (!digest.mergedSha || digest.terminal === 'aborted' || digest.prClosed) continue
    if (digest.kind === 'node') {
      if (digest.nodeContribution?.landing === digest.mergedSha)
        landings.push({
          slug: record.slug,
          sha: digest.mergedSha,
          contribution: digest.nodeContribution.identities as ChangeIdentity[],
        })
    } else landings.push({ slug: record.slug, sha: digest.mergedSha })
  }
  return landings
}
