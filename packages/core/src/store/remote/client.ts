import { StoreWriteTooLargeError } from './errors'
import {
  landingEntry,
  landingQueryBody,
  resolveLandingQuery,
  type LandingEntry,
  type LandingQuery,
} from '../landing-index'
import {
  relatedBuildQueryParams,
  resolveRelatedBuildQuery,
  resolveSlotIdle,
  resolveWorkBuildQuery,
  workBuildQueryNeedsEcho,
  workBuildQueryParams,
  type RelatedBuild,
  type RelatedBuildQuery,
  type SlotIdleVerdict,
  type WorkBuild,
  type WorkBuildQuery,
} from '../wake-index'
import {
  RemoteUnavailableError,
  fetchWithRetry,
  isTransientStatus,
  resolveRemoteRetry,
  responseAttempts,
  type RemoteRetryOptions,
  type RemoteRetryPolicy,
  type RetrySafety,
} from './retry'
import {
  BUILD_CREATION_KEY_CAPABILITY,
  DISPATCH_PLACEMENT_CAPABILITY,
  placementCapabilitiesSchema,
  dispatchPlacementSchema,
} from './protocol'
import type { DispatchPlacement } from '../../kernel/dispatch-placement'
import { creationBuildSlug } from '../../kernel/build-creation'
import { scanCadenceSchema, type ScanCadence } from '../scan-cadence'
import { nodeRewriteWireSchema } from './protocol'
import { z } from 'zod'
import {
  CursorTooOldError,
  CheckpointIntegrityError,
  RetiredSeedGenerationError,
  IncompleteEventReadError,
  validateEventCursor,
  type EventReadOptions,
  type EventPage,
} from '../event-reads'
import { ArtifactMetaUnsupportedError } from '../artifact-meta'
import {
  BuildFeedUnsupportedError,
  decodeBuildPageCursor,
  hasBuildPageFilters,
  requireBuildPageCursorOrder,
  requireMergedCursor,
  resolveBuildPageFilters,
  resolveMergedBuildWindow,
  sameBuildPageFilters,
  parseChangePosition,
  resolveBuildPageLimit,
  type BuildPage,
  type BuildPageOptions,
  type ChangedBuilds,
  type ChangedBuildsOptions,
  type MergedBuildPage,
  type MergedBuildPageOptions,
} from '../build-feed'
import {
  operatorPresenceBodySchema,
  operatorPresenceWireSchema,
  operatorPresenceListSchema,
} from './protocol'
import {
  operatorIdentitySchema,
  type OperatorIdentity,
  type OperatorPresence,
} from '../operator-presence'
import {
  ReducerValueIncompatibilityError,
  clientIdentityError,
  classifyClient,
  releaseVersion,
  supportedClientRangeSchema,
} from './compatibility'
import { stampCompatibility, buildEventPolicy, repositoryEventPolicy } from '../../events/policy'
import { REDUCER_VALUE_CONTRACT_IDENTITY } from '../reducer-value-validation'
import { READ_CATALOG_IDENTITY } from '../../events/compatibility'
import { CATALOG_IDENTITY_HEADER, REDUCER_VALUE_PROJECTION_HEADER } from './version'
import { diagnoseReducerValue, projectReducerValue } from '../reducer-value-validation'
import { prepareEventWrite as validateEventWrite } from '../../events/catalog'
import { prepareRepositoryEventWrite as validateRepositoryEventWrite } from '../../events/repository'
import {
  resolveReducerValue,
  reducerValueRequestSchema,
  reducerValueSchema,
  type ReducerValueRequest,
  type ReducerValue,
} from '../reducer-values'
import { rollupEntry } from '../rollups'
import type { ReducerValueScope, RollupScope } from '../snapshots'
/**
 * RemoteBuildStore (SPEC §7.2 adapter 2): the client half of the remote
 * store — a full BuildStore over the wire protocol in protocol.ts. The
 * contract suite runs against it unchanged; in particular:
 *
 * - D6: a 422 from the server rehydrates as `EventValidationError` with the
 *   server's message — validation feedback survives the wire.
 * - D8: 401/403 surface as `AuthError`; 404 as an `Error` matching the
 *   local adapters' `unknown build "…"` message shape.
 *
 * The client takes a *fixed* base URL for its lifetime; continuity across
 * server restarts lives in the backing store (§7.4), not in the client.
 * `subscribe` is the shared polling implementation over `getEvents(since)`
 * (§7.2); `close()` is a no-op — the server owns the backing store.
 */
import { beginRepoTickResponseSchema, finishRepoTickResponseSchema } from './protocol'
import type { RepoTickCompletion, RepoTickFinish } from '../types'
import {
  EventValidationError,
  type AbEvent,
  type EventEnvelope,
  type EventWrite,
} from '../../events/catalog'
import type { EventType } from '../../events/payloads'
import type {
  RepositoryEvent,
  RepositoryEventEnvelope,
  RepositoryEventType,
  RepositoryEventWrite,
} from '../../events/repository'
import type {
  SessionEvent,
  SessionEventEnvelope,
  SessionEventType,
  SessionEventWrite,
} from '../../events/sessions'
import {
  DEFAULT_TICKET_ASSET_LIMITS,
  TicketAssetValidationError,
  validateTicketAssetInput,
  type TicketAsset,
  type TicketAssetContentEntry,
  type TicketAssetInput,
  type TicketAssetLimits,
  type TicketAssetMeta,
  type TicketAssetSummary,
} from '../ticket-assets'
import { createBuildScopedStore } from '../build-scope'
import { createSessionScopedStore } from '../session-handle'
import { pollingSubscribe } from '../subscribe'
import type { ReducerSnapshot, SnapshotScope } from '../snapshots'
import type { BuildDigest, OpenBuild } from '../types'
import { OpenBuildsCapabilityError } from '../open-builds'
import type {
  StreamChunk,
  StreamOutcome,
  StreamPart,
  StreamRead,
  StreamRecord,
  StreamScope,
} from '../streams/types'
import { StreamBatchTooLargeError, StreamClosedError } from '../streams/types'
import {
  toBytes,
  type Artifact,
  type ArtifactInput,
  type ArtifactMeta,
  type BuildRecord,
  type BuildScopedStore,
  type BuildStore,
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
} from '../types'
import {
  artifactGetResponseSchema,
  artifactMetaListSchema,
  artifactMetaWireSchema,
  buildDigestListSchema,
  buildPageSchema,
  buildRecordListSchema,
  mergedBuildPageSchema,
  buildRecordWireSchema,
  openBuildListSchema,
  changedBuildsSchema,
  repoWakeHeadSchema,
  wakeFeedSchema,
  workBuildsSchema,
  readinessSchema,
  landingRevisionSchema,
  landingsSchema,
  relatedBuildsSchema,
  slotIdleSchema,
  conditionalEventResponseSchema,
  conditionalRepoEventResponseSchema,
  conditionalSessionEventResponseSchema,
  decodeBase64,
  depositsResponseSchema,
  encodeBase64,
  errorBodySchema,
  eventEnvelopeWireSchema,
  eventListSchema,
  repositoryEventEnvelopeWireSchema,
  repoHighWaterSchema,
  repoChangePositionSchema,
  repositoryEventListSchema,
  okResponseSchema,
  reducerSnapshotPutResponseSchema,
  reducerSnapshotResponseSchema,
  placeholderRev,
  substitutePlaceholderRefs,
  repoDepositsResponseSchema,
  repositoryArtifactGetResponseSchema,
  repositoryArtifactMetaListSchema,
  repositoryArtifactMetaWireSchema,
  repositoryRecordWireSchema,
  sessionArtifactGetResponseSchema,
  sessionArtifactMetaListSchema,
  sessionArtifactMetaWireSchema,
  sessionDepositsResponseSchema,
  sessionEventEnvelopeWireSchema,
  sessionEventListSchema,
  sessionRecordListSchema,
  sessionRecordWireSchema,
  streamChunkWireSchema,
  streamReadWireSchema,
  ticketAssetFileResponseSchema,
  ticketAssetLimitsWireSchema,
  ticketAssetManifestResponseSchema,
  ticketAssetMetaWireSchema,
  ticketAssetSummaryListSchema,
  removeTicketAssetResponseSchema,
  streamRecordListSchema,
  streamRecordWireSchema,
} from './protocol'
import {
  AUTOBUILD_VERSION,
  AUTOBUILD_VERSION_HEADER,
  REMOTE_STORE_PROTOCOL_VERSION,
  REMOTE_STORE_PROTOCOL_VERSION_HEADER,
} from './version'
import { type StoreCaller, storeCallerHeaders } from '../caller-attribution'

/** A scoped-token rejection (D8): 401 (missing/expired) or 403 (wrong build). */
export class AuthError extends Error {
  constructor(message: string) {
    super(message)
    this.name = 'AuthError'
  }
}

export interface RemoteStoreIdentity {
  autobuildVersion: string
  protocolVersion: string
}

/** The bounded-wait window the client requests on event reads and watch
 * polls (AUT-334): matches the hosted service's documented ceiling. A server
 * with a smaller ceiling clamps server-side; one that ignores the parameter
 * answers immediately, which only raises the request rate. */
export const REMOTE_EVENT_WAIT_SECONDS = 25

export interface RemoteBuildStoreOptions {
  /** Base URL of a store server (e.g. `http://127.0.0.1:4711`); fixed for life. */
  url: string
  /** Scoped bearer token (D8); omit against an open (no-secret) server. */
  token?: string
  /** Injectable network seam; defaults to global fetch. */
  fetchFn?: typeof fetch
  /** Test seam for exercising package/protocol skew diagnostics. */
  identity?: Partial<RemoteStoreIdentity>
  /** Transient-failure retries; `false` makes a single attempt. */
  retry?: RemoteRetryOptions
  /** Fixed caller attribution for every request; overrides the ambient
   * caller scope. Diagnostic only. */
  caller?: StoreCaller
}

