import type { OperatorIdentity, OperatorPresence } from '../store/operator-presence'
import { readBuildDigests } from '../store/reduced-reads'
/** Repository-scoped sequencing and metadata coordination. Current reductions
 * come exclusively from persisted values; raw methods return actual event output. */
import {
  readBuildFacts,
  readPersistedBuildDigests,
  readRepositoryFacts,
  type CurrentBuildFacts,
  type RepositoryReadFacts,
} from '../store/reduced-reads'
import { repositoryReadFactsReducer } from '../kernel/read-facts'
import type { ReducerValueRequest, ReducerValue } from '../store/reducer-values'
import type { AbEvent, EventEnvelope, EventWrite } from '../events/catalog'
import type { EventType } from '../events/payloads'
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
import type { BuildState } from '../kernel/reducer'
import { createBuildScopedStore } from '../store/build-scope'
import type { ReducerSnapshot, SnapshotScope } from '../store/snapshots'
import { createSessionScopedStore } from '../store/session-handle'
import { meterStore } from './janitor-meter'
import type {
  StreamChunk,
  StreamOutcome,
  StreamPart,
  StreamRead,
  StreamRecord,
  StreamScope,
} from '../store/streams/types'
import type {
  TicketAsset,
  TicketAssetInput,
  TicketAssetLimits,
  TicketAssetMeta,
  TicketAssetSummary,
} from '../store/ticket-assets'
import type {
  Artifact,
  ArtifactInput,
  ArtifactMeta,
  BuildDigest,
  BuildRecord,
  BuildScopedStore,
  BuildStore,
  NewBuildInput,
  NewSessionInput,
  OpenBuild,
  RepositoryArtifact,
  RepositoryArtifactMeta,
  RepositoryRecord,
  RepoTickObservation,
  SessionArtifact,
  SessionArtifactMeta,
  SessionRecord,
  SessionScopedStore,
  SubscribeOptions,
  Unsubscribe,
} from '../store/types'
import type {
  BuildPage,
  BuildPageOptions,
  ChangedBuilds,
  ChangedBuildsOptions,
  MergedBuildPage,
  MergedBuildPageOptions,
  LandingEntry,
  LandingQuery,
  RepoReadiness,
  RelatedBuild,
  RelatedBuildQuery,
  SlotIdleVerdict,
  WorkBuild,
  WorkBuildQuery,
} from '../store/types'

/** The write committed; only the subsequent local projection refresh failed. */
export class CommittedRefreshError<T = unknown> extends Error {
  constructor(
    readonly result: T,
    cause: unknown,
  ) {
    super(cause instanceof Error ? cause.message : String(cause), { cause })
    this.name = 'CommittedRefreshError'
  }
}

export interface RepoViewOptions {
  repo: string
  resident?: boolean
  now?: () => number
}
export type WindowSource = { build: string } | 'journal'
export type BuildFacts = CurrentBuildFacts
export function isWorkDigest(digest: Omit<BuildDigest, 'slug'>): boolean {
  return (
    digest.terminal === undefined ||
    digest.terminal === 'aborted' ||
    digest.reclaimPending === true ||
    digest.executionOpen === true ||
    digest.rejectionsPending === true ||
    digest.releasePending === true
  )
}
class Chain {
  private tail: Promise<unknown> = Promise.resolve()
  run<T>(task: () => Promise<T>): Promise<T> {
    const result = this.tail.then(task)
    this.tail = result.catch(() => {})
    return result
  }
}
interface RawWindow<E> {
  from: number
  cursor: number
  events: E[]
  epoch: number
  dirty: boolean
}
export class RepoViewStore implements BuildStore {
  private epoch = 0
  private readonly windows = new Map<string, RawWindow<AbEvent>>()
  private journalWindow?: RawWindow<RepositoryEvent>
  private readonly repo: string
  private readonly builds = new Map<string, Chain>()
  private readonly journalChain = new Chain()
  private readonly metaChain = new Chain()
  private initialized = false
  private recorded = false
  private tickSample: RepoTickObservation['finished']
  private records: BuildRecord[] = []
  /** `records` by slug, kept with every change to it, so a named-build read
   * never walks the roster (#1512). */
  private readonly recordIndex = new Map<string, BuildRecord>()
  private recordsDirty = true
  /** Records this view's own writes changed since the last listing: the next
   * `listBuilds` re-reads each one (`getBuild`) instead of the whole roster,
   * so a write costs one record read, whatever the fleet's size. */
  private readonly dirtyRecords = new Set<string>()
  private discovery = new Map<string, BuildDigest>()
  private readonly dirtyDigests = new Set<string>()
  private discoveryDirty = true
  /** The repository's open builds as `refreshOpen` (or the first
   * `listOpenBuilds` of an epoch) read them, kept current for the builds this
   * view wrote or was told changed since (`dirtyOpen`), one record and digest
   * read each, or the listing again when that costs less (#1510); a lease
   * change re-reads the record alone. Each value says whether the build's
   * log changed too. */
  private open?: OpenBuild[]
  private openEpoch = -1
  private readonly dirtyOpen = new Map<string, boolean>()
  private readonly epochChanges = new Set<string>()

  /** Named changes since the current dispatcher epoch began; no store reads. */
  changedBuilds(): readonly string[] {
    return [...this.epochChanges]
  }

