import type { ScanCadence } from './scan-cadence'
import type { BoundedEventReads } from './event-reads'
import type { OperatorIdentity, OperatorPresence } from './operator-presence'
export type { OperatorIdentity, OperatorPresence } from './operator-presence'
import type {
  BuildPage,
  BuildPageOptions,
  ChangedBuilds,
  ChangedBuildsOptions,
  MergedBuildPage,
  MergedBuildPageOptions,
} from './build-feed'
import type {
  RelatedBuild,
  RelatedBuildQuery,
  SlotIdleVerdict,
  WorkBuild,
  WorkBuildQuery,
} from './wake-index'
export type {
  RelatedBuild,
  RelatedBuildQuery,
  SlotIdleVerdict,
  WorkBuild,
  WorkBuildDue,
  WorkBuildFlag,
  WorkBuildQuery,
  WorkDuty,
} from './wake-index'
import type { LandingEntry, LandingQuery } from './landing-index'
export type { LandingEntry, LandingQuery } from './landing-index'
import type { RepoReadiness } from './readiness'
export type { RepoReadiness } from './readiness'
export type {
  BuildPage,
  BuildPageFilters,
  BuildPageKind,
  BuildPageOptions,
  ChangedBuild,
  ChangedBuilds,
  ChangedBuildsOptions,
  MergedBuild,
  MergedBuildPage,
  MergedBuildPageOptions,
  MergedBuildTarget,
} from './build-feed'
import type { ReducerValueRequest, ReducerValue } from './reducer-values'
/**
 * The BuildStore seam (SPEC §7): the durable home of everything a build
 * produces — events, artifacts, transcripts — one logical place whether
 * builds run locally or in ten remote sandboxes.
 *
 * Deliberately narrow (§7.2): runners need `append`, `putArtifact`,
 * `getArtifact`, `getEvents(since)`; operator UIs add `listBuilds` and
 * `subscribe`. Liveness (lease + heartbeat) is mutable columns, never events
 * (§15.2.6).
 *
 * Every adapter must satisfy the contract suite in `store/contract.ts`.
 */
import type { AbEvent, EventEnvelope, EventWrite } from '../events/catalog'
import type { EventType, EventPayload } from '../events/payloads'
import type {
  RepositoryEvent,
  RepositoryEventEnvelope,
  RepositoryEventType,
  RepositoryEventWrite,
} from '../events/repository'
import type {
  SessionEvent,
  SessionEventEnvelope,
  SessionEventType,
  SessionEventWrite,
} from '../events/sessions'
export type { SessionEventEnvelope }
import type { TicketRef } from '../ontology'
import type { ReducerSnapshot, ReducerValueScope, RollupScope, SnapshotScope } from './snapshots'
export type { ReducerSnapshot, ReducerValueScope, RollupScope, SnapshotScope }
import type {
  TicketAsset,
  TicketAssetInput,
  TicketAssetLimits,
  TicketAssetMeta,
  TicketAssetSummary,
} from './ticket-assets'
import type {
  StreamChunk,
  StreamOutcome,
  StreamPart,
  StreamRead,
  StreamRecord,
  StreamScope,
} from './streams/types'
export type { StreamRecord, StreamScope }

/** Injectable time source — adapters take one so tests are deterministic. */
export type Clock = () => Date

export const systemClock: Clock = () => new Date()

export interface BuildRecord {
  slug: string
  repo: string
  /** Normalized git origin URL of the build's repository, absent when the
   * repo had no origin remote at dispatch time. A location-independent
   * secondary identity: ambient reads may accept a differently located
   * checkout of the same repository by origin equality (repo stays primary). */
  repoOrigin?: string
  ticket?: TicketRef
  branch?: string
  createdAt: string
  updatedAt: string
  /** Runner lease — mutable liveness, never events (§15.2.6). */
  lease?: { holder: string; expiresAt: string }
  heartbeatAt?: string
}

export interface NewBuildInput {
  slug: string
  repo: string
  /** See BuildRecord.repoOrigin. */
  repoOrigin?: string
  ticket?: TicketRef
  branch?: string
  /** The creating preparation attempt, sent only when `buildCreationIdentity`
   * answers `'keyed'`. A store that allocates the canonical slug derives it
   * from (repo, slug, creationKey) with `creationBuildSlug` and creates at
   * most one build per key; exact-slug adapters ignore it. */
  creationKey?: string
  /** The build's `build.created` fact, appended as seq 1 in the same atomic
   * step as the record: both exist or neither does, so the claim-time facts it
   * freezes (ticket assets, SPEC §6.3) can never be lost to a crash between
   * the two writes. An invalid payload, or any other event type, rejects and
   * creates nothing. */
  created?: EventWrite<'build.created'>
}

export interface ArtifactMeta {
  build: string
  kind: string
  /** 0-based per kind: first deposit of a kind is rev 0 (SPEC §6.3). */
  revision: number
  /** Content address: sha256 hex of the blob (SPEC §7.1). */
  blobRef: string
  metadata: Record<string, unknown>
  createdAt: string
}

/** The projection of one build's event log onto exactly the two facts an
 * operator dashboard needs from every build (AUT-487): the latest terminal
 * fact's kind — `done` for `build.completed`, `aborted` for `build.aborted`,
 * in-order overwrite, exactly `reduceBuild`'s terminal rule — and the seqs of
 * the log's `observation.recorded` occurrences. `terminal` is absent while
 * the log carries neither terminal fact (a queued, running, paused, blocked,
 * or mid-cleanup build). Everything else a dashboard shows comes from the
 * journal, the build records, and the full histories of just the builds that
 * render rows. Nothing is persisted: every adapter derives the digest from
 * the event log on each call, so the log stays the sole authority and the
 * digest can always be discarded and rebuilt. */
/** The open ticket wait a build digest carries: the wait id, its
 * escalation, and the tickets it waits on. */
export interface BuildDigestTicketWait {
  id: string
  escalation: string
  tickets: TicketRef[]
}

/** One entry of `BuildStore.listOpenBuilds`: a nonterminal build's record
 * with its persisted digest. */
export interface OpenBuild {
  record: BuildRecord
  digest: BuildDigest
}