type Safety = RetrySafety | (() => Promise<RetrySafety>)

export class RemoteBuildStore implements BuildStore {
  readonly catalogIdentity = READ_CATALOG_IDENTITY
  readonly networkReads = true
  private readonly base: string
  private readonly token: string | undefined
  private readonly fetchFn: typeof fetch
  private readonly identity: RemoteStoreIdentity
  private readonly retry: RemoteRetryPolicy | false
  private readonly caller: StoreCaller | undefined

  constructor(opts: RemoteBuildStoreOptions) {
    this.base = opts.url.replace(/\/+$/, '')
    this.caller = opts.caller
    this.retry = resolveRemoteRetry(opts.retry)
    this.token = opts.token
    this.fetchFn = opts.fetchFn ?? fetch
    this.identity = {
      autobuildVersion: opts.identity?.autobuildVersion ?? AUTOBUILD_VERSION,
      protocolVersion: opts.identity?.protocolVersion ?? REMOTE_STORE_PROTOCOL_VERSION,
    }
  }

  /** One `/health` probe per instance; `null` when the service predates it. */
  private healthCapabilities: Promise<string[] | null> | undefined

  private capabilities(): Promise<string[] | null> {
    this.healthCapabilities ??= (async () => {
      const response = await this.raw('GET', '/health')
      if (response.status === 404 || response.status === 405) return null
      if (!response.ok) throw await this.toError(response)
      return placementCapabilitiesSchema.parse(await response.json()).capabilities ?? []
    })().catch((error) => {
      this.healthCapabilities = undefined
      throw error
    })
    return this.healthCapabilities
  }

  /** A project credential's server allocates slugs; one without the creation
   * key capability may allocate one the client never learns. */
  async buildCreationIdentity(): Promise<'keyed' | 'allocated'> {
    return (await this.capabilities())?.includes(BUILD_CREATION_KEY_CAPABILITY)
      ? 'keyed'
      : 'allocated'
  }

  async getDispatchPlacement(repo: string): Promise<DispatchPlacement> {
    if (!(await this.capabilities())?.includes(DISPATCH_PLACEMENT_CAPABILITY))
      return { status: 'unknown', reason: 'unsupported-capability' }
    return this.requestJson('GET', `${this.repoPath(repo)}/placement`, dispatchPlacementSchema)
  }

  async inspectDispatcherOverlap(signal: AbortSignal) {
    const response = await this.raw('GET', '/health', undefined, signal)
    if (response.status === 404 || response.status === 405)
      return {
        compatible: false,
        evidence: 'hosted admission metadata unavailable',
      }
    if (!response.ok) throw await this.toError(response)
    const health = (await response.json().catch(() => null)) as {
      autobuildVersion?: string
      protocolVersion?: string
      supportedClientRange?: unknown
    } | null
    const range = supportedClientRangeSchema.safeParse(health?.supportedClientRange)
    if (
      !range.success ||
      !health?.autobuildVersion ||
      !releaseVersion(health.autobuildVersion) ||
      !health.protocolVersion
    )
      return {
        compatible: false,
        evidence: 'hosted admission metadata unavailable',
      }
    if (classifyClient(this.identity.autobuildVersion, range.data) !== 'supported')
      return {
        compatible: false,
        evidence: `hosted service rejects client ${this.identity.autobuildVersion}; supported >=${range.data.minVersion} <${range.data.maxVersionExclusive}`,
      }
    const error = clientIdentityError(
      this.identity.autobuildVersion,
      this.identity.protocolVersion,
      health.autobuildVersion,
      health.protocolVersion,
    )
    return {
      compatible: !error,
      evidence:
        error ??
        `hosted service ${health.autobuildVersion} admits client ${this.identity.autobuildVersion} protocol ${this.identity.protocolVersion}`,
    }
  }

  scopeBuild(slug: string): BuildScopedStore {
    return createBuildScopedStore(this, slug)
  }

  scopeSession(id: string): SessionScopedStore {
    return createSessionScopedStore(this, id)
  }

  private buildPath(slug: string): string {
    return `/builds/${encodeURIComponent(slug)}`
  }

  private repoPath(repo: string): string {
    return `/repos/${encodeURIComponent(repo)}`
  }

  private sessionPath(id: string): string {
    return `/sessions/${encodeURIComponent(id)}`
  }

  private async raw(
    method: 'GET' | 'POST' | 'PUT' | 'DELETE',
    path: string,
    body?: unknown,
    signal?: AbortSignal,
    capabilities: Record<string, string> = {},
    safety: Safety = method === 'POST' ? 'unsafe' : 'idempotent',
    /** After a retry ends in a non-transient answer, a `GET` path whose ok
     * answer replaces it, read within the same retry bound. */
    recoverPath?: (final: Response) => string | undefined,
  ): Promise<Response> {
    const headers: Record<string, string> = {
      ...capabilities,
      ...storeCallerHeaders(this.caller),
      [AUTOBUILD_VERSION_HEADER]: this.identity.autobuildVersion,
      [REMOTE_STORE_PROTOCOL_VERSION_HEADER]: this.identity.protocolVersion,
    }
    if (this.token !== undefined) headers.authorization = `Bearer ${this.token}`
    if (body !== undefined) headers['content-type'] = 'application/json'
    const serialized =
      body === undefined ? undefined : typeof body === 'string' ? body : JSON.stringify(body)
    // Retries (retry.ts): GET/PUT/DELETE and the POSTs a call site marks
    // idempotent retry transient statuses and transport failures; any other
    // POST retries only a 429 or a failure that provably preceded delivery.
    const response = await fetchWithRetry(
      (attemptSignal) =>
        this.fetchFn(`${this.base}${path}`, {
          method,
          headers,
          // A string body is already serialized JSON (the ticket-asset put sizes
          // its exact bytes before sending).
          ...(serialized !== undefined ? { body: serialized } : {}),
          ...(attemptSignal !== undefined ? { signal: attemptSignal } : {}),
        }),
      {
        safety,
        ...(signal !== undefined ? { signal } : {}),
        policy: this.retry,
        ...(recoverPath
          ? {
              recover: (final: Response, bound: AbortSignal) => {
                const target = recoverPath(final)
                if (target === undefined) return undefined
                const { 'content-type': _, ...read } = headers
                return this.fetchFn(`${this.base}${target}`, {
                  method: 'GET',
                  headers: read,
                  signal: bound,
                })
              },
            }
          : {}),
      },
    )
    if (method !== 'GET' && response.status === 413)
      throw await this.toError(response, {
        method,
        route: path,
        requestBytes: Buffer.byteLength(serialized ?? '', 'utf8'),
      })
    return response
  }

  private async toError(
    response: Response,
    request?: { method: string; route: string; requestBytes: number },
  ): Promise<Error> {
    let body: import('./protocol').ErrorBody | undefined
    try {
      body = errorBodySchema.parse(await response.json())
    } catch {
      // Not a protocol error body — fall back to the status line.
    }
    if (
      body?.kind === 'cursor-too-old' &&
      body.scope &&
      body.requestedCursor !== undefined &&
      body.head !== undefined
    )
      return new CursorTooOldError(body.scope, body.requestedCursor, body.head)
    if (body?.kind === 'checkpoint-integrity') return new CheckpointIntegrityError(body.error)
    if (body?.kind === 'retired-seed-generation') return new RetiredSeedGenerationError()
    const message = body?.error ?? `store server responded ${response.status}`
    if (response.status === 401 || response.status === 403) {
      return new AuthError(message)
    }
    // D6: validation feedback crosses the wire as the same error type with
    // the server's message intact.
    if (
      (response.status === 422 || response.status === 413) &&
      message.startsWith('ticket asset')
    ) {
      return new TicketAssetValidationError(message)
    }
    if (response.status === 422 || (response.status === 400 && body?.kind === 'validation'))
      return new EventValidationError(message)
    // Typed stream rejections rehydrate by the server's message shape: the
    // ceiling names its bytes, the closed-append names its stream (a 409 is
    // otherwise the generic already-exists conflict).
    if (response.status === 413 && message.startsWith('stream batch of ')) {
      return new StreamBatchTooLargeError(undefined, undefined, message)
    }
    if (response.status === 413 && request !== undefined)
      return new StoreWriteTooLargeError(
        request.method,
        request.route,
        request.requestBytes,
        body?.error,
      )
    if (response.status === 409 && /^stream ".+" is closed$/.test(message)) {
      return new StreamClosedError(message)
    }
    if (isTransientStatus(response.status, body))
      return new RemoteUnavailableError(message, {
        status: response.status,
        attempts: responseAttempts(response),
      })
    // 404 carries the local adapters' message shape: `unknown build "slug"`.
    return new Error(message)
  }

  private async requestJson<T>(
    method: 'GET' | 'POST',
    path: string,
    schema: { parse: (data: unknown) => T },
    body?: unknown,
    signal?: AbortSignal,
    safety?: Safety,
  ): Promise<T> {
    const response = await this.raw(method, path, body, signal, {}, safety)
    if (!response.ok) throw await this.toError(response)
    return schema.parse(await response.json())
  }

