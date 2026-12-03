import { scanCadenceSchema, type ScanCadence } from './scan-cadence'
import {
  BUILD_EVENT_PAGE_SIZE,
  REPOSITORY_TAIL_WINDOW,
  assertResumeWindow,
  validateEventCursor,
  CheckpointIntegrityError,
  RetiredSeedGenerationError,
  type EventReadOptions,
  type EventPage,
} from './event-reads'
import {
  operatorIdentitySchema,
  OPERATOR_PRESENCE_TTL_MS,
  type OperatorIdentity,
  type OperatorPresence,
} from './operator-presence'
import { READ_CATALOG_IDENTITY } from '../events/compatibility'
import { readPersistedBuildDigests } from './reduced-reads'
import { assertPublicSnapshotReducer } from './snapshots'
import {
  readReducerValue,
  resolveReducerValue,
  type ReducerValueRequest,
  type ReducerValue,
} from './reducer-values'
import { validateTickFinish } from './repo-tick'
import {
  buildPageOrder,
  decodeBuildPageCursor,
  encodeBuildPageCursor,
  parseChangePosition,
  requireBuildPageCursorOrder,
  requireMergedCursor,
  resolveBuildPageFilters,
  resolveBuildPageLimit,
  resolveMergedBuildWindow,
  type BuildPage,
  type MergedBuild,
  type MergedBuildPage,
  type MergedBuildPageOptions,
  type MergedBuildTarget,
  type BuildPageKind,
  type BuildPageOptions,
  type ChangedBuild,
  type ChangedBuilds,
  type ChangedBuildsOptions,
} from './build-feed'
import type { RepoTickCompletion, RepoTickFinish, RepoTickObservation } from './types'
/**
 * The in-memory BuildStore — the reference adapter. Its behavior *is* the
 * contract: the suite in `store/contract.ts` is written against this and
 * every other adapter (SQLite, remote HTTP) must match it.
 */
import {
  prepareEventWrite as validateEventWrite,
  type AbEvent,
  type EventEnvelope,
  type EventWrite,
} from '../events/catalog'
import type { EventType } from '../events/payloads'
import {
  prepareRepositoryEventWrite as validateRepositoryEventWrite,
  type RepositoryEvent,
  type RepositoryEventEnvelope,
  type RepositoryEventType,
  type RepositoryEventWrite,
} from '../events/repository'
import {
  validateSessionEventWrite,
  type SessionEvent,
  type SessionEventEnvelope,
  type SessionEventType,
  type SessionEventWrite,
} from '../events/sessions'
import { humanActor } from '../events/envelope'
import { createBuildScopedStore } from './build-scope'
import {
  type ReducerSnapshot,
  type ReducerValueScope,
  type RollupScope,
  type SnapshotScope,
  rollupScopeKey,
  snapshotScopeKey,
  snapshotSupersedes,
} from './snapshots'
import { KeyedMutex, readRollupValue, type RollupAdvance, type RollupStorage } from './rollups'
import { validateCreatedEvent } from './new-build'
import { createSessionScopedStore } from './session-handle'
import { projectRepositoryStateEvents } from './repo-state-events'
import {
  DEFAULT_ARTIFACT_RETENTION_MAX_REVISIONS,
  isRetentionManagedKind,
  revisionsToPrune,
} from './retention'
import {
  DEFAULT_TICKET_ASSET_LIMITS,
  loadTicketAsset,
  resolvePinnedAsset,
  storeTicketAssetBlobs,
  summarizeTicketAsset,
  validateTicketAssetInput,
  type TicketAsset,
  type TicketAssetInput,
  type TicketAssetLimits,
  type TicketAssetMeta,
  type TicketAssetSummary,
} from './ticket-assets'
import { pollingSubscribe } from './subscribe'
import { MemoryWakeIndex } from './memory-wake-index'
import type { LandingEntry, LandingQuery } from './landing-index'
import type { RepoReadiness } from './readiness'
import type {
  RelatedBuild,
  RelatedBuildQuery,
  SlotIdleVerdict,
  WorkBuild,
  WorkBuildQuery,
} from './wake-index'
import { StreamLocks } from './streams/lock'
import { assembleUIMessageDocument } from './streams/assemble'
import { EVENT_WAIT_POLL_MS, readEventsWithWait, readStreamWithWait } from './streams/wait'
import {
  serializedBatchSize,
  STREAM_BATCH_MAX_BYTES,
  STREAM_FORMAT,
  StreamBatchTooLargeError,
  StreamClosedError,
  streamArtifactInput,
  validateStreamParts,
  type StreamChunk,
  type StreamOutcome,
  type StreamPart,
  type StreamRead,
  type StreamRecord,
  type StreamScope,
} from './streams/types'
import {
  contentHash,
  normalizeOperator,
  systemClock,
  toBytes,
  validateExpectedSeq,
  type Artifact,
  type ArtifactInput,
  type ArtifactMeta,
  type BlobStore,
  type BuildRecord,
  type BuildDigest,
  type OpenBuild,
  type BuildScopedStore,
  type BuildStore,
  type Clock,
  type NewBuildInput,
  type NewSessionInput,
  type RepositoryArtifact,
  type RepositoryArtifactMeta,
  type RepositoryRecord,
  type SessionArtifact,
  type SessionArtifactMeta,
  type SessionRecord,
  type SessionScopedStore,
  type SubscribeOptions,
  type Unsubscribe,
} from './types'

export class MemoryBlobStore implements BlobStore {
  private readonly blobs = new Map<string, Uint8Array>()

  async put(hash: string, bytes: Uint8Array): Promise<void> {
    this.blobs.set(hash, bytes.slice())
  }

  async get(hash: string): Promise<Uint8Array | null> {
    const bytes = this.blobs.get(hash)
    return bytes ? bytes.slice() : null
  }
}

interface Lease {
  holder: string
  expiresAt: number
  ttlMs: number
}

interface RepoState {
  tick?: RepoTickObservation
  record: {
    repo: string
    createdAt: string
    updatedAt: string
    heartbeatAt?: string
  }
  lease?: Lease
  events: RepositoryEvent[]
  artifacts: Map<string, RepositoryArtifactMeta[]>
}

function openBuildSet(openByRepo: Map<string, Set<string>>, repo: string): Set<string> {
  const set = openByRepo.get(repo) ?? new Set<string>()
  openByRepo.set(repo, set)
  return set
}

/** Apply one build-event write to the open-build index: `build.completed`
 * removes the build, `build.aborted` or `build.reopened` re-derive it from
 * the build's latest terminal fact. */
function trackOpenBuild(
  openByRepo: Map<string, Set<string>>,
  state: BuildState,
  type: EventType,
): void {
  if (type === 'build.completed' || type === 'build.aborted') state.lastTerminal = type
  if (type === 'build.completed')
    openBuildSet(openByRepo, state.record.repo).delete(state.record.slug)
  else if (
    (type === 'build.aborted' || type === 'build.reopened') &&
    state.lastTerminal !== 'build.completed'
  )
    openBuildSet(openByRepo, state.record.repo).add(state.record.slug)
}

/** What an `advanceRepo` call records in the wake index. */
type WakeWrite =
  | { kind: 'created'; event?: AbEvent; ticketId?: string }
  | { kind: 'event'; event: AbEvent }
  | { kind: 'repository'; type: string }

interface BuildState {
  nodeWriter?: Lease
  record: {
    slug: string
    repo: string
    repoOrigin?: NewBuildInput['repoOrigin']
    ticket?: NewBuildInput['ticket']
    branch?: string
    createdAt: string
    updatedAt: string
    heartbeatAt?: string
  }
  lease?: Lease
  /** Listing facts (`listBuildsPage` filters), written with the events that
   * change them: `node` from `build.created`, `merged` from the latest
   * `build.completed`, cleared by `build.reopened`. */
  node: boolean
  merged: boolean
  /** Merged-listing facts (`listMergedBuildsPage`): the merging
   * `build.completed` ts (set exactly when `merged`), the latest `pr.opened` /
   * `finalize.completed` PR, and the `build.created` target replaced on a node
   * by `node.parent-accepted`. */
  mergedAt?: string
  pr?: { number: number; url: string }
  target?: MergedBuildTarget
  latestRewrite?: import('../events/payloads').EventPayload<'node.rewritten'>
  earlierRewrites?: Map<string, import('../events/payloads').EventPayload<'node.rewritten'> | null>
  rewrites?: Map<string, import('../events/payloads').EventPayload<'node.rewritten'>>
  events: AbEvent[]
  /** The build's latest terminal fact, maintained by `trackOpen` so open
   * membership never scans the log. */
  lastTerminal?: 'build.completed' | 'build.aborted'
  /** kind → deposits in revision order (index = revision; 0-based, §6.3). */
  artifacts: Map<string, ArtifactMeta[]>
}

/** One live node per build in a repository's latest-position index. */
interface FeedNode {
  slug: string
  position: bigint
  prev: FeedNode | null
  next: FeedNode | null
}

/** A build-listing filter class: every build, one kind, merged builds, or
 * merged builds of one kind. */
type ListingClass = 'all' | BuildPageKind | 'merged' | `merged-${BuildPageKind}`
const LISTING_CLASSES: ListingClass[] = [
  'all',
  'leaf',
  'node',
  'merged',
  'merged-leaf',
  'merged-node',
]
type ListingKey = 'createdAt' | 'updatedAt'

/** A repository's changed-builds index and listing orders. The feed list is
 * ascending by position because every new position is the repository head;
 * a build's change unlinks its node and appends it at the tail in O(1). */
interface RepoFeed {
  nodes: Map<string, FeedNode>
  head: FeedNode | null
  tail: FeedNode | null
  /** Per filter class, slugs sorted by `(createdAt, slug)` and by
   * `(updatedAt, slug)`, kept by binary insertion. */
  listing: Record<ListingClass, Record<ListingKey, string[]>>
  /** Merged builds' slugs sorted by `(mergedAt, slug)`, kept by binary
   * insertion. */
  merged: string[]
}

/** First index in `order` whose `(mergedAt, slug)` is not below `(at, slug)`. */
function mergedIndex(
  order: string[],
  builds: Map<string, BuildState>,
  at: string,
  slug: string,
): number {
  let low = 0
  let high = order.length
  while (low < high) {
    const middle = (low + high) >>> 1
    const state = builds.get(order[middle]!)!
    const key = state.mergedAt!
    if (key < at || (key === at && state.record.slug < slug)) low = middle + 1
    else high = middle
  }
  return low
}

/** Move a build to `mergedAt` (undefined: out of the merged order). */
function setMergedAt(
  feeds: Map<string, RepoFeed>,
  builds: Map<string, BuildState>,
  state: BuildState,
  mergedAt: string | undefined,
): void {
  if (mergedAt === state.mergedAt) return
  const order = repoFeed(feeds, state.record.repo).merged
  const { slug } = state.record
  if (state.mergedAt !== undefined) {
    const index = mergedIndex(order, builds, state.mergedAt, slug)
    if (order[index] === slug) order.splice(index, 1)
  }
  state.mergedAt = mergedAt
  if (mergedAt !== undefined) order.splice(mergedIndex(order, builds, mergedAt, slug), 0, slug)
}

/** First index in `order` whose `(key, slug)` is not below `(at, slug)`. */
function listingIndex(
  order: string[],
  builds: Map<string, BuildState>,
  key: ListingKey,
  at: string,
  slug: string,
): number {
  let low = 0
  let high = order.length
  while (low < high) {
    const middle = (low + high) >>> 1
    const record = builds.get(order[middle]!)!.record
    if (record[key] < at || (record[key] === at && record.slug < slug)) low = middle + 1
    else high = middle
  }
  return low
}

