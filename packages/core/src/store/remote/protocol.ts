export { scanCadenceSchema, scanCadenceWriteSchema } from '../scan-cadence'
import { operatorIdentitySchema, operatorPresenceSchema } from '../operator-presence'
export const operatorPresenceBodySchema = operatorIdentitySchema
export const operatorPresenceWireSchema = operatorPresenceSchema
export const operatorPresenceListSchema = operatorPresenceSchema.array()
import { compatibilityMetadataSchema } from '../../events/policy'
/**
 * The wire protocol of the remote BuildStore (SPEC §7.2 adapter 2): JSON
 * bodies, artifact content as base64, errors as `{error, kind}`. Server
 * (server.ts) and client (client.ts) parse the exact same schemas, so the
 * wire can never drift between the two halves.
 *
 * ── Atomic deposits over the wire (D6, §8.5) ─────────────────────────────
 * `BuildStore.appendWithArtifacts` takes a `makeEvent` callback — not
 * serializable. The wire convention:
 *
 *   client sends  { artifacts: [{kind, contentBase64, metadata?}, …],
 *                   event: { actor, type, payload } }
 *
 * where the payload may embed placeholder refs `{kind, rev: -(index+1)}`
 * pointing at the request's artifacts array (the client runs `makeEvent`
 * against sentinel metas carrying those negative revisions). The server
 * calls the backing store's `appendWithArtifacts` and, inside its
 * `makeEvent`, walks the payload substituting the really-assigned revisions
 * for the negative placeholders — so deposit + event stay one atomic
 * operation server-side.
 *
 * This covers the system's only usage pattern: payloads embed deposited
 * refs as `{kind, rev}` objects (§15.2 — events carry facts and refs).
 * Arbitrary computation over the assigned revisions inside `makeEvent`
 * (e.g. `rev + 1`, string interpolation) is unsupported by design.
 */
import { repoTickCompletionSchema, repoTickObservationSchema } from '../repo-tick'
import { reducerSnapshotWireSchema } from '../snapshots'
import { WORK_DUTIES } from '../wake-index'
import { z } from 'zod'
import { CREATION_KEY } from '../../kernel/build-creation'
import { actorSchema } from '../../events/envelope'
import { eventPayloadSchemas, WAIT_TICKET_LIMIT } from '../../events/payloads'
import { ticketRefSchema } from '../../ontology'
import type { ArtifactMeta, RepositoryArtifactMeta, SessionArtifactMeta } from '../types'
import type { ClockSpan } from '../../kernel/optimization-admission'

// ── Errors (D6: errors as feedback over the wire) ────────────────────────────

export const errorKindSchema = z.enum([
  'validation',
  'not-found',
  'auth',
  'conflict',
  'internal',
  'unsupported-operation',
  'cursor-too-old',
  'checkpoint-integrity',
  'retired-seed-generation',
  // The backing database is saturated (connection slots or pool acquisition)
  // or the service is shutting down; retry after the `Retry-After` header.
  'unavailable',
])
export type ErrorKind = z.infer<typeof errorKindSchema>

export const errorBodySchema = z.object({
  error: z.string(),
  kind: errorKindSchema,
  scope: z
    .union([
      z.object({ kind: z.literal('build'), slug: z.string() }),
      z.object({ kind: z.literal('repo'), repo: z.string() }),
    ])
    .optional(),
  requestedCursor: z.number().int().nonnegative().safe().optional(),
  head: z.number().int().nonnegative().safe().optional(),
  oldestCursor: z.number().int().nonnegative().safe().optional(),
})
export type ErrorBody = z.infer<typeof errorBodySchema>

/**
 * Deliberately loose: the ontology is enforced by `validateEventWrite` in
 * the *backing store* (§8), so its precise EventValidationError message —
 * the agent feedback D6 exists for — survives the wire instead of being
 * shadowed by a duplicate wire-schema error.
 */
export const eventWriteWireSchema = z.object({
  compatibility: compatibilityMetadataSchema.optional(),
  actor: z.unknown(),
  type: z.string().min(1),
  payload: z.unknown(),
})