  async createBuild(input: NewBuildInput): Promise<BuildRecord> {
    const { creationKey } = input
    const response = await this.raw(
      'POST',
      '/builds',
      {
        ...input,
        ...(input.created ? { created: validateEventWrite(input.created) } : {}),
      },
      undefined,
      {},
      // A keyed creation is retryable only where the server honors the key.
      creationKey !== undefined
        ? async () => ((await this.buildCreationIdentity()) === 'keyed' ? 'idempotent' : 'unsafe')
        : 'unsafe',
      // The server answers a repeated key with a conflict. After a retry that
      // conflict means an earlier attempt landed and lost its response, so the
      // build at the key's own slug, read within the retry bound, is this
      // creation's result.
      creationKey !== undefined
        ? (final) =>
            final.status === 409
              ? this.buildPath(creationBuildSlug(input.repo, input.slug, creationKey))
              : undefined
        : undefined,
    )
    if (!response.ok) throw await this.toError(response)
    return buildRecordWireSchema.parse(await response.json())
  }

  async getBuild(slug: string): Promise<BuildRecord | null> {
    const response = await this.raw('GET', this.buildPath(slug))
    if (response.status === 404) return null
    if (!response.ok) throw await this.toError(response)
    return buildRecordWireSchema.parse(await response.json())
  }

  async listBuilds(): Promise<BuildRecord[]> {
    return this.requestJson('GET', '/builds', buildRecordListSchema)
  }

  async listOpenBuilds(repo: string): Promise<OpenBuild[]> {
    // Handled before the repository-existence gate like `build-digests`: an
    // unknown repo answers 200 []. A server without the route answers a
    // capability failure; listing every build instead is never allowed. An
    // older server routes the unrecognized operation through that gate, so
    // its `unknown repo` 404 for an empty or journal-less repository is the
    // same missing capability: this server never answers it for this route.
    const path = `${this.repoPath(repo)}/open-builds`
    const response = await this.raw('GET', path)
    if (!response.ok) {
      const body = errorBodySchema.safeParse(
        await response
          .clone()
          .json()
          .catch(() => null),
      )
      if (
        response.status === 405 ||
        (body.success &&
          ((response.status === 501 && body.data.kind === 'unsupported-operation') ||
            (response.status === 404 &&
              body.data.kind === 'not-found' &&
              (body.data.error === 'no route: GET /repos/:repo/open-builds' ||
                body.data.error === `no route: GET ${new URL(`${this.base}${path}`).pathname}` ||
                body.data.error === `unknown repo "${repo}"`))))
      )
        throw new OpenBuildsCapabilityError(repo)
      throw await this.toError(response)
    }
    return openBuildListSchema.parse(await response.json()) as OpenBuild[]
  }

  async getRepoBuildDigests(repo: string): Promise<Map<string, BuildDigest>> {
    // A repo-scoped batch read (AUT-487): one request regardless of build
    // count. The route answers from build records, so an unknown repo or a
    // repo without a journal record answers 200 with an empty array rather
    // than 404 — the server composes it before the repository-existence gate.
    const response = await this.raw('GET', `${this.repoPath(repo)}/build-digests`)
    if (!response.ok) throw await this.toError(response)
    const digests = buildDigestListSchema.parse(await response.json())
    return new Map(digests.map((digest) => [digest.slug, digest]))
  }

  async append<T extends EventType>(slug: string, event: EventWrite<T>): Promise<EventEnvelope<T>> {
    const envelope = await this.requestJson(
      'POST',
      `${this.buildPath(slug)}/events`,
      eventEnvelopeWireSchema,
      validateEventWrite(event),
    )
    return envelope as unknown as EventEnvelope<T>
  }

  async appendIfCurrent<T extends EventType>(
    slug: string,
    expectedSeq: number,
    event: EventWrite<T>,
  ): Promise<EventEnvelope<T> | null> {
    const envelope = await this.requestJson(
      'POST',
      `${this.buildPath(slug)}/events/conditional`,
      conditionalEventResponseSchema,
      {
        expectedSeq,
        event: validateEventWrite(event),
      },
      undefined,
      'idempotent',
    )
    return envelope as EventEnvelope<T> | null
  }

  /**
   * The wire form of atomic deposits (D6 — see protocol.ts): `makeEvent`
   * runs client-side against sentinel metas whose `revision` is the negative
   * placeholder `-(index+1)`; the resulting payload (carrying the sentinel
   * `{kind, rev}` refs) ships to the server, which substitutes the real
   * revisions inside the backing store's atomic `appendWithArtifacts`.
   * Payloads may embed the deposited refs as `{kind, rev}` objects — the
   * system's only usage pattern; computing over the revision values is
   * unsupported by design.
   */
  async appendWithArtifacts<T extends EventType>(
    slug: string,
    artifacts: ArtifactInput[],
    makeEvent: (deposited: ArtifactMeta[]) => EventWrite<T>,
  ): Promise<{ event: EventEnvelope<T>; artifacts: ArtifactMeta[] }> {
    const sentinels: ArtifactMeta[] = artifacts.map((artifact, index) => ({
      build: slug,
      kind: artifact.kind,
      revision: placeholderRev(index),
      blobRef: '',
      metadata: structuredClone(artifact.metadata ?? {}),
      createdAt: '',
    }))
    const write = makeEvent(sentinels)
    validateEventWrite({
      ...write,
      payload: substitutePlaceholderRefs(
        write.payload,
        sentinels.map((meta) => ({ ...meta, revision: 0 })),
      ),
    })
    const result = await this.requestJson(
      'POST',
      `${this.buildPath(slug)}/deposits`,
      depositsResponseSchema,
      {
        artifacts: artifacts.map((artifact) => ({
          kind: artifact.kind,
          contentBase64: encodeBase64(toBytes(artifact.content)),
          ...(artifact.metadata !== undefined ? { metadata: artifact.metadata } : {}),
        })),
        event: {
          ...write,
          compatibility: stampCompatibility(
            buildEventPolicy[write.type as keyof typeof buildEventPolicy],
            write.compatibility,
          ),
        },
      },
    )
    return {
      event: result.event as unknown as EventEnvelope<T>,
      artifacts: result.artifacts,
    }
  }

  async appendWithArtifactsIfCurrent<T extends EventType>(
    slug: string,
    expectedSeq: number,
    artifacts: ArtifactInput[],
    makeEvent: (deposited: ArtifactMeta[]) => EventWrite<T>,
  ): Promise<{ event: EventEnvelope<T>; artifacts: ArtifactMeta[] } | null> {
    const sentinels: ArtifactMeta[] = artifacts.map((artifact, index) => ({
      build: slug,
      kind: artifact.kind,
      revision: placeholderRev(index),
      blobRef: '',
      metadata: structuredClone(artifact.metadata ?? {}),
      createdAt: '',
    }))
    const write = makeEvent(sentinels)
    validateEventWrite({
      ...write,
      payload: substitutePlaceholderRefs(
        write.payload,
        sentinels.map((meta) => ({ ...meta, revision: 0 })),
      ),
    })
    const result = await this.requestJson(
      'POST',
      `${this.buildPath(slug)}/deposits/conditional`,
      depositsResponseSchema.nullable(),
      {
        expectedSeq,
        artifacts: artifacts.map((artifact) => ({
          kind: artifact.kind,
          contentBase64: encodeBase64(toBytes(artifact.content)),
          ...(artifact.metadata !== undefined ? { metadata: artifact.metadata } : {}),
        })),
        event: {
          ...write,
          compatibility: stampCompatibility(
            buildEventPolicy[write.type as keyof typeof buildEventPolicy],
            write.compatibility,
          ),
        },
      },
      undefined,
      'idempotent',
    )
    if (result === null) return null
    return {
      event: result.event as unknown as EventEnvelope<T>,
      artifacts: result.artifacts,
    }
  }

  /** The BuildStore abort contract (AUT-380): a held read whose caller's
   * signal fires resolves with the empty result — the client-side mirror of
   * the server's `withDisconnect`, which discards the aborted response
   * anyway — instead of rejecting with fetch's AbortError. Failures that are
   * not the caller's own abort (the store being unreachable, say) still
   * reject. */
  private async heldRequest<T>(
    signal: AbortSignal | undefined,
    empty: () => T,
    read: () => Promise<T>,
  ): Promise<T> {
    try {
      return await read()
    } catch (error) {
      if (signal?.aborted) return empty()
      throw error
    }
  }

  async getEvents(slug: string, sinceSeq = 0, opts?: EventReadOptions): Promise<AbEvent[]> {
    const page = await this.getBuildEventPage(slug, sinceSeq, opts)
    if (page.hasMore) throw new IncompleteEventReadError(sinceSeq, page.cursor)
    return page.events
  }

  async getBuildEventPage(
    slug: string,
    since = 0,
    opts?: EventReadOptions,
  ): Promise<EventPage<AbEvent>> {
    validateEventCursor(since)
    const params = new URLSearchParams({ since: String(since) })
    if (opts?.through !== undefined) {
      validateEventCursor(opts.through)
      params.set('through', String(opts.through))
    }
    if (opts?.waitSeconds !== undefined) params.set('wait', String(opts.waitSeconds))
    return this.heldRequest(
      opts?.signal,
      (): EventPage<AbEvent> => ({ events: [], cursor: since, hasMore: false }),
      () =>
        this.requestJson(
          'GET',
          `${this.buildPath(slug)}/events?${params}`,
          z.object({
            events: eventListSchema,
            cursor: z.number().int().nonnegative().safe(),
            hasMore: z.boolean(),
          }),
          undefined,
          opts?.signal,
        ) as Promise<EventPage<AbEvent>>,
    )
  }