/** The filter classes a build currently belongs to. */
function classesOf(state: BuildState): ListingClass[] {
  const kind: BuildPageKind = state.node ? 'node' : 'leaf'
  return state.merged ? ['all', kind, 'merged', `merged-${kind}`] : ['all', kind]
}

function insertListing(
  feed: RepoFeed,
  builds: Map<string, BuildState>,
  state: BuildState,
  keys: ListingKey[],
): void {
  const { slug } = state.record
  for (const name of classesOf(state))
    for (const key of keys) {
      const order = feed.listing[name][key]
      order.splice(listingIndex(order, builds, key, state.record[key], slug), 0, slug)
    }
}

/** Remove a build at its current keys; call before any key or fact moves. */
function removeListing(
  feed: RepoFeed,
  builds: Map<string, BuildState>,
  state: BuildState,
  keys: ListingKey[],
): void {
  const { slug } = state.record
  for (const name of classesOf(state))
    for (const key of keys) {
      const order = feed.listing[name][key]
      const index = listingIndex(order, builds, key, state.record[key], slug)
      if (order[index] === slug) order.splice(index, 1)
    }
}

/** The only writer of a build record's `updatedAt`: it moves the build in
 * every update-ordered listing it belongs to. Module-level, like the helpers
 * below, so the read-budget harness's per-method call vectors stay unchanged. */
function touchBuild(
  feeds: Map<string, RepoFeed>,
  builds: Map<string, BuildState>,
  state: BuildState,
  ts: string,
): void {
  if (ts === state.record.updatedAt) return
  const feed = repoFeed(feeds, state.record.repo)
  removeListing(feed, builds, state, ['updatedAt'])
  state.record.updatedAt = ts
  insertListing(feed, builds, state, ['updatedAt'])
}

/** Record an appended build event in the same synchronous step as its
 * change position: the stored event, rewrite receipts, the listing facts it
 * sets and the build's `updatedAt`. */
function recordBuildEvent(
  feeds: Map<string, RepoFeed>,
  builds: Map<string, BuildState>,
  state: BuildState,
  envelope: AbEvent,
): void {
  state.events.push(structuredClone(envelope))
  if (envelope.type === 'node.rewritten') {
    const receipt = envelope.payload
    state.earlierRewrites ??= new Map()
    state.earlierRewrites.set(receipt.previous, structuredClone(state.latestRewrite ?? null))
    state.rewrites ??= new Map()
    state.rewrites.set(receipt.previous, structuredClone(receipt))
    state.latestRewrite = structuredClone(receipt)
  }
  const facts =
    envelope.type === 'build.created'
      ? { node: envelope.payload.kind === 'node', merged: state.merged }
      : envelope.type === 'build.completed'
        ? { node: state.node, merged: envelope.payload.outcome === 'merged' }
        : envelope.type === 'build.reopened'
          ? { node: state.node, merged: false }
          : undefined
  if (facts && (facts.node !== state.node || facts.merged !== state.merged)) {
    const feed = repoFeed(feeds, state.record.repo)
    removeListing(feed, builds, state, ['createdAt', 'updatedAt'])
    state.node = facts.node
    state.merged = facts.merged
    insertListing(feed, builds, state, ['createdAt', 'updatedAt'])
  }
  if (envelope.type === 'build.completed')
    setMergedAt(
      feeds,
      builds,
      state,
      envelope.payload.outcome === 'merged' ? envelope.ts : undefined,
    )
  else if (envelope.type === 'build.reopened') setMergedAt(feeds, builds, state, undefined)
  else if (envelope.type === 'pr.opened' || envelope.type === 'finalize.completed')
    state.pr = {
      number: envelope.payload.pr.number,
      url: envelope.payload.pr.url,
    }
  else if (envelope.type === 'build.created') state.target = listingTarget(envelope.payload.target)
  else if (envelope.type === 'node.parent-accepted' && state.node)
    state.target = listingTarget(envelope.payload.next.target)
  touchBuild(feeds, builds, state, envelope.ts)
}

function listingTarget(
  target: { build: string; ticket: MergedBuildTarget['ticket'] } | null | undefined,
): MergedBuildTarget | undefined {
  return target ? { build: target.build, ticket: structuredClone(target.ticket) } : undefined
}

/** The repository's feed, created on its first build write. Module-level so
 * the read-budget harness's per-method call vectors stay unchanged. */
function repoFeed(feeds: Map<string, RepoFeed>, repo: string): RepoFeed {
  let feed = feeds.get(repo)
  if (!feed) {
    const listing = Object.fromEntries(
      LISTING_CLASSES.map((name) => [name, { createdAt: [], updatedAt: [] }]),
    ) as unknown as RepoFeed['listing']
    feed = { nodes: new Map(), head: null, tail: null, listing, merged: [] }
    feeds.set(repo, feed)
  }
  return feed
}

interface StreamState {
  record: StreamRecord
  chunks: StreamChunk[]
}

interface SessionState {
  record: SessionRecord
  events: SessionEvent[]
  /** kind → deposits in revision order (index = revision; 0-based, §6.3). */
  artifacts: Map<string, SessionArtifactMeta[]>
}

export class MemoryBuildStore implements BuildStore {
  readonly catalogIdentity = READ_CATALOG_IDENTITY
  private readonly builds = new Map<string, BuildState>()
  private readonly repos = new Map<string, RepoState>()
  private readonly streams = new Map<string, StreamState>()
  /** Per-stream in-process mutex (store/streams/lock.ts): serializes a
   * stream's close against its appends inside this process (AUT-348). */
  private readonly streamLocks = new StreamLocks()
  private readonly sessions = new Map<string, SessionState>()
  /** Reducer snapshots (store/snapshots.ts), keyed by scope and reducer name. */
  private readonly seedCheckpoints = new Map<string, Map<number, ReducerSnapshot>>()
  private readonly seedGenerations = new Map<string, { live: string[]; retired: Set<string> }>()
  private readonly seedLocks = new Map<string, Promise<unknown>>()
  private async withSeedLock<T>(scope: SnapshotScope, body: () => Promise<T>): Promise<T> {
    const key = snapshotScopeKey(scope)
    const previous = this.seedLocks.get(key) ?? Promise.resolve()
    const next = previous.catch(() => {}).then(body)
    this.seedLocks.set(key, next)
    try {
      return await next
    } finally {
      if (this.seedLocks.get(key) === next) this.seedLocks.delete(key)
    }
  }
  private readonly snapshots = new Map<string, ReducerSnapshot>()
  /** `[repo, ticketId, kind, name]` → rows in revision order. A removal is a
   * tombstone row (`removed`, empty manifest) taking the next revision. */
  /** Ticket assets keyed `[repo, ticketId]` → `[kind, name]` → revisions, oldest first. */
  private readonly ticketAssets = new Map<
    string,
    Map<string, { meta: TicketAssetMeta; removed: boolean }[]>
  >()
  private readonly clock: Clock
  private readonly maxRevisions: number
  readonly blobs: BlobStore

  constructor(
    opts: {
      clock?: Clock
      blobs?: BlobStore
      retention?: { maxRevisions?: number }
    } = {},
  ) {
    this.clock = opts.clock ?? systemClock
    this.blobs = opts.blobs ?? new MemoryBlobStore()
    this.maxRevisions = opts.retention?.maxRevisions ?? DEFAULT_ARTIFACT_RETENTION_MAX_REVISIONS
  }

  /** Newest surviving revision of one kind — revisions prune from the front,
   * so the array length is no longer the next revision (retention policy). */
  private static nextRevision(revs: { revision: number }[] | undefined): number {
    return (revs?.at(-1)?.revision ?? -1) + 1
  }

  /** Deposit-time pruning (store/retention.ts): drop revisions past the bound
   * for retention-managed kinds, inside the same critical section as the
   * deposit itself. Non-family kinds are never touched. */
  private pruneBuildKind(state: BuildState, kind: string): void {
    if (!isRetentionManagedKind(kind)) return
    const revs = state.artifacts.get(kind)
    if (!revs) return
    const pruned = revisionsToPrune(
      revs.map((meta) => meta.revision),
      this.maxRevisions,
    )
    if (pruned.length === 0) return
    const drop = new Set(pruned)
    state.artifacts.set(
      kind,
      revs.filter((meta) => !drop.has(meta.revision)),
    )
  }

  private pruneRepoKind(state: RepoState, kind: string): void {
    if (!isRetentionManagedKind(kind)) return
    const revisions = state.artifacts.get(kind)
    if (!revisions) return
    const pruned = revisionsToPrune(
      revisions.map((meta) => meta.revision),
      this.maxRevisions,
    )
    if (pruned.length === 0) return
    const drop = new Set(pruned)
    state.artifacts.set(
      kind,
      revisions.filter((meta) => !drop.has(meta.revision)),
    )
  }

  scopeBuild(slug: string): BuildScopedStore {
    return createBuildScopedStore(this, slug)
  }

  scopeSession(id: string): SessionScopedStore {
    return createSessionScopedStore(this, id)
  }

  private now(): string {
    return this.clock().toISOString()
  }

  private state(slug: string): BuildState {
    const state = this.builds.get(slug)
    if (!state) throw new Error(`unknown build "${slug}"`)
    return state
  }

  private snapshot(state: BuildState): BuildRecord {
    const { record, lease } = state
    return {
      slug: record.slug,
      repo: record.repo,
      ...(record.ticket ? { ticket: structuredClone(record.ticket) } : {}),
      ...(record.branch ? { branch: record.branch } : {}),
      ...(record.repoOrigin !== undefined ? { repoOrigin: record.repoOrigin } : {}),
      createdAt: record.createdAt,
      updatedAt: record.updatedAt,
      ...(record.heartbeatAt ? { heartbeatAt: record.heartbeatAt } : {}),
      ...(lease
        ? {
            lease: {
              holder: lease.holder,
              expiresAt: new Date(lease.expiresAt).toISOString(),
            },
          }
        : {}),
    }
  }

  async createBuild(input: NewBuildInput): Promise<BuildRecord> {
    const created = validateCreatedEvent(input)
    if (this.builds.has(input.slug)) {
      throw new Error(`build "${input.slug}" already exists`)
    }
    const ts = this.now()
    const state: BuildState = {
      record: {
        slug: input.slug,
        repo: input.repo,
        ...(input.repoOrigin !== undefined ? { repoOrigin: input.repoOrigin } : {}),
        ...(input.ticket ? { ticket: structuredClone(input.ticket) } : {}),
        ...(input.branch ? { branch: input.branch } : {}),
        createdAt: ts,
        updatedAt: ts,
      },
      node: created?.payload.kind === 'node',
      merged: false,
      ...(created?.payload.target ? { target: listingTarget(created.payload.target) } : {}),
      events: [],
      artifacts: new Map(),
    }
    if (created !== undefined) {
      state.events.push(
        structuredClone({
          build: input.slug,
          seq: 1,
          ts,
          actor: created.actor,
          type: created.type,
          payload: created.payload,
          compatibility: created.compatibility,
        }) as AbEvent,
      )
    }
    this.builds.set(input.slug, state)
    openBuildSet(this.openByRepo, input.repo).add(input.slug)
    if (created !== undefined) trackOpenBuild(this.openByRepo, state, created.type)
    insertListing(repoFeed(this.feeds, input.repo), this.builds, state, ['createdAt', 'updatedAt'])
    this.advanceRepo(input.repo, input.slug, {
      kind: 'created',
      event: state.events[0],
      ...(input.ticket?.id !== undefined ? { ticketId: input.ticket.id } : {}),
    })
    return this.snapshot(state)
  }