// ── Builds ───────────────────────────────────────────────────────────────────

export const newBuildBodySchema = z.object({
  slug: z.string().min(1),
  repo: z.string().min(1),
  // Additive optional identity: the build repository's normalized git origin.
  // Old servers strip it on create (path-only fallback) and never return it;
  // old clients never send it. No protocol-version bump.
  repoOrigin: z.string().optional(),
  ticket: ticketRefSchema.optional(),
  branch: z.string().min(1).optional(),
  // Additive optional initial `build.created` event, appended atomically with
  // the record. Loose like every event wire schema: the backing store validates.
  created: eventWriteWireSchema.optional(),
  // Additive optional creation key (`build-creation-key-v1`): a project
  // credential's create lands at the slug this key derives, at most once.
  // Old servers strip it; old clients never send it. No protocol-version bump.
  creationKey: z.string().regex(CREATION_KEY).optional(),
})

export const buildRecordWireSchema = z.object({
  slug: z.string(),
  repo: z.string(),
  repoOrigin: z.string().optional(),
  ticket: ticketRefSchema.optional(),
  branch: z.string().optional(),
  createdAt: z.string(),
  updatedAt: z.string(),
  lease: z.object({ holder: z.string(), expiresAt: z.string() }).optional(),
  heartbeatAt: z.string().optional(),
})
export const buildRecordListSchema = z.array(buildRecordWireSchema)

// ── Events ───────────────────────────────────────────────────────────────────

export const eventEnvelopeWireSchema = z.object({
  compatibility: compatibilityMetadataSchema.optional(),
  build: z.string(),
  seq: z.number().int().positive(),
  ts: z.string(),
  actor: actorSchema,
  type: z.string(),
  payload: z.unknown(),
})
export const eventListSchema = z.array(eventEnvelopeWireSchema)

export const conditionalEventBodySchema = z.object({
  expectedSeq: z.number().int().nonnegative(),
  event: eventWriteWireSchema,
})
export const conditionalEventResponseSchema = eventEnvelopeWireSchema.nullable()

// ── Repository journals ─────────────────────────────────────────────────────

export const ensureRepoBodySchema = z.object({ repo: z.string().min(1) })
export const repositoryRecordWireSchema = z.object({
  tick: repoTickObservationSchema.optional(),
  repo: z.string().min(1),
  createdAt: z.string(),
  updatedAt: z.string(),
  lease: z.object({ holder: z.string(), expiresAt: z.string() }).optional(),
  heartbeatAt: z.string().optional(),
})

export const repositoryEventEnvelopeWireSchema = z.object({
  compatibility: compatibilityMetadataSchema.optional(),
  repo: z.string(),
  seq: z.number().int().positive(),
  ts: z.string(),
  actor: actorSchema,
  type: z.string(),
  payload: z.unknown(),
})
export const repositoryEventListSchema = z.array(repositoryEventEnvelopeWireSchema)

/** `POST repos/:repo/events/conditional`: the repository journal's
 * compare-and-append. `201` carries the envelope, `200 null` a miss. */
export const conditionalRepoEventBodySchema = z.object({
  expectedSeq: z.number().int().nonnegative(),
  event: eventWriteWireSchema,
})
export const conditionalRepoEventResponseSchema = repositoryEventEnvelopeWireSchema.nullable()

/** `GET repos/:repo/high-water`: the journal's greatest assigned seq. */
export const repoChangePositionSchema = z.object({
  position: z.string().regex(/^(0|[1-9][0-9]*)$/),
})

/** `GET repos/:repo/changed-builds?since=P`: builds whose latest change
 * position is after `P`, ascending, with the head read in the same snapshot. */
export const changedBuildsSchema = z.object({
  position: z.string().regex(/^(0|[1-9][0-9]*)$/),
  builds: z.array(
    z.object({
      slug: z.string(),
      position: z.string().regex(/^(0|[1-9][0-9]*)$/),
    }),
  ),
})