  /** Each changed build's latest mark guards cached reads against racing writes. */
  private markSeq = 0
  private readonly marked = new Map<string, number>()
  private repoFacts = repositoryReadFactsReducer.finish(repositoryReadFactsReducer.initial())
  /** Latest repository journal cursor incorporated into `repoFacts`. */
  private repoFactsCursor = 0
  /** Latest event seq appended by this view per build, for self-wake tracking (#1495). */
  private readonly appendedSeqs = new Map<string, number>()
  /** While retained (`retainBuildFacts`): each build's facts as
   * `buildFacts` last read them in this epoch, with this view's append count
   * for the build and its record's `updatedAt` at that read. Only
   * `servedBuildFacts` serves them; `buildFacts` always reads. */
  /** Named builds' entries `buildEntries` read outside the listing (#1512),
   * dropped by any write or change note naming the build and by a new epoch. */
  private readonly entryCache = new Map<string, { record: BuildRecord; digest: BuildDigest }>()
  private retained?: Map<
    string,
    {
      epoch: number
      appends: number
      updatedAt?: string
      facts: CurrentBuildFacts
    }
  >
  /** Appends this view made per build: a served read must postdate them. */
  private readonly appends = new Map<string, number>()
  /** The backing store, metered (#1481): inside a janitor visit each call
   * counts as one store call of the operation in progress. */
  private readonly backing: BuildStore
  constructor(backing: BuildStore, opts: RepoViewOptions) {
    backing = meterStore(backing)
    this.backing = backing
    this.getBuildEventPage = backing.getBuildEventPage?.bind(backing)
    this.buildCreationIdentity = backing.buildCreationIdentity?.bind(backing)
    this.getRepositoryTail = backing.getRepositoryTail?.bind(backing)
    this.getStreamSeed = backing.getStreamSeed?.bind(backing)
    this.getHarvestHistoryPage = backing.getHarvestHistoryPage?.bind(backing)
    this.repo = opts.repo
  }
  private build<T>(slug: string, task: () => Promise<T>): Promise<T> {
    let chain = this.builds.get(slug)
    if (!chain) {
      chain = new Chain()
      this.builds.set(slug, chain)
    }
    return chain.run(task)
  }
  async refresh(): Promise<void> {
    this.epochChanges.clear()
    this.epoch++
    await this.refreshJournal()
    await this.metaChain.run(async () => {
      this.invalidateEntries()
      this.initialized = true
    })
  }
  private invalidateEntries(): void {
    this.entryCache.clear()
    this.recordsDirty = true
    this.dirtyRecords.clear()
    this.discoveryDirty = true
    this.dirtyDigests.clear()
    this.recordIndex.clear()
    this.discovery.clear()
  }
  /** Start an epoch that discovers builds through the open-build listing:
   * one read whose cost follows open builds, never settled history. Operator
   * passes use it; dispatcher `refresh` leaves build discovery lazy. */
  async refreshOpen(): Promise<void> {
    this.epoch++
    await this.refreshJournal()
    await this.metaChain.run(() => {
      this.invalidateEntries()
      return this.readOpen()
    })
  }
  private async readOpen(): Promise<void> {
    const epoch = this.epoch
    const since = this.markSeq
    this.open = await this.backing.listOpenBuilds(this.repo)
    this.openEpoch = epoch
    for (const slug of [...this.dirtyOpen.keys()])
      if (!this.changedSince(slug, since)) this.dirtyOpen.delete(slug)
    // Fresh for every build it lists: their pending roster and digest
    // re-reads need not repeat it.
    for (const { record, digest } of this.open) {
      this.shareRecord(record.slug, record, since)
      this.shareDigest(record.slug, digest, since)
    }
  }
  private changedSince(slug: string, since: number): boolean {
    return (this.marked.get(slug) ?? 0) > since
  }
  /** This epoch's open builds, ordered by createdAt then slug: the first call
   * of an epoch reads them once; later calls re-read only the builds this
   * view wrote or was told changed since (`noteChanged`), one record and one
   * persisted digest each. Such a build stays listed once it completes, with
   * its `terminal` digest, until the listing is read again, and joins it when
   * it is new or was reopened. Every other entry is as the last read left it.
   * When re-reading the changed builds (a record and a digest each) would
   * cost more than the listing (a record query and a digest per open build),
   * as after a fleet-wide write such as a target move, it reads the listing
   * again instead. */
  async listOpenBuilds(repo: string): Promise<OpenBuild[]> {
    if (repo !== this.repo) return this.backing.listOpenBuilds(repo)
    return this.metaChain.run(async () => {
      if (
        this.openEpoch !== this.epoch ||
        this.open === undefined ||
        this.dirtyOpen.size * 2 > this.open.length + 1
      )
        await this.readOpen()
      else
        for (const [slug, logChanged] of [...this.dirtyOpen]) {
          this.dirtyOpen.delete(slug)
          try {
            await this.placeOpen(slug, logChanged)
          } catch (error) {
            this.markOpen(slug, logChanged)
            throw error
          }
        }
      return structuredClone(this.open!)
    })
  }
  private markOpen(slug: string, logChanged: boolean): void {
    this.dirtyOpen.set(slug, logChanged || this.dirtyOpen.get(slug) === true)
  }
  /** Re-read one build of the open listing: replaced, removed when gone, or
   * inserted in creation-then-slug order while it has no terminal fact. A
   * listed build whose log did not change keeps its digest. */
  private async placeOpen(slug: string, logChanged: boolean): Promise<void> {
    const since = this.markSeq
    const record = await this.backing.getBuild(slug)
    this.shareRecord(slug, record, since)
    if (record === null || record.repo !== this.repo) return this.applyOpen(slug, null)
    const listed = this.open!.find((entry) => entry.record.slug === slug)
    if (listed !== undefined && !logChanged) return this.applyOpen(slug, record, listed.digest)
    const digest = (await readPersistedBuildDigests(this.backing, this.repo, [record])).get(slug)
    if (digest === undefined) return
    this.shareDigest(slug, digest, since)
    this.applyOpen(slug, record, digest)
  }
  /** Put a re-read build in the open listing: replaced, removed when gone,
   * or inserted in creation-then-slug order while it has no terminal fact. */
  private applyOpen(slug: string, record: BuildRecord | null, digest?: BuildDigest): void {
    const open = this.open!
    const at = open.findIndex((entry) => entry.record.slug === slug)
    if (record === null || digest === undefined) {
      if (at >= 0) open.splice(at, 1)
      return
    }
    if (at >= 0) {
      open[at] = { record, digest }
      return
    }
    if (digest.terminal !== undefined) return
    const after = open.findIndex(
      ({ record: entry }) =>
        entry.createdAt.localeCompare(record.createdAt) > 0 ||
        (entry.createdAt === record.createdAt && entry.slug.localeCompare(record.slug) > 0),
    )
    open.splice(after < 0 ? open.length : after, 0, { record, digest })
  }
  /** Whether this epoch's open listing is held, so a re-read can settle it. */
  private openCurrent(): boolean {
    return this.open !== undefined && this.openEpoch === this.epoch
  }
  /** One re-read serves both listings: a record or digest the open listing
   * re-read settles the roster's or discovery's pending re-read of the same
   * build, and the reverse (`listBuilds`, `getRepoBuildDigests`), when no
   * change to it was marked after the read began (`since`). */
  private shareRecord(slug: string, record: BuildRecord | null, since: number): void {
    if (!this.initialized || this.recordsDirty || !this.dirtyRecords.has(slug)) return
    if (this.changedSince(slug, since)) return
    this.dirtyRecords.delete(slug)
    this.placeRecord(slug, record)
  }
  private shareDigest(slug: string, digest: BuildDigest, since: number): void {
    if (this.discoveryDirty || !this.dirtyDigests.has(slug)) return
    if (this.changedSince(slug, since)) return
    this.dirtyDigests.delete(slug)
    this.discovery.set(slug, digest)
  }
  private shareOpenRecord(slug: string, record: BuildRecord | null, since: number): void {
    if (!this.openCurrent() || this.dirtyOpen.get(slug) !== false) return
    if (this.changedSince(slug, since)) return
    const listed = this.open!.find((entry) => entry.record.slug === slug)
    if (listed === undefined) return
    this.dirtyOpen.delete(slug)
    this.applyOpen(slug, record?.repo === this.repo ? record : null, listed.digest)
  }
  private shareOpenDigest(slug: string, digest: BuildDigest, since: number): void {
    if (!this.openCurrent() || !this.dirtyOpen.has(slug) || this.dirtyRecords.has(slug)) return
    if (this.changedSince(slug, since)) return
    this.dirtyOpen.delete(slug)
    this.applyOpen(slug, this.records.find((record) => record.slug === slug) ?? null, digest)
  }
  async startJournal(): Promise<void> {
    await this.refreshJournal()
  }
  async refreshJournal(): Promise<void> {
    if (this.journalWindow) this.journalWindow.dirty = true
    await this.journalChain.run(async () => {
      const record = await this.backing.getRepo(this.repo)
      const recorded = record !== null
      const reduced = await readRepositoryFacts(this.backing, this.repo, recorded)
      this.recorded = recorded
      this.repoFacts = reduced.value
      this.repoFactsCursor = reduced.cursor
      this.tickSample = record?.tick?.finished
    })
  }
  /** Refresh `repositoryFacts()` only when the repository journal has advanced
   * past `repoFactsCursor`: one constant `getRepoHighWater` read (zero event
   * rows) when unchanged (#1495). */
  async refreshJournalIfChanged(): Promise<boolean> {
    const highWater = await this.backing.getRepoHighWater(this.repo)
    if (highWater <= this.repoFactsCursor) return false
    await this.refreshJournal()
    return true
  }
  /** Latest event seq appended through this view for `slug`; zero reads. */
  lastAppendedSeq(slug: string): number | undefined {
    return this.appendedSeqs.get(slug)
  }
  /** The repository record's latest durable tick sample, as the last journal
   * refresh read it — published or not. Served from that read; never a new one. */
  lastTickSample(): RepoTickObservation['finished'] {
    return this.tickSample === undefined ? undefined : structuredClone(this.tickSample)
  }
  repositoryFacts(): RepositoryReadFacts {
    return structuredClone(this.repoFacts)
  }
  journalRecorded(): boolean {
    return this.recorded
  }
  async refreshBuild(slug: string): Promise<void> {
    await this.build(slug, async () => {
      this.retained?.delete(slug)
    })
  }
  buildState(slug: string): Promise<BuildState> {
    return this.build(slug, async () => (await readBuildFacts(this.backing, slug)).value.state)
  }
  buildFacts(slug: string): Promise<CurrentBuildFacts> {
    return this.build(slug, () => this.readFacts(slug))
  }
  /** Keep (or stop keeping) this epoch's `buildFacts` reads for
   * `servedBuildFacts`. Off by default, so ordinary reads retain nothing.
   * A served value is the object the earlier read returned: its readers
   * treat it as read-only, and the dispatcher updates a state it holds only
   * after appending, which ends serving for that build. */
  retainBuildFacts(retain: boolean): void {
    this.retained = retain ? new Map() : undefined
  }
  /** The facts an earlier `buildFacts` read for `slug` in this epoch while
   * retained, when this view has appended nothing to the build since and the
   * record's `updatedAt` it lists is unchanged; otherwise a fresh read. A
   * tick's fleet-wide stages read each nonterminal build once, so a later
   * stage that only needs this tick's view of the fleet reads nothing more. */
  servedBuildFacts(slug: string): Promise<CurrentBuildFacts> {
    return this.build(slug, async () => {
      const entry = this.retained?.get(slug)
      if (
        entry !== undefined &&
        entry.epoch === this.epoch &&
        entry.appends === (this.appends.get(slug) ?? 0) &&
        entry.updatedAt === this.recordUpdatedAt(slug)
      )
        return entry.facts
      return this.readFacts(slug)
    })
  }
  /** This epoch's retained read of `slug`, whatever was written since. */
  retainedBuildFacts(slug: string): CurrentBuildFacts | undefined {
    const entry = this.retained?.get(slug)
    return entry?.epoch === this.epoch ? entry.facts : undefined
  }
  private recordUpdatedAt(slug: string): string | undefined {
    return (
      this.recordIndex.get(slug) ?? this.open?.find((entry) => entry.record.slug === slug)?.record
    )?.updatedAt
  }
  /** One served read, retained when asked. Runs on the build's chain. */
  private async readFacts(slug: string): Promise<CurrentBuildFacts> {
    const facts = (await readBuildFacts(this.backing, slug)).value
    this.retained?.set(slug, {
      epoch: this.epoch,
      appends: this.appends.get(slug) ?? 0,
      updatedAt: this.recordUpdatedAt(slug),
      facts,
    })
    return facts
  }
  getRepoChangePosition(repo: string): Promise<string> {
    return this.backing.getRepoChangePosition(repo)
  }

