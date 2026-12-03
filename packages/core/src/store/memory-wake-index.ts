/**
 * The memory store's wake feed and work-build index (SPEC §7.2): the same
 * answers the SQL adapters keep with triggers, folded live at each write.
 *
 * A separate object rather than store methods, so the read-budget harness's
 * per-method call vectors on the store stay unchanged. Reads count every
 * entry they visit in the store's `feedReads.examined`; writes count every
 * pending, observation and index entry they touch in `maintenance.examined`,
 * which the write-budget harness reads to prove O(1) maintenance.
 */
import type { AbEvent } from '../events/catalog'
import { isWakeBuildEventType, isWakeRepositoryEventType } from '../events/wake'
import type { OptimizationState } from '../kernel/optimization'
import type { ChangedBuild } from './build-feed'
import {
  dueComponents,
  earliestDue,
  foldDispatchEvent,
  initialDispatchFacts,
  publishedShaOf,
  toWorkBuild,
  workDuties,
  type DispatchFacts,
} from './dispatch-facts'
import { foldOptimizationFacts, isOptimizationFoldType } from './dispatch-optimization'
import { resolveWorkBuildQuery, type WorkBuild, type WorkBuildQuery } from './wake-index'

interface WakeNode {
  slug: string
  position: bigint
  prev: WakeNode | null
  next: WakeNode | null
}

/** What a work build is currently indexed under, so a change can unindex it. */
interface Indexed {
  dueAt?: string
  prNumber?: number
  headSha?: string
  targetBranch?: string
  ownBranch?: string
  /** `source\0id`. */
  ticket?: string
  /** Whether the build is indexed under its published SHAs. */
  published?: boolean
}

const ticketKey = (source: string, id: string) => `${source}\0${id}`

interface BuildWake {
  slug: string
  repo: string
  facts: DispatchFacts
  wakePosition: bigint
  optimization?: OptimizationState
  /** Present while the build is a work build. */
  indexed?: Indexed
}

interface RepoWake {
  head: bigint
  nodes: Map<string, WakeNode>
  first: WakeNode | null
  last: WakeNode | null
  work: Set<string>
  /** Work builds with a due time, sorted by `(dueAt, slug)`. */
  due: { dueAt: string; slug: string }[]
  byPr: Map<number, Set<string>>
  bySha: Map<string, Set<string>>
  byBranch: Map<string, Set<string>>
  byOwnBranch: Map<string, Set<string>>
  byTicket: Map<string, Set<string>>
  byPublished: Map<string, Set<string>>
}

function dueIndex(order: RepoWake['due'], dueAt: string, slug: string): number {
  let low = 0
  let high = order.length
  while (low < high) {
    const middle = (low + high) >>> 1
    const entry = order[middle]!
    if (entry.dueAt < dueAt || (entry.dueAt === dueAt && entry.slug < slug)) low = middle + 1
    else high = middle
  }
  return low
}

function addTo<K>(map: Map<K, Set<string>>, key: K | undefined, slug: string): number {
  if (key === undefined) return 0
  const set = map.get(key) ?? new Set<string>()
  set.add(slug)
  map.set(key, set)
  return 1
}

function removeFrom<K>(map: Map<K, Set<string>>, key: K | undefined, slug: string): number {
  if (key === undefined) return 0
  const set = map.get(key)
  if (!set) return 0
  set.delete(slug)
  if (set.size === 0) map.delete(key)
  return 1
}

export class MemoryWakeIndex {
  /** Pending, observation and index entries writes touched. */
  readonly maintenance = { examined: 0 }
  private readonly repos = new Map<string, RepoWake>()
  private readonly builds = new Map<string, BuildWake>()

  constructor(private readonly reads: { examined: number }) {}

  private repo(repo: string): RepoWake {
    let state = this.repos.get(repo)
    if (!state) {
      state = {
        head: 0n,
        nodes: new Map(),
        first: null,
        last: null,
        work: new Set(),
        due: [],
        byPr: new Map(),
        bySha: new Map(),
        byBranch: new Map(),
        byOwnBranch: new Map(),
        byTicket: new Map(),
        byPublished: new Map(),
      }
      this.repos.set(repo, state)
    }
    return state
  }