/** `GET repos/:repo/changed-builds?since=P&wake=1`: builds whose latest wake
 * position is after `P`, with the wake head. The `wake: true` echo tells a
 * client this server applied the option; an older server ignores it and
 * answers the change feed without the echo. */
export const wakeFeedSchema = changedBuildsSchema.extend({ wake: z.literal(true).optional() })

const positionText = z.string().regex(/^(0|[1-9][0-9]*)$/)

/** `GET repos/:repo/wake-head`: the repository's wake head. An older server
 * has no route and answers 404. */
export const repoWakeHeadSchema = z.object({ position: positionText })

/** `GET repos/:repo/work-builds[?dueBy=T|prNumber=N|headSha=S|targetBranch=B]`:
 * the work-build index (SPEC §7.2). An older server has no route and answers
 * 404. */
export const workBuildsSchema = z.object({
  /** The query kind the server applied; a current server echoes it on every
   * answer, and a client requires it for the duty filters and slot
   * candidates, which an older server would silently answer as `all`. */
  query: z.string().optional(),
  builds: z.array(
    z.object({
      slug: z.string(),
      wakePosition: positionText,
      duties: z.array(z.enum(WORK_DUTIES)).min(1),
      dueAt: z.string().optional(),
      due: z
        .object({
          janitor: z.string().optional(),
          nodePoll: z.string().optional(),
          lease: z.string().optional(),
          optimizationHours: z.string().optional(),
        })
        .optional(),
      prNumber: z.number().int().optional(),
      headSha: z.string().optional(),
      targetBranch: z.string().optional(),
      changePosition: positionText.optional(),
    }),
  ),
})

/** `GET repos/:repo/related-builds?childrenOf=N|ticketId=T`: a node's
 * children or a ticket's builds (SPEC §7.2). An older server answers 404. */
export const relatedBuildsSchema = z.object({
  builds: z.array(z.object({ slug: z.string() })),
})

/** `POST repos/:repo/slot-idle` body: one idle slot verdict. */
export const slotIdleBodySchema = z.object({
  slug: z.string().min(1),
  position: positionText,
  rules: z.string(),
})

/** `POST repos/:repo/slot-idle` answer. An older server answers 404. */
export const slotIdleSchema = z.object({ recorded: z.boolean() })

/** `POST repos/:repo/landings` answer (SPEC §7.2): the confirmed landings
 * matching a key query, or the unrecorded merged nodes. The body is the
 * validated query; a read, safe to retry. The server echoes the query form,
 * and a client requires the echo. An older server answers 404. */
export const landingsSchema = z.object({
  query: z.enum(['keys', 'unrecordedNodes']).optional(),
  landings: z.array(
    z.object({
      slug: z.string(),
      sha: z.string(),
      contribution: z.array(z.string()).optional(),
    }),
  ),
})

/** `GET repos/:repo/readiness`: readiness head and ever-node fact
 * (SPEC §7.2). An older server answers 404. */
export const readinessSchema = z.object({ head: positionText, everNode: z.boolean() })

/** `GET repos/:repo/landing-revision`: repository landing revision (SPEC §7.2). */
export const landingRevisionSchema = z.object({ revision: positionText })

/** The normalized filters a server applied to a build page. */
export const buildPageFiltersSchema = z.object({
  kind: z.enum(['leaf', 'node']).optional(),
  outcome: z.literal('merged').optional(),
  activeSince: z.string().optional(),
})

/** `GET repos/:repo/build-page?limit=N[&cursor=C][&kind=K][&outcome=merged]
 * [&activeSince=T]`: one page, newest first by creation, or by update under
 * `activeSince`. A filtered answer echoes the filters it applied, so a client
 * can tell it from an older server that ignored them. */
export const buildPageSchema = z.object({
  builds: buildRecordListSchema,
  next: z.string().nullable(),
  filters: buildPageFiltersSchema.optional(),
})

/** `GET repos/:repo/merged-build-page?limit=N[&cursor=C][&since=T][&until=T]`:
 * one page of merged builds, most recently merged first, with each build's
 * listing facts. An older server has no route and answers 404. */