  /** repo → open build slugs: every build whose latest terminal fact is not
   * `build.completed`, maintained synchronously at each build-event write. */
  private readonly openByRepo = new Map<string, Set<string>>()

  async listOpenBuilds(repo: string): Promise<OpenBuild[]> {
    const records = [...(this.openByRepo.get(repo) ?? [])]
      .map((slug) => this.snapshot(this.state(slug)))
      .sort((a, b) => a.createdAt.localeCompare(b.createdAt) || a.slug.localeCompare(b.slug))
    const digests = await readPersistedBuildDigests(this, repo, records)
    return records.map((record) => ({
      record,
      digest: digests.get(record.slug)!,
    }))
  }

  async getBuild(slug: string): Promise<BuildRecord | null> {
    const state = this.builds.get(slug)
    return state ? this.snapshot(state) : null
  }

  private readonly repoPositions = new Map<string, bigint>()
  /** Per-repository changed-builds index (see `RepoFeed`). */
  private readonly feeds = new Map<string, RepoFeed>()
  /** Feed and page entries visited by reads; only the read-budget harness
   * reads it, to prove a read's cost is proportional to its answer. */
  private readonly feedReads = { examined: 0 }
  /** The wake feed and work-build index; reads count in `feedReads`. */
  private readonly wakeIndex = new MemoryWakeIndex(this.feedReads)

  /** Advance the repository position; a build write also moves that build's
   * latest position to the new head, in the same synchronous step. */
  private advanceRepo(repo: string, slug?: string, write?: WakeWrite): void {
    const position = (this.repoPositions.get(repo) ?? 0n) + 1n
    this.repoPositions.set(repo, position)
    if (write?.kind === 'repository') this.wakeIndex.repositoryEvent(repo, write.type, position)
    if (slug === undefined) return
    const open = this.openByRepo.get(repo)?.has(slug) ?? false
    if (write?.kind === 'created') {
      this.wakeIndex.created(slug, repo, position, open, this.builds.get(slug)!.record)
      if (write.event) this.wakeIndex.event(slug, write.event, position, open)
    } else if (write?.kind === 'event') this.wakeIndex.event(slug, write.event, position, open)
    this.wakeIndex.changed(slug, position)
    const feed = repoFeed(this.feeds, repo)
    const existing = feed.nodes.get(slug)
    if (existing) {
      if (existing.prev) existing.prev.next = existing.next
      else feed.head = existing.next
      if (existing.next) existing.next.prev = existing.prev
      else feed.tail = existing.prev
    }
    const node: FeedNode = { slug, position, prev: feed.tail, next: null }
    if (feed.tail) feed.tail.next = node
    else feed.head = node
    feed.tail = node
    feed.nodes.set(slug, node)
  }

  async getRepoChangePosition(repo: string): Promise<string> {
    return (this.repoPositions.get(repo) ?? 0n).toString()
  }

  async listBuildsChangedSince(
    repo: string,
    position: string,
    opts?: ChangedBuildsOptions,
  ): Promise<ChangedBuilds> {
    const since = parseChangePosition(position)
    if (opts?.wake)
      return {
        position: this.wakeIndex.head(repo).toString(),
        builds: this.wakeIndex.wakeFeed(repo, since),
      }
    const head = (this.repoPositions.get(repo) ?? 0n).toString()
    const builds: ChangedBuild[] = []
    for (let node = this.feeds.get(repo)?.tail ?? null; node; node = node.prev) {
      this.feedReads.examined++
      if (node.position <= since) break
      builds.push({ slug: node.slug, position: node.position.toString() })
    }
    return { position: head, builds: builds.reverse() }
  }

  async getRepoWakeHead(repo: string): Promise<string> {
    return this.wakeIndex.head(repo).toString()
  }

  async listWorkBuilds(repo: string, query?: WorkBuildQuery): Promise<WorkBuild[]> {
    return this.wakeIndex.workBuilds(repo, query)
  }

  async listRelatedBuilds(repo: string, query: RelatedBuildQuery): Promise<RelatedBuild[]> {
    return this.wakeIndex.relatedBuilds(repo, query)
  }

  async recordSlotIdle(repo: string, slug: string, verdict: SlotIdleVerdict): Promise<boolean> {
    return this.wakeIndex.recordSlotIdle(repo, slug, verdict)
  }

  async listLandings(repo: string, query: LandingQuery): Promise<LandingEntry[]> {
    return this.wakeIndex.landings(repo, query)
  }

  async getRepoLandingRevision(repo: string): Promise<string> {
    return this.wakeIndex.landingRevision(repo)
  }

  async getRepoReadiness(repo: string): Promise<RepoReadiness> {
    return this.wakeIndex.readiness(repo)
  }

  async listBuildsPage(repo: string, opts: BuildPageOptions = {}): Promise<BuildPage> {
    const limit = resolveBuildPageLimit(opts.limit)
    const filters = resolveBuildPageFilters(opts)
    const cursor =
      opts.cursor === undefined
        ? undefined
        : requireBuildPageCursorOrder(decodeBuildPageCursor(opts.cursor), filters)
    const order = buildPageOrder(filters)
    const key: ListingKey = order === 'updated' ? 'updatedAt' : 'createdAt'
    const name: ListingClass =
      filters.kind === undefined
        ? filters.outcome === undefined
          ? 'all'
          : 'merged'
        : filters.outcome === undefined
          ? filters.kind
          : `merged-${filters.kind}`
    const slugs = this.feeds.get(repo)?.listing[name][key] ?? []
    // Index descent: the first slug at or after the cursor key; the page is
    // the slugs before it, newest first. Under `activeSince` the walk stops at
    // the first build updated before it.
    let end = cursor ? listingIndex(slugs, this.builds, key, cursor.at, cursor.slug) : slugs.length
    const builds: BuildRecord[] = []
    let next: string | null = null
    while (end > 0) {
      this.feedReads.examined++
      const state = this.builds.get(slugs[--end]!)!
      if (filters.activeSince !== undefined && state.record.updatedAt < filters.activeSince) break
      if (builds.length === limit) {
        const last = builds.at(-1)!
        next = encodeBuildPageCursor({ order, at: last[key], slug: last.slug })
        break
      }
      builds.push(this.snapshot(state))
    }
    return { builds, next }
  }

  async listMergedBuildsPage(
    repo: string,
    opts: MergedBuildPageOptions = {},
  ): Promise<MergedBuildPage> {
    const limit = resolveBuildPageLimit(opts.limit)
    const window = resolveMergedBuildWindow(opts)
    const cursor = opts.cursor === undefined ? undefined : requireMergedCursor(opts.cursor)
    const slugs = this.feeds.get(repo)?.merged ?? []
    // Index descent from the cursor key, else `(until, '')`, else the end;
    // the walk stops at the first build merged before `since`.
    let end = cursor
      ? mergedIndex(slugs, this.builds, cursor.at, cursor.slug)
      : window.until !== undefined
        ? mergedIndex(slugs, this.builds, window.until, '')
        : slugs.length
    const builds: MergedBuild[] = []
    let next: string | null = null
    while (end > 0) {
      this.feedReads.examined++
      const state = this.builds.get(slugs[--end]!)!
      const mergedAt = state.mergedAt!
      if (window.since !== undefined && mergedAt < window.since) break
      if (builds.length === limit) {
        const last = builds.at(-1)!
        next = encodeBuildPageCursor({
          order: 'merged',
          at: last.mergedAt,
          slug: last.record.slug,
        })
        break
      }
      builds.push({
        record: this.snapshot(state),
        mergedAt,
        kind: state.node ? 'node' : 'leaf',
        ...(state.pr ? { pr: { ...state.pr } } : {}),
        ...(state.target ? { target: listingTarget(state.target)! } : {}),
      })
    }
    return { builds, next }
  }

  async listBuildsForRepo(repo: string): Promise<BuildRecord[]> {
    return [...this.builds.values()]
      .filter((state) => state.record.repo === repo)
      .map((state) => this.snapshot(state))
      .sort((a, b) => a.createdAt.localeCompare(b.createdAt) || a.slug.localeCompare(b.slug))
  }

  async listBuilds(): Promise<BuildRecord[]> {
    return [...this.builds.values()]
      .map((state) => this.snapshot(state))
      .sort((a, b) => a.createdAt.localeCompare(b.createdAt) || a.slug.localeCompare(b.slug))
  }

  async getNodeRewrite(slug: string, previous?: string, beforePrevious?: string) {
    const state = this.state(slug)
    return structuredClone(
      (beforePrevious !== undefined
        ? state.earlierRewrites?.get(beforePrevious)
        : previous === undefined
          ? state.latestRewrite
          : state.rewrites?.get(previous)) ?? null,
    )
  }

  async getRepoBuildDigests(repo: string): Promise<Map<string, BuildDigest>> {
    return readPersistedBuildDigests(this, repo)
  }

  async append<T extends EventType>(slug: string, event: EventWrite<T>): Promise<EventEnvelope<T>> {
    const state = this.state(slug)
    const validated = validateEventWrite(event)
    const envelope = {
      build: slug,
      seq: state.events.length + 1,
      ts: this.now(),
      actor: validated.actor,
      type: validated.type,
      payload: validated.payload,
      compatibility: validated.compatibility,
    } as EventEnvelope<T>
    trackOpenBuild(this.openByRepo, state, envelope.type)
    recordBuildEvent(this.feeds, this.builds, state, envelope as AbEvent)
    this.advanceRepo(state.record.repo, slug, { kind: 'event', event: envelope as AbEvent })
    return envelope
  }

  async appendIfCurrent<T extends EventType>(
    slug: string,
    expectedSeq: number,
    event: EventWrite<T>,
  ): Promise<EventEnvelope<T> | null> {
    const state = this.state(slug)
    validateExpectedSeq(expectedSeq)
    const validated = validateEventWrite(event)

    // No await occurs between comparison and mutation. JavaScript's run-to-
    // completion semantics make this one atomic critical section even when
    // concurrent remote requests interleave elsewhere in the adapter.
    if (state.events.length !== expectedSeq) return null
    const envelope = {
      build: slug,
      seq: expectedSeq + 1,
      ts: this.now(),
      actor: validated.actor,
      type: validated.type,
      payload: validated.payload,
      compatibility: validated.compatibility,
    } as EventEnvelope<T>
    trackOpenBuild(this.openByRepo, state, envelope.type)
    recordBuildEvent(this.feeds, this.builds, state, envelope as AbEvent)
    this.advanceRepo(state.record.repo, slug, { kind: 'event', event: envelope as AbEvent })
    return envelope
  }

