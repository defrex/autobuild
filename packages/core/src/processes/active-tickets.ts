/**
 * Active-ticket identity by bounded per-ticket lookups (#1520, RFC 0008
 * §5.3). Whether a ticket already has an active build is answered by the
 * work-build index's exact `{ticket}` query over a small candidate set of
 * stored refs, never by listing builds:
 *
 * 1. the ticket's own ref;
 * 2. its migration pre-images: every stored ref whose recorded migrations
 *    walk forward to it, chains included, plus a same-id probe per migrated
 *    source so an uncovered live claim sharing the id fails closed;
 * 3. its projected hosted aliases (`ticketStarts.identities`), each expanded
 *    through the same pre-images.
 *
 * Every hit is then checked with the forward predicate the pass-wide scan
 * used (`resolveTicketRef` under its catch policy, then `matchesTicket`), so
 * an extra probe can only add a query, never a wrong match. Completeness for
 * hosted aliases is the dispatcher's identity gate's job: a hosted build
 * whose identity is not projected yet makes admission wait.
 */
import type { TicketRef } from '../ontology'
import { resolveTicketRef, type TicketMigrations } from '../kernel/ticket-migrations'
import type { TicketStarts } from '../kernel/ticket-starts'
import { readPersistedBuildDigest } from '../store/reduced-reads'
import type { BuildDigest, BuildRecord, BuildStore } from '../store/types'

/** An active build's ticket ref, normalized through recorded migrations. */
export interface ActiveTicketRef {
  slug: string
  createdAt: string
  ref: TicketRef
}

export type TicketIdentities = TicketStarts['identities']

const refKey = (ref: TicketRef) => `${ref.source}\0${ref.id}`
const isHosted = (destination: string) => destination === 'hosted' || destination === 'database'

/** The stored refs that may resolve to a ref of the destination source: the
 * ref itself, its `database`/`hosted` compatibility alias, every reverse
 * mapping of a recorded migration (transitively, cycle-guarded), and a
 * same-id probe in each migrated-from source. Hosted ids match mapping
 * values case-insensitively. A superset is safe: hits are re-checked
 * forward. */
export function ticketPreimageIndex(
  migrations: TicketMigrations,
  destination: string,
): (ref: TicketRef) => TicketRef[] {
  const hosted = isHosted(destination)
  const walkDestination = destination === 'database' ? 'hosted' : destination
  const fold = (source: string, id: string) =>
    hosted && source === walkDestination ? id.toLowerCase() : id
  // {to, value} → its pre-images {from, key}; identity routes are never walked.
  const reverse = new Map<string, TicketRef[]>()
  const migrated = new Set<string>()
  for (const m of migrations.migrations) {
    if (m.from === m.to) continue
    migrated.add(m.from)
    for (const [from, to] of Object.entries(m.mapping)) {
      const target = refKey({ source: m.to, id: fold(m.to, to) })
      const list = reverse.get(target) ?? []
      list.push({ source: m.from, id: from })
      reverse.set(target, list)
    }
  }
  migrated.delete(walkDestination)
  return (ref) => {
    const out = new Map<string, TicketRef>()
    const add = (candidate: TicketRef) => out.set(refKey(candidate), candidate)
    const bases: TicketRef[] = hosted
      ? [
          { source: 'hosted', id: ref.id },
          { source: 'database', id: ref.id },
        ]
      : [{ source: ref.source, id: ref.id }]
    for (const base of bases) add(base)
    for (const source of migrated) add({ source, id: ref.id })
    const queue: TicketRef[] = [{ source: walkDestination, id: ref.id }]
    const visited = new Set<string>()
    while (queue.length > 0) {
      const current = queue.shift()!
      const key = refKey({ source: current.source, id: fold(current.source, current.id) })
      if (visited.has(key)) continue
      visited.add(key)
      for (const pre of reverse.get(key) ?? []) {
        add(pre)
        queue.push(pre)
      }
    }
    return [...out.values()]
  }
}

