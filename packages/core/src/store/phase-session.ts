import type { ReducerValueRequest, ReducerValue } from './reducer-values'
/**
 * Local ambient phase-session wrapper for a BuildStore.
 *
 * This module's "session" is the CLI's validated ambient phase/Harvest
 * identity (agent-session attribution): it scopes a local store handle to the
 * exact build or repository resource and rejects agent-attributed event
 * writes for any other `AB_SESSION`. It is unrelated to the operator-session
 * scope handles in `session-handle.ts` (hosted-only, AUT-339), which scope a
 * store to a single operator session's record.
 *
 * A build session whose build targets a node may also read that node's
 * `buildReadFacts` value, its own repository's `repositoryReadFacts` value and
 * that repository's record: what attempt resolution needs (RFC 0005 §6.1).
 * Nothing else outside its own build is readable, and nothing is writable.
 */
import type { ReducerSnapshot, ReducerValueScope, SnapshotScope } from './snapshots'
import { readBuildFacts } from './reduced-reads'
import { appendJudgePreference, judgeScopeRefusal, type JudgeScope } from './judge-authority'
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
  BuildStore,
  NewBuildInput,
  NewSessionInput,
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

export type PhaseSessionScope =
  | { kind: 'build'; id: string; session: string }
  | { kind: 'repo'; id: string; session: string }

/** An in-process authority failure for a local phase-session store handle. */
export class PhaseSessionError extends Error {
  constructor(
    readonly scope: PhaseSessionScope,
    readonly operation: string,
    readonly target?: { kind: 'build' | 'repo' | 'admin'; id?: string },
    message?: string,
  ) {
    const authority = `${scope.kind} ${JSON.stringify(scope.id)} and session ${JSON.stringify(scope.session)}`
    const addressed =
      target === undefined
        ? operation
        : target.kind === 'admin'
          ? `${operation} (admin)`
          : `${operation} targeting ${target.kind} ${JSON.stringify(target.id)}`
    super(message ?? `local phase-session store scoped to ${authority} forbids ${addressed}`)
    this.name = 'PhaseSessionError'
  }
}

type BuildPhaseSessionScope = Extract<PhaseSessionScope, { kind: 'build' }>
type RepositoryPhaseSessionScope = Extract<PhaseSessionScope, { kind: 'repo' }>

/** Nested same-build scoping is idempotent while a foreign scope can never
 * widen this ambient-session handle. */
export interface BuildPhaseSessionStore extends BuildStore {
  readonly phaseSession: BuildPhaseSessionScope
  readonly buildScope: string
  scopeBuild(slug: string): BuildPhaseSessionStore
}

export interface RepositoryPhaseSessionStore extends BuildStore {
  readonly phaseSession: RepositoryPhaseSessionScope
  scopeBuild(slug: string): never
}

export type PhaseSessionStore = BuildPhaseSessionStore | RepositoryPhaseSessionStore

function actorSession(actor: unknown): string | null {
  if (typeof actor !== 'object' || actor === null) return null
  const { kind, session } = actor as { kind?: unknown; session?: unknown }
  return kind === 'agent' && typeof session === 'string' ? session : null
}

/**
 * Restrict a local Store handle to the exact resource and session supplied by
 * a validated ambient agent identity. Resource checks apply to every method;
 * the session dimension applies only to agent-attributed event writes so the
 * CLI's trusted KERNEL plumbing remains usable. A build scope whose build
 * targets a node additionally reads the node's `buildReadFacts`, its own
 * repository's `repositoryReadFacts` and that repository's record, resolved
 * once from the build's own `build.created` facts on the first foreign read.
 */