  listBuildsChangedSince(
    repo: string,
    position: string,
    opts?: ChangedBuildsOptions,
  ): Promise<ChangedBuilds> {
    return this.backing.listBuildsChangedSince(repo, position, opts)
  }

  getRepoWakeHead(repo: string): Promise<string> {
    return this.backing.getRepoWakeHead(repo)
  }

  listWorkBuilds(repo: string, query?: WorkBuildQuery): Promise<WorkBuild[]> {
    return this.backing.listWorkBuilds(repo, query)
  }

  listRelatedBuilds(repo: string, query: RelatedBuildQuery): Promise<RelatedBuild[]> {
    return this.backing.listRelatedBuilds(repo, query)
  }

  recordSlotIdle(repo: string, slug: string, verdict: SlotIdleVerdict): Promise<boolean> {
    return this.backing.recordSlotIdle(repo, slug, verdict)
  }

  listLandings(repo: string, query: LandingQuery): Promise<LandingEntry[]> {
    return this.backing.listLandings(repo, query)
  }

  getRepoLandingRevision(repo: string): Promise<string> {
    return this.backing.getRepoLandingRevision(repo)
  }

  getRepoReadiness(repo: string): Promise<RepoReadiness> {
    return this.backing.getRepoReadiness(repo)
  }