  async putArtifact(slug: string, artifact: ArtifactInput): Promise<ArtifactMeta> {
    return this.requestJson('POST', `${this.buildPath(slug)}/artifacts`, artifactMetaWireSchema, {
      kind: artifact.kind,
      contentBase64: encodeBase64(toBytes(artifact.content)),
      ...(artifact.metadata !== undefined ? { metadata: artifact.metadata } : {}),
    })
  }

  async getArtifact(slug: string, kind: string, rev?: number): Promise<Artifact | null> {
    const params = new URLSearchParams({ kind })
    if (rev !== undefined) params.set('rev', String(rev))
    const result = await this.requestJson(
      'GET',
      `${this.buildPath(slug)}/artifacts?${params}`,
      artifactGetResponseSchema,
    )
    if (result === null) return null
    return { meta: result.meta, content: decodeBase64(result.contentBase64) }
  }

  private artifactMetaUnsupported = false

  async getNodeRewrite(slug: string, previous?: string, beforePrevious?: string) {
    return this.requestJson(
      'GET',
      `${this.buildPath(slug)}/node-rewrite?${new URLSearchParams({ ...(previous === undefined ? {} : { previous }), ...(beforePrevious === undefined ? {} : { beforePrevious }) })}`,
      nodeRewriteWireSchema,
    )
  }

  async getLatestArtifactMeta(slug: string, kind: string): Promise<ArtifactMeta | null> {
    if (this.artifactMetaUnsupported) throw new ArtifactMetaUnsupportedError()
    const response = await this.raw(
      'GET',
      `${this.buildPath(slug)}/artifact-meta?${new URLSearchParams({ kind })}`,
    )
    if (!response.ok) {
      const body = errorBodySchema.safeParse(
        await response
          .clone()
          .json()
          .catch(() => null),
      )
      if (
        body.success &&
        ((response.status === 501 && body.data.kind === 'unsupported-operation') ||
          (response.status === 404 &&
            body.data.kind === 'not-found' &&
            (body.data.error === 'no route: GET /builds/:slug/artifact-meta' ||
              body.data.error ===
                `no route: GET ${new URL(`${this.base}${this.buildPath(slug)}/artifact-meta`).pathname}`)))
      ) {
        this.artifactMetaUnsupported = true
        throw new ArtifactMetaUnsupportedError()
      }
      throw await this.toError(response)
    }
    return artifactMetaWireSchema.nullable().parse(await response.json())
  }

  async listArtifacts(slug: string, kind?: string): Promise<ArtifactMeta[]> {
    const query = kind !== undefined ? `?kind=${encodeURIComponent(kind)}` : ''
    return this.requestJson(
      'GET',
      `${this.buildPath(slug)}/artifact-list${query}`,
      artifactMetaListSchema,
    )
  }

  async claimNodeWriter(slug: string, holder: string, ttlMs: number): Promise<boolean> {
    const result = await this.requestJson(
      'POST',
      `${this.buildPath(slug)}/node-writer/claim`,
      okResponseSchema,
      { holder, ttlMs },
      undefined,
      'idempotent',
    )
    return result.ok
  }

  async renewNodeWriter(slug: string, holder: string): Promise<boolean> {
    const result = await this.requestJson(
      'POST',
      `${this.buildPath(slug)}/node-writer/heartbeat`,
      okResponseSchema,
      { holder },
      undefined,
      'idempotent',
    )
    return result.ok
  }

  async releaseNodeWriter(slug: string, holder: string): Promise<void> {
    await this.requestJson(
      'POST',
      `${this.buildPath(slug)}/node-writer/release`,
      okResponseSchema,
      {
        holder,
      },
      undefined,
      'idempotent',
    )
  }

  async claimLease(slug: string, holder: string, ttlMs: number): Promise<boolean> {
    const result = await this.requestJson(
      'POST',
      `${this.buildPath(slug)}/lease/claim`,
      okResponseSchema,
      { holder, ttlMs },
      undefined,
      'idempotent',
    )
    return result.ok
  }

  async heartbeat(slug: string, holder: string): Promise<boolean> {
    const result = await this.requestJson(
      'POST',
      `${this.buildPath(slug)}/lease/heartbeat`,
      okResponseSchema,
      { holder },
      undefined,
      'idempotent',
    )
    return result.ok
  }

  async releaseLease(slug: string, holder: string): Promise<void> {
    await this.requestJson(
      'POST',
      `${this.buildPath(slug)}/lease/release`,
      okResponseSchema,
      {
        holder,
      },
      undefined,
      'idempotent',
    )
  }

  async getScanCadence(repo: string): Promise<ScanCadence | null> {
    return this.requestJson(
      'GET',
      `${this.repoPath(repo)}/scan-cadence`,
      scanCadenceSchema.nullable(),
    )
  }
  async putScanCadence(
    repo: string,
    cadence: ScanCadence,
    allowClockRollback = false,
  ): Promise<void> {
    await this.requestJson(
      'POST',
      `${this.repoPath(repo)}/scan-cadence`,
      okResponseSchema,
      {
        cadence: scanCadenceSchema.parse(cadence),
        allowClockRollback,
      },
      undefined,
      'idempotent',
    )
  }

  async upsertOperatorPresence(
    repo: string,
    identity: OperatorIdentity,
    signal?: AbortSignal,
  ): Promise<OperatorPresence> {
    return this.requestJson(
      'POST',
      `${this.repoPath(repo)}/operator-presence`,
      operatorPresenceWireSchema,
      operatorPresenceBodySchema.parse(identity),
      signal ? AbortSignal.any([signal, AbortSignal.timeout(10_000)]) : AbortSignal.timeout(10_000),
      'idempotent',
    )
  }

  async removeOperatorPresence(repo: string, id: string, signal?: AbortSignal): Promise<void> {
    id = operatorIdentitySchema.shape.id.parse(id)
    const response = await this.raw(
      'DELETE',
      `${this.repoPath(repo)}/operator-presence/${encodeURIComponent(id)}`,
      undefined,
      signal,
    )
    if (response.status === 404 || response.status === 405) return
    if (!response.ok) throw await this.toError(response)
    const result = okResponseSchema.strict().parse(await response.json())
    if (!result.ok) throw new Error('operator withdrawal was not acknowledged')
  }

  async listOperatorPresence(repo: string): Promise<OperatorPresence[]> {
    return this.requestJson(
      'GET',
      `${this.repoPath(repo)}/operator-presence`,
      operatorPresenceListSchema,
    )
  }

  async ensureRepo(repo: string): Promise<RepositoryRecord> {
    return this.requestJson(
      'POST',
      '/repos',
      repositoryRecordWireSchema,
      { repo },
      undefined,
      'idempotent',
    )
  }

  async getRepo(repo: string): Promise<RepositoryRecord | null> {
    const response = await this.raw('GET', this.repoPath(repo))
    if (response.status === 404) return null
    if (!response.ok) throw await this.toError(response)
    return repositoryRecordWireSchema.parse(await response.json())
  }

  async appendRepo<T extends RepositoryEventType>(
    repo: string,
    event: RepositoryEventWrite<T>,
  ): Promise<RepositoryEventEnvelope<T>> {
    const envelope = await this.requestJson(
      'POST',
      `${this.repoPath(repo)}/events`,
      repositoryEventEnvelopeWireSchema,
      validateRepositoryEventWrite(event),
    )
    return envelope as unknown as RepositoryEventEnvelope<T>
  }

  async appendRepoIfCurrent<T extends RepositoryEventType>(
    repo: string,
    expectedSeq: number,
    event: RepositoryEventWrite<T>,
  ): Promise<RepositoryEventEnvelope<T> | null> {
    const envelope = await this.requestJson(
      'POST',
      `${this.repoPath(repo)}/events/conditional`,
      conditionalRepoEventResponseSchema,
      { expectedSeq, event: validateRepositoryEventWrite(event) },
      undefined,
      'idempotent',
    )
    return envelope as unknown as RepositoryEventEnvelope<T> | null
  }

  async appendRepoWithArtifacts<T extends RepositoryEventType>(
    repo: string,
    artifacts: ArtifactInput[],
    makeEvent: (deposited: RepositoryArtifactMeta[]) => RepositoryEventWrite<T>,
  ): Promise<{
    event: RepositoryEventEnvelope<T>
    artifacts: RepositoryArtifactMeta[]
  }> {
    const sentinels: RepositoryArtifactMeta[] = artifacts.map((artifact, index) => ({
      repo,
      kind: artifact.kind,
      revision: placeholderRev(index),
      blobRef: '',
      metadata: structuredClone(artifact.metadata ?? {}),
      createdAt: '',
    }))
    const write = makeEvent(sentinels)
    validateRepositoryEventWrite({
      ...write,
      payload: substitutePlaceholderRefs(
        write.payload,
        sentinels.map((meta) => ({ ...meta, revision: 0 })),
      ),
    })
    const result = await this.requestJson(
      'POST',
      `${this.repoPath(repo)}/deposits`,
      repoDepositsResponseSchema,
      {
        artifacts: artifacts.map((artifact) => ({
          kind: artifact.kind,
          contentBase64: encodeBase64(toBytes(artifact.content)),
          ...(artifact.metadata !== undefined ? { metadata: artifact.metadata } : {}),
        })),
        event: {
          ...write,
          compatibility: stampCompatibility(
            repositoryEventPolicy[write.type as keyof typeof repositoryEventPolicy],
            write.compatibility,
          ),
        },
      },
    )
    return {
      event: result.event as unknown as RepositoryEventEnvelope<T>,
      artifacts: result.artifacts,
    }
  }