/** The projected aliases of a hosted ticket, by canonical id (lowercased). */
function aliasIndex(identities: TicketIdentities): Map<string, Set<string>> {
  const index = new Map<string, Set<string>>()
  for (const { recorded, canonical } of Object.values(identities)) {
    const key = canonical.toLowerCase()
    const set = index.get(key) ?? new Set<string>()
    set.add(recorded)
    index.set(key, set)
  }
  return index
}

/** Every stored ref a lookup for `ticket` queries: the closure of the ticket
 * id and its projected aliases under `preimages`, deduped. */
export function candidateRefs(
  ticket: TicketRef,
  identities: TicketIdentities,
  preimages: (ref: TicketRef) => TicketRef[],
  aliases: Map<string, Set<string>> = aliasIndex(identities),
): TicketRef[] {
  const ids = new Set([ticket.id])
  if (ticket.source === 'hosted')
    for (const alias of aliases.get(ticket.id.toLowerCase()) ?? []) ids.add(alias)
  const out = new Map<string, TicketRef>()
  for (const id of ids)
    for (const ref of preimages({ source: ticket.source, id })) out.set(refKey(ref), ref)
  return [...out.values()]
}

/** Whether a build whose resolved ref is `ref` embodies `requested`: by the
 * normalized recorded id, or, for hosted, by its projected canonical
 * identity. Hosted ids compare case-insensitively. */
export function matchesTicket(
  requested: TicketRef,
  ref: TicketRef,
  slug: string,
  identities: TicketIdentities,
): boolean {
  if (ref.source !== requested.source) return false
  const hosted = requested.source === 'hosted'
  const same = (a: string, b: string) => (hosted ? a.toLowerCase() === b.toLowerCase() : a === b)
  if (same(ref.id, requested.id)) return true
  const identity = identities[slug]
  return hosted && identity?.recorded === ref.id && same(identity.canonical, requested.id)
}

/** A live build's ticket ref resolved through recorded migrations. An
 * uncovered ref from a migrated-from source throws (record continuity with
 * `ab ticket migration record`); an unrelated source stays in its own
 * namespace. */
export function resolveActiveRef(
  migrations: TicketMigrations,
  stored: TicketRef,
  destination: string,
  slug: string,
): TicketRef {
  try {
    return resolveTicketRef(migrations, stored, destination, slug)
  } catch (error) {
    if (migrations.migrations.some((m) => m.from === stored.source && m.from !== m.to)) throw error
    return stored
  }
}

/** What the identity duty owes one build: `project` an open hosted build
 * whose identity is missing or stale, `release` a terminal build's entry,
 * or nothing. A build whose resolution throws is not hosted-resolving; the
 * lookup's probe fails closed for it instead. */
export function identityNeed(
  record: Pick<BuildRecord, 'slug' | 'ticket'>,
  digest: Pick<BuildDigest, 'terminal'> | undefined,
  identities: TicketIdentities,
  migrations: TicketMigrations,
  destination: string,
): { need: 'project'; ref: TicketRef } | { need: 'release' } | { need: 'none' } {
  const entry = identities[record.slug]
  if (digest === undefined || digest.terminal !== undefined)
    return entry !== undefined ? { need: 'release' } : { need: 'none' }
  if (record.ticket === undefined || !isHosted(destination)) return { need: 'none' }
  let ref: TicketRef
  try {
    ref = resolveActiveRef(migrations, record.ticket, destination, record.slug)
  } catch {
    return { need: 'none' }
  }
  if (ref.source !== 'hosted') return { need: 'none' }
  return entry?.recorded === ref.id ? { need: 'none' } : { need: 'project', ref }
}

export interface ActiveTicketLookupOptions {
  repo: string
  /** The configured ticket source's name. */
  destination: string
  migrations: TicketMigrations
  /** Durable identities plus any resolved in memory this pass. */
  identities: TicketIdentities
}