  listBuildsPage(repo: string, opts?: BuildPageOptions): Promise<BuildPage> {
    return this.backing.listBuildsPage(repo, opts)
  }

  listMergedBuildsPage(repo: string, opts?: MergedBuildPageOptions): Promise<MergedBuildPage> {
    return this.backing.listMergedBuildsPage(repo, opts)
  }

  listBuildsForRepo(repo: string): Promise<BuildRecord[]> {
    return this.backing.listBuildsForRepo(repo)
  }

  async listBuilds(): Promise<BuildRecord[]> {
    if (!this.initialized) await this.refresh()
    return this.metaChain.run(async () => {
      if (this.recordsDirty) {
        this.recordsDirty = false
        this.dirtyRecords.clear()
        this.setRecords(await this.backing.listBuilds())
      } else {
        // Own writes since the last listing: one record read each, never the roster.
        for (const slug of [...this.dirtyRecords]) {
          this.dirtyRecords.delete(slug)
          const since = this.markSeq
          let record: BuildRecord | null
          try {
            record = await this.backing.getBuild(slug)
          } catch (error) {
            this.dirtyRecords.add(slug)
            throw error
          }
          this.placeRecord(slug, record)
          this.shareOpenRecord(slug, record, since)
        }
      }
      return structuredClone(this.records)
    })
  }
  async getRepoBuildDigests(repo: string): Promise<Map<string, BuildDigest>> {
    if (repo !== this.repo) return this.backing.getRepoBuildDigests(repo)
    await this.listBuilds()
    return this.metaChain.run(async () => {
      if (this.discoveryDirty) {
        this.discoveryDirty = false
        this.discovery = await readBuildDigests(this.backing, repo)
      }
      if (this.dirtyDigests.size) {
        const records = this.records.filter((record) => this.dirtyDigests.has(record.slug))
        this.dirtyDigests.clear()
        const since = this.markSeq
        try {
          for (const [slug, digest] of await readPersistedBuildDigests(
            this.backing,
            repo,
            records,
          )) {
            this.discovery.set(slug, digest)
            this.shareOpenDigest(slug, digest, since)
          }
        } catch (error) {
          for (const record of records) this.dirtyDigests.add(record.slug)
          throw error
        }
      }
      const missing = this.records.filter(
        (record) => record.repo === repo && !this.discovery.has(record.slug),
      )
      if (missing.length)
        for (const [slug, digest] of await readPersistedBuildDigests(this.backing, repo, missing))
          this.discovery.set(slug, digest)
      return structuredClone(this.discovery)
    })
  }
  /** The named builds of this view's repository with their digests, in
   * listing order (creation, then slug), for lookups an indexed query already
   * narrowed (#1512). Never lists the repository: a build this epoch's
   * listing holds clean costs nothing; any other costs one record read and
   * one persisted digest read, cached until a write, change note or new epoch
   * names it. A gone build or another repository's is omitted. */
  async buildEntries(
    slugs: Iterable<string>,
  ): Promise<{ record: BuildRecord; digest: BuildDigest }[]> {
    const wanted = [...new Set(slugs)]
    if (wanted.length === 0) return []
    return this.metaChain.run(async () => {
      const listed =
        this.initialized && !this.recordsDirty && !this.discoveryDirty
          ? this.recordIndex
          : undefined
      const entries: { record: BuildRecord; digest: BuildDigest }[] = []
      for (const slug of wanted) {
        const record = listed?.get(slug)
        const digest = this.discovery.get(slug)
        if (
          record !== undefined &&
          digest !== undefined &&
          !this.dirtyRecords.has(slug) &&
          !this.dirtyDigests.has(slug)
        ) {
          if (record.repo === this.repo) entries.push({ record, digest })
          continue
        }
        let entry = this.entryCache.get(slug)
        if (entry === undefined) {
          const since = this.markSeq
          const read = await this.backing.getBuild(slug)
          if (read === null || read.repo !== this.repo) continue
          const digests = await readPersistedBuildDigests(this.backing, this.repo, [read])
          entry = { record: read, digest: digests.get(slug)! }
          if (!this.changedSince(slug, since)) this.entryCache.set(slug, entry)
        }
        entries.push(entry)
      }
      return structuredClone(
        entries.sort(
          (a, b) =>
            a.record.createdAt.localeCompare(b.record.createdAt) ||
            a.record.slug.localeCompare(b.record.slug),
        ),
      )
    })
  }
  async getEvents(
    slug: string,
    sinceSeq = 0,
    opts?: { waitSeconds?: number; signal?: AbortSignal },
  ): Promise<AbEvent[]> {
    if (opts?.waitSeconds !== undefined || opts?.signal !== undefined)
      return this.backing.getEvents(slug, sinceSeq, opts)
    return this.build(slug, async () => {
      let window = this.windows.get(slug)
      if (!window || sinceSeq < window.from) {
        const events = await this.backing.getEvents(slug, sinceSeq)
        window = {
          from: sinceSeq,
          cursor: Math.max(sinceSeq, events.at(-1)?.seq ?? 0),
          events,
          epoch: this.epoch,
          dirty: false,
        }
        this.windows.set(slug, window)
      } else if (window.dirty || window.epoch !== this.epoch) {
        let delta = await this.backing.getEvents(slug, window.cursor)
        if (delta.some((event, index) => event.seq !== window!.cursor + index + 1)) {
          delta = await this.backing.getEvents(slug, window.from)
          window.events = []
        }
        window.events.push(...delta)
        window.cursor = delta.at(-1)?.seq ?? window.cursor
        window.epoch = this.epoch
        window.dirty = false
      }
      return structuredClone(window.events.filter((event) => event.seq > sinceSeq))
    })
  }
  async getRepoEvents(
    repo: string,
    sinceSeq = 0,
    opts?: { waitSeconds?: number; signal?: AbortSignal },
  ): Promise<RepositoryEvent[]> {
    if (repo !== this.repo || opts?.waitSeconds !== undefined || opts?.signal !== undefined)
      return this.backing.getRepoEvents(repo, sinceSeq, opts)
    return this.journalChain.run(async () => {
      let window = this.journalWindow
      if (!window || sinceSeq < window.from) {
        const events = await this.backing.getRepoEvents(repo, sinceSeq)
        window = {
          from: sinceSeq,
          cursor: Math.max(sinceSeq, events.at(-1)?.seq ?? 0),
          events,
          epoch: this.epoch,
          dirty: false,
        }
        this.journalWindow = window
      } else if (window.dirty || window.epoch !== this.epoch) {
        let delta = await this.backing.getRepoEvents(repo, window.cursor)
        if (delta.some((event, index) => event.seq !== window!.cursor + index + 1)) {
          delta = await this.backing.getRepoEvents(repo, window.from)
          window.events = []
        }
        window.events.push(...delta)
        window.cursor = delta.at(-1)?.seq ?? window.cursor
        window.epoch = this.epoch
        window.dirty = false
      }
      return structuredClone(window.events.filter((event) => event.seq > sinceSeq))
    })
  }
  getRepoStateEvents(repo: string): Promise<RepositoryEvent[]> {
    return this.backing.getRepoStateEvents(repo)
  }
  getBuildEventPage: BuildStore['getBuildEventPage']
  buildCreationIdentity: BuildStore['buildCreationIdentity']
  getRepositoryTail: BuildStore['getRepositoryTail']
  getStreamSeed: BuildStore['getStreamSeed']
  getHarvestHistoryPage: BuildStore['getHarvestHistoryPage']
  getReducerValue(
    scope: import('../store/snapshots').ReducerValueScope,
    request: ReducerValueRequest,
  ): Promise<ReducerValue> {
    return this.backing.getReducerValue(scope, request)
  }
  getReducerSnapshot(
    scope: SnapshotScope,
    name: string,
    version: number,
  ): Promise<ReducerSnapshot | null> {
    return this.backing.getReducerSnapshot(scope, name, version)
  }
  putReducerSnapshot(
    scope: SnapshotScope,
    name: string,
    snapshot: ReducerSnapshot,
  ): Promise<boolean> {
    return this.backing.putReducerSnapshot(scope, name, snapshot)
  }
  getRepoHighWater(repo: string): Promise<number> {
    return this.backing.getRepoHighWater(repo)
  }
  // Raw windows are owned by their cursor consumers, and values persist at the adapter boundary.
  releaseWindowsBelow(source: WindowSource, minCursor: number): void {
    const trim = <E extends { seq: number }>(window: RawWindow<E> | undefined): void => {
      if (!window || minCursor <= window.from) return
      window.events = window.events.filter((event) => event.seq > minCursor)
      window.from = minCursor
      window.cursor = Math.max(window.cursor, minCursor)
    }
    if (source === 'journal') trim(this.journalWindow)
    else trim(this.windows.get(source.build))
  }