export function scopeLocalStoreToPhaseSession(
  store: BuildStore,
  scope: BuildPhaseSessionScope,
): BuildPhaseSessionStore
export function scopeLocalStoreToPhaseSession(
  store: BuildStore,
  scope: RepositoryPhaseSessionScope,
): RepositoryPhaseSessionStore
export function scopeLocalStoreToPhaseSession(
  store: BuildStore,
  scope: PhaseSessionScope,
): PhaseSessionStore
export function scopeLocalStoreToPhaseSession(
  store: BuildStore,
  scope: PhaseSessionScope,
): PhaseSessionStore {
  const target = (kind: 'build' | 'repo', id: string) => ({ kind, id }) as const
  const own = (operation: string, kind: 'build' | 'repo', id: string): void => {
    if (scope.kind !== kind || scope.id !== id) {
      throw new PhaseSessionError(scope, operation, target(kind, id))
    }
  }
  const isOwn = (kind: 'build' | 'repo', id: string): boolean =>
    scope.kind === kind && scope.id === id
  /** The target node and repository a targeted (non-node) build may read,
   * derived from its immutable `build.created` facts; memoized per handle,
   * and resolved only on a read that would otherwise be refused. */
  let grant: Promise<{ node: string; repo: string } | null> | undefined
  const targetGrant = (): Promise<{ node: string; repo: string } | null> => {
    if (scope.kind !== 'build') return Promise.resolve(null)
    grant ??= readBuildFacts(store, scope.id).then(
      ({ value }) => {
        const created = value.created
        const node = value.state.target?.build
        if (created?.type !== 'build.created' || value.state.kind === 'node' || !node) return null
        return { node, repo: created.payload.repo }
      },
      (error: unknown) => {
        grant = undefined
        throw error
      },
    )
    return grant
  }
  const readsTarget = async (target: ReducerValueScope, reducer: string): Promise<boolean> => {
    if (scope.kind !== 'build' || target.kind === 'rollup') return false
    if (target.kind === 'build' ? reducer !== 'buildReadFacts' : reducer !== 'repositoryReadFacts')
      return false
    const granted = await targetGrant()
    if (granted === null) return false
    return target.kind === 'build' ? target.slug === granted.node : target.repo === granted.repo
  }
  const admin = (operation: string): never => {
    throw new PhaseSessionError(scope, operation, { kind: 'admin' })
  }
  /** Streams carry no actor, so the session dimension does not gate them —
   * only the exact-resource guard does. Addressed operations resolve the
   * target's scope from its record; an unknown id delegates so the backing
   * store's `unknown stream` feedback survives. */
  const ownStreamScope = (record: StreamRecord): void => {
    const matches =
      scope.kind === 'build'
        ? record.scope.kind === 'build' && record.scope.build === scope.id
        : record.scope.kind === 'repo' && record.scope.repo === scope.id
    if (!matches) {
      throw new PhaseSessionError(
        scope,
        'stream',
        record.scope.kind === 'build'
          ? ({ kind: 'build', id: record.scope.build } as const)
          : record.scope.kind === 'repo'
            ? ({ kind: 'repo', id: record.scope.repo } as const)
            : // Session-scoped streams are hosted-only; an ambient phase
              // session never owns one.
              ({ kind: 'admin' } as const),
      )
    }
  }
  const ownStream = async (streamId: string): Promise<void> => {
    const record = await store.getStream(streamId)
    if (record) ownStreamScope(record)
  }
  const streamScope = (): StreamScope =>
    scope.kind === 'build' ? { kind: 'build', build: scope.id } : { kind: 'repo', repo: scope.id }
  const ownStreamScopeArg = (operation: string, candidate: StreamScope): void => {
    const expected = streamScope()
    if (JSON.stringify(candidate) !== JSON.stringify(expected)) {
      throw new PhaseSessionError(
        scope,
        operation,
        candidate.kind === 'build'
          ? ({ kind: 'build', id: candidate.build } as const)
          : candidate.kind === 'repo'
            ? ({ kind: 'repo', id: candidate.repo } as const)
            : ({ kind: 'admin' } as const),
      )
    }
  }
  const authorizeActor = (operation: string, actor: unknown): void => {
    if (
      typeof actor !== 'object' ||
      actor === null ||
      (actor as { kind?: unknown }).kind !== 'agent'
    ) {
      return
    }
    const session = actorSession(actor)
    if (session !== scope.session) {
      throw new PhaseSessionError(
        scope,
        operation,
        undefined,
        `local phase-session store scoped to session ${JSON.stringify(scope.session)} may not write events attributed to ${
          session === null
            ? 'an agent without a valid session'
            : `session ${JSON.stringify(session)}`
        }`,
      )
    }
  }

  const scoped = {
    phaseSession: scope,
    ...(scope.kind === 'build' ? { buildScope: scope.id } : {}),

    scopeBuild(slug: string): BuildPhaseSessionStore {
      own('scopeBuild', 'build', slug)
      return scoped as BuildPhaseSessionStore
    },

    async createBuild(_input: NewBuildInput): Promise<BuildRecord> {
      return admin('createBuild')
    },
    async getBuild(slug: string): Promise<BuildRecord | null> {
      own('getBuild', 'build', slug)
      return store.getBuild(slug)
    },
    async listBuildsForRepo(repo: string): Promise<BuildRecord[]> {
      own('listBuildsForRepo', 'repo', repo)
      return store.listBuildsForRepo(repo)
    },
    async getRepoChangePosition(repo: string): Promise<string> {
      own('getRepoChangePosition', 'repo', repo)
      return store.getRepoChangePosition(repo)
    },
    async listBuildsChangedSince(
      repo: string,
      position: string,
      opts?: ChangedBuildsOptions,
    ): Promise<ChangedBuilds> {
      own('listBuildsChangedSince', 'repo', repo)
      return store.listBuildsChangedSince(repo, position, opts)
    },
    async getRepoWakeHead(repo: string): Promise<string> {
      own('getRepoWakeHead', 'repo', repo)
      return store.getRepoWakeHead(repo)
    },
    async listWorkBuilds(repo: string, query?: WorkBuildQuery): Promise<WorkBuild[]> {
      own('listWorkBuilds', 'repo', repo)
      return store.listWorkBuilds(repo, query)
    },
    async listRelatedBuilds(repo: string, query: RelatedBuildQuery): Promise<RelatedBuild[]> {
      own('listRelatedBuilds', 'repo', repo)
      return store.listRelatedBuilds(repo, query)
    },
    async recordSlotIdle(repo: string, slug: string, verdict: SlotIdleVerdict): Promise<boolean> {
      own('recordSlotIdle', 'repo', repo)
      return store.recordSlotIdle(repo, slug, verdict)
    },
    async listLandings(repo: string, query: LandingQuery): Promise<LandingEntry[]> {
      own('listLandings', 'repo', repo)
      return store.listLandings(repo, query)
    },
    async getRepoLandingRevision(repo: string): Promise<string> {
      own('getRepoLandingRevision', 'repo', repo)
      return store.getRepoLandingRevision(repo)
    },
    async getRepoReadiness(repo: string): Promise<RepoReadiness> {
      own('getRepoReadiness', 'repo', repo)
      return store.getRepoReadiness(repo)
    },
    async listBuildsPage(repo: string, opts?: BuildPageOptions): Promise<BuildPage> {
      own('listBuildsPage', 'repo', repo)
      return store.listBuildsPage(repo, opts)
    },
    async listMergedBuildsPage(
      repo: string,
      opts?: MergedBuildPageOptions,
    ): Promise<MergedBuildPage> {
      own('listMergedBuildsPage', 'repo', repo)
      return store.listMergedBuildsPage(repo, opts)
    },
    async listBuilds(): Promise<BuildRecord[]> {
      return admin('listBuilds')
    },
    async append<T extends EventType>(
      slug: string,
      event: EventWrite<T>,
    ): Promise<EventEnvelope<T>> {
      own('append', 'build', slug)
      authorizeActor('append', event.actor)
      return store.append(slug, event)
    },
    async appendIfCurrent<T extends EventType>(
      slug: string,
      expectedSeq: number,
      event: EventWrite<T>,
    ): Promise<EventEnvelope<T> | null> {
      own('appendIfCurrent', 'build', slug)
      authorizeActor('appendIfCurrent', event.actor)
      return store.appendIfCurrent(slug, expectedSeq, event)
    },
    async appendWithArtifacts<T extends EventType>(
      slug: string,
      artifacts: ArtifactInput[],
      makeEvent: (deposited: ArtifactMeta[]) => EventWrite<T>,
    ): Promise<{ event: EventEnvelope<T>; artifacts: ArtifactMeta[] }> {
      own('appendWithArtifacts', 'build', slug)
      return store.appendWithArtifacts(slug, artifacts, (deposited) => {
        const event = makeEvent(deposited)
        authorizeActor('appendWithArtifacts', event.actor)
        return event
      })
    },
    async appendWithArtifactsIfCurrent<T extends EventType>(
      slug: string,
      expectedSeq: number,
      artifacts: ArtifactInput[],
      makeEvent: (deposited: ArtifactMeta[]) => EventWrite<T>,
    ): Promise<{ event: EventEnvelope<T>; artifacts: ArtifactMeta[] } | null> {
      own('appendWithArtifactsIfCurrent', 'build', slug)
      return store.appendWithArtifactsIfCurrent(slug, expectedSeq, artifacts, (deposited) => {
        const event = makeEvent(deposited)
        authorizeActor('appendWithArtifactsIfCurrent', event.actor)
        return event
      })
    },
    ...(store.getBuildEventPage
      ? {
          async getBuildEventPage(
            slug: string,
            since?: number,
            opts?: import('./event-reads').EventReadOptions,
          ) {
            own('getBuildEventPage', 'build', slug)
            return store.getBuildEventPage!(slug, since, opts)
          },
        }
      : {}),
    ...(store.getRepositoryTail
      ? {
          async getRepositoryTail(
            repo: string,
            since?: number,
            opts?: import('./event-reads').EventReadOptions,
          ) {
            own('getRepositoryTail', 'repo', repo)
            return store.getRepositoryTail!(repo, since, opts)
          },
        }
      : {}),
    ...(store.getHarvestHistoryPage
      ? {
          async getHarvestHistoryPage(repo: string, before?: number) {
            own('getHarvestHistoryPage', 'repo', repo)
            return store.getHarvestHistoryPage!(repo, before)
          },
        }
      : {}),
    ...(store.getStreamSeed
      ? {
          async getStreamSeed(target: SnapshotScope, cursor: number) {
            if (target.kind === 'build') own('getStreamSeed', 'build', target.slug)
            else own('getStreamSeed', 'repo', target.repo)
            return store.getStreamSeed!(target, cursor)
          },
        }
      : {}),
    async getEvents(
      slug: string,
      sinceSeq?: number,
      opts?: { waitSeconds?: number; signal?: AbortSignal },
    ): Promise<AbEvent[]> {
      own('getEvents', 'build', slug)
      return store.getEvents(slug, sinceSeq, opts)
    },
    async putArtifact(slug: string, artifact: ArtifactInput): Promise<ArtifactMeta> {
      own('putArtifact', 'build', slug)
      return store.putArtifact(slug, artifact)
    },
    async getArtifact(slug: string, kind: string, rev?: number): Promise<Artifact | null> {
      own('getArtifact', 'build', slug)
      return store.getArtifact(slug, kind, rev)
    },
    async listArtifacts(slug: string, kind?: string): Promise<ArtifactMeta[]> {
      own('listArtifacts', 'build', slug)
      return store.listArtifacts(slug, kind)
    },
    async claimNodeWriter(_slug: string, _holder: string, _ttlMs: number): Promise<boolean> {
      throw new Error('phase sessions cannot mutate node writer leases')
    },
    async renewNodeWriter(_slug: string, _holder: string): Promise<boolean> {
      throw new Error('phase sessions cannot mutate node writer leases')
    },
    async releaseNodeWriter(_slug: string, _holder: string): Promise<void> {
      throw new Error('phase sessions cannot mutate node writer leases')
    },
    async claimLease(slug: string, holder: string, ttlMs: number): Promise<boolean> {
      own('claimLease', 'build', slug)
      return store.claimLease(slug, holder, ttlMs)
    },
    async heartbeat(slug: string, holder: string): Promise<boolean> {
      own('heartbeat', 'build', slug)
      return store.heartbeat(slug, holder)
    },
    async releaseLease(slug: string, holder: string): Promise<void> {
      own('releaseLease', 'build', slug)
      return store.releaseLease(slug, holder)
    },
    subscribe(
      slug: string,
      opts: SubscribeOptions,
      onEvent: (event: AbEvent) => void,
    ): Unsubscribe {
      own('subscribe', 'build', slug)
      return store.subscribe(slug, opts, onEvent)
    },

    async getScanCadence(): Promise<never> {
      return admin('getScanCadence')
    },
    async putScanCadence(): Promise<never> {
      return admin('putScanCadence')
    },
    async upsertOperatorPresence(): Promise<never> {
      return admin('upsertOperatorPresence')
    },
    async removeOperatorPresence(): Promise<never> {
      return admin('removeOperatorPresence')
    },
    async listOperatorPresence(repo: string) {
      own('listOperatorPresence', 'repo', repo)
      return store.listOperatorPresence(repo)
    },
    async ensureRepo(_repo: string): Promise<RepositoryRecord> {
      return admin('ensureRepo')
    },
    async getRepo(repo: string): Promise<RepositoryRecord | null> {
      if (!isOwn('repo', repo) && (await targetGrant())?.repo !== repo) {
        own('getRepo', 'repo', repo)
      }
      return store.getRepo(repo)
    },
    async appendRepo<T extends RepositoryEventType>(
      repo: string,
      event: RepositoryEventWrite<T>,
    ): Promise<RepositoryEventEnvelope<T>> {
      own('appendRepo', 'repo', repo)
      authorizeActor('appendRepo', event.actor)
      return store.appendRepo(repo, event)
    },
    async appendRepoIfCurrent<T extends RepositoryEventType>(
      repo: string,
      expectedSeq: number,
      event: RepositoryEventWrite<T>,
    ): Promise<RepositoryEventEnvelope<T> | null> {
      own('appendRepoIfCurrent', 'repo', repo)
      authorizeActor('appendRepoIfCurrent', event.actor)
      return store.appendRepoIfCurrent(repo, expectedSeq, event)
    },
    async appendRepoWithArtifacts<T extends RepositoryEventType>(
      repo: string,
      artifacts: ArtifactInput[],
      makeEvent: (deposited: RepositoryArtifactMeta[]) => RepositoryEventWrite<T>,
    ): Promise<{
      event: RepositoryEventEnvelope<T>
      artifacts: RepositoryArtifactMeta[]
    }> {
      own('appendRepoWithArtifacts', 'repo', repo)
      return store.appendRepoWithArtifacts(repo, artifacts, (deposited) => {
        const event = makeEvent(deposited)
        authorizeActor('appendRepoWithArtifacts', event.actor)
        return event
      })
    },
    async getRepoEvents(
      repo: string,
      sinceSeq?: number,
      opts?: { waitSeconds?: number; signal?: AbortSignal },
    ): Promise<RepositoryEvent[]> {
      own('getRepoEvents', 'repo', repo)
      return store.getRepoEvents(repo, sinceSeq, opts)
    },
    async getRepoStateEvents(repo: string): Promise<RepositoryEvent[]> {
      own('getRepoStateEvents', 'repo', repo)
      return store.getRepoStateEvents(repo)
    },
    async getRepoHighWater(repo: string): Promise<number> {
      own('getRepoHighWater', 'repo', repo)
      return store.getRepoHighWater(repo)
    },
    async getReducerValue(
      target: ReducerValueScope,
      request: ReducerValueRequest,
    ): Promise<ReducerValue> {
      // A rollup spans its repository's builds, so it is owned like `repo`.
      const kind = target.kind === 'build' ? 'build' : 'repo'
      const id = target.kind === 'build' ? target.slug : target.repo
      if (!isOwn(kind, id) && !(await readsTarget(target, request.reducer))) {
        own('getReducerValue', kind, id)
      }
      return store.getReducerValue(target, request)
    },
    async getReducerSnapshot(
      target: SnapshotScope,
      reducer: string,
      version: number,
    ): Promise<ReducerSnapshot | null> {
      if (target.kind === 'build') own('getReducerSnapshot', 'build', target.slug)
      else own('getReducerSnapshot', 'repo', target.repo)
      return store.getReducerSnapshot(target, reducer, version)
    },
    async putReducerSnapshot(
      target: SnapshotScope,
      reducer: string,
      snapshot: ReducerSnapshot,
    ): Promise<boolean> {
      if (target.kind === 'build') own('putReducerSnapshot', 'build', target.slug)
      else own('putReducerSnapshot', 'repo', target.repo)
      return store.putReducerSnapshot(target, reducer, snapshot)
    },
    async getRepoBuildDigests(repo: string): Promise<Map<string, BuildDigest>> {
      own('getRepoBuildDigests', 'repo', repo)
      return store.getRepoBuildDigests(repo)
    },
    async listOpenBuilds(repo: string): Promise<OpenBuild[]> {
      own('listOpenBuilds', 'repo', repo)
      return store.listOpenBuilds(repo)
    },
    async putRepoArtifact(repo: string, artifact: ArtifactInput): Promise<RepositoryArtifactMeta> {
      own('putRepoArtifact', 'repo', repo)
      return store.putRepoArtifact(repo, artifact)
    },
    async getRepoArtifact(
      repo: string,
      kind: string,
      rev?: number,
    ): Promise<RepositoryArtifact | null> {
      own('getRepoArtifact', 'repo', repo)
      return store.getRepoArtifact(repo, kind, rev)
    },
    async listRepoArtifacts(repo: string, kind?: string): Promise<RepositoryArtifactMeta[]> {
      own('listRepoArtifacts', 'repo', repo)
      return store.listRepoArtifacts(repo, kind)
    },
    async ticketAssetLimits(repo: string): Promise<TicketAssetLimits> {
      own('ticketAssetLimits', 'repo', repo)
      return store.ticketAssetLimits(repo)
    },
    async putTicketAsset(
      repo: string,
      ticketId: string,
      asset: TicketAssetInput,
    ): Promise<TicketAssetMeta> {
      own('putTicketAsset', 'repo', repo)
      return store.putTicketAsset(repo, ticketId, asset)
    },
    async getTicketAsset(
      repo: string,
      ticketId: string,
      kind: string,
      name: string,
      rev?: number,
    ): Promise<TicketAsset | null> {
      own('getTicketAsset', 'repo', repo)
      return store.getTicketAsset(repo, ticketId, kind, name, rev)
    },
    async getPinnedTicketAsset(
      slug: string,
      kind: string,
      name: string,
      rev?: number,
    ): Promise<TicketAsset | null> {
      own('getPinnedTicketAsset', 'build', slug)
      return store.getPinnedTicketAsset(slug, kind, name, rev)
    },
    async listTicketAssets(
      repo: string,
      ticketId: string,
      opts?: { revisions?: boolean },
    ): Promise<TicketAssetSummary[]> {
      own('listTicketAssets', 'repo', repo)
      return store.listTicketAssets(repo, ticketId, opts)
    },
    async removeTicketAsset(
      repo: string,
      ticketId: string,
      kind: string,
      name: string,
    ): Promise<TicketAssetMeta | null> {
      own('removeTicketAsset', 'repo', repo)
      return store.removeTicketAsset(repo, ticketId, kind, name)
    },
    async claimRepoLease(repo: string, holder: string, ttlMs: number): Promise<boolean> {
      own('claimRepoLease', 'repo', repo)
      return store.claimRepoLease(repo, holder, ttlMs)
    },
    async beginRepoTick(repo: string) {
      own('beginRepoTick', 'repo', repo)
      throw new Error('phase sessions cannot begin repository ticks')
    },
    async finishRepoTick(repo: string) {
      own('finishRepoTick', 'repo', repo)
      throw new Error('phase sessions cannot finish repository ticks')
    },
    async heartbeatRepo(repo: string, holder: string): Promise<boolean> {
      own('heartbeatRepo', 'repo', repo)
      return store.heartbeatRepo(repo, holder)
    },
    async releaseRepoLease(repo: string, holder: string): Promise<void> {
      own('releaseRepoLease', 'repo', repo)
      return store.releaseRepoLease(repo, holder)
    },

    async createStream(candidate: StreamScope, label: string): Promise<StreamRecord> {
      ownStreamScopeArg('createStream', candidate)
      return store.createStream(candidate, label)
    },
    async appendStreamParts(streamId: string, parts: StreamPart[]): Promise<StreamChunk> {
      await ownStream(streamId)
      return store.appendStreamParts(streamId, parts)
    },
    async readStream(
      streamId: string,
      opts?: { since?: number; waitSeconds?: number },
    ): Promise<StreamRead> {
      await ownStream(streamId)
      return store.readStream(streamId, opts)
    },
    async closeStream(streamId: string, outcome: StreamOutcome): Promise<StreamRecord> {
      await ownStream(streamId)
      return store.closeStream(streamId, outcome)
    },
    async getStream(streamId: string): Promise<StreamRecord | null> {
      await ownStream(streamId)
      return store.getStream(streamId)
    },
    async listStreams(candidate: StreamScope): Promise<StreamRecord[]> {
      ownStreamScopeArg('listStreams', candidate)
      return store.listStreams(candidate)
    },

    // Operator sessions are hosted-only: an ambient phase-session handle —
    // a local construct — never creates or touches one.
    createSession(_input: NewSessionInput): Promise<SessionRecord> {
      return admin('createSession')
    },
    getSession(_id: string): Promise<SessionRecord | null> {
      return admin('getSession')
    },
    listSessions(_repo: string): Promise<SessionRecord[]> {
      return admin('listSessions')
    },
    appendSessionEvent<T extends SessionEventType>(
      _id: string,
      _event: SessionEventWrite<T>,
    ): Promise<SessionEventEnvelope<T>> {
      return admin('appendSessionEvent')
    },
    appendSessionEventIfCurrent<T extends SessionEventType>(
      _id: string,
      _expectedSeq: number,
      _event: SessionEventWrite<T>,
    ): Promise<SessionEventEnvelope<T> | null> {
      return admin('appendSessionEventIfCurrent')
    },
    getSessionEvents(_id: string, _sinceSeq?: number): Promise<SessionEvent[]> {
      return admin('getSessionEvents')
    },
    appendSessionWithArtifacts<T extends SessionEventType>(
      _id: string,
      _artifacts: ArtifactInput[],
      _makeEvent: (deposited: SessionArtifactMeta[]) => SessionEventWrite<T>,
    ): Promise<{
      event: SessionEventEnvelope<T>
      artifacts: SessionArtifactMeta[]
    }> {
      return admin('appendSessionWithArtifacts')
    },
    putSessionArtifact(_id: string, _artifact: ArtifactInput): Promise<SessionArtifactMeta> {
      return admin('putSessionArtifact')
    },
    getSessionArtifact(_id: string, _kind: string, _rev?: number): Promise<null> {
      return admin('getSessionArtifact')
    },
    listSessionArtifacts(_id: string, _kind?: string): Promise<SessionArtifactMeta[]> {
      return admin('listSessionArtifacts')
    },
    scopeSession(_id: string): never {
      return admin('scopeSession')
    },

    close(): Promise<void> {
      return store.close()
    },
  } satisfies BuildStore & {
    readonly phaseSession: PhaseSessionScope
    readonly buildScope?: string
    scopeBuild(slug: string): BuildPhaseSessionStore
  }
  return scoped as PhaseSessionStore
}