  async getRepoEvents(
    repo: string,
    sinceSeq = 0,
    opts?: { waitSeconds?: number; signal?: AbortSignal },
  ): Promise<RepositoryEvent[]> {
    const params = new URLSearchParams({ since: String(sinceSeq) })
    if (opts?.waitSeconds !== undefined) params.set('wait', String(opts.waitSeconds))
    return this.heldRequest(
      opts?.signal,
      (): RepositoryEvent[] => [],
      () =>
        this.requestJson(
          'GET',
          `${this.repoPath(repo)}/events?${params}`,
          repositoryEventListSchema,
          undefined,
          opts?.signal,
        ) as Promise<RepositoryEvent[]>,
    )
  }

  async getStreamSeed(scope: SnapshotScope, cursor: number): Promise<ReducerValue> {
    validateEventCursor(cursor)
    const root = scope.kind === 'build' ? this.buildPath(scope.slug) : this.repoPath(scope.repo)
    // The same projection and catalog headers as named values, so the server
    // answers a source checkout canonically rather than projecting it onto the
    // last release's contract.
    const response = await this.raw(
      'GET',
      `${root}/stream-seed?cursor=${cursor}`,
      undefined,
      undefined,
      {
        [REDUCER_VALUE_PROJECTION_HEADER]: '1',
        [CATALOG_IDENTITY_HEADER]: REDUCER_VALUE_CONTRACT_IDENTITY,
      },
    )
    if (!response.ok) throw await this.toError(response)
    const value = reducerValueSchema.parse(await response.json())
    const request = {
      reducer: scope.kind === 'build' ? 'buildStreamSeed' : 'repositoryAttention',
    }
    const { reducer } = resolveReducerValue(scope, request)
    if (value.version !== reducer.version || diagnoseReducerValue(request.reducer, value.value))
      throw new ReducerValueIncompatibilityError(
        request.reducer,
        scope,
        reducer.version,
        value.version,
        'invalid historical seed',
      )
    return value as ReducerValue
  }
  async getRepositoryTail(
    repo: string,
    since = 0,
    opts?: EventReadOptions,
  ): Promise<RepositoryEvent[]> {
    validateEventCursor(since)
    const params = new URLSearchParams({ since: String(since) })
    const through = opts?.through
    if (through !== undefined) {
      validateEventCursor(through)
      params.set('through', String(through))
    }
    if (opts?.waitSeconds !== undefined) params.set('wait', String(opts.waitSeconds))
    const events = await this.heldRequest(
      opts?.signal,
      (): RepositoryEvent[] => [],
      () =>
        this.requestJson(
          'GET',
          `${this.repoPath(repo)}/events?${params}`,
          repositoryEventListSchema,
          undefined,
          opts?.signal,
        ) as Promise<RepositoryEvent[]>,
    )
    // A server older than `through` ignores it; its resume window still caps
    // the response, and the client never returns rows past the bound.
    return through === undefined ? events : events.filter((event) => event.seq <= through)
  }
  getHarvestHistoryPage(
    repo: string,
    before = Number.MAX_SAFE_INTEGER,
  ): Promise<EventPage<RepositoryEvent>> {
    validateEventCursor(before)
    return this.requestJson(
      'GET',
      `${this.repoPath(repo)}/harvest-history?before=${before}`,
      z.object({
        events: repositoryEventListSchema,
        cursor: z.number().int().nonnegative().safe(),
        hasMore: z.boolean(),
      }),
    ) as Promise<EventPage<RepositoryEvent>>
  }

  async getReducerValue(
    scope: ReducerValueScope,
    request: ReducerValueRequest,
  ): Promise<ReducerValue> {
    if (scope.kind === 'rollup') return this.getRollupValue(scope, request)
    const { reducer } = resolveReducerValue(scope, request)
    const root = scope.kind === 'build' ? this.buildPath(scope.slug) : this.repoPath(scope.repo)
    const response = await this.raw(
      'POST',
      `${root}/reducer-values`,
      request,
      undefined,
      {
        [REDUCER_VALUE_PROJECTION_HEADER]: '1',
        [CATALOG_IDENTITY_HEADER]: REDUCER_VALUE_CONTRACT_IDENTITY,
      },
      'idempotent',
    )
    if (!response.ok) throw await this.toError(response)
    let body: unknown
    try {
      body = await response.json()
    } catch (error) {
      if (!(error instanceof SyntaxError)) throw error
      throw new ReducerValueIncompatibilityError(
        request.reducer,
        scope,
        reducer.version,
        undefined,
        'invalid reducer envelope: expected JSON',
      )
    }
    const parsed = reducerValueSchema.safeParse(body)
    const serverVersion =
      body && typeof body === 'object' && 'version' in body && typeof body.version === 'number'
        ? body.version
        : undefined
    const fail = (reason: string): never => {
      throw new ReducerValueIncompatibilityError(
        request.reducer,
        scope,
        reducer.version,
        serverVersion,
        reason,
      )
    }
    if (!parsed.success) fail(`invalid reducer envelope: ${parsed.error.message}`)
    const result = parsed.data!
    // The shape this reader can represent is the contract. A different reducer
    // version is the server's cache identity, so release lines may skew freely.
    const projected = projectReducerValue(request.reducer, result.value)
    if ('path' in projected)
      fail(`invalid finished value at ${projected.path}: expected ${projected.expected}`)
    const identity = response.headers.get(CATALOG_IDENTITY_HEADER)
    return {
      version: result.version,
      cursor: result.cursor,
      value: (projected as { value: unknown }).value as ReducerValue['value'],
      ...(identity === null ? {} : { catalogIdentity: identity }),
    }
  }

  /** `POST …/rollup-values` (SPEC §7.7): one request, answered by the
   * server's canonical rollup. The client never runs the engine and never
   * falls back to the feed, build values or events. Rollups have no released
   * projection catalog, so a version other than this client's, an absent
   * route (an older server) or a value outside the rollup's schema is a typed
   * `ReducerValueIncompatibilityError`. */
  private async getRollupValue(
    scope: RollupScope,
    request: ReducerValueRequest,
  ): Promise<ReducerValue> {
    const parsed = reducerValueRequestSchema.parse(request)
    const def = rollupEntry(parsed.reducer)
    // Reject invalid arguments before the network.
    def.args.parse(parsed.args ?? {})
    def.read.parse(parsed.read ?? {})
    const response = await this.raw(
      'POST',
      `${this.repoPath(scope.repo)}/rollup-values`,
      parsed,
      undefined,
      {},
      'idempotent',
    )
    const fail = (serverVersion: number | undefined, reason: string): never => {
      throw new ReducerValueIncompatibilityError(
        parsed.reducer,
        scope,
        def.version,
        serverVersion,
        reason,
      )
    }
    if (response.status === 404 || response.status === 405)
      fail(undefined, 'server does not serve rollups')
    if (response.status === 400) {
      // The request passed local validation, so a server-side validation
      // refusal is a capability gap: an older server without this rollup.
      const refusal = errorBodySchema.safeParse(
        await response
          .clone()
          .json()
          .catch(() => null),
      )
      if (refusal.success && refusal.data.kind === 'validation')
        fail(undefined, `server does not serve rollup "${parsed.reducer}": ${refusal.data.error}`)
    }
    if (!response.ok) throw await this.toError(response)
    let body: unknown
    try {
      body = await response.json()
    } catch (error) {
      if (!(error instanceof SyntaxError)) throw error
      fail(undefined, 'invalid rollup envelope: expected JSON')
    }
    const envelope = reducerValueSchema.safeParse(body)
    if (!envelope.success) fail(undefined, `invalid rollup envelope: ${envelope.error.message}`)
    const result = envelope.data!
    if (result.version !== def.version) fail(result.version, 'rollup version differs')
    const value = def.valueSchema.safeParse(result.value)
    if (!value.success) fail(result.version, `invalid rollup value: ${value.error.message}`)
    const identity = response.headers.get(CATALOG_IDENTITY_HEADER)
    return {
      version: result.version,
      cursor: result.cursor,
      value: result.value,
      ...(identity === null ? {} : { catalogIdentity: identity }),
    }
  }

  private snapshotPath(scope: SnapshotScope, reducer: string): string {
    const root = scope.kind === 'build' ? this.buildPath(scope.slug) : this.repoPath(scope.repo)
    return `${root}/snapshots/${encodeURIComponent(reducer)}`
  }

  async getReducerSnapshot(
    scope: SnapshotScope,
    reducer: string,
    version: number,
  ): Promise<ReducerSnapshot | null> {
    // Additive routes, no protocol bump. A store that predates them answers
    // 404 or 405 for the route, which reads as "no snapshot": the caller
    // replays the log. Auth and transport failures still surface.
    const response = await this.raw(
      'GET',
      `${this.snapshotPath(scope, reducer)}?version=${version}`,
    )
    if (response.status === 404 || response.status === 405) return null
    if (!response.ok) throw await this.toError(response)
    return reducerSnapshotResponseSchema.parse(await response.json())
  }

  async putReducerSnapshot(
    scope: SnapshotScope,
    reducer: string,
    snapshot: ReducerSnapshot,
  ): Promise<boolean> {
    const response = await this.raw('PUT', this.snapshotPath(scope, reducer), {
      version: snapshot.version,
      cursor: snapshot.cursor,
      state: snapshot.state ?? null,
    })
    if (response.status === 404 || response.status === 405) return false
    if (!response.ok) throw await this.toError(response)
    return reducerSnapshotPutResponseSchema.parse(await response.json()).written
  }

  async getRepoChangePosition(repo: string): Promise<string> {
    return this.requestJson(
      'GET',
      `${this.repoPath(repo)}/change-position`,
      repoChangePositionSchema,
    ).then((body) => body.position)
  }

