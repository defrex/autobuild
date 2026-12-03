import type { ReducerValueRequest, ReducerValue } from './reducer-values'
import type { ReducerSnapshot, SnapshotScope } from './snapshots'
import type { EventType } from '../events/payloads'
import type { EventWrite } from '../events/catalog'
import type { RepositoryEventType, RepositoryEventWrite } from '../events/repository'
import type { AbEvent, EventEnvelope } from '../events/catalog'
import type { RepositoryEvent, RepositoryEventEnvelope } from '../events/repository'
import type {
  SessionEvent,
  SessionEventEnvelope,
  SessionEventType,
  SessionEventWrite,
} from '../events/sessions'
import type {
  Artifact,
  ArtifactInput,
  ArtifactMeta,
  BuildDigest,
  OpenBuild,
  BuildRecord,
  BuildScopedStore,
  BuildStore,
  NewBuildInput,
  RepositoryArtifact,
  RepositoryArtifactMeta,
  RepositoryRecord,
  SessionArtifactMeta,
  SessionRecord,
  SubscribeOptions,
  Unsubscribe,
} from './types'
import type {
  BuildPage,
  ChangedBuilds,
  LandingEntry,
  MergedBuildPage,
  RelatedBuild,
  RepoReadiness,
  WorkBuild,
} from './types'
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

/** Interface-level authority failure. It is deliberately independent of the
 * remote transport's authentication errors: tokens carry this scope over the
 * wire, while every adapter enforces it before delegation. */
export class BuildScopeError extends Error {
  constructor(
    readonly scope: string,
    readonly operation: string,
    readonly target?: string,
  ) {
    super(
      target === undefined
        ? `build-scoped store for ${JSON.stringify(scope)} forbids ${operation}`
        : `build-scoped store for ${JSON.stringify(scope)} forbids ${operation} targeting ${JSON.stringify(target)}`,
    )
    this.name = 'BuildScopeError'
  }
}

/** Wrap a full store with one-build authority. The wrapper intentionally keeps
 * the complete BuildStore shape so accidental admin, collection, repository,
 * or foreign-build calls fail loudly instead of disappearing behind a type
 * assertion. */