  private foldBuildAppend(slug: string, event: AbEvent): void {
    const prev = this.appendedSeqs.get(slug) ?? 0
    if (event.seq > prev) this.appendedSeqs.set(slug, event.seq)
    const window = this.windows.get(slug)
    if (!window || event.seq <= window.cursor) return
    if (event.seq !== window.cursor + 1) {
      window.dirty = true
      return
    }
    window.events.push(event)
    window.cursor = event.seq
  }
  /** Replace the listing and its slug index together. */
  private setRecords(records: BuildRecord[]): void {
    this.records = records
    this.recordIndex.clear()
    for (const record of records) this.recordIndex.set(record.slug, record)
  }
  /** Put a re-read record in place: replaced, removed when gone, or inserted
   * in the listing's creation-then-slug order. */
  private placeRecord(slug: string, record: BuildRecord | null): void {
    const at = this.records.findIndex((entry) => entry.slug === slug)
    if (record === null) {
      if (at >= 0) this.records.splice(at, 1)
      this.recordIndex.delete(slug)
      return
    }
    this.recordIndex.set(slug, record)
    if (at >= 0) {
      this.records[at] = record
      return
    }
    const after = this.records.findIndex(
      (entry) =>
        entry.createdAt.localeCompare(record.createdAt) > 0 ||
        (entry.createdAt === record.createdAt && entry.slug.localeCompare(record.slug) > 0),
    )
    this.records.splice(after < 0 ? this.records.length : after, 0, record)
  }
  /** Builds another writer changed since this view's last listing (#1493):
   * the next `listBuilds` re-reads each record (inserting a new build,
   * removing a vanished one) and the next `getRepoBuildDigests` each digest,
   * one read each, never the roster. Not a local append, so served build
   * facts need not postdate anything. */
  noteChanged(slugs: Iterable<string>): void {
    for (const slug of slugs) {
      this.epochChanges.add(slug)
      this.entryCache.delete(slug)
      this.marked.set(slug, ++this.markSeq)
      this.markOpen(slug, true)
      this.dirtyRecords.add(slug)
      this.dirtyDigests.add(slug)
    }
  }
  /** A write through this view changed `slug`'s record and, unless
   * `recordOnly` (a lease change), its log. */
  private invalidate(slug: string, recordOnly = false): void {
    this.epochChanges.add(slug)
    this.entryCache.delete(slug)
    this.marked.set(slug, ++this.markSeq)
    this.markOpen(slug, !recordOnly)
    this.dirtyRecords.add(slug)
    if (recordOnly) return
    this.dirtyDigests.add(slug)
    this.appends.set(slug, (this.appends.get(slug) ?? 0) + 1)
  }
  async createBuild(input: NewBuildInput): Promise<BuildRecord> {
    const record = await this.backing.createBuild(input)
    this.invalidate(input.slug)
    return record
  }
  append<T extends EventType>(slug: string, event: EventWrite<T>): Promise<EventEnvelope<T>> {
    return this.build(slug, async () => {
      const result = await this.backing.append(slug, event)
      this.foldBuildAppend(slug, result as AbEvent)
      this.invalidate(slug)
      return result
    })
  }
  appendIfCurrent<T extends EventType>(
    slug: string,
    expectedSeq: number,
    event: EventWrite<T>,
  ): Promise<EventEnvelope<T> | null> {
    return this.build(slug, async () => {
      const result = await this.backing.appendIfCurrent(slug, expectedSeq, event)
      if (result) this.foldBuildAppend(slug, result as AbEvent)
      else {
        const window = this.windows.get(slug)
        if (window) window.dirty = true
      }
      this.invalidate(slug)
      return result
    })
  }
  appendWithArtifacts<T extends EventType>(
    slug: string,
    artifacts: ArtifactInput[],
    makeEvent: (deposited: ArtifactMeta[]) => EventWrite<T>,
  ): Promise<{ event: EventEnvelope<T>; artifacts: ArtifactMeta[] }> {
    return this.build(slug, async () => {
      const result = await this.backing.appendWithArtifacts(slug, artifacts, makeEvent)
      this.foldBuildAppend(slug, result.event as AbEvent)
      this.invalidate(slug)
      return result
    })
  }
  appendWithArtifactsIfCurrent<T extends EventType>(
    slug: string,
    expectedSeq: number,
    artifacts: ArtifactInput[],
    makeEvent: (deposited: ArtifactMeta[]) => EventWrite<T>,
  ): Promise<{ event: EventEnvelope<T>; artifacts: ArtifactMeta[] } | null> {
    return this.build(slug, async () => {
      const result = await this.backing.appendWithArtifactsIfCurrent(
        slug,
        expectedSeq,
        artifacts,
        makeEvent,
      )
      if (result) this.foldBuildAppend(slug, result.event as AbEvent)
      else {
        const window = this.windows.get(slug)
        if (window) window.dirty = true
      }
      this.invalidate(slug)
      return result
    })
  }
  private foldJournalAppend(event: RepositoryEvent): void {
    const window = this.journalWindow
    if (window && event.seq > window.cursor) {
      if (event.seq === window.cursor + 1) {
        window.events.push(event)
        window.cursor = event.seq
      } else window.dirty = true
    }
  }
  private async refreshCommitted<T>(result: T): Promise<T> {
    try {
      await this.refreshJournal()
    } catch (error) {
      throw new CommittedRefreshError(result, error)
    }
    return result
  }
  async appendRepo<T extends RepositoryEventType>(
    repo: string,
    event: RepositoryEventWrite<T>,
  ): Promise<RepositoryEventEnvelope<T>> {
    const result = await this.backing.appendRepo(repo, event)
    if (repo === this.repo) {
      this.foldJournalAppend(result as RepositoryEvent)
      return this.refreshCommitted(result)
    }
    return result
  }
  async appendRepoIfCurrent<T extends RepositoryEventType>(
    repo: string,
    expectedSeq: number,
    event: RepositoryEventWrite<T>,
  ): Promise<RepositoryEventEnvelope<T> | null> {
    const result = await this.backing.appendRepoIfCurrent(repo, expectedSeq, event)
    if (result === null) return null
    if (repo === this.repo) {
      this.foldJournalAppend(result as RepositoryEvent)
      return this.refreshCommitted(result)
    }
    return result
  }
  async appendRepoWithArtifacts<T extends RepositoryEventType>(
    repo: string,
    artifacts: ArtifactInput[],
    makeEvent: (deposited: RepositoryArtifactMeta[]) => RepositoryEventWrite<T>,
  ): Promise<{
    event: RepositoryEventEnvelope<T>
    artifacts: RepositoryArtifactMeta[]
  }> {
    const result = await this.backing.appendRepoWithArtifacts(repo, artifacts, makeEvent)
    if (repo === this.repo) {
      this.foldJournalAppend(result.event as RepositoryEvent)
      return this.refreshCommitted(result)
    }
    return result
  }
  async claimNodeWriter(slug: string, holder: string, ttlMs: number): Promise<boolean> {
    return this.backing.claimNodeWriter(slug, holder, ttlMs)
  }
  async renewNodeWriter(slug: string, holder: string): Promise<boolean> {
    return this.backing.renewNodeWriter(slug, holder)
  }
  async releaseNodeWriter(slug: string, holder: string): Promise<void> {
    return this.backing.releaseNodeWriter(slug, holder)
  }
  async claimLease(slug: string, holder: string, ttlMs: number): Promise<boolean> {
    const result = await this.backing.claimLease(slug, holder, ttlMs)
    this.invalidate(slug, true)
    return result
  }
  async heartbeat(slug: string, holder: string): Promise<boolean> {
    const result = await this.backing.heartbeat(slug, holder)
    this.invalidate(slug, true)
    return result
  }
  async releaseLease(slug: string, holder: string): Promise<void> {
    await this.backing.releaseLease(slug, holder)
    this.invalidate(slug, true)
  }
  getScanCadence(repo: string) {
    return this.backing.getScanCadence(repo)
  }
  putScanCadence(
    repo: string,
    cadence: import('../store/scan-cadence').ScanCadence,
    allowClockRollback = false,
  ) {
    return this.backing.putScanCadence(repo, cadence, allowClockRollback)
  }
  upsertOperatorPresence(
    repo: string,
    identity: OperatorIdentity,
    signal?: AbortSignal,
  ): Promise<OperatorPresence> {
    return this.backing.upsertOperatorPresence(repo, identity, signal)
  }
  removeOperatorPresence(repo: string, id: string, signal?: AbortSignal): Promise<void> {
    return this.backing.removeOperatorPresence(repo, id, signal)
  }
  listOperatorPresence(repo: string): Promise<OperatorPresence[]> {
    return this.backing.listOperatorPresence(repo)
  }
  ensureRepo(repo: string): Promise<RepositoryRecord> {
    return this.backing.ensureRepo(repo)
  }
  // ── Plain delegation ───────────────────────────────────────────────────────