  async listBuildsForRepo(repo: string): Promise<BuildRecord[]> {
    return this.requestJson('GET', `${this.repoPath(repo)}/builds`, buildRecordListSchema)
  }

  async listBuildsChangedSince(
    repo: string,
    position: string,
    opts?: ChangedBuildsOptions,
  ): Promise<ChangedBuilds> {
    parseChangePosition(position)
    if (!opts?.wake)
      return this.buildFeedRequest(
        'changedBuilds',
        repo,
        'changed-builds',
        new URLSearchParams({ since: position }),
        changedBuildsSchema,
      )
    const feed = await this.buildFeedRequest(
      'wakeFeed',
      repo,
      'changed-builds',
      new URLSearchParams({ since: position, wake: '1' }),
      wakeFeedSchema,
    )
    // An older server ignores `wake` and answers the change feed without the
    // echo: a typed capability error, never the change feed as a wake feed.
    if (feed.wake !== true) throw new BuildFeedUnsupportedError('wakeFeed')
    return {
      position: feed.position,
      builds: feed.builds.map((build) => ({ slug: build.slug, position: build.position })),
    }
  }

  async getRepoWakeHead(repo: string): Promise<string> {
    const body = await this.buildFeedRequest(
      'wakeHead',
      repo,
      'wake-head',
      new URLSearchParams(),
      repoWakeHeadSchema,
    )
    return body.position
  }

  async listWorkBuilds(repo: string, query?: WorkBuildQuery): Promise<WorkBuild[]> {
    const resolved = resolveWorkBuildQuery(query)
    const body = await this.buildFeedRequest(
      'workBuilds',
      repo,
      'work-builds',
      workBuildQueryParams(resolved),
      workBuildsSchema,
    )
    // An older server ignores the filter it does not know and answers every
    // work build: a typed capability error, never that answer as the filter's.
    if (workBuildQueryNeedsEcho(resolved) && body.query !== resolved.kind)
      throw new BuildFeedUnsupportedError('workBuildFilters')
    // Rebuilt field by field, like `listMergedBuildsPage`.
    return body.builds.map((build) => ({
      slug: build.slug,
      wakePosition: build.wakePosition,
      duties: build.duties,
      ...(build.dueAt !== undefined ? { dueAt: build.dueAt } : {}),
      ...(build.due !== undefined
        ? {
            due: {
              ...(build.due.janitor !== undefined ? { janitor: build.due.janitor } : {}),
              ...(build.due.nodePoll !== undefined ? { nodePoll: build.due.nodePoll } : {}),
              ...(build.due.lease !== undefined ? { lease: build.due.lease } : {}),
              ...(build.due.optimizationHours !== undefined
                ? { optimizationHours: build.due.optimizationHours }
                : {}),
            },
          }
        : {}),
      ...(build.prNumber !== undefined ? { prNumber: build.prNumber } : {}),
      ...(build.headSha !== undefined ? { headSha: build.headSha } : {}),
      ...(build.targetBranch !== undefined ? { targetBranch: build.targetBranch } : {}),
      ...(build.changePosition !== undefined ? { changePosition: build.changePosition } : {}),
    }))
  }

  async listRelatedBuilds(repo: string, query: RelatedBuildQuery): Promise<RelatedBuild[]> {
    const body = await this.buildFeedRequest(
      'relatedBuilds',
      repo,
      'related-builds',
      relatedBuildQueryParams(resolveRelatedBuildQuery(query)),
      relatedBuildsSchema,
    )
    return body.builds.map((build) => ({ slug: build.slug }))
  }

  async recordSlotIdle(repo: string, slug: string, verdict: SlotIdleVerdict): Promise<boolean> {
    const { position, rules } = resolveSlotIdle(verdict)
    const body = await this.buildFeedRequest(
      'slotIdle',
      repo,
      'slot-idle',
      new URLSearchParams(),
      slotIdleSchema,
      { slug, position, rules },
    )
    return body.recorded
  }

  async listLandings(repo: string, query: LandingQuery): Promise<LandingEntry[]> {
    const resolved = resolveLandingQuery(query)
    const body = await this.buildFeedRequest(
      'landings',
      repo,
      'landings',
      new URLSearchParams(),
      landingsSchema,
      landingQueryBody(resolved),
    )
    // The server echoes the form it answered; anything else is a server that
    // does not serve the landing index, never an answer to rebuild here.
    if (body.query !== resolved.kind) throw new BuildFeedUnsupportedError('landings')
    return body.landings.map(landingEntry)
  }

  async getRepoReadiness(repo: string) {
    const body = await this.buildFeedRequest(
      'readiness',
      repo,
      'readiness',
      new URLSearchParams(),
      readinessSchema,
    )
    return { head: body.head, everNode: body.everNode }
  }

  async getRepoLandingRevision(repo: string): Promise<string> {
    const body = await this.buildFeedRequest(
      'landingRevision',
      repo,
      'landing-revision',
      new URLSearchParams(),
      landingRevisionSchema,
    )
    return body.revision
  }

  async listBuildsPage(repo: string, opts: BuildPageOptions = {}): Promise<BuildPage> {
    const query = new URLSearchParams({
      limit: String(resolveBuildPageLimit(opts.limit)),
    })
    const filters = resolveBuildPageFilters(opts)
    if (opts.cursor !== undefined) {
      requireBuildPageCursorOrder(decodeBuildPageCursor(opts.cursor), filters)
      query.set('cursor', opts.cursor)
    }
    if (filters.kind !== undefined) query.set('kind', filters.kind)
    if (filters.outcome !== undefined) query.set('outcome', filters.outcome)
    if (filters.activeSince !== undefined) query.set('activeSince', filters.activeSince)
    const filtered = hasBuildPageFilters(filters)
    const page = await this.buildFeedRequest(
      filtered ? 'buildPageFilters' : 'buildPage',
      repo,
      'build-page',
      query,
      buildPageSchema,
    )
    // An older server ignores the filter parameters and answers an
    // unfiltered page without the echo. The client never filters that page
    // itself and never retries without filters.
    if (filtered && !sameBuildPageFilters(page.filters, filters))
      throw new BuildFeedUnsupportedError('buildPageFilters')
    // Rebuilt field by field: a consumer compiling without strictNullChecks
    // infers zod's `.nullable()` as optional, which `BuildPage` rejects.
    return { builds: page.builds, next: page.next ?? null }
  }

  async listMergedBuildsPage(
    repo: string,
    opts: MergedBuildPageOptions = {},
  ): Promise<MergedBuildPage> {
    const query = new URLSearchParams({
      limit: String(resolveBuildPageLimit(opts.limit)),
    })
    const window = resolveMergedBuildWindow(opts)
    if (opts.cursor !== undefined) {
      requireMergedCursor(opts.cursor)
      query.set('cursor', opts.cursor)
    }
    if (window.since !== undefined) query.set('since', window.since)
    if (window.until !== undefined) query.set('until', window.until)
    // An older server has no route and answers 404: a typed capability error,
    // never a fallback to listing builds or reading events.
    const page = await this.buildFeedRequest(
      'mergedBuildPage',
      repo,
      'merged-build-page',
      query,
      mergedBuildPageSchema,
    )
    // Rebuilt field by field, like `listBuildsPage`.
    return {
      builds: page.builds.map((item) => ({
        record: item.record,
        mergedAt: item.mergedAt,
        kind: item.kind,
        ...(item.pr ? { pr: { number: item.pr.number, url: item.pr.url } } : {}),
        ...(item.target
          ? { target: { build: item.target.build, ticket: item.target.ticket } }
          : {}),
      })),
      next: page.next ?? null,
    }
  }

  /** One request to an additive feed route. A server on this release line
   * that lacks the route answers 501, or 404 from its route table (or, for a
   * journal-less repository, from its existence gate, which the feed routes
   * sit before): that is `BuildFeedUnsupportedError`, never a fallback to
   * listing builds or reading events. */
  private async buildFeedRequest<T>(
    capability:
      | 'changedBuilds'
      | 'buildPage'
      | 'buildPageFilters'
      | 'mergedBuildPage'
      | 'wakeFeed'
      | 'wakeHead'
      | 'workBuilds'
      | 'relatedBuilds'
      | 'slotIdle'
      | 'landings'
      | 'readiness'
      | 'landingRevision',
    repo: string,
    route:
      | 'changed-builds'
      | 'build-page'
      | 'merged-build-page'
      | 'wake-head'
      | 'work-builds'
      | 'related-builds'
      | 'slot-idle'
      | 'landings'
      | 'readiness'
      | 'landing-revision',
    query: URLSearchParams,
    schema: { parse: (data: unknown) => T },
    /** A body makes it a POST: a cache write or a keyed read, safe to retry. */
    payload?: unknown,
  ): Promise<T> {
    const search = query.size === 0 ? '' : `?${query}`
    const method = payload === undefined ? 'GET' : 'POST'
    const response = await this.raw(
      method,
      `${this.repoPath(repo)}/${route}${search}`,
      payload,
      undefined,
      undefined,
      'idempotent',
    )
    if (response.ok) return schema.parse(await response.json())
    const body = errorBodySchema.safeParse(
      await response
        .clone()
        .json()
        .catch(() => null),
    )
    if (
      body.success &&
      ((response.status === 501 && body.data.kind === 'unsupported-operation') ||
        (response.status === 404 &&
          body.data.kind === 'not-found' &&
          (body.data.error === `no route: ${method} /repos/:repo/${route}` ||
            body.data.error ===
              `no route: ${method} ${new URL(`${this.base}${this.repoPath(repo)}/${route}`).pathname}` ||
            body.data.error === `unknown repo "${repo}"`)))
    )
      throw new BuildFeedUnsupportedError(capability)
    throw await this.toError(response)
  }