export interface BuildDigest {
  compatibility?: import('../events/compatibility').CompatibilityState
  /** A kernel landing requested an audit and no audit settlement has followed. */
  integrationAuditPending?: true
  /** Compact confirmed landing evidence for admission; avoids full build reads. */
  mergedSha?: string
  nodeContribution?: EventPayload<'node.contribution-recorded'>
  kind?: 'work' | 'node'
  /** Build slot-admission priority when non-normal; omitted for normal. */
  priority?: import('../kernel/dispatch-capacity').MarkedPriority
  /** Sorted node build slugs the build's target or parent moves have ever
   * named; a monotone superset of its node relationships. Current adapters
   * always present it, possibly empty; it is absent only in an older peer's
   * answer, so read it through `digestNodeTargets`. */
  nodeTargets?: string[]
  nodeOpened?: true
  prClosed?: true
  /** Latest landing, contribution, completion or abort fact sequence. */
  readinessChangeSeq?: number
  slug: string
  terminal?: 'done' | 'aborted'
  /** A ticket wait was requested and the dispatcher has not yet accepted or
   * refused it — the one signal that makes its wait stage read the build. */
  waitPending?: true
  /** An entered ticket wait that has not ended (by `wait.ended`, an answer
   * to its escalation, or the dispatcher's `policy/wait-unresolvable`
   * raise) — the one signal that makes the dispatcher's release stage
   * consider the build. */
  ticketWait?: BuildDigestTicketWait
  /** A node's optimization signal: `false` for a plain node, absent for a
   * leaf. The one signal that makes the dispatcher's proposer stage and the
   * attempt creation hold read a node; absent on a node only in an older
   * peer's answer, so read it through `digestOptimization`. */
  optimization?: false | import('../kernel/optimization').OptimizationSignal
  /** Ascending-seq `{seq, ts}` pairs for every `observation.recorded` in the
   * build's log; `ts` is the event envelope timestamp (AUT-521: the harvest
   * pressure gate measures drift from the oldest unclaimed occurrence's ts,
   * so per-occurrence timestamps travel with the digest). */
  observations: { seq: number; ts: string }[]
  /** Envelope ts of the log's latest `pr.merged` event, absent when the log
   * has none (AUT-521: latest-wins suffices for drift, which counts a build
   * when any of its merges is strictly after the oldest unclaimed
   * observation). */
  merged?: string
  /** A `pr-attachment.hosted` has no later matching `pr-attachment.reclaimed`
   * (the `pendingPrAttachmentReclaims` rule). Absent otherwise. */
  reclaimPending?: true
  /** The latest `execution.started` has no later `execution.ended` with the
   * same `instance` (the `openExecution` rule). Absent otherwise. */
  executionOpen?: true
  /** Every `execution.started` and `execution.ended` the build recorded:
   * what an optimization node's activity pass compares with the facts its
   * clock has accounted. Always present from current stores; absent only
   * from an older service's answer. */
  executionFacts?: number
  /** An optimization node has a settled, non-accepted attempt whose ticket
   * has not moved to the rejected role yet: a post-terminal duty that keeps
   * a completed node polled, like `reclaimPending`. Absent otherwise. */
  rejectionsPending?: true
  /** A completed build whose PR merged still has an open workspace (its
   * latest `workspace.provisioned` / `workspace.cleanup-required` has no
   * later `workspace.released`): a post-terminal cleanup duty that keeps the
   * build janitor-visited, like `reclaimPending`. Absent otherwise. */
  releasePending?: true
}

export type RepoTickCompletion =
  | {
      outcome: 'completed'
      counters: RepositoryEventEnvelope<'dispatcher.tick-completed'>['payload']['counters']
    }
  | {
      outcome: 'failed'
      error: string
      forgeRequests?: import('../ports/forge-telemetry').ForgeRequestCounts
    }

/** Bounded operational telemetry; never workflow or queue authority. */
export interface RepoTickObservation {
  /** The run that last began or finished a tick. */
  run: string
  open?: { startedAt: string }
  /** Retained across begin, even when the next run has a different holder. */
  finished?: RepoTickCompletion & {
    run: string
    startedAt: string
    completedAt: string
  }
}
export interface RepoTickFinish {
  observation: RepoTickObservation
  events: RepositoryEvent[]
}

export interface RepositoryRecord {
  repo: string
  createdAt: string
  updatedAt: string
  tick?: RepoTickObservation
  /** Repository workflow lease (harvest single-flight), separate from builds. */
  lease?: { holder: string; expiresAt: string }
  heartbeatAt?: string
}

export interface RepositoryArtifactMeta {
  repo: string
  kind: string
  revision: number
  blobRef: string
  metadata: Record<string, unknown>
  createdAt: string
}

export interface RepositoryArtifact {
  meta: RepositoryArtifactMeta
  content: Uint8Array
}

/** An operator session: hosted-only durable orchestrator-conversation state
 * (SPEC §7.1.1). The record carries only identity and timestamps; everything
 * else — status, open turn, pending approval, wake settings — is a reduction
 * of the session's own event log (the hosted package's session-reducer.ts),
 * never a column. */
export interface SessionRecord {
  /** Store-assigned (`os_<uuid>`). */
  id: string
  repo: string
  /** The owning operator's normalized identity (trimmed nonblank — the same
   * normalization `OperatorTokenScope` applies). A session belongs to its
   * creating operator. */
  operator: string
  title?: string
  createdAt: string
  updatedAt: string
}

export interface NewSessionInput {
  repo: string
  operator: string
  title?: string
}

/** The operator identity's one normalization — trimmed, nonblank. The same
 * normalization `OperatorTokenScope` applies to its `user` claim, so a token's
 * user matches the session records it creates. */
export function normalizeOperator(operator: string): string {
  const trimmed = operator.trim()
  if (!trimmed) throw new Error('operator is required')
  return trimmed
}

export interface SessionArtifactMeta {
  session: string
  kind: string
  /** 0-based per kind, like build and repository artifacts (§6.3). */
  revision: number
  blobRef: string
  metadata: Record<string, unknown>
  createdAt: string
}

export interface SessionArtifact {
  meta: SessionArtifactMeta
  content: Uint8Array
}

export interface ArtifactInput {
  kind: string
  content: string | Uint8Array
  metadata?: Record<string, unknown>
}

export interface Artifact {
  meta: ArtifactMeta
  content: Uint8Array
}

/**
 * Content-addressed blob storage (SPEC §7.1) — a plain directory locally,
 * any object store remotely. The database stores refs, never bulk content.
 * The interface is deliberately this narrow; do not widen it.
 */
export interface BlobStore {
  put(hash: string, bytes: Uint8Array): Promise<void>
  get(hash: string): Promise<Uint8Array | null>
}

export type Unsubscribe = () => void