  async appendWithArtifacts<T extends EventType>(
    slug: string,
    artifacts: ArtifactInput[],
    makeEvent: (deposited: ArtifactMeta[]) => EventWrite<T>,
  ): Promise<{ event: EventEnvelope<T>; artifacts: ArtifactMeta[] }> {
    const state = this.state(slug)
    // Prepare phase — validate every input and store the blobs *before*
    // touching build state, mirroring the SQLite adapter: an invalid input
    // mid-bundle persists nothing, and orphaned blobs are harmless because
    // they are content-addressed (D6, §8.5).
    const prepared: {
      kind: string
      blobRef: string
      metadata: Record<string, unknown>
    }[] = []
    for (const artifact of artifacts) {
      if (!artifact.kind) throw new Error('artifact kind is required')
      const bytes = toBytes(artifact.content)
      const blobRef = contentHash(bytes)
      await this.blobs.put(blobRef, bytes)
      prepared.push({
        kind: artifact.kind,
        blobRef,
        metadata: structuredClone(artifact.metadata ?? {}),
      })
    }
    // Commit phase — fully synchronous (no await), so no interleaved writer
    // can slip between revision assignment, event validation, and the
    // deposits landing: "there is no state where an artifact exists without
    // its event or vice versa" (D6, §8.5). Everything is validated before
    // the first mutation, so no rollback path exists to get wrong.
    //
    // Ordering invariant (AUT-322): event validation precedes any retention
    // prune — validation runs before the deposit loop below, and the per-kind
    // prune happens inside that loop after the deposit, so a same-kind batch
    // whose prune scope covers a sibling never deletes that sibling before
    // the batch's event is validated.
    const ts = this.now()
    const nextRev = new Map<string, number>()
    const deposited: ArtifactMeta[] = prepared.map((p) => {
      const revision =
        nextRev.get(p.kind) ?? MemoryBuildStore.nextRevision(state.artifacts.get(p.kind))
      nextRev.set(p.kind, revision + 1)
      return {
        build: slug,
        kind: p.kind,
        revision,
        blobRef: p.blobRef,
        metadata: p.metadata,
        createdAt: ts,
      }
    })
    const validated = validateEventWrite(makeEvent(structuredClone(deposited)))
    for (const meta of deposited) {
      const revs = state.artifacts.get(meta.kind) ?? []
      revs.push(meta)
      state.artifacts.set(meta.kind, revs)
      this.pruneBuildKind(state, meta.kind)
    }
    const envelope = {
      build: slug,
      seq: state.events.length + 1,
      ts,
      actor: validated.actor,
      type: validated.type,
      payload: validated.payload,
      compatibility: validated.compatibility,
    } as EventEnvelope<T>
    trackOpenBuild(this.openByRepo, state, envelope.type)
    recordBuildEvent(this.feeds, this.builds, state, envelope as AbEvent)
    this.advanceRepo(state.record.repo, slug, { kind: 'event', event: envelope as AbEvent })
    return { event: envelope, artifacts: structuredClone(deposited) }
  }

  async appendWithArtifactsIfCurrent<T extends EventType>(
    slug: string,
    expectedSeq: number,
    artifacts: ArtifactInput[],
    makeEvent: (deposited: ArtifactMeta[]) => EventWrite<T>,
  ): Promise<{ event: EventEnvelope<T>; artifacts: ArtifactMeta[] } | null> {
    const state = this.state(slug)
    // Prepare phase — validate every input and store the blobs *before*
    // touching build state, mirroring the SQLite adapter: an invalid input
    // mid-bundle persists nothing, and orphaned blobs are harmless because
    // they are content-addressed (D6, §8.5).
    validateExpectedSeq(expectedSeq)
    const prepared: {
      kind: string
      blobRef: string
      metadata: Record<string, unknown>
    }[] = []
    for (const artifact of artifacts) {
      if (!artifact.kind) throw new Error('artifact kind is required')
      const bytes = toBytes(artifact.content)
      const blobRef = contentHash(bytes)
      await this.blobs.put(blobRef, bytes)
      prepared.push({
        kind: artifact.kind,
        blobRef,
        metadata: structuredClone(artifact.metadata ?? {}),
      })
    }
    // Commit phase — fully synchronous (no await), so no interleaved writer
    // can slip between revision assignment, event validation, and the
    // deposits landing: "there is no state where an artifact exists without
    // its event or vice versa" (D6, §8.5). Everything is validated before
    // the first mutation, so no rollback path exists to get wrong.
    //
    // Ordering invariant (AUT-322): event validation precedes any retention
    // prune — validation runs before the deposit loop below, and the per-kind
    // prune happens inside that loop after the deposit, so a same-kind batch
    // whose prune scope covers a sibling never deletes that sibling before
    // the batch's event is validated.
    if (state.events.length !== expectedSeq) return null
    const ts = this.now()
    const nextRev = new Map<string, number>()
    const deposited: ArtifactMeta[] = prepared.map((p) => {
      const revision =
        nextRev.get(p.kind) ?? MemoryBuildStore.nextRevision(state.artifacts.get(p.kind))
      nextRev.set(p.kind, revision + 1)
      return {
        build: slug,
        kind: p.kind,
        revision,
        blobRef: p.blobRef,
        metadata: p.metadata,
        createdAt: ts,
      }
    })
    const validated = validateEventWrite(makeEvent(structuredClone(deposited)))
    for (const meta of deposited) {
      const revs = state.artifacts.get(meta.kind) ?? []
      revs.push(meta)
      state.artifacts.set(meta.kind, revs)
      this.pruneBuildKind(state, meta.kind)
    }
    const envelope = {
      build: slug,
      seq: state.events.length + 1,
      ts,
      actor: validated.actor,
      type: validated.type,
      payload: validated.payload,
      compatibility: validated.compatibility,
    } as EventEnvelope<T>
    trackOpenBuild(this.openByRepo, state, envelope.type)
    recordBuildEvent(this.feeds, this.builds, state, envelope as AbEvent)
    this.advanceRepo(state.record.repo, slug, { kind: 'event', event: envelope as AbEvent })
    return { event: envelope, artifacts: structuredClone(deposited) }
  }

  async getEvents(
    slug: string,
    sinceSeq = 0,
    opts?: { waitSeconds?: number; signal?: AbortSignal },
  ): Promise<AbEvent[]> {
    return readEventsWithWait({
      read: async () => {
        const state = this.state(slug)
        return structuredClone(state.events.filter((e) => e.seq > sinceSeq)) as AbEvent[]
      },
      waitSeconds: opts?.waitSeconds,
      signal: opts?.signal,
      // Hosted budget: held build-event reads poll at most once per second
      // (AUT-383) — not the 25 ms stream default, which is presentation
      // content's cadence.
      pollMs: EVENT_WAIT_POLL_MS,
    })
  }

  async putArtifact(slug: string, artifact: ArtifactInput): Promise<ArtifactMeta> {
    const state = this.state(slug)
    if (!artifact.kind) throw new Error('artifact kind is required')
    const bytes = toBytes(artifact.content)
    const blobRef = contentHash(bytes)
    await this.blobs.put(blobRef, bytes)
    const revs = state.artifacts.get(artifact.kind) ?? []
    const meta: ArtifactMeta = {
      build: slug,
      kind: artifact.kind,
      revision: MemoryBuildStore.nextRevision(revs),
      blobRef,
      metadata: structuredClone(artifact.metadata ?? {}),
      createdAt: this.now(),
    }
    revs.push(meta)
    state.artifacts.set(artifact.kind, revs)
    this.pruneBuildKind(state, artifact.kind)
    touchBuild(this.feeds, this.builds, state, meta.createdAt)
    return structuredClone(meta)
  }

  async getArtifact(slug: string, kind: string, rev?: number): Promise<Artifact | null> {
    const state = this.state(slug)
    const revs = state.artifacts.get(kind)
    if (!revs || revs.length === 0) return null
    const meta =
      rev === undefined ? revs.at(-1) : revs.find((candidate) => candidate.revision === rev)
    if (!meta) return null
    const content = await this.blobs.get(meta.blobRef)
    if (!content) return null
    return { meta: structuredClone(meta), content }
  }

  async getLatestArtifactMeta(slug: string, kind: string): Promise<ArtifactMeta | null> {
    return structuredClone(this.state(slug).artifacts.get(kind)?.at(-1) ?? null)
  }

  async listArtifacts(slug: string, kind?: string): Promise<ArtifactMeta[]> {
    const state = this.state(slug)
    const all = [...state.artifacts.values()].flat()
    const filtered = kind ? all.filter((meta) => meta.kind === kind) : all
    return structuredClone(
      filtered.sort((a, b) => a.kind.localeCompare(b.kind) || a.revision - b.revision),
    )
  }

  async claimNodeWriter(slug: string, holder: string, ttlMs: number): Promise<boolean> {
    const state = this.state(slug)
    const now = this.clock().getTime()
    const lease = state.nodeWriter
    if (lease && lease.holder !== holder && lease.expiresAt > now) {
      return false
    }
    state.nodeWriter = { holder, expiresAt: now + ttlMs, ttlMs }
    touchBuild(this.feeds, this.builds, state, new Date(now).toISOString())
    return true
  }

  async renewNodeWriter(slug: string, holder: string): Promise<boolean> {
    const state = this.state(slug)
    const now = this.clock().getTime()
    const lease = state.nodeWriter
    if (!lease || lease.holder !== holder || lease.expiresAt <= now) {
      return false
    }
    lease.expiresAt = now + lease.ttlMs
    touchBuild(this.feeds, this.builds, state, new Date(now).toISOString())
    return true
  }

  async releaseNodeWriter(slug: string, holder: string): Promise<void> {
    const state = this.state(slug)
    if (state.nodeWriter?.holder === holder) {
      state.nodeWriter = undefined
      touchBuild(this.feeds, this.builds, state, this.now())
    }
  }

  async claimLease(slug: string, holder: string, ttlMs: number): Promise<boolean> {
    const state = this.state(slug)
    const now = this.clock().getTime()
    const lease = state.lease
    if (lease && lease.holder !== holder && lease.expiresAt > now) {
      return false
    }
    state.lease = { holder, expiresAt: now + ttlMs, ttlMs }
    this.wakeIndex.lease(slug, state.lease.expiresAt)
    touchBuild(this.feeds, this.builds, state, new Date(now).toISOString())
    return true
  }

  async heartbeat(slug: string, holder: string): Promise<boolean> {
    const state = this.state(slug)
    const now = this.clock().getTime()
    const lease = state.lease
    if (!lease || lease.holder !== holder || lease.expiresAt <= now) {
      return false
    }
    lease.expiresAt = now + lease.ttlMs
    this.wakeIndex.lease(slug, lease.expiresAt)
    state.record.heartbeatAt = new Date(now).toISOString()
    touchBuild(this.feeds, this.builds, state, state.record.heartbeatAt)
    return true
  }

  async releaseLease(slug: string, holder: string): Promise<void> {
    const state = this.state(slug)
    if (state.lease?.holder === holder) {
      state.lease = undefined
      this.wakeIndex.lease(slug, undefined)
      touchBuild(this.feeds, this.builds, state, this.now())
    }
  }

  subscribe(slug: string, opts: SubscribeOptions, onEvent: (event: AbEvent) => void): Unsubscribe {
    return pollingSubscribe((since) => this.getEvents(slug, since), opts, onEvent)
  }

  private repoState(repo: string): RepoState {
    const state = this.repos.get(repo)
    if (!state) throw new Error(`unknown repo "${repo}"`)
    return state
  }

  private repoSnapshot(state: RepoState): RepositoryRecord {
    return {
      ...(state.tick ? { tick: structuredClone(state.tick) } : {}),
      repo: state.record.repo,
      createdAt: state.record.createdAt,
      updatedAt: state.record.updatedAt,
      ...(state.record.heartbeatAt ? { heartbeatAt: state.record.heartbeatAt } : {}),
      ...(state.lease
        ? {
            lease: {
              holder: state.lease.holder,
              expiresAt: new Date(state.lease.expiresAt).toISOString(),
            },
          }
        : {}),
    }
  }