  async getRepoHighWater(repo: string): Promise<number> {
    // Additive route beside `state-events`; the store service and client
    // retain this additive route throughout the supported client window.
    return this.requestJson('GET', `${this.repoPath(repo)}/high-water`, repoHighWaterSchema).then(
      (body) => (body as { seq: number }).seq,
    )
  }

  async getRepoStateEvents(repo: string): Promise<RepositoryEvent[]> {
    // The bounded repository-journal read (AUT-489): one additive route next
    // to `GET events`, reusing the same wire shape. No protocol-version bump
    // and no change to existing routes — a client on the previous release
    // never calls this route, so behavioral identity of the old surface is
    // the whole cross-version contract.
    return this.requestJson(
      'GET',
      `${this.repoPath(repo)}/state-events`,
      repositoryEventListSchema,
    ) as Promise<RepositoryEvent[]>
  }

  async putRepoArtifact(repo: string, artifact: ArtifactInput): Promise<RepositoryArtifactMeta> {
    return this.requestJson(
      'POST',
      `${this.repoPath(repo)}/artifacts`,
      repositoryArtifactMetaWireSchema,
      {
        kind: artifact.kind,
        contentBase64: encodeBase64(toBytes(artifact.content)),
        ...(artifact.metadata !== undefined ? { metadata: artifact.metadata } : {}),
      },
    )
  }

  async getRepoArtifact(
    repo: string,
    kind: string,
    rev?: number,
  ): Promise<RepositoryArtifact | null> {
    const params = new URLSearchParams({ kind })
    if (rev !== undefined) params.set('rev', String(rev))
    const result = await this.requestJson(
      'GET',
      `${this.repoPath(repo)}/artifacts?${params}`,
      repositoryArtifactGetResponseSchema,
    )
    return result === null
      ? null
      : { meta: result.meta, content: decodeBase64(result.contentBase64) }
  }

  async listRepoArtifacts(repo: string, kind?: string): Promise<RepositoryArtifactMeta[]> {
    const query = kind !== undefined ? `?kind=${encodeURIComponent(kind)}` : ''
    return this.requestJson(
      'GET',
      `${this.repoPath(repo)}/artifact-list${query}`,
      repositoryArtifactMetaListSchema,
    )
  }

  /** The limits this store handle enforces locally, fetched once per repo
   * and cached. A server that predates the route (404) gets the defaults. */
  private readonly assetLimits = new Map<
    string,
    Promise<TicketAssetLimits & { maxRequestBytes?: number }>
  >()

  private assetLimitsFor(repo: string): Promise<TicketAssetLimits & { maxRequestBytes?: number }> {
    let cached = this.assetLimits.get(repo)
    if (cached === undefined) {
      cached = (async () => {
        const response = await this.raw('GET', `${this.repoPath(repo)}/ticket-asset-limits`)
        if (response.status === 404) return { ...DEFAULT_TICKET_ASSET_LIMITS }
        if (!response.ok) throw await this.toError(response)
        return ticketAssetLimitsWireSchema.parse(await response.json())
      })()
      cached.catch(() => this.assetLimits.delete(repo))
      this.assetLimits.set(repo, cached)
    }
    return cached
  }

  async ticketAssetLimits(repo: string): Promise<TicketAssetLimits> {
    const { maxBytes, maxEntries } = await this.assetLimitsFor(repo)
    return { maxBytes, maxEntries }
  }

  private assetPath(repo: string, ticketId: string): string {
    return `${this.repoPath(repo)}/tickets/${encodeURIComponent(ticketId)}/assets`
  }

  async putTicketAsset(
    repo: string,
    ticketId: string,
    asset: TicketAssetInput,
  ): Promise<TicketAssetMeta> {
    const limits = await this.assetLimitsFor(repo)
    try {
      validateTicketAssetInput(asset, limits)
    } catch (error) {
      if (
        error instanceof TicketAssetValidationError &&
        limits.maxRequestBytes !== undefined &&
        /^ticket asset exceeds the \d+-byte/.test(error.message)
      ) {
        throw new TicketAssetValidationError(
          `ticket asset exceeds this store's ${limits.maxBytes}-byte limit (deployment request ceiling ${limits.maxRequestBytes} bytes)`,
        )
      }
      throw error
    }
    const text = JSON.stringify({
      kind: asset.kind,
      name: asset.name,
      layout: asset.layout,
      entries: asset.entries.map((entry) =>
        entry.type === 'dir'
          ? { type: 'dir', path: entry.path }
          : {
              type: 'file',
              path: entry.path,
              contentBase64: encodeBase64(entry.content),
            },
      ),
    })
    if (limits.maxRequestBytes !== undefined) {
      const bytes = new TextEncoder().encode(text).length
      if (bytes > limits.maxRequestBytes) {
        throw new TicketAssetValidationError(
          `ticket asset exceeds this store's ${limits.maxBytes}-byte limit (deployment request ceiling ${limits.maxRequestBytes} bytes): the encoded request is ${bytes} bytes`,
        )
      }
    }
    return this.requestJson('POST', this.assetPath(repo, ticketId), ticketAssetMetaWireSchema, text)
  }

  async getTicketAsset(
    repo: string,
    ticketId: string,
    kind: string,
    name: string,
    rev?: number,
  ): Promise<TicketAsset | null> {
    const params = new URLSearchParams({ kind, name })
    if (rev !== undefined) params.set('rev', String(rev))
    const meta = await this.requestJson(
      'GET',
      `${this.assetPath(repo, ticketId)}?${params}`,
      ticketAssetManifestResponseSchema,
    )
    if (meta === null) return null
    // One request per file, pinned to the manifest's revision, so no response
    // carries more than a single file.
    const entries: TicketAssetContentEntry[] = []
    for (const entry of meta.entries) {
      if (entry.type === 'dir') {
        entries.push({ type: 'dir', path: entry.path })
        continue
      }
      const fileParams = new URLSearchParams({
        kind,
        name,
        rev: String(meta.revision),
        path: entry.path,
      })
      const file = await this.requestJson(
        'GET',
        `${this.assetPath(repo, ticketId)}/file?${fileParams}`,
        ticketAssetFileResponseSchema,
      )
      if (file === null) {
        throw new Error(
          `ticket asset ${kind}/${name} revision ${meta.revision} vanished mid-download`,
        )
      }
      entries.push({
        type: 'file',
        path: entry.path,
        content: decodeBase64(file.contentBase64),
      })
    }
    return { meta, entries }
  }

  async getPinnedTicketAsset(
    slug: string,
    kind: string,
    name: string,
    rev?: number,
  ): Promise<TicketAsset | null> {
    const params = new URLSearchParams({ kind, name })
    if (rev !== undefined) params.set('rev', String(rev))
    const meta = await this.requestJson(
      'GET',
      `${this.buildPath(slug)}/ticket-assets?${params}`,
      ticketAssetManifestResponseSchema,
    )
    if (meta === null) return null
    // One request per file, pinned to the manifest's revision, so no response
    // carries more than a single file.
    const entries: TicketAssetContentEntry[] = []
    for (const entry of meta.entries) {
      if (entry.type === 'dir') {
        entries.push({ type: 'dir', path: entry.path })
        continue
      }
      const fileParams = new URLSearchParams({
        kind,
        name,
        rev: String(meta.revision),
        path: entry.path,
      })
      const file = await this.requestJson(
        'GET',
        `${this.buildPath(slug)}/ticket-assets/file?${fileParams}`,
        ticketAssetFileResponseSchema,
      )
      if (file === null) {
        throw new Error(
          `ticket asset ${kind}/${name} revision ${meta.revision} vanished mid-download`,
        )
      }
      entries.push({
        type: 'file',
        path: entry.path,
        content: decodeBase64(file.contentBase64),
      })
    }
    return { meta, entries }
  }

  async listTicketAssets(
    repo: string,
    ticketId: string,
    opts?: { revisions?: boolean },
  ): Promise<TicketAssetSummary[]> {
    const query = opts?.revisions ? '?revisions=1' : ''
    return this.requestJson(
      'GET',
      `${this.assetPath(repo, ticketId)}/list${query}`,
      ticketAssetSummaryListSchema,
    )
  }

  async removeTicketAsset(
    repo: string,
    ticketId: string,
    kind: string,
    name: string,
  ): Promise<TicketAssetMeta | null> {
    return this.requestJson(
      'POST',
      `${this.assetPath(repo, ticketId)}/remove`,
      removeTicketAssetResponseSchema,
      { kind, name },
    )
  }

  async beginRepoTick(repo: string, holder: string): Promise<string | null> {
    return this.requestJson(
      'POST',
      `${this.repoPath(repo)}/tick/begin`,
      beginRepoTickResponseSchema,
      { holder },
    )
  }
  async finishRepoTick(
    repo: string,
    holder: string,
    completion: RepoTickCompletion,
    events: RepositoryEventWrite[],
  ): Promise<RepoTickFinish | null> {
    return (await this.requestJson(
      'POST',
      `${this.repoPath(repo)}/tick/finish`,
      finishRepoTickResponseSchema,
      {
        holder,
        completion,
        events: events.map((event) => validateRepositoryEventWrite(event)),
      },
    )) as RepoTickFinish | null
  }

  async claimRepoLease(repo: string, holder: string, ttlMs: number): Promise<boolean> {
    const result = await this.requestJson(
      'POST',
      `${this.repoPath(repo)}/lease/claim`,
      okResponseSchema,
      { holder, ttlMs },
      undefined,
      'idempotent',
    )
    return result.ok
  }