export interface SubscribeOptions {
  /** Deliver events with seq strictly greater than this (default 0 = all). */
  fromSeq?: number
  /** Poll interval for the current polling implementation (§7.2). In bounded-wait
   * mode (`waitSeconds` set) it is the floor between request *starts* —
   * elapsed request time counts toward the gap. */
  pollMs?: number
  /** Bounded-wait window in whole seconds. When set against a store whose
   * event reads honor the bound (an `http(s)` store's server holds the
   * request), each poll cycle issues one held request instead of polling
   * every `pollMs`; delivery latency drops to about one server-side poll.
   * The adapter clamps at its own ceiling; it never rejects. */
  waitSeconds?: number
}

export interface BuildStore extends BoundedEventReads {
  /** Optional provider-owned evidence. Absent/unknown evidence requires
   * cutover; journal write admission is checked separately before yield. */
  inspectDispatcherOverlap?(signal: AbortSignal): Promise<{
    compatible: boolean
    evidence: string
  }>

  /** Catalog used for event-derived batch answers, when known by this adapter. */
  readonly catalogIdentity?: string
  /** Reads cross a network boundary; presentation polling may use a relaxed cadence. */
  readonly networkReads?: boolean
  /** Return an interface-enforced handle with authority over exactly `slug`.
   * The handle retains this shape so foreign/admin calls fail loudly. */
  scopeBuild(slug: string): BuildScopedStore

  /** How `createBuild` chooses the canonical slug. Absent: exactly
   * `input.slug`. `'keyed'`: `input.slug`, or `creationBuildSlug(repo, slug,
   * creationKey)` when a key is sent. `'allocated'`: possibly a slug the
   * caller never learns if the response is lost, so absence at a known slug
   * proves nothing. */
  buildCreationIdentity?(): Promise<'keyed' | 'allocated'>
  createBuild(input: NewBuildInput): Promise<BuildRecord>
  getBuild(slug: string): Promise<BuildRecord | null>
  listBuilds(): Promise<BuildRecord[]>
  /**
   * Read-only exact-repo listing, ordered by creation time then slug.
   * Records (including ticket projection) match the filtered global listing.
   * Unknown/build-less repos return [] without creating a repository journal.
   */
  listBuildsForRepo(repo: string): Promise<BuildRecord[]>

  /** Repository-wide change position, a canonical unsigned decimal string.
   * Advances atomically with repository/build event insertions, build creation,
   * and stored repository lease holder transitions. Positions are ordered: a
   * later such write yields a strictly greater value, compared numerically
   * (`compareChangePositions`). Unknown repos return "0" without creating
   * state. Renewals/heartbeats and passive expiry do not move it. Independent
   * of event cursors; consumers periodically refresh mutable facts outside its
   * coverage. */
  getRepoChangePosition(repo: string): Promise<string>

  /**
   * The changed-builds feed: builds of `repo` whose latest change position is
   * greater than `position`, ascending by position, each once at its latest
   * position. A build's position moves in the same transaction as its creation
   * and every build event. The returned `position` is the repository head,
   * read in the same snapshot, so a caller may save it as its next watermark.
   * Cost is proportional to the answer and reads no event rows. An unknown
   * repository answers `{position: '0', builds: []}` and creates no state; an
   * argument at or above the head answers no builds; a head below the
   * argument means the repository was reset. A non-canonical position rejects
   * with `BuildFeedValidationError`.
   *
   * With `{ wake: true }` it is the wake feed (SPEC §7.2): builds whose
   * latest *wake* position is greater than `position`, ascending, each once
   * at its latest wake position, and `position` is the repository wake head
   * read in the same snapshot. A build's wake position is the change position
   * of its latest wake-class write (`events/wake.ts`), maintained in the
   * writing transaction for every writer; quiet events never make a build
   * appear. Same cost and validation as the change feed.
   */
  listBuildsChangedSince(
    repo: string,
    position: string,
    opts?: ChangedBuildsOptions,
  ): Promise<ChangedBuilds>

  /**
   * The repository wake head (SPEC §7.2): the greatest wake position of any
   * of its builds, also advanced by repository wake events (pause and resume,
   * configuration reload, a dispatcher runtime change, a held condition
   * clearing). A canonical unsigned decimal in the change-position space, so
   * it compares with saved change positions. One keyed read; an unknown
   * repository answers "0" and creates no state. Scoped handles reject.
   */
  getRepoWakeHead(repo: string): Promise<string>

  /**
   * The work-build index (SPEC §7.2): every open build, and every completed
   * build that still has a pending workspace release, attachment reclaim,
   * attempt rejection, open execution or integration audit, ordered by slug.
   * A query narrows it:
   *
   * - `dueBy`: work builds whose earliest due time (janitor backoff, node idle
   *   poll, execution lease expiry, optimization hours budget) is at or
   *   before the instant, ascending by due time, then slug;
   * - `prNumber`, `headSha`, `targetBranch`: work builds carrying that latest
   *   forge mapping value;
   * - `branch`: work builds whose own branch (the record's, set at creation)
   *   is that branch;
   * - `ticket`: work builds that claimed that `{source, id}` ticket;
   * - `publishedSha`: work builds the kernel ever published that SHA for
   *   (`publication.requested` and `node.opened` SHAs, `node.rewritten`
   *   heads), lower-cased.
   * - `execution: true`: builds with an open execution (an `execution.started`
   *   without its instance-matched `execution.ended`);
   * - `ticketWait: true`: work builds with a requested ticket wait not yet
   *   entered or refused, or an entered one not yet ended, answered or made
   *   unresolvable (the build digest's `waitPending` / `ticketWait` fold);
   * - `node: true`: open node builds;
   * - `openPr: true`: open builds whose latest PR fact leaves a PR open or
   *   conflicted and that target no node (a superset of the open root PRs
   *   backpressure counts);
   * - `slotCandidates: rules`: every open build without an idle verdict
   *   recorded under `rules` (`recordSlotIdle`), each with its current
   *   `changePosition`. It always contains every slot holder and waiter.
   *
   * Every fact is kept in the writing transaction of the event or lease write
   * that changes it, never from reduced values. Each form reads zero event
   * rows and costs what its answer costs: finished builds with no duties are
   * never visited. An unknown repository answers [] and creates no state.
   * More than one key or an invalid value rejects with
   * `BuildFeedValidationError`. Scoped handles reject.
   */
  listWorkBuilds(repo: string, query?: WorkBuildQuery): Promise<WorkBuild[]>