  async ensureRepo(repo: string): Promise<RepositoryRecord> {
    if (!repo) throw new Error('repo is required')
    let state = this.repos.get(repo)
    if (!state) {
      const ts = this.now()
      state = {
        record: { repo, createdAt: ts, updatedAt: ts },
        events: [],
        artifacts: new Map(),
      }
      this.repos.set(repo, state)
    }
    return this.repoSnapshot(state)
  }

  private readonly scanCadence = new Map<string, ScanCadence>()
  async getScanCadence(repo: string): Promise<ScanCadence | null> {
    return structuredClone(this.scanCadence.get(repo) ?? null)
  }
  async putScanCadence(
    repo: string,
    input: ScanCadence,
    allowClockRollback = false,
  ): Promise<void> {
    if (!this.repos.has(repo)) throw new Error(`unknown repo "${repo}"`)
    const cadence = scanCadenceSchema.parse(input)
    const previous = this.scanCadence.get(repo)
    if (
      !previous ||
      previous.scanSeq !== cadence.scanSeq ||
      (previous.scanSeq === cadence.scanSeq &&
        (allowClockRollback || Date.parse(cadence.startedAt) >= Date.parse(previous.startedAt)))
    )
      this.scanCadence.set(repo, structuredClone(cadence))
  }

  private readonly operators = new Map<string, Map<string, OperatorPresence>>()

  async upsertOperatorPresence(
    repo: string,
    input: OperatorIdentity,
    signal?: AbortSignal,
  ): Promise<OperatorPresence> {
    signal?.throwIfAborted()
    if (!repo) throw new Error('repo is required')
    const identity = operatorIdentitySchema.parse(input)
    let rows = this.operators.get(repo)
    if (!rows) {
      rows = new Map()
      this.operators.set(repo, rows)
    }
    const old = rows.get(identity.id)
    const row = {
      ...identity,
      repo,
      startedAt: old?.startedAt ?? identity.startedAt,
      heartbeatAt: new Date(
        Math.max(this.clock().getTime(), old ? Date.parse(old.heartbeatAt) : -Infinity),
      ).toISOString(),
    }
    rows.set(identity.id, row)
    return { ...row }
  }

  async removeOperatorPresence(repo: string, id: string): Promise<void> {
    id = operatorIdentitySchema.shape.id.parse(id)
    this.operators.get(repo)?.delete(id)
  }

  async listOperatorPresence(repo: string): Promise<OperatorPresence[]> {
    const cutoff = this.clock().getTime() - OPERATOR_PRESENCE_TTL_MS
    return [...(this.operators.get(repo)?.values() ?? [])]
      .filter((row) => Date.parse(row.heartbeatAt) > cutoff)
      .sort((a, b) => (a.id < b.id ? -1 : a.id > b.id ? 1 : 0))
      .map((row) => ({ ...row }))
  }

  async getRepo(repo: string): Promise<RepositoryRecord | null> {
    const state = this.repos.get(repo)
    return state ? this.repoSnapshot(state) : null
  }

  async appendRepo<T extends RepositoryEventType>(
    repo: string,
    event: RepositoryEventWrite<T>,
  ): Promise<RepositoryEventEnvelope<T>> {
    const state = this.repoState(repo)
    const validated = validateRepositoryEventWrite(event)
    const envelope = {
      repo,
      seq: state.events.length + 1,
      ts: this.now(),
      actor: validated.actor,
      type: validated.type,
      payload: validated.payload,
      compatibility: validated.compatibility,
    } as RepositoryEventEnvelope<T>
    state.events.push(structuredClone(envelope) as RepositoryEvent)
    this.advanceRepo(repo, undefined, { kind: 'repository', type: envelope.type })
    state.record.updatedAt = envelope.ts
    return envelope
  }

  async appendRepoIfCurrent<T extends RepositoryEventType>(
    repo: string,
    expectedSeq: number,
    event: RepositoryEventWrite<T>,
  ): Promise<RepositoryEventEnvelope<T> | null> {
    const state = this.repoState(repo)
    validateExpectedSeq(expectedSeq)
    const validated = validateRepositoryEventWrite(event)
    // No await between comparison and mutation: one atomic critical section.
    if (state.events.length !== expectedSeq) return null
    const envelope = {
      repo,
      seq: expectedSeq + 1,
      ts: this.now(),
      actor: validated.actor,
      type: validated.type,
      payload: validated.payload,
      compatibility: validated.compatibility,
    } as RepositoryEventEnvelope<T>
    state.events.push(structuredClone(envelope) as RepositoryEvent)
    this.advanceRepo(repo, undefined, { kind: 'repository', type: envelope.type })
    state.record.updatedAt = envelope.ts
    return envelope
  }

  async appendRepoWithArtifacts<T extends RepositoryEventType>(
    repo: string,
    artifacts: ArtifactInput[],
    makeEvent: (deposited: RepositoryArtifactMeta[]) => RepositoryEventWrite<T>,
  ): Promise<{
    event: RepositoryEventEnvelope<T>
    artifacts: RepositoryArtifactMeta[]
  }> {
    const state = this.repoState(repo)
    const prepared: {
      kind: string
      blobRef: string
      metadata: Record<string, unknown>
    }[] = []
    for (const artifact of artifacts) {
      if (!artifact.kind) throw new Error('artifact kind is required')
      const bytes = toBytes(artifact.content)
      const blobRef = contentHash(bytes)
      await this.blobs.put(blobRef, bytes)
      prepared.push({
        kind: artifact.kind,
        blobRef,
        metadata: structuredClone(artifact.metadata ?? {}),
      })
    }
    const ts = this.now()
    const nextRev = new Map<string, number>()
    const deposited = prepared.map((item): RepositoryArtifactMeta => {
      const revision =
        nextRev.get(item.kind) ?? MemoryBuildStore.nextRevision(state.artifacts.get(item.kind))
      nextRev.set(item.kind, revision + 1)
      return {
        repo,
        kind: item.kind,
        revision,
        blobRef: item.blobRef,
        metadata: item.metadata,
        createdAt: ts,
      }
    })
    // Ordering invariant (AUT-322): event validation precedes any retention
    // prune — validation runs before the deposit loop below, and the
    // per-kind prune happens inside that loop after the deposit (same shape
    // as `appendWithArtifacts` on the build side).
    const validated = validateRepositoryEventWrite(makeEvent(structuredClone(deposited)))
    for (const meta of deposited) {
      const revisions = state.artifacts.get(meta.kind) ?? []
      revisions.push(meta)
      state.artifacts.set(meta.kind, revisions)
      this.pruneRepoKind(state, meta.kind)
    }
    const envelope = {
      repo,
      seq: state.events.length + 1,
      ts,
      actor: validated.actor,
      type: validated.type,
      payload: validated.payload,
      compatibility: validated.compatibility,
    } as RepositoryEventEnvelope<T>
    state.events.push(structuredClone(envelope) as RepositoryEvent)
    this.advanceRepo(repo, undefined, { kind: 'repository', type: envelope.type })
    state.record.updatedAt = ts
    return { event: envelope, artifacts: structuredClone(deposited) }
  }

  async getRepoEvents(
    repo: string,
    sinceSeq = 0,
    opts?: { waitSeconds?: number; signal?: AbortSignal },
  ): Promise<RepositoryEvent[]> {
    return readEventsWithWait({
      read: async () => {
        return structuredClone(
          this.repoState(repo).events.filter((event) => event.seq > sinceSeq),
        ) as RepositoryEvent[]
      },
      waitSeconds: opts?.waitSeconds,
      signal: opts?.signal,
      // Hosted budget: held repository-event reads poll at most once per
      // second (AUT-383) — not the 25 ms stream default, which is
      // presentation content's cadence.
      pollMs: EVENT_WAIT_POLL_MS,
    })
  }

  async getRepoHighWater(repo: string): Promise<number> {
    return this.repoState(repo).events.at(-1)?.seq ?? 0
  }

  async getBuildEventPage(
    slug: string,
    since = 0,
    opts?: EventReadOptions,
  ): Promise<EventPage<AbEvent>> {
    validateEventCursor(since)
    if (opts?.through !== undefined) validateEventCursor(opts.through)
    let more = false
    const page = await readEventsWithWait({
      read: async () => {
        const through = Math.min(
          this.state(slug).events.length,
          opts?.through ?? Number.MAX_SAFE_INTEGER,
        )
        const selected = this.state(slug).events.slice(
          since,
          Math.min(through, since + BUILD_EVENT_PAGE_SIZE + 1),
        )
        more = selected.length > BUILD_EVENT_PAGE_SIZE
        return structuredClone(selected.slice(0, BUILD_EVENT_PAGE_SIZE))
      },
      waitSeconds: opts?.waitSeconds,
      signal: opts?.signal,
      pollMs: EVENT_WAIT_POLL_MS,
    })
    return { events: page, cursor: page.at(-1)?.seq ?? since, hasMore: more }
  }
  async getRepositoryTail(
    repo: string,
    since = 0,
    opts?: EventReadOptions,
  ): Promise<RepositoryEvent[]> {
    validateEventCursor(since)
    if (opts?.through !== undefined) validateEventCursor(opts.through)
    return readEventsWithWait({
      read: async () => {
        const head = await this.getRepoHighWater(repo)
        assertResumeWindow({ kind: 'repo', repo }, since, head)
        return structuredClone(
          this.repoState(repo).events.slice(since, Math.min(head, opts?.through ?? head)),
        )
      },
      waitSeconds: opts?.waitSeconds,
      signal: opts?.signal,
      pollMs: EVENT_WAIT_POLL_MS,
    })
  }
  async getHarvestHistoryPage(
    repo: string,
    before = Number.MAX_SAFE_INTEGER,
  ): Promise<EventPage<RepositoryEvent>> {
    validateEventCursor(before)
    const events = this.repoState(repo)
      .events.filter((event) => event.seq < before && event.type.startsWith('harvest.'))
      .reverse()
    const page = structuredClone(events.slice(0, BUILD_EVENT_PAGE_SIZE))
    return {
      events: page,
      cursor: page.at(-1)?.seq ?? before,
      hasMore: events.length > BUILD_EVENT_PAGE_SIZE,
    }
  }

  /** The scope's log tail, or `undefined` for a scope that does not exist. */
  private snapshotTail(scope: SnapshotScope): number | undefined {
    const events =
      scope.kind === 'build'
        ? this.builds.get(scope.slug)?.events
        : this.repos.get(scope.repo)?.events
    return events === undefined ? undefined : (events.at(-1)?.seq ?? 0)
  }

  /** Per-rollup-key serialization (SPEC §7.7). A memory store is one
   * in-process instance, so there is no other instance to coordinate with. */
  private rollupLocks = new KeyedMutex()

  async getReducerValue(
    scope: ReducerValueScope,
    request: ReducerValueRequest,
  ): Promise<ReducerValue> {
    if (scope.kind === 'rollup') return readRollupValue(scope, request, this.rollupStorage(scope))
    // Reject invalid requests before touching storage.
    resolveReducerValue(scope, request)
    if (request.reducer === 'buildStreamSeed' || request.reducer === 'repositoryAttention')
      return this.withSeedLock(scope, () => this.readSeedValue(scope, request))
    return this.readValue(scope, request)
  }