export const mergedBuildPageSchema = z.object({
  builds: z.array(
    z.object({
      record: buildRecordWireSchema,
      mergedAt: z.string(),
      kind: z.enum(['leaf', 'node']),
      pr: z.object({ number: z.number().int(), url: z.string() }).optional(),
      target: z.object({ build: z.string(), ticket: ticketRefSchema }).optional(),
    }),
  ),
  next: z.string().nullable(),
})

export const repoHighWaterSchema = z.object({
  seq: z.number().int().nonnegative(),
})

/** `GET builds|repos/:id/snapshots/:reducer?version=N`: the snapshot or `null`. */
/** `PUT …/snapshots/:reducer` request body. */
export const reducerSnapshotPutBodySchema = reducerSnapshotWireSchema

export const reducerSnapshotResponseSchema = reducerSnapshotWireSchema.nullable()

/** `PUT builds|repos/:id/snapshots/:reducer`: whether the row was written. */
export const reducerSnapshotPutResponseSchema = z.object({
  written: z.boolean(),
})

export const repositoryArtifactMetaWireSchema = z.object({
  repo: z.string(),
  kind: z.string(),
  revision: z.number().int().nonnegative(),
  blobRef: z.string(),
  metadata: z.record(z.string(), z.unknown()),
  createdAt: z.string(),
})
export const repositoryArtifactMetaListSchema = z.array(repositoryArtifactMetaWireSchema)
export const repositoryArtifactGetResponseSchema = z.union([
  z.null(),
  z.object({
    meta: repositoryArtifactMetaWireSchema,
    contentBase64: z.string(),
  }),
])
export const repoDepositsResponseSchema = z.object({
  event: repositoryEventEnvelopeWireSchema,
  artifacts: repositoryArtifactMetaListSchema,
})

// ── Ticket assets (SPEC §7.1) ────────────────────────────────────────────────

export const ticketAssetLayoutSchema = z.enum(['file', 'tree'])
/** An entry on the put request: `{type:'file',path,contentBase64}` or `{type:'dir',path}`. */
export const ticketAssetEntryWireInputSchema = z.discriminatedUnion('type', [
  z.object({
    type: z.literal('file'),
    path: z.string(),
    contentBase64: z.string(),
  }),
  z.object({ type: z.literal('dir'), path: z.string() }),
])
export const putTicketAssetBodySchema = z.object({
  kind: z.string(),
  name: z.string(),
  layout: ticketAssetLayoutSchema,
  entries: z.array(ticketAssetEntryWireInputSchema),
})
/** A manifest entry: `dir` entries carry no size or blobRef. */
export const ticketAssetEntryWireSchema = z.discriminatedUnion('type', [
  z.object({
    type: z.literal('file'),
    path: z.string(),
    size: z.number().int().nonnegative(),
    blobRef: z.string(),
  }),
  z.object({ type: z.literal('dir'), path: z.string() }),
])
export const ticketAssetMetaWireSchema = z.object({
  repo: z.string(),
  ticketId: z.string(),
  kind: z.string(),
  name: z.string(),
  revision: z.number().int().nonnegative(),
  layout: ticketAssetLayoutSchema,
  size: z.number().int().nonnegative(),
  entries: z.array(ticketAssetEntryWireSchema),
  createdAt: z.string(),
})
export const ticketAssetSummaryWireSchema = z.object({
  repo: z.string(),
  ticketId: z.string(),
  kind: z.string(),
  name: z.string(),
  revision: z.number().int().nonnegative(),
  layout: ticketAssetLayoutSchema,
  size: z.number().int().nonnegative(),
  fileCount: z.number().int().nonnegative(),
  dirCount: z.number().int().nonnegative(),
  createdAt: z.string(),
})
export const ticketAssetSummaryListSchema = z.array(ticketAssetSummaryWireSchema)
/** `GET …/assets` answers the manifest only (no bytes); null when absent or removed. */
export const ticketAssetManifestResponseSchema = ticketAssetMetaWireSchema.nullable()
/** `GET …/assets/file` answers one file's bytes; null when absent. */
export const ticketAssetFileResponseSchema = z.object({ contentBase64: z.string() }).nullable()
export const removeTicketAssetBodySchema = z.object({
  kind: z.string(),
  name: z.string(),
})
export const removeTicketAssetResponseSchema = ticketAssetMetaWireSchema.nullable()
export const ticketAssetLimitsWireSchema = z.object({
  maxBytes: z.number().int().nonnegative(),
  maxEntries: z.number().int().positive(),
  /** Largest request or response body the deployment can carry. Absent: no ceiling. */
  maxRequestBytes: z.number().int().positive().optional(),
})
export type TicketAssetLimitsWire = z.infer<typeof ticketAssetLimitsWireSchema>