  /**
   * Builds related to a node or a ticket (SPEC §7.2), settled builds
   * included, ordered by slug:
   *
   * - `childrenOf: node`: every build whose `build.created` target, or either
   *   side of a `node.parent-requested` / `node.parent-accepted`, named the
   *   node (the build digest's `nodeTargets` rule, insert-only). An
   *   optimization node's attempts are its children.
   * - `ticketId: id`: every build created for the ticket id, as recorded at
   *   creation, before any read projection or migration.
   *
   * Kept in the writing transaction; reads zero event rows and costs what its
   * answer costs. An unknown repository answers [] and creates no state. An
   * invalid query rejects with `BuildFeedValidationError`. Scoped handles
   * reject.
   */
  listRelatedBuilds(repo: string, query: RelatedBuildQuery): Promise<RelatedBuild[]>

  /**
   * Record an idle slot verdict for `slotCandidates`: as of change position
   * `verdict.position`, under slot rules `verdict.rules`, the build holds no
   * capacity slot, requests none and is not time-dependent. Recorded only
   * while the build is open and its change position is exactly
   * `verdict.position`; answers false otherwise (an unknown build or
   * repository included, creating no state). A cache, not an event: it moves
   * no change position, wake head or `updatedAt`, and any later move of the
   * build's change position erases it.
   *
   * The caller must decide from facts covering every event at or before
   * `verdict.position`, and must never record a build that holds or requests
   * a slot or whose slot state reads a clock or a lease. A non-canonical
   * position or invalid rules reject with `BuildFeedValidationError`. Scoped
   * handles reject.
   */
  recordSlotIdle(repo: string, slug: string, verdict: SlotIdleVerdict): Promise<boolean>

  /**
   * The landing index (SPEC §7.2). A confirmed landing is a build with a
   * merged SHA (its latest `pr.merged`), whose latest terminal fact is not
   * `build.aborted` and that never recorded `pr.closed`; a node build is one
   * only once its latest `node.contribution-recorded` landing equals that
   * merged SHA, and then carries the recorded identities as `contribution`.
   * A node landing transports its contribution, a leaf landing its own
   * `build:<slug>`. The query takes one form:
   *
   * - keys: the confirmed landings whose slug is in `slugs`, whose merged SHA
   *   is in `shas`, or that transport an identity in `transports` (any key
   *   matches). At least one key and at most `LANDING_QUERY_MAX_KEYS` in
   *   total, each a nonblank string;
   * - `unrecordedNodes: true`: every merged node build whose contribution is
   *   not recorded at its merged SHA, whatever its terminal or PR facts, each
   *   with its merged SHA and no `contribution`.
   *
   * Ordered by slug, each build once. Kept in the writing transaction of the
   * event that changes it, never from reduced values; every build counts,
   * mixed-version deferred ones included. Reads zero event rows and costs
   * what its matches cost. An unknown repository answers [] and creates no
   * state. An empty, oversized, blank-keyed or mixed query rejects with
   * `BuildFeedValidationError`. Scoped handles reject.
   */
  listLandings(repo: string, query: LandingQuery): Promise<LandingEntry[]>

  /**
   * The repository landing revision (SPEC §7.2): a canonical unsigned
   * decimal that advances in the writing transaction whenever a build's
   * confirmed landing changes — it becomes confirmed, stops being confirmed,
   * or changes its merged SHA or contribution while confirmed — and never
   * otherwise. Two equal revisions mean the same confirmed landings. One
   * keyed read; an unknown repository, or one without any confirmed landing
   * yet, answers "0" and creates no state. Scoped handles reject.
   */
  getRepoLandingRevision(repo: string): Promise<string>

  /**
   * The repository readiness row (SPEC §7.2), kept in the writing
   * transaction of the event that changes it, never from reduced values:
   *
   * - `head`: a canonical unsigned decimal that advances by exactly one for
   *   each readiness fact (`READINESS_FACT_EVENT_TYPES`, the build digest's
   *   `readinessChangeSeq` list) appended to any of the repository's builds,
   *   mixed-version deferred ones included, and never otherwise. Two equal
   *   heads mean no build's readiness changed between them;
   * - `everNode`: true once any build of the repository was created with
   *   `kind: 'node'`, whatever became of it since, and never cleared.
   *
   * One keyed read, zero event rows. An unknown repository answers
   * `{ head: '0', everNode: false }` and creates no state. Scoped handles
   * reject.
   */
  getRepoReadiness(repo: string): Promise<RepoReadiness>

  /**
   * One page of `repo`'s builds, newest first by creation with slug
   * descending to break ties. Records match `listBuildsForRepo` records,
   * including the ticket projection. `next` is null on the last page. Cursors
   * are opaque, valid only for the adapter that issued them, and continue
   * only a request with the same filters.
   *
   * Optional filters narrow the page: `kind` (`leaf` or `node`, from the
   * build's `build.created` kind), `outcome: 'merged'` (the latest
   * `build.completed` was merged and no `build.reopened` followed) and
   * `activeSince` (an ISO instant; `updatedAt` at or after it). They are
   * answered from per-build facts written in the same transaction as the
   * event or write that changes them, never from events or reduced values.
   * Without `activeSince` a filtered page is the filtered subsequence of the
   * creation order. With it, the page is ordered by `updatedAt` descending,
   * then slug descending, and its cursor carries `(updatedAt, slug)`. Because
   * `updatedAt` moves, a build written between two page requests may appear
   * twice in one traversal or be skipped once; consumers dedupe by slug.
   * Every write bumps `updatedAt` and a build's span never ends later than its
   * latest event, so `activeSince` matches a superset of the builds whose span
   * overlaps the window.
   *
   * Every filter combination is one bounded range scan: a page reads at most
   * `limit + 1` entries, whatever the repository's build count or the number
   * of matches. An unknown repository answers `{builds: [], next: null}` and
   * creates no state. A malformed cursor, a cursor of the other order, an
   * invalid filter or a limit outside 1..100 rejects with
   * `BuildFeedValidationError`.
   */
  listBuildsPage(repo: string, opts?: BuildPageOptions): Promise<BuildPage>