  /** The rollup engine's port over the `snapshots` map: the rollup row under
   * the rollup scope, absorbed contributions under each build's scope. */
  private rollupStorage(scope: RollupScope): RollupStorage {
    const repo = scope.repo
    const rowKey = (key: string) => `${rollupScopeKey(scope)}\u0000${key}`
    const head = () => this.getRepoChangePosition(repo)
    const read = async (key: string) => {
      const stored = this.snapshots.get(rowKey(key))
      return stored === undefined
        ? null
        : {
            version: stored.version,
            state: structuredClone(stored.state),
            token: JSON.stringify(stored),
          }
    }
    const advance: RollupAdvance = {
      head,
      read,
      changed: (since) => this.listBuildsChangedSince(repo, since),
      buildValue: async (slug, request) =>
        this.builds.has(slug) ? this.readValue({ kind: 'build', slug }, request) : null,
      contributions: async (key, slugs) => {
        const found = new Map<string, unknown>()
        for (const slug of slugs) {
          const stored = this.snapshots.get(
            `${snapshotScopeKey({ kind: 'build', slug })}\u0000${key}`,
          )
          if (stored !== undefined) found.set(slug, structuredClone(stored.state))
        }
        return found
      },
      // One synchronous block: conditional on the row read, then every write.
      commit: async (key, observed, row, contributionKey, writes) => {
        const current = this.snapshots.get(rowKey(key))
        if ((current === undefined ? null : JSON.stringify(current)) !== observed) return false
        this.snapshots.set(rowKey(key), {
          version: row.version,
          cursor: 0,
          state: JSON.parse(JSON.stringify(row.state)),
        })
        for (const [slug, contribution] of writes) {
          const cacheKey = `${snapshotScopeKey({ kind: 'build', slug })}\u0000${contributionKey}`
          if (contribution === null) this.snapshots.delete(cacheKey)
          else
            this.snapshots.set(cacheKey, {
              version: row.version,
              cursor: 0,
              state: JSON.parse(JSON.stringify(contribution)),
            })
        }
        return true
      },
      renew: async () => {},
    }
    return {
      now: () => this.clock(),
      buildReadConcurrency: 16,
      head,
      read,
      serialize: (key, run) => this.rollupLocks.run(rowKey(key), () => run(advance)),
    }
  }

  private async readSeedValue(
    scope: SnapshotScope,
    request: ReducerValueRequest,
  ): Promise<ReducerValue> {
    const { key } = resolveReducerValue(scope, request)
    const scopeKey = snapshotScopeKey(scope)
    if (this.snapshotTail(scope) === undefined) throw new Error('unknown reducer scope')
    const generations = this.seedGenerations.get(scopeKey) ?? {
      live: [],
      retired: new Set<string>(),
    }
    if (generations.retired.has(key)) throw new RetiredSeedGenerationError()
    if (generations.live.includes(key) && !this.snapshots.has(`${scopeKey}\u0000${key}`))
      throw new CheckpointIntegrityError('missing canonical stream seed')
    if (!generations.live.includes(key)) {
      generations.live.push(key)
      if (generations.live.length > 2) {
        const retired = generations.live.shift()!
        generations.retired.add(retired)
        this.seedCheckpoints.delete(`${scopeKey}\u0000${retired}`)
        this.snapshots.delete(`${scopeKey}\u0000${retired}`)
      }
      this.seedGenerations.set(scopeKey, generations)
    }
    return this.readValue(scope, request, {
      latest: async (identity, through) => {
        const checkpoints = this.seedCheckpoints.get(`${scopeKey}\u0000${identity}`)
        const cursor = Math.max(-1, ...[...(checkpoints?.keys() ?? [])].filter((c) => c <= through))
        return checkpoints?.get(cursor) ?? null
      },
      coverage: async (identity, cursor) =>
        this.seedCheckpoints.get(`${scopeKey}\u0000${identity}`)?.has(cursor) ?? false,
      publish: async (identity, snapshot, checkpoints) => {
        const cacheKey = `${scopeKey}\u0000${identity}`
        const next = new Map(this.seedCheckpoints.get(cacheKey))
        for (const checkpoint of checkpoints)
          next.set(checkpoint.cursor, structuredClone(checkpoint))
        for (const cursor of next.keys())
          if (cursor < snapshot.cursor - REPOSITORY_TAIL_WINDOW) next.delete(cursor)
        this.seedCheckpoints.set(cacheKey, next)
        this.snapshots.set(cacheKey, structuredClone(snapshot))
      },
    })
  }

  async getStreamSeed(scope: SnapshotScope, cursor: number): Promise<ReducerValue> {
    validateEventCursor(cursor)
    return this.withSeedLock(scope, async () => {
      const head = this.snapshotTail(scope)
      if (head === undefined) throw new Error('unknown reducer scope')
      assertResumeWindow(scope, cursor, head)
      const request = {
        reducer: scope.kind === 'build' ? 'buildStreamSeed' : 'repositoryAttention',
      }
      const current = await this.readSeedValue(scope, request)
      const { key, entry, reducer } = resolveReducerValue(scope, request)
      const checkpoint = this.seedCheckpoints
        .get(`${snapshotScopeKey(scope)}\u0000${key}`)
        ?.get(cursor)
      if (!checkpoint) throw new CheckpointIntegrityError('missing stream-seed checkpoint')
      const state = checkpoint.state as { acc: unknown }
      if (!entry.validate(state.acc))
        throw new CheckpointIntegrityError('corrupt stream-seed checkpoint')
      return {
        ...current,
        cursor,
        value: entry.value(reducer.finish(state.acc)),
      }
    })
  }

  private async readValue(
    scope: SnapshotScope,
    request: ReducerValueRequest,
    checkpoints?: import('./reducer-values').ReducerValueStorage['checkpoints'],
  ): Promise<ReducerValue> {
    return readReducerValue(scope, request, {
      ...(checkpoints ? { checkpoints } : {}),
      highWater: async () => {
        const tail = this.snapshotTail(scope)
        if (tail === undefined) throw new Error('unknown reducer scope')
        return tail
      },
      events: async (since, through) =>
        structuredClone(
          (scope.kind === 'build'
            ? this.state(scope.slug).events
            : this.repoState(scope.repo).events
          ).slice(since, through),
        ) as (AbEvent | RepositoryEvent)[],
      put: (key, snapshot) => this.putSnapshot(scope, key, snapshot),
      read: async (key) => {
        const snapshot = this.snapshots.get(`${snapshotScopeKey(scope)}\u0000${key}`)
        return snapshot === undefined
          ? null
          : {
              snapshot: structuredClone(snapshot),
              token: JSON.stringify(snapshot),
            }
      },
      repair: async (key, observed, snapshot) => {
        const cacheKey = `${snapshotScopeKey(scope)}\u0000${key}`
        const current = this.snapshots.get(cacheKey)
        const tail = this.snapshotTail(scope)
        if (
          !current ||
          JSON.stringify(current) !== observed.token ||
          tail === undefined ||
          snapshot.cursor > tail
        )
          return false
        if (observed.snapshot.cursor > snapshot.cursor && tail >= observed.snapshot.cursor)
          return false
        this.snapshots.set(cacheKey, JSON.parse(JSON.stringify(snapshot)))
        return true
      },
    })
  }

  async getReducerSnapshot(
    scope: SnapshotScope,
    reducer: string,
    version: number,
  ): Promise<ReducerSnapshot | null> {
    assertPublicSnapshotReducer(reducer)
    const tail = this.snapshotTail(scope)
    if (tail === undefined) return null
    const stored = this.snapshots.get(`${snapshotScopeKey(scope)}\u0000${reducer}`)
    if (stored === undefined || stored.version !== version || stored.cursor > tail) return null
    return {
      version: stored.version,
      cursor: stored.cursor,
      state: structuredClone(stored.state),
    }
  }

  async putReducerSnapshot(
    scope: SnapshotScope,
    reducer: string,
    snapshot: ReducerSnapshot,
  ): Promise<boolean> {
    assertPublicSnapshotReducer(reducer)
    return this.putSnapshot(scope, reducer, snapshot)
  }

  private async putSnapshot(
    scope: SnapshotScope,
    reducer: string,
    snapshot: ReducerSnapshot,
  ): Promise<boolean> {
    const tail = this.snapshotTail(scope)
    if (tail === undefined || snapshot.cursor > tail) return false
    const key = `${snapshotScopeKey(scope)}\u0000${reducer}`
    if (!snapshotSupersedes(snapshot, this.snapshots.get(key))) return false
    // The JSON round trip is the stored form every adapter shares, so callers
    // cannot alias what the store holds.
    this.snapshots.set(key, {
      version: snapshot.version,
      cursor: snapshot.cursor,
      state: JSON.parse(JSON.stringify(snapshot.state ?? null)),
    })
    return true
  }

  async getRepoStateEvents(repo: string): Promise<RepositoryEvent[]> {
    // The oracle runs on the in-memory journal itself, which keeps the pure
    // derivation honest against real adapter data.
    return structuredClone(
      projectRepositoryStateEvents(this.repoState(repo).events as RepositoryEvent[]),
    )
  }

  async putRepoArtifact(repo: string, artifact: ArtifactInput): Promise<RepositoryArtifactMeta> {
    const state = this.repoState(repo)
    if (!artifact.kind) throw new Error('artifact kind is required')
    const bytes = toBytes(artifact.content)
    const blobRef = contentHash(bytes)
    await this.blobs.put(blobRef, bytes)
    const revisions = state.artifacts.get(artifact.kind) ?? []
    const meta: RepositoryArtifactMeta = {
      repo,
      kind: artifact.kind,
      revision: MemoryBuildStore.nextRevision(revisions),
      blobRef,
      metadata: structuredClone(artifact.metadata ?? {}),
      createdAt: this.now(),
    }
    revisions.push(meta)
    state.artifacts.set(artifact.kind, revisions)
    this.pruneRepoKind(state, artifact.kind)
    state.record.updatedAt = meta.createdAt
    return structuredClone(meta)
  }

  async getRepoArtifact(
    repo: string,
    kind: string,
    rev?: number,
  ): Promise<RepositoryArtifact | null> {
    const revisions = this.repoState(repo).artifacts.get(kind)
    if (!revisions || revisions.length === 0) return null
    const meta =
      rev === undefined
        ? revisions.at(-1)
        : revisions.find((candidate) => candidate.revision === rev)
    if (!meta) return null
    const content = await this.blobs.get(meta.blobRef)
    return content ? { meta: structuredClone(meta), content } : null
  }

  async listRepoArtifacts(repo: string, kind?: string): Promise<RepositoryArtifactMeta[]> {
    const all = [...this.repoState(repo).artifacts.values()].flat()
    return structuredClone(
      (kind ? all.filter((meta) => meta.kind === kind) : all).sort(
        (a, b) => a.kind.localeCompare(b.kind) || a.revision - b.revision,
      ),
    )
  }

  private assetRows(
    repo: string,
    ticketId: string,
    kind: string,
    name: string,
    create: true,
  ): { meta: TicketAssetMeta; removed: boolean }[]
  private assetRows(
    repo: string,
    ticketId: string,
    kind: string,
    name: string,
  ): { meta: TicketAssetMeta; removed: boolean }[] | undefined
  private assetRows(
    repo: string,
    ticketId: string,
    kind: string,
    name: string,
    create = false,
  ): { meta: TicketAssetMeta; removed: boolean }[] | undefined {
    const ticketKey = JSON.stringify([repo, ticketId])
    const nameKey = JSON.stringify([kind, name])
    let names = this.ticketAssets.get(ticketKey)
    if (!names) {
      if (!create) return undefined
      names = new Map()
      this.ticketAssets.set(ticketKey, names)
    }
    let rows = names.get(nameKey)
    if (!rows && create) {
      rows = []
      names.set(nameKey, rows)
    }
    return rows
  }