export function createBuildScopedStore(store: BuildStore, scope: string): BuildScopedStore {
  const own = (operation: string, slug: string): void => {
    if (slug !== scope) throw new BuildScopeError(scope, operation, slug)
  }
  /** Stream scopes ride on the record, not on an argument: create and list
   * name the scope directly; addressed operations resolve the target's scope
   * and reject when it is not exactly this build's. An unknown id delegates
   * so the backing store's `unknown stream` feedback survives. */
  const ownStreamScope = (record: StreamRecord): void => {
    if (record.scope.kind !== 'build' || record.scope.build !== scope) {
      throw new BuildScopeError(scope, 'stream', record.id)
    }
  }
  const ownStream = async (_operation: string, streamId: string): Promise<void> => {
    const record = await store.getStream(streamId)
    if (record) ownStreamScope(record)
  }
  const buildScope = (operation: string, candidate: StreamScope): void => {
    if (candidate.kind !== 'build' || candidate.build !== scope) {
      throw new BuildScopeError(scope, operation, JSON.stringify(candidate))
    }
  }
  return {
    buildScope: scope,
    scopeBuild(slug: string): BuildScopedStore {
      own('scopeBuild', slug)
      return this
    },
    createBuild(_input: NewBuildInput): Promise<BuildRecord> {
      return Promise.reject(new BuildScopeError(scope, 'createBuild'))
    },
    async getBuild(slug: string): Promise<BuildRecord | null> {
      own('getBuild', slug)
      return store.getBuild(slug)
    },
    listBuildsForRepo(repo: string): Promise<BuildRecord[]> {
      return Promise.reject(new BuildScopeError(scope, 'listBuildsForRepo', repo))
    },
    async getScanCadence(): Promise<never> {
      throw new BuildScopeError(scope, 'getScanCadence')
    },
    async putScanCadence(): Promise<never> {
      throw new BuildScopeError(scope, 'putScanCadence')
    },
    async upsertOperatorPresence(): Promise<never> {
      throw new BuildScopeError(scope, 'upsertOperatorPresence')
    },
    async removeOperatorPresence(): Promise<never> {
      throw new BuildScopeError(scope, 'removeOperatorPresence')
    },
    async listOperatorPresence(): Promise<never> {
      throw new BuildScopeError(scope, 'listOperatorPresence')
    },
    getRepoChangePosition(repo: string): Promise<string> {
      return Promise.reject(new BuildScopeError(scope, 'getRepoChangePosition', repo))
    },
    listBuildsChangedSince(repo: string): Promise<ChangedBuilds> {
      return Promise.reject(new BuildScopeError(scope, 'listBuildsChangedSince', repo))
    },
    listBuildsPage(repo: string): Promise<BuildPage> {
      return Promise.reject(new BuildScopeError(scope, 'listBuildsPage', repo))
    },
    listMergedBuildsPage(repo: string): Promise<MergedBuildPage> {
      return Promise.reject(new BuildScopeError(scope, 'listMergedBuildsPage', repo))
    },
    getRepoWakeHead(repo: string): Promise<string> {
      return Promise.reject(new BuildScopeError(scope, 'getRepoWakeHead', repo))
    },
    listWorkBuilds(repo: string): Promise<WorkBuild[]> {
      return Promise.reject(new BuildScopeError(scope, 'listWorkBuilds', repo))
    },
    listRelatedBuilds(repo: string): Promise<RelatedBuild[]> {
      return Promise.reject(new BuildScopeError(scope, 'listRelatedBuilds', repo))
    },
    recordSlotIdle(repo: string): Promise<boolean> {
      return Promise.reject(new BuildScopeError(scope, 'recordSlotIdle', repo))
    },
    listLandings(repo: string): Promise<LandingEntry[]> {
      return Promise.reject(new BuildScopeError(scope, 'listLandings', repo))
    },
    getRepoLandingRevision(repo: string): Promise<string> {
      return Promise.reject(new BuildScopeError(scope, 'getRepoLandingRevision', repo))
    },
    getRepoReadiness(repo: string): Promise<RepoReadiness> {
      return Promise.reject(new BuildScopeError(scope, 'getRepoReadiness', repo))
    },
    listBuilds(): Promise<BuildRecord[]> {
      return Promise.reject(new BuildScopeError(scope, 'listBuilds'))
    },
    async append<T extends EventType>(
      slug: string,
      event: EventWrite<T>,
    ): Promise<EventEnvelope<T>> {
      own('append', slug)
      return store.append(slug, event)
    },
    async appendIfCurrent<T extends EventType>(
      slug: string,
      expectedSeq: number,
      event: EventWrite<T>,
    ): Promise<EventEnvelope<T> | null> {
      own('appendIfCurrent', slug)
      return store.appendIfCurrent(slug, expectedSeq, event)
    },
    async appendWithArtifacts<T extends EventType>(
      slug: string,
      artifacts: ArtifactInput[],
      makeEvent: (deposited: ArtifactMeta[]) => EventWrite<T>,
    ): Promise<{ event: EventEnvelope<T>; artifacts: ArtifactMeta[] }> {
      own('appendWithArtifacts', slug)
      return store.appendWithArtifacts(slug, artifacts, makeEvent)
    },
    async appendWithArtifactsIfCurrent<T extends EventType>(
      slug: string,
      expectedSeq: number,
      artifacts: ArtifactInput[],
      makeEvent: (deposited: ArtifactMeta[]) => EventWrite<T>,
    ): Promise<{ event: EventEnvelope<T>; artifacts: ArtifactMeta[] } | null> {
      own('appendWithArtifactsIfCurrent', slug)
      return store.appendWithArtifactsIfCurrent(slug, expectedSeq, artifacts, makeEvent)
    },
    ...(store.getBuildEventPage
      ? {
          async getBuildEventPage(
            slug: string,
            since?: number,
            opts?: import('./event-reads').EventReadOptions,
          ) {
            own('getBuildEventPage', slug)
            return store.getBuildEventPage!(slug, since, opts)
          },
        }
      : {}),
    ...(store.getStreamSeed
      ? {
          async getStreamSeed(target: SnapshotScope, cursor: number) {
            if (target.kind !== 'build')
              throw new BuildScopeError(scope, 'getStreamSeed', target.repo)
            own('getStreamSeed', target.slug)
            return store.getStreamSeed!(target, cursor)
          },
        }
      : {}),
    async getEvents(
      slug: string,
      sinceSeq?: number,
      opts?: { waitSeconds?: number; signal?: AbortSignal },
    ): Promise<AbEvent[]> {
      own('getEvents', slug)
      return store.getEvents(slug, sinceSeq, opts)
    },
    async putArtifact(slug: string, artifact: ArtifactInput): Promise<ArtifactMeta> {
      own('putArtifact', slug)
      return store.putArtifact(slug, artifact)
    },
    async getArtifact(slug: string, kind: string, rev?: number): Promise<Artifact | null> {
      own('getArtifact', slug)
      return store.getArtifact(slug, kind, rev)
    },
    async listArtifacts(slug: string, kind?: string): Promise<ArtifactMeta[]> {
      own('listArtifacts', slug)
      return store.listArtifacts(slug, kind)
    },
    async claimNodeWriter(slug: string, holder: string, ttlMs: number): Promise<boolean> {
      own('claimNodeWriter', slug)
      return store.claimNodeWriter(slug, holder, ttlMs)
    },
    async renewNodeWriter(slug: string, holder: string): Promise<boolean> {
      own('renewNodeWriter', slug)
      return store.renewNodeWriter(slug, holder)
    },
    async releaseNodeWriter(slug: string, holder: string): Promise<void> {
      own('releaseNodeWriter', slug)
      return store.releaseNodeWriter(slug, holder)
    },
    async claimLease(slug: string, holder: string, ttlMs: number): Promise<boolean> {
      own('claimLease', slug)
      return store.claimLease(slug, holder, ttlMs)
    },
    async heartbeat(slug: string, holder: string): Promise<boolean> {
      own('heartbeat', slug)
      return store.heartbeat(slug, holder)
    },
    async releaseLease(slug: string, holder: string): Promise<void> {
      own('releaseLease', slug)
      return store.releaseLease(slug, holder)
    },
    subscribe(
      slug: string,
      opts: SubscribeOptions,
      onEvent: (event: AbEvent) => void,
    ): Unsubscribe {
      own('subscribe', slug)
      return store.subscribe(slug, opts, onEvent)
    },
    ensureRepo(repo: string): Promise<RepositoryRecord> {
      return Promise.reject(new BuildScopeError(scope, 'ensureRepo', repo))
    },
    getRepo(repo: string): Promise<RepositoryRecord | null> {
      return Promise.reject(new BuildScopeError(scope, 'getRepo', repo))
    },
    appendRepo<T extends RepositoryEventType>(
      repo: string,
      _event: RepositoryEventWrite<T>,
    ): Promise<RepositoryEventEnvelope<T>> {
      return Promise.reject(new BuildScopeError(scope, 'appendRepo', repo))
    },
    appendRepoIfCurrent<T extends RepositoryEventType>(
      repo: string,
      _expectedSeq: number,
      _event: RepositoryEventWrite<T>,
    ): Promise<RepositoryEventEnvelope<T> | null> {
      return Promise.reject(new BuildScopeError(scope, 'appendRepoIfCurrent', repo))
    },
    appendRepoWithArtifacts<T extends RepositoryEventType>(
      repo: string,
      _artifacts: ArtifactInput[],
      _makeEvent: (deposited: RepositoryArtifactMeta[]) => RepositoryEventWrite<T>,
    ): Promise<{
      event: RepositoryEventEnvelope<T>
      artifacts: RepositoryArtifactMeta[]
    }> {
      return Promise.reject(new BuildScopeError(scope, 'appendRepoWithArtifacts', repo))
    },
    getRepoEvents(repo: string, _sinceSeq?: number): Promise<RepositoryEvent[]> {
      return Promise.reject(new BuildScopeError(scope, 'getRepoEvents', repo))
    },
    getRepoStateEvents(repo: string): Promise<RepositoryEvent[]> {
      return Promise.reject(new BuildScopeError(scope, 'getRepoStateEvents', repo))
    },
    getRepoHighWater(repo: string): Promise<number> {
      return Promise.reject(new BuildScopeError(scope, 'getRepoHighWater', repo))
    },
    async getReducerValue(
      target: import('./snapshots').ReducerValueScope,
      request: ReducerValueRequest,
    ): Promise<ReducerValue> {
      if (target.kind !== 'build') {
        throw new BuildScopeError(scope, 'getReducerValue', target.repo)
      }
      own('getReducerValue', target.slug)
      return store.getReducerValue(target, request)
    },
    async getReducerSnapshot(
      target: SnapshotScope,
      reducer: string,
      version: number,
    ): Promise<ReducerSnapshot | null> {
      if (target.kind !== 'build') {
        throw new BuildScopeError(scope, 'getReducerSnapshot', target.repo)
      }
      own('getReducerSnapshot', target.slug)
      return store.getReducerSnapshot(target, reducer, version)
    },
    async putReducerSnapshot(
      target: SnapshotScope,
      reducer: string,
      snapshot: ReducerSnapshot,
    ): Promise<boolean> {
      if (target.kind !== 'build') {
        throw new BuildScopeError(scope, 'putReducerSnapshot', target.repo)
      }
      own('putReducerSnapshot', target.slug)
      return store.putReducerSnapshot(target, reducer, snapshot)
    },
    getRepoBuildDigests(repo: string): Promise<Map<string, BuildDigest>> {
      return Promise.reject(new BuildScopeError(scope, 'getRepoBuildDigests', repo))
    },
    listOpenBuilds(repo: string): Promise<OpenBuild[]> {
      return Promise.reject(new BuildScopeError(scope, 'listOpenBuilds', repo))
    },
    putRepoArtifact(repo: string, _artifact: ArtifactInput): Promise<RepositoryArtifactMeta> {
      return Promise.reject(new BuildScopeError(scope, 'putRepoArtifact', repo))
    },
    getRepoArtifact(
      repo: string,
      _kind: string,
      _rev?: number,
    ): Promise<RepositoryArtifact | null> {
      return Promise.reject(new BuildScopeError(scope, 'getRepoArtifact', repo))
    },
    listRepoArtifacts(repo: string, _kind?: string): Promise<RepositoryArtifactMeta[]> {
      return Promise.reject(new BuildScopeError(scope, 'listRepoArtifacts', repo))
    },
    ticketAssetLimits(repo: string): Promise<TicketAssetLimits> {
      return Promise.reject(new BuildScopeError(scope, 'ticketAssetLimits', repo))
    },
    putTicketAsset(
      repo: string,
      _ticketId: string,
      _asset: TicketAssetInput,
    ): Promise<TicketAssetMeta> {
      return Promise.reject(new BuildScopeError(scope, 'putTicketAsset', repo))
    },
    getTicketAsset(
      repo: string,
      _ticketId: string,
      _kind: string,
      _name: string,
      _rev?: number,
    ): Promise<TicketAsset | null> {
      return Promise.reject(new BuildScopeError(scope, 'getTicketAsset', repo))
    },
    async getPinnedTicketAsset(
      slug: string,
      kind: string,
      name: string,
      rev?: number,
    ): Promise<TicketAsset | null> {
      own('getPinnedTicketAsset', slug)
      return store.getPinnedTicketAsset(slug, kind, name, rev)
    },
    listTicketAssets(
      repo: string,
      _ticketId: string,
      _opts?: { revisions?: boolean },
    ): Promise<TicketAssetSummary[]> {
      return Promise.reject(new BuildScopeError(scope, 'listTicketAssets', repo))
    },
    removeTicketAsset(
      repo: string,
      _ticketId: string,
      _kind: string,
      _name: string,
    ): Promise<TicketAssetMeta | null> {
      return Promise.reject(new BuildScopeError(scope, 'removeTicketAsset', repo))
    },
    claimRepoLease(repo: string, _holder: string, _ttlMs: number): Promise<boolean> {
      return Promise.reject(new BuildScopeError(scope, 'claimRepoLease', repo))
    },
    beginRepoTick(repo: string) {
      return Promise.reject(new BuildScopeError(scope, 'beginRepoTick', repo))
    },
    finishRepoTick(repo: string) {
      return Promise.reject(new BuildScopeError(scope, 'finishRepoTick', repo))
    },
    heartbeatRepo(repo: string, _holder: string): Promise<boolean> {
      return Promise.reject(new BuildScopeError(scope, 'heartbeatRepo', repo))
    },
    releaseRepoLease(repo: string, _holder: string): Promise<void> {
      return Promise.reject(new BuildScopeError(scope, 'releaseRepoLease', repo))
    },
    createSession(input): Promise<SessionRecord> {
      return Promise.reject(new BuildScopeError(scope, 'createSession', input.repo))
    },
    getSession(id: string): Promise<SessionRecord | null> {
      return Promise.reject(new BuildScopeError(scope, 'getSession', id))
    },
    listSessions(repo: string): Promise<SessionRecord[]> {
      return Promise.reject(new BuildScopeError(scope, 'listSessions', repo))
    },
    appendSessionEvent<T extends SessionEventType>(
      id: string,
      _event: SessionEventWrite<T>,
    ): Promise<SessionEventEnvelope<T>> {
      return Promise.reject(new BuildScopeError(scope, 'appendSessionEvent', id))
    },
    appendSessionEventIfCurrent<T extends SessionEventType>(
      id: string,
      _expectedSeq: number,
      _event: SessionEventWrite<T>,
    ): Promise<SessionEventEnvelope<T> | null> {
      return Promise.reject(new BuildScopeError(scope, 'appendSessionEventIfCurrent', id))
    },
    getSessionEvents(id: string, _sinceSeq?: number): Promise<SessionEvent[]> {
      return Promise.reject(new BuildScopeError(scope, 'getSessionEvents', id))
    },
    appendSessionWithArtifacts<T extends SessionEventType>(
      id: string,
      _artifacts: ArtifactInput[],
      _makeEvent: (deposited: SessionArtifactMeta[]) => SessionEventWrite<T>,
    ): Promise<{
      event: SessionEventEnvelope<T>
      artifacts: SessionArtifactMeta[]
    }> {
      return Promise.reject(new BuildScopeError(scope, 'appendSessionWithArtifacts', id))
    },
    putSessionArtifact(id: string, _artifact: ArtifactInput): Promise<SessionArtifactMeta> {
      return Promise.reject(new BuildScopeError(scope, 'putSessionArtifact', id))
    },
    getSessionArtifact(id: string, _kind: string, _rev?: number): Promise<null> {
      return Promise.reject(new BuildScopeError(scope, 'getSessionArtifact', id))
    },
    listSessionArtifacts(id: string, _kind?: string): Promise<SessionArtifactMeta[]> {
      return Promise.reject(new BuildScopeError(scope, 'listSessionArtifacts', id))
    },
    scopeSession(id: string): never {
      throw new BuildScopeError(scope, 'scopeSession', id)
    },
    async createStream(candidate: StreamScope, label: string): Promise<StreamRecord> {
      buildScope('createStream', candidate)
      return store.createStream(candidate, label)
    },
    async appendStreamParts(streamId: string, parts: StreamPart[]): Promise<StreamChunk> {
      await ownStream('appendStreamParts', streamId)
      return store.appendStreamParts(streamId, parts)
    },
    async readStream(
      streamId: string,
      opts?: { since?: number; waitSeconds?: number },
    ): Promise<StreamRead> {
      await ownStream('readStream', streamId)
      return store.readStream(streamId, opts)
    },
    async closeStream(streamId: string, outcome: StreamOutcome): Promise<StreamRecord> {
      await ownStream('closeStream', streamId)
      return store.closeStream(streamId, outcome)
    },
    async getStream(streamId: string): Promise<StreamRecord | null> {
      await ownStream('getStream', streamId)
      return store.getStream(streamId)
    },
    async listStreams(candidate: StreamScope): Promise<StreamRecord[]> {
      buildScope('listStreams', candidate)
      return store.listStreams(candidate)
    },
    close(): Promise<void> {
      return Promise.reject(new BuildScopeError(scope, 'close'))
    },
  }
}