  /**
   * One page of `repo`'s merged builds, most recently merged first: merge
   * time descending, then slug descending. Served from the same per-build
   * listing facts as `listBuildsPage`, each written in the same transaction
   * as the event that changes it:
   *
   * - `mergedAt`: the latest `build.completed` envelope `ts` when its outcome
   *   is merged; cleared by a non-merged completion or `build.reopened`. Later
   *   writes (workspace release, PR-attachment reclaim, escalations) never
   *   move it.
   * - `pr`: number and url of the latest `pr.opened` or `finalize.completed`.
   * - `target`: `build.created`'s target, replaced on a node build by each
   *   `node.parent-accepted` `next.target` (null clears it).
   * - `kind`: `node` when `build.created` kind is `node`, else `leaf`.
   *
   * `since` is inclusive and `until` exclusive, both on merge time. Records
   * match `listBuildsForRepo` records, including the ticket projection. A
   * cursor is opaque and continues only a request with the same window. A
   * page is one bounded range scan over at most `limit + 1` entries, and reads
   * zero event rows and zero reduced values, whatever the repository's build
   * count, a build's log length, or the writes after its merge. An unknown
   * repository answers `{builds: [], next: null}` and creates no state. An
   * invalid instant, `since` after `until`, a malformed cursor, a cursor of
   * another order or a limit outside 1..100 rejects with
   * `BuildFeedValidationError`. Scoped handles reject.
   */
  listMergedBuildsPage(repo: string, opts?: MergedBuildPageOptions): Promise<MergedBuildPage>

  /**
   * Append one validated event; the store assigns `seq` (per-build,
   * monotonic, starting at 1) and `ts` (§15.1). Writes must pass
   * `validateEventWrite` — invalid events throw `EventValidationError`.
   */
  append<T extends EventType>(slug: string, event: EventWrite<T>): Promise<EventEnvelope<T>>

  /**
   * Atomically append one validated event only when the build stream's
   * current sequence equals `expectedSeq` (0 for an empty stream). Returns
   * null when the stream has advanced. A comparison miss must not mutate the
   * stream or build timestamps. Invalid events and unknown builds reject just
   * as they do for `append`.
   */
  appendIfCurrent<T extends EventType>(
    slug: string,
    expectedSeq: number,
    event: EventWrite<T>,
  ): Promise<EventEnvelope<T> | null>

  /**
   * Atomic deposit (D6): store artifacts, then append the event that
   * references them — one operation, no state where an artifact exists
   * without its event or vice versa. `makeEvent` receives the deposited
   * metas (with assigned revisions) so the payload can carry `{kind, rev}`
   * refs. If the event fails validation, the artifact deposit is rolled
   * back (orphaned blobs are harmless — they are content-addressed).
   *
   * Ordering invariant (AUT-322): the adapter must run `validateEventWrite`
   * on the batch event *before* any retention prune (store/retention.ts) of
   * artifacts in the same deposit batch, so a same-kind batch larger than
   * the retention bound never loses a sibling to a prune that outran
   * validation; on validation failure the batch — deposits and prunes —
   * must leave no trace. `revisionsToPrune` is a pure function of the full
   * post-batch revision set, so pruning once per distinct batch kind after
   * validation is equivalent to per-deposit pruning.
   */
  appendWithArtifacts<T extends EventType>(
    slug: string,
    artifacts: ArtifactInput[],
    makeEvent: (deposited: ArtifactMeta[]) => EventWrite<T>,
  ): Promise<{ event: EventEnvelope<T>; artifacts: ArtifactMeta[] }>

  /** Atomic conditional deposit. A stale head returns null without revisions,
   * timestamps, retention changes or artifact deposits. */
  appendWithArtifactsIfCurrent<T extends EventType>(
    slug: string,
    expectedSeq: number,
    artifacts: ArtifactInput[],
    makeEvent: (deposited: ArtifactMeta[]) => EventWrite<T>,
  ): Promise<{ event: EventEnvelope<T>; artifacts: ArtifactMeta[] } | null>

  /** Complete suffix with seq strictly greater than `sinceSeq` (default 0), in order.
   * Hosted adapters throw IncompleteEventReadError when another page exists;
   * use getBuildEventPage to traverse explicit history.
   * When nothing newer exists and `opts.waitSeconds` is given (whole
   * seconds; clamped at the adapter's ceiling, never rejected), the adapter
   * honors the bound: it returns no later than the bound and as soon as an
   * event with `seq > sinceSeq` is appended; when such events already exist
   * it returns immediately. Omitting `waitSeconds` (or 0) is the immediate
   * form.
   *
   * `opts.signal` lets a caller cancel the held read before its bound (a
   * watcher or a disconnected peer torn down mid-hold). When the signal
   * fires, the adapter resolves with its current result — the empty read it
   * would otherwise keep polling for — and stops polling; it MUST NOT wait
   * past the bound because of the signal, and a read that finds data before
   * the abort still returns it. */
  getEvents(
    slug: string,
    sinceSeq?: number,
    opts?: { waitSeconds?: number; signal?: AbortSignal },
  ): Promise<AbEvent[]>

  /** One entry for EVERY build whose record's repo is `repo` (completeness is
   * contractual: a freshly created build whose log holds none of the
   * digest-relevant event types still gets its entry, with empty
   * `observations` and no `terminal`), keyed by slug. A read-only, repo-scoped
   * batch query shaped like `listBuilds`: it performs no `ensureRepo`, never
   * writes, and an unknown or build-less repo answers an empty map rather
   * than rejecting. Derived from the event log on every call — the log is the
   * sole authority, so there is nothing to refresh or invalidate. The
   * derivation is the shared `reduceBuildDigest` (store/digest.ts), so every
   * adapter answers identical results for identical logs. */
  /** Indexed kernel publication receipt keyed by node and previous head.
   * Omitting previous returns the latest receipt, also indexed. beforePrevious
   * returns the receipt immediately preceding the latest receipt with that
   * previous head (and takes precedence over previous). Both cursor and result
   * use indexes; repeated previous heads may conservatively truncate a proof.
   * One bounded record; absent capability fails closed. Never scans history. */
  getNodeRewrite?(
    slug: string,
    previous?: string,
    beforePrevious?: string,
  ): Promise<EventPayload<'node.rewritten'> | null>

  getRepoBuildDigests(repo: string): Promise<Map<string, BuildDigest>>

  /** The records and persisted digests of the repository's open builds —
   * those whose latest terminal fact is not `build.completed`, so queued,
   * running, paused, blocked and settled-awaiting-merge builds plus aborted
   * builds still in cleanup — ordered by createdAt then slug. Membership is
   * maintained with each build insert and with each `build.completed`,
   * `build.aborted` and `build.reopened` append, in the appending
   * transaction, so the cost is proportional to open builds and never to
   * settled history. Read-only; an unknown repo answers an empty list. */
  listOpenBuilds(repo: string): Promise<OpenBuild[]>