  async ticketAssetLimits(_repo: string): Promise<TicketAssetLimits> {
    return { ...DEFAULT_TICKET_ASSET_LIMITS }
  }

  async putTicketAsset(
    repo: string,
    ticketId: string,
    asset: TicketAssetInput,
  ): Promise<TicketAssetMeta> {
    const size = validateTicketAssetInput(asset)
    const entries = await storeTicketAssetBlobs(this.blobs, asset.entries)
    const rows = this.assetRows(repo, ticketId, asset.kind, asset.name, true)
    const meta: TicketAssetMeta = {
      repo,
      ticketId,
      kind: asset.kind,
      name: asset.name,
      revision: MemoryBuildStore.nextRevision(rows.map((row) => row.meta)),
      layout: asset.layout,
      size,
      entries,
      createdAt: this.now(),
    }
    rows.push({ meta, removed: false })
    return structuredClone(meta)
  }

  async getTicketAsset(
    repo: string,
    ticketId: string,
    kind: string,
    name: string,
    rev?: number,
  ): Promise<TicketAsset | null> {
    const rows = this.assetRows(repo, ticketId, kind, name)
    const row =
      rev === undefined ? rows?.at(-1) : rows?.find((candidate) => candidate.meta.revision === rev)
    if (!row || row.removed) return null
    return loadTicketAsset(this.blobs, row.meta)
  }

  async getPinnedTicketAsset(
    slug: string,
    kind: string,
    name: string,
    rev?: number,
  ): Promise<TicketAsset | null> {
    return resolvePinnedAsset(this, slug, kind, name, rev)
  }

  async listTicketAssets(
    repo: string,
    ticketId: string,
    opts?: { revisions?: boolean },
  ): Promise<TicketAssetSummary[]> {
    const out: TicketAssetSummary[] = []
    const names = this.ticketAssets.get(JSON.stringify([repo, ticketId]))
    for (const rows of names?.values() ?? []) {
      if (opts?.revisions) {
        for (const row of rows) if (!row.removed) out.push(summarizeTicketAsset(row.meta))
      } else {
        const latest = rows.at(-1)
        if (latest && !latest.removed) out.push(summarizeTicketAsset(latest.meta))
      }
    }
    return out.sort(
      (a, b) =>
        a.kind.localeCompare(b.kind) || a.name.localeCompare(b.name) || a.revision - b.revision,
    )
  }

  async removeTicketAsset(
    repo: string,
    ticketId: string,
    kind: string,
    name: string,
  ): Promise<TicketAssetMeta | null> {
    const rows = this.assetRows(repo, ticketId, kind, name)
    const latest = rows?.at(-1)
    if (!rows || !latest || latest.removed) return null
    rows.push({
      meta: {
        ...latest.meta,
        revision: latest.meta.revision + 1,
        size: 0,
        entries: [],
        createdAt: this.now(),
      },
      removed: true,
    })
    return structuredClone(latest.meta)
  }

  async beginRepoTick(repo: string, holder: string): Promise<string | null> {
    const state = this.repoState(repo)
    if (
      !state.lease ||
      state.lease.holder !== holder ||
      state.lease.expiresAt <= this.clock().getTime()
    )
      return null
    const startedAt = this.now()
    state.tick = {
      run: holder,
      open: { startedAt },
      ...(state.tick?.finished ? { finished: state.tick.finished } : {}),
    }
    state.record.updatedAt = startedAt
    return startedAt
  }

  async finishRepoTick(
    repo: string,
    holder: string,
    completion: RepoTickCompletion,
    events: RepositoryEventWrite[],
  ): Promise<RepoTickFinish | null> {
    const validated = validateTickFinish(holder, completion, events)
    const state = this.repoState(repo)
    if (
      !state.lease ||
      state.lease.holder !== holder ||
      state.lease.expiresAt <= this.clock().getTime()
    )
      return null
    if (state.tick?.run !== holder || !state.tick.open) throw new Error('no open repository tick')
    const completedAt = this.now()
    const envelopes = validated.map((event, index) => ({
      ...event,
      repo,
      seq: state.events.length + index + 1,
      ts: completedAt,
    })) as RepositoryEvent[]
    state.tick = {
      run: holder,
      finished: {
        ...structuredClone(completion),
        run: holder,
        startedAt: state.tick.open.startedAt,
        completedAt,
      },
    }
    state.events.push(...structuredClone(envelopes))
    for (const event of envelopes)
      this.advanceRepo(repo, undefined, { kind: 'repository', type: event.type })
    state.record.updatedAt = completedAt
    return structuredClone({ observation: state.tick, events: envelopes })
  }

  async claimRepoLease(repo: string, holder: string, ttlMs: number): Promise<boolean> {
    const state = this.repoState(repo)
    const now = this.clock().getTime()
    if (state.lease && state.lease.holder !== holder && state.lease.expiresAt > now) {
      return false
    }
    if (state.lease?.holder !== holder) this.advanceRepo(repo)
    state.lease = { holder, expiresAt: now + ttlMs, ttlMs }
    state.record.updatedAt = new Date(now).toISOString()
    return true
  }

  async heartbeatRepo(repo: string, holder: string): Promise<boolean> {
    const state = this.repoState(repo)
    const now = this.clock().getTime()
    const lease = state.lease
    if (!lease || lease.holder !== holder || lease.expiresAt <= now) return false
    lease.expiresAt = now + lease.ttlMs
    state.record.heartbeatAt = new Date(now).toISOString()
    state.record.updatedAt = state.record.heartbeatAt
    return true
  }

  async releaseRepoLease(repo: string, holder: string): Promise<void> {
    const state = this.repoState(repo)
    if (state.lease?.holder === holder) {
      this.advanceRepo(repo)
      state.lease = undefined
      state.record.updatedAt = this.now()
    }
  }

  // ── Operator sessions (SPEC §7.1.1 — a third resource kind) ─────────

  private sessionState(id: string): SessionState {
    const state = this.sessions.get(id)
    if (!state) throw new Error(`unknown session "${id}"`)
    return state
  }

  private sessionSnapshot(state: SessionState): SessionRecord {
    return structuredClone(state.record)
  }

  async createSession(input: NewSessionInput): Promise<SessionRecord> {
    const operator = normalizeOperator(input.operator)
    if (!input.repo) throw new Error('repo is required')
    const ts = this.now()
    const id = `os_${crypto.randomUUID()}`
    const state: SessionState = {
      record: {
        id,
        repo: input.repo,
        operator,
        ...(input.title !== undefined ? { title: input.title } : {}),
        createdAt: ts,
        updatedAt: ts,
      },
      events: [],
      artifacts: new Map(),
    }
    // The record and its first fact land together: `session.created` (seq 1,
    // actor the operator) is validated and appended in the same synchronous
    // commit as the insert — there is no state where a session exists without
    // its creation fact (D6).
    const validated = validateSessionEventWrite({
      actor: humanActor(operator),
      type: 'session.created',
      payload: input.title !== undefined ? { title: input.title } : {},
    })
    state.events.push({
      session: id,
      seq: 1,
      ts,
      actor: validated.actor,
      type: validated.type,
      payload: validated.payload,
    } as SessionEvent)
    this.sessions.set(id, state)
    return this.sessionSnapshot(state)
  }

  async getSession(id: string): Promise<SessionRecord | null> {
    const state = this.sessions.get(id)
    return state ? this.sessionSnapshot(state) : null
  }

  async listSessions(repo: string): Promise<SessionRecord[]> {
    // Pinned tiebreak (store/types.ts): Map iteration is insertion order and
    // Map.set on an existing key preserves position, so insertion order *is*
    // creation order — the store-assigned monotonic creation sequence for
    // free, no counter needed. Sessions are never deleted, so ties never
    // reorder over time.
    return [...this.sessions.values()]
      .filter((state) => state.record.repo === repo)
      .map((state) => this.sessionSnapshot(state))
  }

  async appendSessionEvent<T extends SessionEventType>(
    id: string,
    event: SessionEventWrite<T>,
  ): Promise<SessionEventEnvelope<T>> {
    const state = this.sessionState(id)
    const validated = validateSessionEventWrite(event)
    const envelope = {
      session: id,
      seq: state.events.length + 1,
      ts: this.now(),
      actor: validated.actor,
      type: validated.type,
      payload: validated.payload,
    } as SessionEventEnvelope<T>
    state.events.push(structuredClone(envelope) as SessionEvent)
    state.record.updatedAt = envelope.ts
    return envelope
  }

  async appendSessionEventIfCurrent<T extends SessionEventType>(
    id: string,
    expectedSeq: number,
    event: SessionEventWrite<T>,
  ): Promise<SessionEventEnvelope<T> | null> {
    const state = this.sessionState(id)
    validateExpectedSeq(expectedSeq)
    const validated = validateSessionEventWrite(event)

    // No await occurs between comparison and mutation. JavaScript's run-to-
    // completion semantics make this one atomic critical section even when
    // concurrent remote requests interleave elsewhere in the adapter.
    if (state.events.length !== expectedSeq) return null
    const envelope = {
      session: id,
      seq: expectedSeq + 1,
      ts: this.now(),
      actor: validated.actor,
      type: validated.type,
      payload: validated.payload,
    } as SessionEventEnvelope<T>
    state.events.push(structuredClone(envelope) as SessionEvent)
    state.record.updatedAt = envelope.ts
    return envelope
  }

  async getSessionEvents(
    id: string,
    sinceSeq = 0,
    opts?: { waitSeconds?: number; signal?: AbortSignal },
  ): Promise<SessionEvent[]> {
    const read = async (): Promise<SessionEvent[]> =>
      structuredClone(this.sessionState(id).events.filter((event) => event.seq > sinceSeq))
    return readEventsWithWait({
      read,
      waitSeconds: opts?.waitSeconds,
      signal: opts?.signal,
      // Hosted budget: held session-event reads poll at most once per second
      // (AUT-383), matching the build and repository event reads — not the
      // 25 ms stream default, which is presentation content's cadence.
      pollMs: EVENT_WAIT_POLL_MS,
    })
  }