// ── Judge sessions (SPEC §13.1.1) ────────────────────────────────────────────

/** Every BuildStore member a judge store refuses, classified. A member added
 * to BuildStore fails typecheck here until it is classified, so no new read
 * reaches a judge unreviewed. Only `append` (the one preference) and `close`
 * pass through. */
const JUDGE_REFUSED: Record<
  Exclude<keyof BuildStore, 'append' | 'close'>,
  'read' | 'write' | 'property'
> = {
  inspectDispatcherOverlap: 'read',
  catalogIdentity: 'property',
  networkReads: 'property',
  scopeBuild: 'read',
  buildCreationIdentity: 'read',
  createBuild: 'write',
  getBuild: 'read',
  listBuilds: 'read',
  listBuildsForRepo: 'read',
  getRepoChangePosition: 'read',
  listBuildsChangedSince: 'read',
  listBuildsPage: 'read',
  listMergedBuildsPage: 'read',
  getRepoWakeHead: 'read',
  listWorkBuilds: 'read',
  listRelatedBuilds: 'read',
  recordSlotIdle: 'write',
  listLandings: 'read',
  getRepoLandingRevision: 'read',
  getRepoReadiness: 'read',
  appendIfCurrent: 'write',
  appendWithArtifacts: 'write',
  appendWithArtifactsIfCurrent: 'write',
  getEvents: 'read',
  getNodeRewrite: 'read',
  getRepoBuildDigests: 'read',
  listOpenBuilds: 'read',
  putArtifact: 'write',
  getArtifact: 'read',
  getLatestArtifactMeta: 'read',
  listArtifacts: 'read',
  claimNodeWriter: 'write',
  renewNodeWriter: 'write',
  releaseNodeWriter: 'write',
  claimLease: 'write',
  heartbeat: 'write',
  releaseLease: 'write',
  subscribe: 'read',
  ensureRepo: 'write',
  getRepo: 'read',
  getScanCadence: 'read',
  putScanCadence: 'write',
  upsertOperatorPresence: 'write',
  removeOperatorPresence: 'write',
  listOperatorPresence: 'read',
  appendRepo: 'write',
  appendRepoIfCurrent: 'write',
  appendRepoWithArtifacts: 'write',
  getRepoEvents: 'read',
  getRepoStateEvents: 'read',
  getRepoHighWater: 'read',
  getReducerValue: 'read',
  getReducerSnapshot: 'read',
  putReducerSnapshot: 'write',
  putRepoArtifact: 'write',
  getRepoArtifact: 'read',
  listRepoArtifacts: 'read',
  ticketAssetLimits: 'read',
  putTicketAsset: 'write',
  getTicketAsset: 'read',
  getPinnedTicketAsset: 'read',
  listTicketAssets: 'read',
  removeTicketAsset: 'write',
  beginRepoTick: 'write',
  finishRepoTick: 'write',
  claimRepoLease: 'write',
  heartbeatRepo: 'write',
  releaseRepoLease: 'write',
  createSession: 'write',
  getSession: 'read',
  listSessions: 'read',
  appendSessionEvent: 'write',
  appendSessionEventIfCurrent: 'write',
  getSessionEvents: 'read',
  appendSessionWithArtifacts: 'write',
  putSessionArtifact: 'write',
  getSessionArtifact: 'read',
  listSessionArtifacts: 'read',
  scopeSession: 'read',
  createStream: 'write',
  appendStreamParts: 'write',
  readStream: 'read',
  closeStream: 'write',
  getStream: 'read',
  listStreams: 'read',
  getBuildEventPage: 'read',
  getRepositoryTail: 'read',
  getStreamSeed: 'read',
  getHarvestHistoryPage: 'read',
}