  putArtifact(slug: string, artifact: ArtifactInput): Promise<ArtifactMeta>
  /** Latest revision when `rev` is omitted; null if kind (or rev) absent. */
  getArtifact(slug: string, kind: string, rev?: number): Promise<Artifact | null>
  /** Latest metadata only: constant-size lookup, without loading blob content. */
  getLatestArtifactMeta?(slug: string, kind: string): Promise<ArtifactMeta | null>
  listArtifacts(slug: string, kind?: string): Promise<ArtifactMeta[]>

  /**
   * Take or renew the runner lease. Succeeds when unheld, expired, or
   * already held by `holder` (renewal). Claiming is how a new sandbox takes
   * over a dead one's build (§7.4, §15.6-C).
   */
  /** Independent node-branch writer authority. Expiry permits recovery of the
   * durable reserved operation, never an incompatible writer. */
  claimNodeWriter(slug: string, holder: string, ttlMs: number): Promise<boolean>
  renewNodeWriter(slug: string, holder: string): Promise<boolean>
  releaseNodeWriter(slug: string, holder: string): Promise<void>

  claimLease(slug: string, holder: string, ttlMs: number): Promise<boolean>
  /** Bump liveness; false (no-op) unless `holder` holds an unexpired lease. */
  heartbeat(slug: string, holder: string): Promise<boolean>
  releaseLease(slug: string, holder: string): Promise<void>

  /**
   * Push is the specced interface; the current implementation is polling
   * `getEvents(since)` (§7.2). Events are delivered in seq order, each
   * exactly once per subscription.
   */
  subscribe(slug: string, opts: SubscribeOptions, onEvent: (event: AbEvent) => void): Unsubscribe

  // ── Repository journal (outer-loop workflows and controls) ───────────────
  // Kept alongside, not inside, build streams: repository state is not a build.
  ensureRepo(repo: string): Promise<RepositoryRecord>
  getRepo(repo: string): Promise<RepositoryRecord | null>
  /** One keyed, replaceable scheduling cache row; missing reads create nothing. */
  getScanCadence(repo: string): Promise<ScanCadence | null>
  putScanCadence(repo: string, cadence: ScanCadence, allowClockRollback?: boolean): Promise<void>

  /** Mutable advisory liveness. No event, lease or repository creation. */
  upsertOperatorPresence(
    repo: string,
    identity: OperatorIdentity,
    signal?: AbortSignal,
  ): Promise<OperatorPresence>
  removeOperatorPresence(repo: string, id: string, signal?: AbortSignal): Promise<void>
  listOperatorPresence(repo: string): Promise<OperatorPresence[]>
  appendRepo<T extends RepositoryEventType>(
    repo: string,
    event: RepositoryEventWrite<T>,
  ): Promise<RepositoryEventEnvelope<T>>
  /** Atomically append one validated repository event only when the
   * repository journal's current sequence equals `expectedSeq` (0 for an
   * empty journal). Returns null when the journal has advanced; a miss must
   * not mutate the journal or the stream timestamp. Invalid events and
   * unknown repositories reject as `appendRepo` does. The repository mirror
   * of the build log's `appendIfCurrent`: the operator sandbox service
   * records a background attempt's outcome through it exactly once across
   * processes. */
  appendRepoIfCurrent<T extends RepositoryEventType>(
    repo: string,
    expectedSeq: number,
    event: RepositoryEventWrite<T>,
  ): Promise<RepositoryEventEnvelope<T> | null>
  appendRepoWithArtifacts<T extends RepositoryEventType>(
    repo: string,
    artifacts: ArtifactInput[],
    makeEvent: (deposited: RepositoryArtifactMeta[]) => RepositoryEventWrite<T>,
  ): Promise<{
    event: RepositoryEventEnvelope<T>
    artifacts: RepositoryArtifactMeta[]
  }>
  /** Repository events in sequence order. Hosted adapters enforce the
   * retained tail window and reject expired cursors.
   * The optional bounded wait mirrors `getEvents` exactly, including the
   * resolve-with-current-result abort contract of `opts.signal`. */
  getRepoEvents(
    repo: string,
    sinceSeq?: number,
    opts?: { waitSeconds?: number; signal?: AbortSignal },
  ): Promise<RepositoryEvent[]>
  /** Bounded repository-journal read for stateless full-state readers
   * (AUT-489): every durable fact (REPOSITORY_STATE_EVENT_TYPES) plus — when
   * the journal has one — the tail from the latest `dispatcher.run-started`,
   * excluding latest-only types; plus exactly the maximum-sequence fact for
   * each REPOSITORY_LATEST_EVENT_TYPES type across the whole journal.
   * Reducing this subset with the state readers yields exactly what a full
   * replay yields (`projectRepositoryStateEvents` is the normative oracle).
   * Unknown repo rejects like `getRepoEvents`. */
  getRepoStateEvents(repo: string): Promise<RepositoryEvent[]>
  /** The journal's true high-water mark: the greatest assigned seq of any
   * event type, 0 for an empty journal. Returns no event rows — the cursor a
   * long-lived reader (the dispatcher's repository view) needs to resume with
   * `getRepoEvents(repo, cursor)` even when the bounded subset excludes the
   * journal's trailing events. Unknown repo rejects like `getRepoEvents`;
   * never an `ensureRepo` side effect. */
  getRepoHighWater(repo: string): Promise<number>
  /** A named JSON answer reduced from the authoritative log. Checkpoints are
   * maintained privately by the adapter and cannot be supplied by callers.
   *
   * A `{kind: 'rollup', repo}` scope names a derived reducer (SPEC §7.7,
   * `ROLLUPS` in `kernel/reducer-registry.ts`): the adapter advances it by
   * the builds changed since its saved change position, serialized per key
   * and committed atomically, and answers `cursor: 0` with the reflected
   * position inside the value. `request.read` carries its read-time
   * arguments; named reducers reject them. An unknown repository answers the
   * empty value and creates nothing. */
  getReducerValue(scope: ReducerValueScope, request: ReducerValueRequest): Promise<ReducerValue>
  /** The stored reducer snapshot for a scope (a build log or a repository
   * journal), a cache beside the log and never an authority. `null` when
   * absent, when the stored version differs from `version`, when the stored
   * cursor is ahead of the scope's log tail, or when the scope is unknown (no
   * `ensureRepo` side effect, no rejection). A store without snapshot storage
   * answers `null`. Reserved `value.*` names reject: their checkpoints are
   * internal to getReducerValue, not public snapshot resources. */
  getReducerSnapshot(
    scope: SnapshotScope,
    reducer: string,
    version: number,
  ): Promise<ReducerSnapshot | null>
  /** Upsert a reducer snapshot; the stored cursor never decreases. Writes only
   * when no row exists, when `cursor` is above the stored one (whatever the
   * versions — a mismatched row is replaced as soon as any writer advances
   * past it), or when the cursor is equal and `version` is higher. Everything
   * else, and any cursor beyond the log tail, is a no-op. Atomic, so
   * concurrent writers cannot undo each other's progress. Resolves `true`
   * when the row was written. Reserved `value.*` names reject before storage
   * access; only getReducerValue may write these checkpoints. */
  putReducerSnapshot(
    scope: SnapshotScope,
    reducer: string,
    snapshot: ReducerSnapshot,
  ): Promise<boolean>
  putRepoArtifact(repo: string, artifact: ArtifactInput): Promise<RepositoryArtifactMeta>
  getRepoArtifact(repo: string, kind: string, rev?: number): Promise<RepositoryArtifact | null>
  listRepoArtifacts(repo: string, kind?: string): Promise<RepositoryArtifactMeta[]>
  // ── Ticket assets (SPEC §7.1 — files attached to a ticket) ─────────────
  // Keyed by (repo, ticketId, kind, name); revisions are 0-based. The store
  // owns these bytes; hosted current assets use the ticket service store (SPEC §13).
  /** The effective ceilings this store accepts for `repo` (a remote
   * deployment may advertise lower ones than the defaults). */
  ticketAssetLimits(repo: string): Promise<TicketAssetLimits>
  /** Validate, then store a new revision. Over-limit or invalid input rejects
   * with `TicketAssetValidationError` and stores nothing. */
  putTicketAsset(repo: string, ticketId: string, asset: TicketAssetInput): Promise<TicketAssetMeta>
  /** Latest live revision when `rev` is omitted; null when the asset is
   * absent, removed (latest row is a tombstone), or `rev` is not a real
   * revision. An explicit `rev` of an earlier revision keeps working after a
   * removal, so a build that pinned it still retrieves it. */
  getTicketAsset(
    repo: string,
    ticketId: string,
    kind: string,
    name: string,
    rev?: number,
  ): Promise<TicketAsset | null>
  /** The ticket asset `kind/name` exactly as build `slug` froze it (SPEC
   * §6.3): the latest pinned revision, or with `rev` any revision the build
   * ever pinned. Reads the build's own events, never the ticket's current
   * state, so it is stable after a replace or removal and works for finished
   * builds. Null when the build never pinned it. Rejects an unknown build. */
  getPinnedTicketAsset(
    slug: string,
    kind: string,
    name: string,
    rev?: number,
  ): Promise<TicketAsset | null>
  /** Default: the latest live revision per (kind, name). `revisions: true`:
   * every real revision (no tombstones). Summaries carry no manifest. */
  listTicketAssets(
    repo: string,
    ticketId: string,
    opts?: { revisions?: boolean },
  ): Promise<TicketAssetSummary[]>
  /** Tombstone the asset (the next revision number, empty manifest). Returns
   * the removed revision's meta, or null when no live asset exists. */
  removeTicketAsset(
    repo: string,
    ticketId: string,
    kind: string,
    name: string,
  ): Promise<TicketAssetMeta | null>
  /** Fenced by the unexpired repository lease. Null means authority was lost.
   * Finish validates all boundaries before atomically depositing them and telemetry.
   * Neither method renews the lease. */
  beginRepoTick(repo: string, holder: string): Promise<string | null>
  finishRepoTick(
    repo: string,
    holder: string,
    completion: RepoTickCompletion,
    events: RepositoryEventWrite[],
  ): Promise<RepoTickFinish | null>
  claimRepoLease(repo: string, holder: string, ttlMs: number): Promise<boolean>
  heartbeatRepo(repo: string, holder: string): Promise<boolean>
  releaseRepoLease(repo: string, holder: string): Promise<void>