  /** A build was created at change `position`: creation wakes. `record`
   * carries the build's own branch and claimed ticket. */
  created(
    slug: string,
    repo: string,
    position: bigint,
    open: boolean,
    record: { branch?: string; ticket?: { source: string; id: string } } = {},
  ): void {
    const facts = initialDispatchFacts()
    facts.open = open
    facts.ownBranch = record.branch || null
    facts.ticketSource = record.ticket?.source ?? null
    facts.ticketId = record.ticket?.id ?? null
    const build: BuildWake = { slug, repo, facts, wakePosition: 0n }
    this.builds.set(slug, build)
    this.wake(build, position)
    this.reindex(build)
  }

  /** A build event was appended at change `position`. */
  event(slug: string, envelope: AbEvent, position: bigint, open: boolean): void {
    const build = this.builds.get(slug)
    if (!build) return
    const { facts } = build
    this.maintenance.examined += foldDispatchEvent(facts, envelope)
    facts.open = open
    // A work build's publication joins the index at once: one entry.
    const sha = publishedShaOf(envelope)
    if (sha !== null && build.indexed?.published)
      this.maintenance.examined += addTo(this.repo(build.repo).byPublished, sha, slug)
    if (facts.node && isOptimizationFoldType(envelope.type)) {
      const folded = foldOptimizationFacts(build.optimization, [structuredClone(envelope)])
      build.optimization = folded.state
      facts.optimizationDue = folded.due
    }
    if (isWakeBuildEventType(envelope.type)) this.wake(build, position)
    this.reindex(build)
  }

  /** The build's execution lease changed (claim, renewal or release). */
  lease(slug: string, expiresAt: number | undefined): void {
    const build = this.builds.get(slug)
    if (!build) return
    build.facts.leaseDue = expiresAt === undefined ? null : new Date(expiresAt).toISOString()
    this.reindex(build)
  }

  /** A repository event was appended at change `position`. */
  repositoryEvent(repo: string, type: string, position: bigint): void {
    if (!isWakeRepositoryEventType(type)) return
    const state = this.repo(repo)
    if (position > state.head) state.head = position
  }

  head(repo: string): bigint {
    return this.repos.get(repo)?.head ?? 0n
  }

  private wake(build: BuildWake, position: bigint): void {
    build.wakePosition = position
    const state = this.repo(build.repo)
    if (position > state.head) state.head = position
    const existing = state.nodes.get(build.slug)
    if (existing) {
      if (existing.prev) existing.prev.next = existing.next
      else state.first = existing.next
      if (existing.next) existing.next.prev = existing.prev
      else state.last = existing.prev
    }
    const node: WakeNode = { slug: build.slug, position, prev: state.last, next: null }
    if (state.last) state.last.next = node
    else state.first = node
    state.last = node
    state.nodes.set(build.slug, node)
  }