  async appendSessionWithArtifacts<T extends SessionEventType>(
    id: string,
    artifacts: ArtifactInput[],
    makeEvent: (deposited: SessionArtifactMeta[]) => SessionEventWrite<T>,
  ): Promise<{
    event: SessionEventEnvelope<T>
    artifacts: SessionArtifactMeta[]
  }> {
    const state = this.sessionState(id)
    const prepared: {
      kind: string
      blobRef: string
      metadata: Record<string, unknown>
    }[] = []
    for (const artifact of artifacts) {
      if (!artifact.kind) throw new Error('artifact kind is required')
      const bytes = toBytes(artifact.content)
      const blobRef = contentHash(bytes)
      await this.blobs.put(blobRef, bytes)
      prepared.push({
        kind: artifact.kind,
        blobRef,
        metadata: structuredClone(artifact.metadata ?? {}),
      })
    }
    // Same shape as `appendRepoWithArtifacts`: everything is validated before
    // the first mutation, so the synchronous commit has no rollback path to
    // get wrong (D6) and the validation-before-prune invariant (AUT-322)
    // holds trivially — session artifacts are not retention-managed.
    const ts = this.now()
    const nextRev = new Map<string, number>()
    const deposited = prepared.map((item): SessionArtifactMeta => {
      const revision =
        nextRev.get(item.kind) ?? MemoryBuildStore.nextRevision(state.artifacts.get(item.kind))
      nextRev.set(item.kind, revision + 1)
      return {
        session: id,
        kind: item.kind,
        revision,
        blobRef: item.blobRef,
        metadata: item.metadata,
        createdAt: ts,
      }
    })
    const validated = validateSessionEventWrite(makeEvent(structuredClone(deposited)))
    for (const meta of deposited) {
      const revisions = state.artifacts.get(meta.kind) ?? []
      revisions.push(meta)
      state.artifacts.set(meta.kind, revisions)
    }
    const envelope = {
      session: id,
      seq: state.events.length + 1,
      ts,
      actor: validated.actor,
      type: validated.type,
      payload: validated.payload,
    } as SessionEventEnvelope<T>
    state.events.push(structuredClone(envelope) as SessionEvent)
    state.record.updatedAt = ts
    return { event: envelope, artifacts: structuredClone(deposited) }
  }

  async putSessionArtifact(id: string, artifact: ArtifactInput): Promise<SessionArtifactMeta> {
    const state = this.sessionState(id)
    if (!artifact.kind) throw new Error('artifact kind is required')
    const bytes = toBytes(artifact.content)
    const blobRef = contentHash(bytes)
    await this.blobs.put(blobRef, bytes)
    const revisions = state.artifacts.get(artifact.kind) ?? []
    const meta: SessionArtifactMeta = {
      session: id,
      kind: artifact.kind,
      revision: MemoryBuildStore.nextRevision(revisions),
      blobRef,
      metadata: structuredClone(artifact.metadata ?? {}),
      createdAt: this.now(),
    }
    revisions.push(meta)
    state.artifacts.set(artifact.kind, revisions)
    state.record.updatedAt = meta.createdAt
    return structuredClone(meta)
  }

  async getSessionArtifact(
    id: string,
    kind: string,
    rev?: number,
  ): Promise<SessionArtifact | null> {
    const revisions = this.sessionState(id).artifacts.get(kind)
    if (!revisions || revisions.length === 0) return null
    const meta =
      rev === undefined
        ? revisions.at(-1)
        : revisions.find((candidate) => candidate.revision === rev)
    if (!meta) return null
    const content = await this.blobs.get(meta.blobRef)
    return content ? { meta: structuredClone(meta), content } : null
  }

  async listSessionArtifacts(id: string, kind?: string): Promise<SessionArtifactMeta[]> {
    const all = [...this.sessionState(id).artifacts.values()].flat()
    return structuredClone(
      (kind ? all.filter((meta) => meta.kind === kind) : all).sort(
        (a, b) => a.kind.localeCompare(b.kind) || a.revision - b.revision,
      ),
    )
  }

  // ── Streams (SPEC §7.6 — the third primitive) ───────────────────────────

  private streamState(streamId: string): StreamState {
    const state = this.streams.get(streamId)
    if (!state) throw new Error(`unknown stream "${streamId}"`)
    return state
  }

  private snapshotStream(state: StreamState): StreamRecord {
    return structuredClone(state.record)
  }

  /** Stream-chunk retention (SPEC §7.6, deposit-path and count-based like
   * artifact retention): at create, drop the chunks of every previously
   * closed stream in the same scope except the most recently closed one.
   * Records and finalized artifacts are never touched; open streams are
   * never pruned. Runs in the same synchronous commit as the create. */
  private pruneStreamChunksInCommit(scope: StreamScope): void {
    const inScope = [...this.streams.values()].filter(
      (state) =>
        state.record.status === 'closed' &&
        state.record.scope.kind === scope.kind &&
        (scope.kind === 'build'
          ? state.record.scope.kind === 'build' && state.record.scope.build === scope.build
          : scope.kind === 'repo'
            ? state.record.scope.kind === 'repo' && state.record.scope.repo === scope.repo
            : state.record.scope.kind === 'session' &&
              state.record.scope.session === scope.session),
    )
    if (inScope.length <= 1) return
    // Most recently closed survives (order by closedAt, tie-break by id).
    const keep = inScope
      .map((state) => state.record)
      .sort(
        (a, b) => (a.closedAt ?? '').localeCompare(b.closedAt ?? '') || a.id.localeCompare(b.id),
      )
      .at(-1)!
    for (const state of inScope) {
      if (state.record.id !== keep.id) state.chunks = []
    }
  }

  async createStream(scope: StreamScope, label: string): Promise<StreamRecord> {
    if (!label) throw new Error('stream label is required')
    if (scope.kind === 'build') this.state(scope.build)
    else if (scope.kind === 'repo') this.repoState(scope.repo)
    else this.sessionState(scope.session)
    const id = `st_${crypto.randomUUID()}`
    const record: StreamRecord = {
      id,
      scope: structuredClone(scope),
      label,
      format: STREAM_FORMAT,
      status: 'open',
      createdAt: this.now(),
    }
    // Synchronous commit: the retention prune and the insert are one step.
    this.pruneStreamChunksInCommit(record.scope)
    this.streams.set(id, { record, chunks: [] })
    return this.snapshotStream(this.streamState(id))
  }

  async appendStreamParts(streamId: string, parts: StreamPart[]): Promise<StreamChunk> {
    // Validate and size-check before taking the per-stream lock, so invalid
    // input keeps its current error precedence (AUT-348).
    validateStreamParts(parts)
    const bytes = serializedBatchSize(parts)
    if (bytes > STREAM_BATCH_MAX_BYTES) throw new StreamBatchTooLargeError(bytes)
    // The per-stream lock covers the closed check and the mutation as one
    // critical section: an append issued during a close waits for the close
    // to commit, then fails the status check with an explicit
    // StreamClosedError instead of being silently omitted from the artifact.
    return this.streamLocks.run(streamId, () => {
      const state = this.streamState(streamId)
      if (state.record.status === 'closed') throw new StreamClosedError(streamId)
      const chunk: StreamChunk = {
        stream: streamId,
        seq: state.chunks.length + 1,
        ts: this.now(),
        parts: structuredClone(parts),
      }
      state.chunks.push(chunk)
      return structuredClone(chunk)
    })
  }

  async readStream(
    streamId: string,
    opts?: { since?: number; waitSeconds?: number; signal?: AbortSignal },
  ): Promise<StreamRead> {
    const read = async (): Promise<StreamRead> => {
      const state = this.streamState(streamId)
      const record = state.record
      return {
        chunks: structuredClone(state.chunks.filter((chunk) => chunk.seq > (opts?.since ?? 0))),
        status: record.status,
        ...(record.outcome !== undefined ? { outcome: record.outcome } : {}),
        ...(record.artifact !== undefined ? { artifact: structuredClone(record.artifact) } : {}),
      }
    }
    return readStreamWithWait({
      read,
      waitSeconds: opts?.waitSeconds,
      signal: opts?.signal,
    })
  }

  async closeStream(streamId: string, outcome: StreamOutcome): Promise<StreamRecord> {
    // The per-stream lock covers prepare and commit as one critical section
    // (AUT-348): the commit is synchronous, so with the lock held, no in-
    // process append can land inside the prepare window — one that waits
    // instead rejects on the closed check below.
    return this.streamLocks.run(streamId, async () => {
      const state = this.streamState(streamId)
      if (state.record.status === 'closed') return this.snapshotStream(state)
      // Prepare phase — assemble and store the blob before touching stream
      // state (mirrors appendWithArtifacts: content-addressed orphans are
      // harmless; a deposit failure leaves the stream open and unwritten).
      const { document, droppedPartCount } = await assembleUIMessageDocument(
        structuredClone(state.chunks.flatMap((chunk) => chunk.parts)),
      )
      const ts = this.now()
      const record = structuredClone(state.record)
      const input = streamArtifactInput(
        record.id,
        record.scope,
        record.label,
        outcome,
        document,
        state.chunks.length,
        droppedPartCount,
      )
      const bytes = toBytes(input.content)
      const blobRef = contentHash(bytes)
      await this.blobs.put(blobRef, bytes)
      // Commit phase — fully synchronous (no await), so no interleaved writer
      // can slip between the artifact deposit and the close landing. A close
      // that raced us through the prepare phase wins; ours is the no-op.
      const closed: StreamRecord = {
        ...record,
        status: 'closed',
        closedAt: ts,
        outcome,
        artifact: { kind: input.kind, revision: 0, blobRef },
      }
      // A close that raced us through the prepare phase wins; ours is the no-op.
      const fresh = this.streams.get(streamId)
      if (fresh && fresh.record.status === 'closed') return this.snapshotStream(fresh)
      state.record = closed
      if (record.scope.kind === 'build') {
        const meta: ArtifactMeta = {
          build: record.scope.build,
          kind: input.kind,
          revision: 0,
          blobRef,
          metadata: structuredClone(input.metadata),
          createdAt: ts,
        }
        const buildState = this.state(record.scope.build)
        const revs = buildState.artifacts.get(input.kind) ?? []
        revs.push(meta)
        buildState.artifacts.set(input.kind, revs)
      } else if (record.scope.kind === 'repo') {
        const repoMeta: RepositoryArtifactMeta = {
          repo: record.scope.repo,
          kind: input.kind,
          revision: 0,
          blobRef,
          metadata: structuredClone(input.metadata),
          createdAt: ts,
        }
        const repoState = this.repoState(record.scope.repo)
        const revs = repoState.artifacts.get(input.kind) ?? []
        revs.push(repoMeta)
        repoState.artifacts.set(input.kind, revs)
      } else {
        const sessionMeta: SessionArtifactMeta = {
          session: record.scope.session,
          kind: input.kind,
          revision: 0,
          blobRef,
          metadata: structuredClone(input.metadata),
          createdAt: ts,
        }
        const sessionState = this.sessionState(record.scope.session)
        const revs = sessionState.artifacts.get(input.kind) ?? []
        revs.push(sessionMeta)
        sessionState.artifacts.set(input.kind, revs)
      }
      return this.snapshotStream(state)
    })
  }

  async getStream(streamId: string): Promise<StreamRecord | null> {
    const state = this.streams.get(streamId)
    return state ? this.snapshotStream(state) : null
  }

  async listStreams(scope: StreamScope): Promise<StreamRecord[]> {
    // A list of nothing is nothing: an unknown scope lists empty (only
    // createStream requires the scope's resource to exist).
    const records = [...this.streams.values()]
      .filter(
        (state) =>
          state.record.scope.kind === scope.kind &&
          (scope.kind === 'build'
            ? state.record.scope.kind === 'build' && state.record.scope.build === scope.build
            : scope.kind === 'repo'
              ? state.record.scope.kind === 'repo' && state.record.scope.repo === scope.repo
              : state.record.scope.kind === 'session' &&
                state.record.scope.session === scope.session),
      )
      .map((state) => this.snapshotStream(state))
    // Pinned tiebreak (store/types.ts): Map iteration is insertion order and
    // Map.set on an existing key preserves position, so insertion order *is*
    // creation order — the store-assigned monotonic creation sequence for
    // free, no counter needed. Streams are never deleted (retention prunes
    // stream_chunks only), so ties never reorder over time.
    return records
  }

  async close(): Promise<void> {
    // Nothing to release.
  }
}