  // ── Operator sessions (SPEC §7.1.1 — a third resource kind) ────────────
  // Hosted-only durable orchestrator-conversation state: a record keyed by
  // repository and operator, its own small typed event catalog
  // (events/sessions.ts) with a per-session sequence, and session-scoped
  // streams. The record and its first fact (`session.created`) land together;
  // every later fact appends through the same validated gate as builds and
  // the repository journal. Nothing local creates sessions; adapters merely
  // implement the contract uniformly.
  /** Create the record and atomically append `session.created` (seq 1,
   * actor the operator). Unlike builds, nothing else ever creates sessions. */
  createSession(input: NewSessionInput): Promise<SessionRecord>
  getSession(id: string): Promise<SessionRecord | null>
  /** Every session of `repo` in creation order: `createdAt` ascending, with
   * same-millisecond ties broken by a store-assigned monotonic creation
   * sequence — never by the random `os_<uuid>` id. The counter is assigned at
   * `createSession`, is never reused (sessions are never deleted), and is not
   * part of `SessionRecord`. This makes the returned order a function of the
   * creation history alone, so every adapter (memory, SQLite, Postgres,
   * remote) returns the same order for the same creation history. */
  listSessions(repo: string): Promise<SessionRecord[]>
  /** Append one validated session event; the store assigns the per-session
   * `seq` (monotonic, from 1) and `ts`. Unknown sessions reject; invalid
   * events throw `EventValidationError` and append nothing. */
  appendSessionEvent<T extends SessionEventType>(
    id: string,
    event: SessionEventWrite<T>,
  ): Promise<SessionEventEnvelope<T>>
  /** Atomically append one validated session event only when the session's
   * current sequence equals `expectedSeq` (0 would only match a session with
   * no facts — impossible, since `session.created` is always seq 1). Returns
   * null when the session has advanced; a comparison miss must not mutate the
   * log or the record's `updatedAt`. The three turn-start sites (message
   * route, answer route, dispatcher tick) race on the same idle session, and
   * two concurrent `turn.started` facts would break the single-open-turn
   * invariant — this is the sessions mirror of the build log's
   * `appendIfCurrent`. Invalid events and unknown sessions reject just as
   * they do for `appendSessionEvent`. */
  appendSessionEventIfCurrent<T extends SessionEventType>(
    id: string,
    expectedSeq: number,
    event: SessionEventWrite<T>,
  ): Promise<SessionEventEnvelope<T> | null>
  /** Complete suffix with seq strictly greater than `sinceSeq` (default 0), in order.
   * Hosted adapters throw IncompleteEventReadError when another page exists;
   * use getBuildEventPage to traverse explicit history.
   * When nothing newer exists, an adapter honors `waitSeconds` with the
   * same clamp/early-return rules as stream reads (§7.6): whole seconds,
   * above 30 clamped to 30, returning as soon as an event lands.
   * `opts.signal` carries the same resolve-with-current-result abort
   * contract as `getEvents`: on abort the adapter stops polling and resolves
   * with its current result, never waiting past the bound. */
  getSessionEvents(
    id: string,
    sinceSeq?: number,
    opts?: { waitSeconds?: number; signal?: AbortSignal },
  ): Promise<SessionEvent[]>
  /** Same atomic-deposit and validation-before-prune contracts as
   * `appendWithArtifacts` (D6, AUT-322): the batch event is validated before
   * any retention prune of artifacts in the same deposit batch, and an
   * invalid event leaves no trace. */
  appendSessionWithArtifacts<T extends SessionEventType>(
    id: string,
    artifacts: ArtifactInput[],
    makeEvent: (deposited: SessionArtifactMeta[]) => SessionEventWrite<T>,
  ): Promise<{
    event: SessionEventEnvelope<T>
    artifacts: SessionArtifactMeta[]
  }>
  putSessionArtifact(id: string, artifact: ArtifactInput): Promise<SessionArtifactMeta>
  /** Latest revision when `rev` is omitted; null if kind (or rev) absent. */
  getSessionArtifact(id: string, kind: string, rev?: number): Promise<SessionArtifact | null>
  listSessionArtifacts(id: string, kind?: string): Promise<SessionArtifactMeta[]>
  /** Return an interface-enforced handle with authority over exactly one
   * session: its record, events, artifacts, and session-scoped streams. */
  scopeSession(id: string): SessionScopedStore