// ── Operator sessions (SPEC §7.1.1) ─────────────────────────────────────────

export const newSessionBodySchema = z.object({
  repo: z.string().min(1),
  operator: z.string().min(1),
  title: z.string().optional(),
})

export const sessionRecordWireSchema = z.object({
  id: z.string(),
  repo: z.string(),
  operator: z.string(),
  title: z.string().optional(),
  createdAt: z.string(),
  updatedAt: z.string(),
})
export const sessionRecordListSchema = z.array(sessionRecordWireSchema)

export const sessionEventEnvelopeWireSchema = z.object({
  session: z.string(),
  seq: z.number().int().positive(),
  ts: z.string(),
  actor: actorSchema,
  type: z.string(),
  payload: z.unknown(),
})
export const sessionEventListSchema = z.array(sessionEventEnvelopeWireSchema)

export const conditionalSessionEventBodySchema = z.object({
  expectedSeq: z.number().int().nonnegative(),
  event: eventWriteWireSchema,
})
export const conditionalSessionEventResponseSchema = sessionEventEnvelopeWireSchema.nullable()

export const sessionArtifactMetaWireSchema = z.object({
  session: z.string(),
  kind: z.string(),
  revision: z.number().int().nonnegative(),
  blobRef: z.string(),
  metadata: z.record(z.string(), z.unknown()),
  createdAt: z.string(),
})
export const sessionArtifactMetaListSchema = z.array(sessionArtifactMetaWireSchema)
export const sessionArtifactGetResponseSchema = z.union([
  z.null(),
  z.object({
    meta: sessionArtifactMetaWireSchema,
    contentBase64: z.string(),
  }),
])
export const sessionDepositsResponseSchema = z.object({
  event: sessionEventEnvelopeWireSchema,
  artifacts: sessionArtifactMetaListSchema,
})

// ── Build digests (repo-scoped batch read, AUT-487) ────────────────────────
// The wire form of `BuildDigest` (store/types.ts). `terminal` is omitted when
// the build's log carries no terminal fact, per the protocol's omission
// convention for optional members.
// A `[start, end]` active-hours span. Not `z.tuple`: a consumer compiling
// without `strictNullChecks` (a plugin's default tsc) infers its members as
// optional, which no longer assigns to `ClockSpan`.
const clockSpanSchema = z.custom<ClockSpan>(
  (value) =>
    Array.isArray(value) &&
    value.length === 2 &&
    value.every((part) => typeof part === 'string' && part.length > 0),
  { message: 'expected a [start, end] span of two non-empty strings' },
)