/** The members a judge store refuses, for exhaustive negative tests. */
export const JUDGE_REFUSED_MEMBERS = Object.freeze(
  Object.entries(JUDGE_REFUSED)
    .filter(([, kind]) => kind !== 'property')
    .map(([name, kind]) => ({
      name: name as keyof BuildStore,
      kind: kind as 'read' | 'write',
    })),
)

function judgeError(scope: JudgeScope, operation: string, message: string): PhaseSessionError {
  return new PhaseSessionError(
    { kind: 'build', id: scope.build, session: scope.session },
    operation,
    undefined,
    message,
  )
}

function judgeStore(
  store: BuildStore,
  scope: JudgeScope,
  append: BuildStore['append'],
): JudgeSessionStore {
  const wrapper: Record<string, unknown> = { judgeSession: scope }
  for (const [name, kind] of Object.entries(JUDGE_REFUSED)) {
    if (kind === 'property') continue
    wrapper[name] = () => {
      throw judgeError(
        scope,
        name,
        kind === 'read'
          ? `a judge session has no read authority: ${name} is refused`
          : `a judge session may only record its preference: ${name} is refused`,
      )
    }
  }
  wrapper.append = append
  wrapper.close = () => store.close()
  return wrapper as unknown as JudgeSessionStore
}