  // ── Streams (SPEC §7.6 — the third primitive) ───────────────────────────
  // An append-only, per-stream sequenced log of protocol parts with an
  // open-then-closed lifecycle that finalizes into an artifact. Presentation,
  // never routing: no kernel, engine, reducer, or dispatcher decision reads
  // stream content; outcomes travel only the typed CLI. Chunk vocabulary:
  // the AI SDK UI Message Stream protocol (`ai-ui-message-stream/v1`).
  //
  // Stream ids are store-assigned (`st_<uuid>`); the scope is fixed at
  // create and every operation addresses the stream by id.

  /** Create an open stream under `scope`. Store-assigned id and
   * `createdAt`; `format` is the literal `ai-ui-message-stream/v1`. */
  createStream(scope: StreamScope, label: string): Promise<StreamRecord>

  /** Append one batch of parts. Each part must be a JSON object whose `type`
   * is a nonempty string; the store performs no further protocol validation
   * on append. The store assigns the per-stream sequence (from 1) and the
   * timestamp. A batch whose serialized size exceeds 1,048,576 bytes rejects
   * with `StreamBatchTooLargeError` without mutation; a closed or unknown
   * stream rejects (`StreamClosedError` / `Error`) and writes nothing. */
  appendStreamParts(streamId: string, parts: StreamPart[]): Promise<StreamChunk>

  /** Chunks with sequence strictly greater than `since` (default 0), in
   * order, plus the stream's current status and, when closed, its outcome
   * and artifact reference. When no newer chunk exists and the stream is
   * open, an adapter honors `waitSeconds` (whole seconds; above 30 clamped
   * to 30): it returns no later than the bound and as soon as a chunk is
   * appended or the stream closes. Closed streams never wait.
   * `opts.signal` carries the same resolve-with-current-result abort
   * contract as `getEvents`: on abort the adapter stops polling and resolves
   * with its current result, never waiting past the bound. */
  readStream(
    streamId: string,
    opts?: { since?: number; waitSeconds?: number; signal?: AbortSignal },
  ): Promise<StreamRead>

  /** Close with an outcome. One atomic operation: assemble the chunks into
   * the protocol's `UIMessage[]` document, deposit it as an artifact
   * (`stream:<streamId>`, revision 0) on the owning scope, and mark the
   * stream closed. If the artifact deposit fails the stream stays open and
   * nothing is written. Closing an already-closed stream is a no-op
   * returning the record. */
  closeStream(streamId: string, outcome: StreamOutcome): Promise<StreamRecord>

  /** The stream record, or null when the id is unknown. */
  getStream(streamId: string): Promise<StreamRecord | null>

  /** Every stream in `scope` in creation order: `createdAt` ascending, with
   * same-millisecond ties broken by a store-assigned monotonic creation
   * sequence — never by the random `st_<uuid>` id. The counter is assigned at
   * `createStream`, is never reused (streams are never deleted — retention
   * prunes `stream_chunks` only), and is not part of `StreamRecord`. This
   * makes the returned order a function of the creation history alone, so
   * every adapter (memory, SQLite, Postgres, remote) returns the same order
   * for the same creation history. */
  listStreams(scope: StreamScope): Promise<StreamRecord[]>

  close(): Promise<void>
}

/** A BuildStore constrained to one build stream. `buildScope` is immutable;
 * attempting to re-scope to another slug is an authority error. */
export interface BuildScopedStore extends BuildStore {
  readonly buildScope: string
  scopeBuild(slug: string): BuildScopedStore
}

/** A BuildStore constrained to one operator session. `sessionScope` is
 * immutable; the handle may touch only its own session's events, artifacts,
 * and session-scoped streams, and rejects session create/list and every
 * build/repository operation. The handle confines access to exactly one
 * historical session, mirroring `BuildScopedStore`. */
export interface SessionScopedStore extends BuildStore {
  readonly sessionScope: string
  scopeSession(id: string): SessionScopedStore
}

/** Shared runtime guard for in-process conditional append callers. */
export function validateExpectedSeq(expectedSeq: number): void {
  if (!Number.isInteger(expectedSeq) || expectedSeq < 0) {
    throw new Error(`expectedSeq must be a nonnegative integer, got ${expectedSeq}`)
  }
}

/** sha256 hex — the content address for blobs (SPEC §7.1). */
export function contentHash(bytes: Uint8Array): string {
  return new Bun.CryptoHasher('sha256').update(bytes).digest('hex')
}

export function toBytes(content: string | Uint8Array): Uint8Array {
  return typeof content === 'string' ? new TextEncoder().encode(content) : content
}

export function textContent(artifact: Artifact): string {
  return new TextDecoder().decode(artifact.content)
}