  /** Move the build in or out of the work set, the due order and the
   * mapping maps to match its facts. */
  private reindex(build: BuildWake): void {
    const state = this.repo(build.repo)
    const { facts, slug } = build
    const next: Indexed | undefined =
      workDuties(facts).length === 0
        ? undefined
        : {
            dueAt: earliestDue(Object.values(dueComponents(facts))),
            ...(facts.prNumber !== null ? { prNumber: facts.prNumber } : {}),
            ...(facts.headSha !== null ? { headSha: facts.headSha } : {}),
            ...(facts.targetBranch !== null ? { targetBranch: facts.targetBranch } : {}),
            ...(facts.ownBranch !== null ? { ownBranch: facts.ownBranch } : {}),
            ...(facts.ticketSource !== null && facts.ticketId !== null
              ? { ticket: ticketKey(facts.ticketSource, facts.ticketId) }
              : {}),
            published: true,
          }
    const previous = build.indexed
    let touched = 0
    if (previous === undefined && next !== undefined) {
      state.work.add(slug)
      touched++
    } else if (previous !== undefined && next === undefined) {
      state.work.delete(slug)
      touched++
    }
    if (previous?.dueAt !== next?.dueAt) {
      if (previous?.dueAt !== undefined) {
        const index = dueIndex(state.due, previous.dueAt, slug)
        if (state.due[index]?.slug === slug) state.due.splice(index, 1)
        touched++
      }
      if (next?.dueAt !== undefined) {
        state.due.splice(dueIndex(state.due, next.dueAt, slug), 0, { dueAt: next.dueAt, slug })
        touched++
      }
    }
    if (previous?.prNumber !== next?.prNumber)
      touched +=
        removeFrom(state.byPr, previous?.prNumber, slug) + addTo(state.byPr, next?.prNumber, slug)
    if (previous?.headSha !== next?.headSha)
      touched +=
        removeFrom(state.bySha, previous?.headSha, slug) + addTo(state.bySha, next?.headSha, slug)
    if (previous?.targetBranch !== next?.targetBranch)
      touched +=
        removeFrom(state.byBranch, previous?.targetBranch, slug) +
        addTo(state.byBranch, next?.targetBranch, slug)
    if (previous?.ownBranch !== next?.ownBranch)
      touched +=
        removeFrom(state.byOwnBranch, previous?.ownBranch, slug) +
        addTo(state.byOwnBranch, next?.ownBranch, slug)
    if (previous?.ticket !== next?.ticket)
      touched +=
        removeFrom(state.byTicket, previous?.ticket, slug) +
        addTo(state.byTicket, next?.ticket, slug)
    // Membership transitions move every published SHA of this one build,
    // as the SQL adapters' work flag does.
    if (!!previous?.published !== !!next?.published)
      for (const sha of facts.publishedShas)
        touched += next?.published
          ? addTo(state.byPublished, sha, slug)
          : removeFrom(state.byPublished, sha, slug)
    build.indexed = next
    this.maintenance.examined += touched
  }

  /** Builds whose wake position is after `since`, ascending. */
  wakeFeed(repo: string, since: bigint): ChangedBuild[] {
    const builds: ChangedBuild[] = []
    for (let node = this.repos.get(repo)?.last ?? null; node; node = node.prev) {
      this.reads.examined++
      if (node.position <= since) break
      builds.push({ slug: node.slug, position: node.position.toString() })
    }
    return builds.reverse()
  }

  workBuilds(repo: string, query?: WorkBuildQuery): WorkBuild[] {
    const resolved = resolveWorkBuildQuery(query)
    const state = this.repos.get(repo)
    if (!state) return []
    const entry = (slug: string) => {
      const build = this.builds.get(slug)!
      return toWorkBuild(slug, build.facts, build.wakePosition)!
    }
    if (resolved.kind === 'dueBy') {
      const answer: WorkBuild[] = []
      for (const due of state.due) {
        this.reads.examined++
        if (due.dueAt > resolved.value) break
        answer.push(entry(due.slug))
      }
      return answer
    }
    const slugs = (() => {
      switch (resolved.kind) {
        case 'all':
          return state.work
        case 'prNumber':
          return state.byPr.get(resolved.value)
        case 'headSha':
          return state.bySha.get(resolved.value)
        case 'targetBranch':
          return state.byBranch.get(resolved.value)
        case 'branch':
          return state.byOwnBranch.get(resolved.value)
        case 'ticket':
          return state.byTicket.get(ticketKey(resolved.value.source, resolved.value.id))
        case 'publishedSha':
          return state.byPublished.get(resolved.value)
      }
    })()
    const answer: WorkBuild[] = []
    for (const slug of slugs ?? []) {
      this.reads.examined++
      answer.push(entry(slug))
    }
    return answer.sort((a, b) => (a.slug < b.slug ? -1 : a.slug > b.slug ? 1 : 0))
  }
}