export const buildDigestWireSchema = z.object({
  compatibility: z
    .object({
      unknownFacts: z.number().int().nonnegative(),
      decisiveFacts: z.number().int().nonnegative(),
      lastSeq: z.number().int().nonnegative(),
      decisiveBoundary: z.number().int().nonnegative(),
      types: z.array(z.string()),
      writerVersions: z.array(z.string()),
      legacyVersionUnavailable: z.boolean(),
      decisiveTypes: z.array(z.string()).default([]),
      decisiveWriterVersions: z.array(z.string()).default([]),
      decisiveLegacyVersionUnavailable: z.boolean().default(false),
    })
    .optional(),
  integrationAuditPending: z.literal(true).optional(),
  mergedSha: z.string().min(1).optional(),
  nodeContribution: eventPayloadSchemas['node.contribution-recorded'].optional(),
  kind: z.enum(['work', 'node']).optional(),
  // Additive; an older service omits it, and its clients treat woken builds as normal priority.
  priority: z.enum(['urgent', 'high', 'low']).optional(),
  // Always present from current services; absent only from an older one.
  nodeTargets: z.array(z.string().min(1)).optional(),
  nodeOpened: z.literal(true).optional(),
  prClosed: z.literal(true).optional(),
  slug: z.string().min(1),
  terminal: z.enum(['done', 'aborted']).optional(),
  observations: z.array(
    z.object({
      seq: z.number().int().positive(),
      ts: z.string().min(1),
    }),
  ),
  merged: z.string().min(1).optional(),
  readinessChangeSeq: z.number().int().positive().optional(),
  reclaimPending: z.literal(true).optional(),
  executionOpen: z.literal(true).optional(),
  // Additive; an older service omits it, and its clients' optimization
  // activity pass then fails closed with a typed capability error.
  executionFacts: z.number().int().nonnegative().optional(),
  // Additive; an older service omits it, and its clients see no pending
  // rejection until the service deploys. Clients never read node logs instead.
  rejectionsPending: z.literal(true).optional(),
  // Additive; an older service omits it, and its clients retry a merged
  // build's pending workspace release only once the service deploys.
  releasePending: z.literal(true).optional(),
  // Additive ticket-wait members; an older service omits both, and its
  // clients then see no pending request and no open wait to release.
  waitPending: z.literal(true).optional(),
  ticketWait: z
    .object({
      id: z.string().min(1),
      escalation: z.string().min(1),
      tickets: z.array(ticketRefSchema).max(WAIT_TICKET_LIMIT),
    })
    .optional(),
  // Additive optimization signal on node digests; an older service omits it,
  // and its clients' proposer stage and attempt creation hold then fail
  // closed with a typed capability error rather than reading each node.
  optimization: z
    .union([
      z.literal(false),
      z.object({
        stopped: z.literal(true).optional(),
        measured: z.literal(true).optional(),
        inFlight: z.number().int().nonnegative(),
        concurrency: z.number().int().nonnegative(),
        attemptRoom: z.number().int().nonnegative().optional(),
        emptyProposals: z.number().int().nonnegative(),
        openedAt: z.string().min(1),
        maxHours: z.number().positive().optional(),
        // Additive active-hours clock; an older service omits it, and its
        // clients skip the hours condition of a proposal request, which the
        // build read then confirms.
        clock: z
          .object({
            activeMs: z.number().nonnegative(),
            spans: z.array(clockSpanSchema),
            open: z.array(z.string().min(1)),
            stoppedAt: z.string().min(1).optional(),
            settled: z.literal(true).optional(),
          })
          .optional(),
        proposal: z
          .object({
            request: z.string().min(1),
            deposited: z
              .object({
                ids: z.array(z.string().min(1)),
                at: z.string().min(1),
              })
              .optional(),
          })
          .optional(),
        wakeSeq: z.number().int().positive().optional(),
        deferredSeq: z.number().int().positive().optional(),
      }),
    ])
    .optional(),
})
export const buildDigestListSchema = z.array(buildDigestWireSchema)
/** `GET /repos/{repo}/open-builds`: the records and digests of the repo's
 * open builds (latest terminal fact is not `build.completed`). */
export const openBuildListSchema = z.array(
  z.object({ record: buildRecordWireSchema, digest: buildDigestWireSchema }),
)

// ── Artifacts ────────────────────────────────────────────────────────────────

export const artifactMetaWireSchema = z.object({
  build: z.string(),
  kind: z.string(),
  revision: z.number().int().nonnegative(),
  blobRef: z.string(),
  metadata: z.record(z.string(), z.unknown()),
  createdAt: z.string(),
})
export const artifactMetaListSchema = z.array(artifactMetaWireSchema)