  async heartbeatRepo(repo: string, holder: string): Promise<boolean> {
    const result = await this.requestJson(
      'POST',
      `${this.repoPath(repo)}/lease/heartbeat`,
      okResponseSchema,
      { holder },
      undefined,
      'idempotent',
    )
    return result.ok
  }

  async releaseRepoLease(repo: string, holder: string): Promise<void> {
    await this.requestJson(
      'POST',
      `${this.repoPath(repo)}/lease/release`,
      okResponseSchema,
      {
        holder,
      },
      undefined,
      'idempotent',
    )
  }

  // ── Operator sessions (SPEC §7.1.1) ──────────────────────────────────
  // Mirrors the repository-journal family: collection routes under
  // /repos/{repo}/sessions and addressed routes under /sessions/{id}.

  async createSession(input: NewSessionInput): Promise<SessionRecord> {
    return this.requestJson(
      'POST',
      `${this.repoPath(input.repo)}/sessions`,
      sessionRecordWireSchema,
      input,
    )
  }

  async getSession(id: string): Promise<SessionRecord | null> {
    const response = await this.raw('GET', this.sessionPath(id))
    if (response.status === 404) return null
    if (!response.ok) throw await this.toError(response)
    const body: unknown = await response.json()
    return body === null ? null : sessionRecordWireSchema.parse(body)
  }

  async listSessions(repo: string): Promise<SessionRecord[]> {
    return this.requestJson('GET', `${this.repoPath(repo)}/sessions`, sessionRecordListSchema)
  }

  async appendSessionEvent<T extends SessionEventType>(
    id: string,
    event: SessionEventWrite<T>,
  ): Promise<SessionEventEnvelope<T>> {
    const envelope = await this.requestJson(
      'POST',
      `${this.sessionPath(id)}/events`,
      sessionEventEnvelopeWireSchema,
      { actor: event.actor, type: event.type, payload: event.payload },
    )
    return envelope as unknown as SessionEventEnvelope<T>
  }

  async appendSessionEventIfCurrent<T extends SessionEventType>(
    id: string,
    expectedSeq: number,
    event: SessionEventWrite<T>,
  ): Promise<SessionEventEnvelope<T> | null> {
    const envelope = await this.requestJson(
      'POST',
      `${this.sessionPath(id)}/events/conditional`,
      conditionalSessionEventResponseSchema,
      {
        expectedSeq,
        event: { actor: event.actor, type: event.type, payload: event.payload },
      },
      undefined,
      'idempotent',
    )
    return envelope as SessionEventEnvelope<T> | null
  }

  async getSessionEvents(
    id: string,
    sinceSeq = 0,
    opts?: { waitSeconds?: number; signal?: AbortSignal },
  ): Promise<SessionEvent[]> {
    const params = new URLSearchParams({ since: String(sinceSeq) })
    if (opts?.waitSeconds !== undefined) params.set('wait', String(opts.waitSeconds))
    return this.heldRequest(
      opts?.signal,
      (): SessionEvent[] => [],
      () =>
        this.requestJson(
          'GET',
          `${this.sessionPath(id)}/events?${params}`,
          sessionEventListSchema,
          undefined,
          opts?.signal,
        ) as Promise<SessionEvent[]>,
    )
  }

  async appendSessionWithArtifacts<T extends SessionEventType>(
    id: string,
    artifacts: ArtifactInput[],
    makeEvent: (deposited: SessionArtifactMeta[]) => SessionEventWrite<T>,
  ): Promise<{
    event: SessionEventEnvelope<T>
    artifacts: SessionArtifactMeta[]
  }> {
    const sentinels: SessionArtifactMeta[] = artifacts.map((artifact, index) => ({
      session: id,
      kind: artifact.kind,
      revision: placeholderRev(index),
      blobRef: '',
      metadata: structuredClone(artifact.metadata ?? {}),
      createdAt: '',
    }))
    const write = makeEvent(sentinels)
    const result = await this.requestJson(
      'POST',
      `${this.sessionPath(id)}/deposits`,
      sessionDepositsResponseSchema,
      {
        artifacts: artifacts.map((artifact) => ({
          kind: artifact.kind,
          contentBase64: encodeBase64(toBytes(artifact.content)),
          ...(artifact.metadata !== undefined ? { metadata: artifact.metadata } : {}),
        })),
        event: { actor: write.actor, type: write.type, payload: write.payload },
      },
    )
    return {
      event: result.event as unknown as SessionEventEnvelope<T>,
      artifacts: result.artifacts,
    }
  }

  async putSessionArtifact(id: string, artifact: ArtifactInput): Promise<SessionArtifactMeta> {
    return this.requestJson(
      'POST',
      `${this.sessionPath(id)}/artifacts`,
      sessionArtifactMetaWireSchema,
      {
        kind: artifact.kind,
        contentBase64: encodeBase64(toBytes(artifact.content)),
        ...(artifact.metadata !== undefined ? { metadata: artifact.metadata } : {}),
      },
    )
  }

  async getSessionArtifact(
    id: string,
    kind: string,
    rev?: number,
  ): Promise<SessionArtifact | null> {
    const params = new URLSearchParams({ kind })
    if (rev !== undefined) params.set('rev', String(rev))
    const result = await this.requestJson(
      'GET',
      `${this.sessionPath(id)}/artifacts?${params}`,
      sessionArtifactGetResponseSchema,
    )
    return result === null
      ? null
      : { meta: result.meta, content: decodeBase64(result.contentBase64) }
  }

  async listSessionArtifacts(id: string, kind?: string): Promise<SessionArtifactMeta[]> {
    const query = kind !== undefined ? `?kind=${encodeURIComponent(kind)}` : ''
    return this.requestJson(
      'GET',
      `${this.sessionPath(id)}/artifact-list${query}`,
      sessionArtifactMetaListSchema,
    )
  }

  subscribe(slug: string, opts: SubscribeOptions, onEvent: (event: AbEvent) => void): Unsubscribe {
    // Default to the bounded-wait window (AUT-334): a plain `subscribe` on a
    // quiet stream costs one held request per wait window, not one request
    // per `pollMs`. Callers may pass their own `waitSeconds` (or 0 to force
    // the immediate interval loop); a server that ignores the parameter
    // answers immediately and the cadence degrades to the old request rate.
    const { waitSeconds = REMOTE_EVENT_WAIT_SECONDS, ...rest } = opts
    return pollingSubscribe(
      async (since, pollOpts) => (await this.getBuildEventPage(slug, since, pollOpts)).events,
      { ...rest, waitSeconds: waitSeconds > 0 ? waitSeconds : undefined },
      onEvent,
    )
  }

  // ── Streams (SPEC §7.6) ──────────────────────────────────────────────────
  // Create and list are scoped, so they use the family routes. The four
  // addressed operations know only the stream id — a store-assigned id is
  // globally unique — so they use the protocol's top-level `/streams/{id}`
  // routes, where the server resolves the stream's own scope and
  // authorizes against it.

  private streamFamilyPath(scope: StreamScope): string {
    return scope.kind === 'build'
      ? `${this.buildPath(scope.build)}/streams`
      : scope.kind === 'repo'
        ? `${this.repoPath(scope.repo)}/streams`
        : `${this.sessionPath(scope.session)}/streams`
  }

  private streamPath(streamId: string, suffix = ''): string {
    return `/streams/${encodeURIComponent(streamId)}${suffix}`
  }

  async createStream(scope: StreamScope, label: string): Promise<StreamRecord> {
    return this.requestJson('POST', this.streamFamilyPath(scope), streamRecordWireSchema, {
      label,
    }) as Promise<StreamRecord>
  }

  async appendStreamParts(streamId: string, parts: StreamPart[]): Promise<StreamChunk> {
    return this.requestJson('POST', this.streamPath(streamId, '/chunks'), streamChunkWireSchema, {
      parts,
    }) as Promise<StreamChunk>
  }

  async readStream(
    streamId: string,
    opts?: { since?: number; waitSeconds?: number; signal?: AbortSignal },
  ): Promise<StreamRead> {
    const params = new URLSearchParams({ since: String(opts?.since ?? 0) })
    if (opts?.waitSeconds !== undefined) params.set('wait', String(opts.waitSeconds))
    // A closed stream never waits, so an aborted hold was necessarily on an
    // open stream — the empty read is `open` with no chunks.
    return this.heldRequest(
      opts?.signal,
      (): StreamRead => ({ chunks: [], status: 'open' }),
      () =>
        this.requestJson(
          'GET',
          `${this.streamPath(streamId, '/chunks')}?${params}`,
          streamReadWireSchema,
          undefined,
          opts?.signal,
        ) as Promise<StreamRead>,
    )
  }

  async closeStream(streamId: string, outcome: StreamOutcome): Promise<StreamRecord> {
    return this.requestJson('POST', this.streamPath(streamId, '/close'), streamRecordWireSchema, {
      outcome,
    }) as Promise<StreamRecord>
  }

  async getStream(streamId: string): Promise<StreamRecord | null> {
    const response = await this.raw('GET', this.streamPath(streamId))
    if (response.status === 404) return null
    if (!response.ok) throw await this.toError(response)
    return streamRecordWireSchema.parse(await response.json()) as StreamRecord
  }

  async listStreams(scope: StreamScope): Promise<StreamRecord[]> {
    return this.requestJson('GET', this.streamFamilyPath(scope), streamRecordListSchema) as Promise<
      StreamRecord[]
    >
  }

  async close(): Promise<void> {
    // No-op: the server owns the backing store's lifecycle.
  }
}