/**
 * Per-ticket active-build lookups for one stage invocation. Each candidate
 * ref costs one indexed `listWorkBuilds({ticket})`; each distinct open hit
 * one `getBuild` and one persisted digest read (zero event rows when
 * current). Memoized per instance, so a ticket asked twice costs nothing.
 */
export class ActiveTicketLookup {
  private readonly preimages: (ref: TicketRef) => TicketRef[]
  private readonly aliases: Map<string, Set<string>>
  private readonly queried = new Map<string, Promise<string[]>>()
  private readonly hits = new Map<string, Promise<ActiveTicketRef | undefined>>()
  private readonly found = new Map<string, Promise<ActiveTicketRef[]>>()

  constructor(
    private readonly store: Pick<BuildStore, 'listWorkBuilds' | 'getBuild' | 'getReducerValue'>,
    private readonly opts: ActiveTicketLookupOptions,
  ) {
    this.preimages = ticketPreimageIndex(opts.migrations, opts.destination)
    this.aliases = aliasIndex(opts.identities)
  }

  /** Every active build embodying `ticket`, oldest first (then by slug). */
  find(ticket: TicketRef): Promise<ActiveTicketRef[]> {
    const key = refKey(ticket)
    let pending = this.found.get(key)
    if (pending === undefined) {
      pending = this.findUncached(ticket)
      this.found.set(key, pending)
    }
    return pending
  }

  /** The `source:id` keys of the listed tickets that have an active build.
   * An empty list makes zero reads. */
  async activeKeys(tickets: readonly { ref: TicketRef }[]): Promise<Set<string>> {
    const keys = new Set<string>()
    for (const { ref } of tickets)
      if ((await this.find(ref)).length > 0) keys.add(`${ref.source}:${ref.id}`)
    return keys
  }

  private async findUncached(ticket: TicketRef): Promise<ActiveTicketRef[]> {
    const slugs = new Set<string>()
    for (const ref of candidateRefs(ticket, this.opts.identities, this.preimages, this.aliases))
      for (const slug of await this.query(ref)) slugs.add(slug)
    const matches: ActiveTicketRef[] = []
    for (const slug of slugs) {
      const hit = await this.hit(slug)
      if (hit !== undefined && matchesTicket(ticket, hit.ref, slug, this.opts.identities))
        matches.push(hit)
    }
    return matches.sort(
      (a, b) =>
        Date.parse(a.createdAt) - Date.parse(b.createdAt) ||
        (a.slug < b.slug ? -1 : a.slug > b.slug ? 1 : 0),
    )
  }

  private query(ref: TicketRef): Promise<string[]> {
    const key = refKey(ref)
    let pending = this.queried.get(key)
    if (pending === undefined) {
      pending = this.store
        .listWorkBuilds(this.opts.repo, { ticket: { source: ref.source, id: ref.id } })
        .then((builds) =>
          builds.filter(({ duties }) => duties.includes('open')).map(({ slug }) => slug),
        )
      this.queried.set(key, pending)
    }
    return pending
  }

  /** One open build's resolved ref; undefined when it is gone, terminal or
   * has no ticket. An uncovered migrated claim throws. */
  private hit(slug: string): Promise<ActiveTicketRef | undefined> {
    let pending = this.hits.get(slug)
    if (pending === undefined) {
      pending = (async () => {
        const record = await this.store.getBuild(slug)
        if (record === null || record.repo !== this.opts.repo || record.ticket === undefined)
          return undefined
        const { value: digest } = await readPersistedBuildDigest(this.store, slug)
        // Aborted builds in cleanup are excluded; deferred builds included.
        if (digest.terminal !== undefined) return undefined
        const ref = resolveActiveRef(
          this.opts.migrations,
          record.ticket,
          this.opts.destination,
          slug,
        )
        return { slug, createdAt: record.createdAt, ref }
      })()
      this.hits.set(slug, pending)
    }
    return pending
  }
}