export const putArtifactBodySchema = z.object({
  kind: z.string().min(1),
  contentBase64: z.string(),
  metadata: z.record(z.string(), z.unknown()).optional(),
})

/** GET …/artifacts: JSON `null` when the kind (or rev) is absent (§7.2). */
export const artifactGetResponseSchema = z.union([
  z.null(),
  z.object({
    meta: artifactMetaWireSchema,
    contentBase64: z.string(),
  }),
])

// ── Atomic deposits (see module header) ──────────────────────────────────────

export const depositsBodySchema = z.object({
  expectedSeq: z.number().int().nonnegative().optional(),
  artifacts: z.array(putArtifactBodySchema),
  event: eventWriteWireSchema,
})

export const depositsResponseSchema = z.object({
  event: eventEnvelopeWireSchema,
  artifacts: artifactMetaListSchema,
})

// ── Leases (§7.4, §15.2.6) ───────────────────────────────────────────────────

export const leaseClaimBodySchema = z.object({
  holder: z.string().min(1),
  ttlMs: z.number().int().nonnegative(),
})
export const leaseHolderBodySchema = z.object({ holder: z.string().min(1) })
export const okResponseSchema = z.object({ ok: z.boolean() })

// ── Streams (SPEC §7.6 — the third primitive) ────────────────────────────
//
// Deliberately loose on part contents: the store performs no protocol
// validation on append (assembly at close does that), and `looseObject` —
// not `z.object` — so unknown part keys survive the wire untouched.

export const streamScopeWireSchema = z.discriminatedUnion('kind', [
  z.object({ kind: z.literal('build'), build: z.string().min(1) }),
  z.object({ kind: z.literal('repo'), repo: z.string().min(1) }),
  z.object({ kind: z.literal('session'), session: z.string().min(1) }),
])

export const streamArtifactRefWireSchema = z.object({
  kind: z.string(),
  revision: z.number().int().nonnegative(),
  blobRef: z.string(),
})

export const streamRecordWireSchema = z.object({
  id: z.string(),
  scope: streamScopeWireSchema,
  label: z.string(),
  format: z.string(),
  status: z.enum(['open', 'closed']),
  createdAt: z.string(),
  closedAt: z.string().optional(),
  outcome: z.enum(['completed', 'aborted']).optional(),
  artifact: streamArtifactRefWireSchema.optional(),
})
export const streamRecordListSchema = z.array(streamRecordWireSchema)

export const createStreamBodySchema = z.object({ label: z.string().min(1) })
export const closeStreamBodySchema = z.object({
  outcome: z.enum(['completed', 'aborted']),
})

export const streamPartWireSchema = z.looseObject({ type: z.string().min(1) })
export const appendStreamBodySchema = z.object({
  parts: z.array(streamPartWireSchema).min(1),
})

export const streamChunkWireSchema = z.object({
  stream: z.string(),
  seq: z.number().int().positive(),
  ts: z.string(),
  parts: z.array(z.record(z.string(), z.unknown())),
})
export const streamReadWireSchema = z.object({
  chunks: z.array(streamChunkWireSchema),
  status: z.enum(['open', 'closed']),
  outcome: z.enum(['completed', 'aborted']).optional(),
  artifact: streamArtifactRefWireSchema.optional(),
})

// ── Base64 content encoding ──────────────────────────────────────────────────

export function encodeBase64(bytes: Uint8Array): string {
  return Buffer.from(bytes).toString('base64')
}

export function decodeBase64(text: string): Uint8Array {
  if (
    text.length % 4 !== 0 ||
    !/^(?:[A-Za-z0-9+/]{4})*(?:[A-Za-z0-9+/]{2}==|[A-Za-z0-9+/]{3}=)?$/.test(text)
  ) {
    throw new Error('artifact content is not valid base64')
  }
  const bytes = new Uint8Array(Buffer.from(text, 'base64'))
  if (encodeBase64(bytes) !== text) throw new Error('artifact content is not valid base64')
  return bytes
}