export interface JudgeSessionStore extends BuildStore {
  readonly judgeSession: JudgeScope
}

/**
 * A local store handle for one judge session: it appends exactly one
 * `panel.preferred` for its own panel, judge and session, and refuses every
 * read. The local store has no server, so this in-process guard is the
 * authority; it checks and appends atomically through the inner, unwrapped
 * store. The runner never hands a judge a store path (a local judge writes its
 * preference outbox instead); this guards a hand-set `AB_STORE`.
 */
export function scopeLocalStoreToJudgeSession(
  store: BuildStore,
  scope: JudgeScope,
): JudgeSessionStore {
  return judgeStore(
    store,
    scope,
    async <T extends EventType>(slug: string, event: EventWrite<T>) => {
      if (slug !== scope.build)
        throw judgeError(scope, 'append', `a judge session may write only build ${scope.build}`)
      const result = await appendJudgePreference(store, scope, event)
      if (result.kind === 'refused') throw judgeError(scope, 'append', result.reason)
      // The rule admitted only `panel.preferred`, so `T` is that type.
      return result.event as unknown as EventEnvelope<T>
    },
  )
}

/**
 * A remote store handle for one judge session. Its `build-judge` credential is
 * refused every read on the server, so this wrapper checks only the write's
 * scope, with no store call, and posts it; the hosted guard is the authority
 * for duplicates and lifecycle.
 */
export function scopeRemoteStoreToJudgeSession(
  store: BuildStore,
  scope: JudgeScope,
): JudgeSessionStore {
  return judgeStore(store, scope, async (slug, event) => {
    if (slug !== scope.build)
      throw judgeError(scope, 'append', `a judge session may write only build ${scope.build}`)
    const refusal = judgeScopeRefusal(scope, event)
    if (refusal !== undefined) throw judgeError(scope, 'append', refusal)
    return store.append(slug, event)
  })
}