  scopeBuild(slug: string): BuildScopedStore {
    return createBuildScopedStore(this, slug)
  }
  scopeSession(id: string): SessionScopedStore {
    return createSessionScopedStore(this, id)
  }
  getBuild(slug: string): Promise<BuildRecord | null> {
    return this.backing.getBuild(slug)
  }
  putArtifact(slug: string, artifact: ArtifactInput): Promise<ArtifactMeta> {
    return this.backing.putArtifact(slug, artifact)
  }
  getArtifact(slug: string, kind: string, rev?: number): Promise<Artifact | null> {
    return this.backing.getArtifact(slug, kind, rev)
  }
  get getNodeRewrite(): BuildStore['getNodeRewrite'] {
    return this.backing.getNodeRewrite?.bind(this.backing)
  }

  get getLatestArtifactMeta(): BuildStore['getLatestArtifactMeta'] {
    return this.backing.getLatestArtifactMeta?.bind(this.backing)
  }
  listArtifacts(slug: string, kind?: string): Promise<ArtifactMeta[]> {
    return this.backing.listArtifacts(slug, kind)
  }
  subscribe(slug: string, opts: SubscribeOptions, onEvent: (event: AbEvent) => void): Unsubscribe {
    return this.backing.subscribe(slug, opts, onEvent)
  }
  getRepo(repo: string): Promise<RepositoryRecord | null> {
    return this.backing.getRepo(repo)
  }
  putRepoArtifact(repo: string, artifact: ArtifactInput): Promise<RepositoryArtifactMeta> {
    return this.backing.putRepoArtifact(repo, artifact)
  }
  getRepoArtifact(repo: string, kind: string, rev?: number): Promise<RepositoryArtifact | null> {
    return this.backing.getRepoArtifact(repo, kind, rev)
  }
  listRepoArtifacts(repo: string, kind?: string): Promise<RepositoryArtifactMeta[]> {
    return this.backing.listRepoArtifacts(repo, kind)
  }
  ticketAssetLimits(repo: string): Promise<TicketAssetLimits> {
    return this.backing.ticketAssetLimits(repo)
  }
  putTicketAsset(
    repo: string,
    ticketId: string,
    asset: TicketAssetInput,
  ): Promise<TicketAssetMeta> {
    return this.backing.putTicketAsset(repo, ticketId, asset)
  }
  getTicketAsset(
    repo: string,
    ticketId: string,
    kind: string,
    name: string,
    rev?: number,
  ): Promise<TicketAsset | null> {
    return this.backing.getTicketAsset(repo, ticketId, kind, name, rev)
  }
  getPinnedTicketAsset(
    slug: string,
    kind: string,
    name: string,
    rev?: number,
  ): Promise<TicketAsset | null> {
    return this.backing.getPinnedTicketAsset(slug, kind, name, rev)
  }
  listTicketAssets(
    repo: string,
    ticketId: string,
    opts?: { revisions?: boolean },
  ): Promise<TicketAssetSummary[]> {
    return this.backing.listTicketAssets(repo, ticketId, opts)
  }
  removeTicketAsset(
    repo: string,
    ticketId: string,
    kind: string,
    name: string,
  ): Promise<TicketAssetMeta | null> {
    return this.backing.removeTicketAsset(repo, ticketId, kind, name)
  }
  beginRepoTick(repo: string, holder: string) {
    return this.backing.beginRepoTick(repo, holder)
  }
  async finishRepoTick(...args: Parameters<BuildStore['finishRepoTick']>) {
    const result = await this.backing.finishRepoTick(...args)
    // The committed observation is the newest durable sample; keep it without a read.
    if (result && args[0] === this.repo) this.tickSample = result.observation.finished
    if (result && result.events.length > 0 && args[0] === this.repo) {
      for (const event of result.events) this.foldJournalAppend(event)
      return this.refreshCommitted(result)
    }
    return result
  }
  claimRepoLease(repo: string, holder: string, ttlMs: number): Promise<boolean> {
    return this.backing.claimRepoLease(repo, holder, ttlMs)
  }
  heartbeatRepo(repo: string, holder: string): Promise<boolean> {
    return this.backing.heartbeatRepo(repo, holder)
  }
  releaseRepoLease(repo: string, holder: string): Promise<void> {
    return this.backing.releaseRepoLease(repo, holder)
  }
  createSession(input: NewSessionInput): Promise<SessionRecord> {
    return this.backing.createSession(input)
  }
  getSession(id: string): Promise<SessionRecord | null> {
    return this.backing.getSession(id)
  }
  listSessions(repo: string): Promise<SessionRecord[]> {
    return this.backing.listSessions(repo)
  }
  appendSessionEvent<T extends SessionEventType>(
    id: string,
    event: SessionEventWrite<T>,
  ): Promise<SessionEventEnvelope<T>> {
    return this.backing.appendSessionEvent(id, event)
  }
  appendSessionEventIfCurrent<T extends SessionEventType>(
    id: string,
    expectedSeq: number,
    event: SessionEventWrite<T>,
  ): Promise<SessionEventEnvelope<T> | null> {
    return this.backing.appendSessionEventIfCurrent(id, expectedSeq, event)
  }
  getSessionEvents(
    id: string,
    sinceSeq?: number,
    opts?: { waitSeconds?: number; signal?: AbortSignal },
  ): Promise<SessionEvent[]> {
    return this.backing.getSessionEvents(id, sinceSeq, opts)
  }
  appendSessionWithArtifacts<T extends SessionEventType>(
    id: string,
    artifacts: ArtifactInput[],
    makeEvent: (deposited: SessionArtifactMeta[]) => SessionEventWrite<T>,
  ): Promise<{
    event: SessionEventEnvelope<T>
    artifacts: SessionArtifactMeta[]
  }> {
    return this.backing.appendSessionWithArtifacts(id, artifacts, makeEvent)
  }
  putSessionArtifact(id: string, artifact: ArtifactInput): Promise<SessionArtifactMeta> {
    return this.backing.putSessionArtifact(id, artifact)
  }
  getSessionArtifact(id: string, kind: string, rev?: number): Promise<SessionArtifact | null> {
    return this.backing.getSessionArtifact(id, kind, rev)
  }
  listSessionArtifacts(id: string, kind?: string): Promise<SessionArtifactMeta[]> {
    return this.backing.listSessionArtifacts(id, kind)
  }
  createStream(scope: StreamScope, label: string): Promise<StreamRecord> {
    return this.backing.createStream(scope, label)
  }
  appendStreamParts(streamId: string, parts: StreamPart[]): Promise<StreamChunk> {
    return this.backing.appendStreamParts(streamId, parts)
  }
  readStream(
    streamId: string,
    opts?: { since?: number; waitSeconds?: number; signal?: AbortSignal },
  ): Promise<StreamRead> {
    return this.backing.readStream(streamId, opts)
  }
  closeStream(streamId: string, outcome: StreamOutcome): Promise<StreamRecord> {
    return this.backing.closeStream(streamId, outcome)
  }
  getStream(streamId: string): Promise<StreamRecord | null> {
    return this.backing.getStream(streamId)
  }
  listStreams(scope: StreamScope): Promise<StreamRecord[]> {
    return this.backing.listStreams(scope)
  }
  close(): Promise<void> {
    return this.backing.close()
  }
}