// ── Placeholder refs for atomic deposits ─────────────────────────────────────

/** The negative sentinel revision for the deposit at `index`: -(index+1). */
export function placeholderRev(index: number): number {
  return -(index + 1)
}

function isPlaceholderRef(value: unknown): value is { kind: string; rev: number } {
  if (typeof value !== 'object' || value === null || Array.isArray(value)) {
    return false
  }
  if (Object.keys(value).length !== 2) return false
  const { kind, rev } = value as { kind?: unknown; rev?: unknown }
  return typeof kind === 'string' && typeof rev === 'number' && Number.isInteger(rev) && rev < 0
}

/**
 * Walk a JSON payload, replacing every placeholder ref `{kind, rev: -(i+1)}`
 * with the deposited artifact's real `{kind, rev}`. An out-of-range
 * placeholder is left untouched — event validation then rejects the negative
 * rev (artifact refs are nonnegative, §15.2), rolling the deposit back.
 */
export function substitutePlaceholderRefs(
  value: unknown,
  deposited: Array<ArtifactMeta | RepositoryArtifactMeta | SessionArtifactMeta>,
): unknown {
  if (isPlaceholderRef(value)) {
    const meta = deposited[-value.rev - 1]
    if (meta === undefined) return value
    return { kind: meta.kind, rev: meta.revision }
  }
  if (Array.isArray(value)) {
    return value.map((item) => substitutePlaceholderRefs(item, deposited))
  }
  if (typeof value === 'object' && value !== null) {
    return Object.fromEntries(
      Object.entries(value).map(([key, item]) => [key, substitutePlaceholderRefs(item, deposited)]),
    )
  }
  return value
}

/** Issuance is an authentication operation, separate from the BuildStore port. */
export const delegateCredentialBodySchema = z.discriminatedUnion('kind', [
  z.strictObject({ kind: z.literal('build-runner'), id: z.string().min(1) }),
  z.strictObject({
    kind: z.literal('build-phase'),
    id: z.string().min(1),
    session: z.string().min(1),
  }),
  z.strictObject({
    kind: z.literal('build-judge'),
    id: z.string().min(1),
    session: z.string().min(1),
    panel: z.string().min(1),
    judge: z.number().int().min(1),
  }),
  z.strictObject({
    kind: z.literal('harvest-runner'),
    execution: z.string().min(1),
    repo: z.string().min(1),
    id: z.string().min(1),
    leaseHolder: z.string().min(1),
  }),
  z.strictObject({
    kind: z.literal('harvest-phase'),
    repo: z.string().min(1),
    id: z.string().min(1),
    session: z.string().min(1),
  }),
])
export type DelegateCredentialTarget = z.infer<typeof delegateCredentialBodySchema>
export const delegateCredentialResponseSchema = z.strictObject({
  token: z.string().min(1),
})

export {
  reducerValueRequestSchema,
  reducerValueSchema,
} from '../reducer-values'
export const beginRepoTickResponseSchema = z.iso.datetime().nullable()
export const finishRepoTickBodySchema = z.object({
  holder: z.string().min(1),
  completion: repoTickCompletionSchema,
  events: z.array(z.object({ actor: actorSchema, type: z.string(), payload: z.unknown() })),
})
export const finishRepoTickResponseSchema = z
  .object({
    observation: repoTickObservationSchema,
    events: z.array(repositoryEventEnvelopeWireSchema),
  })
  .nullable()

export const nodeRewriteWireSchema = eventPayloadSchemas['node.rewritten'].nullable()

/** Optional and independently negotiated; no change to released value contracts. */
export const DISPATCH_PLACEMENT_CAPABILITY = 'dispatch-placement-v1'
/** `/health` capability: keyed project creation lands at `creationBuildSlug`. */
export const BUILD_CREATION_KEY_CAPABILITY = 'build-creation-key-v1'
export const placementCapabilitiesSchema = z.object({
  capabilities: z.array(z.string()).optional(),
})
export { dispatchPlacementSchema } from '../../kernel/dispatch-placement'
