import {
  dispatchPlacementFactSchema,
  type DispatchPlacementFact,
  type DispatchPlacement,
} from '@defrex/autobuild/store-adapter'
import { captureProject, admitProject } from './project-lifecycle'
import { scanCadenceSchema, type ScanCadence } from '@defrex/autobuild/store-adapter'
import { lockSeed, admitSeed, seedValueStorage, loadSeed } from './stream-seeds'
import {
  BUILD_EVENT_PAGE_SIZE,
  IncompleteEventReadError,
  assertResumeWindow,
  validateEventCursor,
  CheckpointIntegrityError,
  type EventPage,
  type EventReadOptions,
} from '@defrex/autobuild/store-adapter'
import { PROJECT_BLOB_LOCK, reserveProjectBlobs } from './project-lifecycle'
import { hostedProjectContext } from './request-context'
import {
  operatorIdentitySchema,
  operatorPresenceSchema,
  OPERATOR_PRESENCE_TTL_MS,
  type OperatorIdentity,
  type OperatorPresence,
} from '@defrex/autobuild/store-adapter'
import { READ_CATALOG_IDENTITY } from '@defrex/autobuild/store-adapter'
import {
  repositoryRead,
  hasRepositoryReadContext,
  knownRepositoryExists,
  recordRepositoryExistence,
} from './request-context'
import { readPersistedBuildDigests } from '@defrex/autobuild/store-adapter'
import { assertPublicSnapshotReducer } from '@defrex/autobuild/store-adapter'
import {
  readReducerValue,
  readRollupValue,
  resolveReducerValue,
  type ReducerValueRequest,
  type ReducerValue,
  type ReducerValueScope,
  type ReducerValueStorage,
  type RollupAdvance,
  type RollupRow,
  type RollupScope,
  type RollupStorage,
  type ValueCacheRow,
} from '@defrex/autobuild/store-adapter'
import { validateTickFinish } from '@defrex/autobuild/store-adapter'
import type {
  RepoTickCompletion,
  RepoTickFinish,
  RepoTickObservation,
} from '@defrex/autobuild/store-adapter'
import type { SQL } from 'bun'
import { sharedPostgresPool } from './pool'
import {
  BuildFeedValidationError,
  buildPageOrder,
  decodeBuildPageCursor,
  encodeBuildPageCursor,
  hasBuildPageFilters,
  requireBuildPageCursorOrder,
  requireMergedCursor,
  resolveBuildPageFilters,
  parseChangePosition,
  parseListingTarget,
  resolveBuildPageLimit,
  resolveMergedBuildWindow,
  type BuildPage,
  type BuildPageCursor,
  type BuildPageFilters,
  type BuildPageOptions,
  type ChangedBuilds,
  type ChangedBuildsOptions,
  type MergedBuild,
  type MergedBuildPage,
  type MergedBuildPageOptions,
  type MergedBuildWindow,
} from '@defrex/autobuild/store-adapter'
import {
  applyOptimizationMaintenance,
  planOptimizationMaintenance,
  resolveLandingQuery,
  resolveRelatedBuildQuery,
  resolveSlotIdle,
  resolveWorkBuildQuery,
  workBuildFromRow,
  type LandingEntry,
  type LandingQuery,
  type RelatedBuild,
  type RelatedBuildQuery,
  type SlotIdleVerdict,
  type WorkBuild,
  type WorkBuildQuery,
  type WorkBuildRow,
} from '@defrex/autobuild/store-adapter'
import {
  READINESS_SQL,
  LANDING_REVISION_SQL,
  landingFromRow,
  landingsQuery,
  OPTIMIZATION_GAP_SQL,
  relatedBuildsQuery,
  WAKE_FEED_SQL,
  workBuildsQuery,
} from './wake-index'
import {
  contentHash,
  humanActor,
  createBuildScopedStore,
  createSessionScopedStore,
  EVENT_WAIT_POLL_MS,
  normalizeOperator,
  pollingSubscribe,
  systemClock,
  toBytes,
  resolvePinnedAsset,
  validateCreatedEvent,
  prepareEventWrite as validateEventWrite,
  validateExpectedSeq,
  prepareRepositoryEventWrite as validateRepositoryEventWrite,
  validateSessionEventWrite,
  type AbEvent,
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
  type EventEnvelope,
  type EventType,
  type EventWrite,
  type NewBuildInput,
  type NewSessionInput,
  type RepositoryArtifact,
  type RepositoryArtifactMeta,
  type RepositoryEvent,
  type RepositoryEventEnvelope,
  type RepositoryEventType,
  type RepositoryEventWrite,
  type RepositoryRecord,
  type SessionArtifact,
  type SessionArtifactMeta,
  type SessionEvent,
  type SessionEventEnvelope,
  type SessionEventType,
  type SessionEventWrite,
  type SessionRecord,
  type SessionScopedStore,
  type SubscribeOptions,
  type Unsubscribe,
} from '@defrex/autobuild/store-adapter'
import type {
  StreamChunk,
  StreamOutcome,
  StreamPart,
  StreamRead,
  StreamRecord,
  StreamScope,
} from '@defrex/autobuild/store-adapter'
import {
  assembleUIMessageDocument,
  readEventsWithWait,
  readStreamWithWait,
  serializedBatchSize,
  STREAM_BATCH_MAX_BYTES,
  STREAM_FORMAT,
  StreamBatchTooLargeError,
  StreamClosedError,
  streamArtifactInput,
  validateStreamParts,
} from '@defrex/autobuild/store-adapter'
import {
  DEFAULT_ARTIFACT_RETENTION_MAX_REVISIONS,
  isRetentionManagedKind,
  revisionsToPrune,
} from '@defrex/autobuild/store-adapter'
import {
  REPOSITORY_STATE_EVENT_TYPES,
  REPOSITORY_LATEST_EVENT_TYPES,
  readRepoStateEventsWithAnchorRecheck,
} from '@defrex/autobuild/store-adapter'
import {
  DEFAULT_TICKET_ASSET_LIMITS,
  loadTicketAsset,
  storeTicketAssetBlobs,
  summarizeTicketAsset,
  validateTicketAssetInput,
  type TicketAsset,
  type TicketAssetEntry,
  type TicketAssetInput,
  type TicketAssetLimits,
  type TicketAssetMeta,
  type TicketAssetSummary,
} from '@defrex/autobuild/store-adapter'
import type { ReducerSnapshot, SnapshotScope } from '@defrex/autobuild/store-adapter'
import { assertSchema } from './schema'
import { PlanRetryRunner, type Exec, type Row } from './retry'

/**
 * A filtered page's candidate statement: one backward range scan of the
 * `build_listing_facts` index for the filter class and order, at most `limit`
 * entries, joined to `builds` by primary key.
 *
 * The class index leads with the class's columns (`merged`, then `node`), and
 * the statement both bounds and orders by the row `(class columns, key,
 * slug)` instead of testing the columns for equality. The planner therefore
 * sees no constant to drop from the order, and every other index would need a
 * full sort to produce it, so no plan can walk a wider index and discard
 * non-matching rows, however the classes are distributed over time. The lower
 * bound is `activeSince` or `-infinity`; the upper bound is the cursor or
 * `infinity`. The cursor keeps the ordering column's exact text.
 */
export function filteredBuildPageQuery(
  repo: string,
  limit: number,
  filters: BuildPageFilters,
  cursor?: BuildPageCursor,
): { sql: string; params: (string | number)[] } {
  const column = buildPageOrder(filters) === 'updated' ? 'updated_at' : 'created_at'
  const classColumns: string[] = []
  const classValues: string[] = []
  if (filters.outcome === 'merged') {
    classColumns.push('f.merged')
    classValues.push('true')
  }
  if (filters.kind !== undefined) {
    classColumns.push('f.node')
    classValues.push(String(filters.kind === 'node'))
  }
  const key = [...classColumns, `f.${column}`, 'f.slug'].join(', ')
  const bound = (at: string, slug: string) => [...classValues, at, slug].join(', ')
  return {
    sql: `SELECT b.*, f.${column}::text AS cursor_at, f.${column} AS page_key
      FROM build_listing_facts f JOIN builds b ON b.slug = f.slug
      WHERE f.repo = $1 AND (${key}) < (${bound('$2::timestamptz', '$3')})
        AND (${key}) >= (${bound('$5::timestamptz', "''")})
      ORDER BY ${[...classColumns, `f.${column}`, 'f.slug'].map((name) => `${name} DESC`).join(', ')}
      LIMIT $4`,
    params: [
      repo,
      cursor?.at ?? 'infinity',
      cursor?.slug ?? '',
      limit,
      filters.activeSince ?? '-infinity',
    ],
  }
}

/**
 * A merged page's candidate statement: one backward range scan of the partial
 * `build_listing_merged_at` index from the cursor key, else `(until, '')`,
 * else `infinity`, down to `since` or `-infinity`; at most `limit` entries
 * joined to `builds` by primary key. It reads no event and no reduced value.
 * The cursor keeps `merged_at`'s exact text.
 */
export function mergedBuildPageQuery(
  repo: string,
  limit: number,
  window: MergedBuildWindow,
  cursor?: BuildPageCursor,
): { sql: string; params: (string | number)[] } {
  return {
    sql: `SELECT b.*, f.merged_at::text AS cursor_at, f.merged_at AS page_key,
        f.node AS listing_node, f.pr_number AS listing_pr_number, f.pr_url AS listing_pr_url,
        f.target AS listing_target
      FROM build_listing_facts f JOIN builds b ON b.slug = f.slug
      WHERE f.repo = $1 AND f.merged_at IS NOT NULL
        AND (f.merged_at, f.slug) < ($2::timestamptz, $3)
        AND f.merged_at >= $5::timestamptz
      ORDER BY f.merged_at DESC, f.slug DESC
      LIMIT $4`,
    params: [
      repo,
      cursor?.at ?? window.until ?? 'infinity',
      cursor?.slug ?? '',
      limit,
      window.since ?? '-infinity',
    ],
  }
}

/** `timestamptz::text` under the ISO DateStyle, the page cursor's sort key. */
const POSTGRES_TIMESTAMP_TEXT =
  /^\d{4,}-\d{2}-\d{2}[ T]\d{2}:\d{2}:\d{2}(\.\d{1,6})?([+-]\d{2}(:?\d{2}){0,2}|Z)?( BC)?$/

// The held-read poll cadence for event waits — a re-export of the canonical
// core constant (AUT-388), not a second definition. See core
// `store/streams/wait.ts` for the budget's semantics and the AUT-334
// rationale for why the bound is nominal rather than hard.
export { EVENT_WAIT_POLL_MS }

// ── Cached-plan invalidation retry (AUT-396) ─────────────────────────
// After a migration adds a column, pooled connections hold cached plans for
// statements returning `*` from that table, and the next execution on each
// stale plan fails with SQLSTATE 0A000 ("cached plan must not change result
// type") — and keeps failing, because Bun reuses named prepared statements
// keyed by query text and never rebuilds a rejected plan. Every store read
// and write path therefore executes through the `run`/`tx` runners below,
// which pin one pooled connection and retry the whole operation exactly once
// on a plan-change error. The retry re-prepares every statement the body
// executes under freshly minted marked variants — a migration can have
// poisoned any `*`-returning plan the body touches, not only the statement
// that failed first — and the variants are memoized per statement text:
// after the first failure, later executions skip the poisoned plans
// entirely, so a migration costs one failed execution per connection per
// statement and a bounded number of extra prepared statements — not one per
// operation. Every
// `SELECT *` (and `RETURNING *` — none exist today) on the
// migration-extendable tables — `streams`, `sessions`, `builds`, and every
// other store table — is kept under that same-connection retry rather than
// replaced by explicit column lists, which would cover only the tables named
// today and drift with the schema. See `./retry` for the Bun/PostgreSQL
// mechanics.

interface PreparedArtifact {
  bytes?: Uint8Array
  kind: string
  blobRef: string
  metadata: Record<string, unknown>
}

const iso = (value: unknown): string =>
  value instanceof Date ? value.toISOString() : new Date(String(value)).toISOString()
const num = (value: unknown): number => Number(value)
const json = <T>(value: unknown): T => (typeof value === 'string' ? JSON.parse(value) : value) as T

export interface PostgresBuildStoreOptions {
  sql: SQL
  blobs: BlobStore
  clock?: Clock
  /** Artifact retention (store/retention.ts): how many newest revisions of
   * each retention-managed dispatcher kind survive. Default 200. */
  retention?: { maxRevisions?: number }
}

export class PostgresBuildStore implements BuildStore {
  readonly catalogIdentity = READ_CATALOG_IDENTITY
  readonly networkReads = true
  readonly blobs: BlobStore
  private readonly clock: Clock
  private readonly maxRevisions: number

  constructor(
    private readonly sql: SQL,
    options: Omit<PostgresBuildStoreOptions, 'sql'>,
  ) {
    this.blobs = options.blobs
    this.clock = options.clock ?? systemClock
    this.maxRevisions = options.retention?.maxRevisions ?? DEFAULT_ARTIFACT_RETENTION_MAX_REVISIONS
  }

  /** The shared plan-retry mechanics (`./retry`): one runner per pool owner,
   * so its memoized markers are namespaced to this store instance (see
   * `./retry` for why the memo and the per-instance namespace exist). */
  private readonly retry = new PlanRetryRunner()

  /** Run a non-transactional operation on one pinned pooled connection,
   * retrying it exactly once — same connection, statements freshly prepared —
   * when a cached plan fails to revalidate (AUT-396). A run body must not
   * call a public store method: reserving inside a reservation yields a
   * brand-new connection instead of the pinned one — and must execute its
   * statements sequentially, for failure attribution. See `./retry`. */
  private async run<T>(body: (q: Exec) => Promise<T>): Promise<T> {
    return this.retry.run(this.sql, body)
  }

  /** Run a transactional operation on one pinned pooled connection, retrying
   * the whole body exactly once on a plan-change error: the failed attempt
   * rolls back, and the body re-runs in a fresh transaction on the same
   * connection with freshly prepared statements (AUT-396). See `./retry`. */
  private async tx<T>(body: (q: Exec) => Promise<T>): Promise<T> {
    return this.retry.tx(this.sql, body)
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

  private record(row: Row): BuildRecord {
    return {
      slug: String(row.slug),
      repo: String(row.repo),
      ...(row.ticket ? { ticket: json(row.ticket) } : {}),
      ...(row.branch ? { branch: String(row.branch) } : {}),
      ...(row.repo_origin ? { repoOrigin: String(row.repo_origin) } : {}),
      createdAt: iso(row.created_at),
      updatedAt: iso(row.updated_at),
      ...(row.heartbeat_at ? { heartbeatAt: iso(row.heartbeat_at) } : {}),
      ...(row.lease_holder && row.lease_expires_at
        ? {
            lease: {
              holder: String(row.lease_holder),
              expiresAt: iso(row.lease_expires_at),
            },
          }
        : {}),
    }
  }

  private repoRecord(row: Row): RepositoryRecord {
    return {
      ...(row.tick ? { tick: structuredClone(row.tick) as RepoTickObservation } : {}),
      repo: String(row.repo),
      createdAt: iso(row.created_at),
      updatedAt: iso(row.updated_at),
      ...(row.heartbeat_at ? { heartbeatAt: iso(row.heartbeat_at) } : {}),
      ...(row.lease_holder && row.lease_expires_at
        ? {
            lease: {
              holder: String(row.lease_holder),
              expiresAt: iso(row.lease_expires_at),
            },
          }
        : {}),
    }
  }

  private async lockBuild(q: Exec, slug: string): Promise<Row> {
    const rows: Row[] = await q`SELECT * FROM builds WHERE slug = ${slug} FOR UPDATE`
    const row = rows[0]
    if (!row) throw new Error(`unknown build "${slug}"`)
    return row
  }

  private async lockRepo(q: Exec, repo: string): Promise<Row> {
    const rows: Row[] = await q`SELECT * FROM repo_streams WHERE repo = ${repo} FOR UPDATE`
    const row = rows[0]
    if (!row) throw new Error(`unknown repo "${repo}"`)
    return row
  }

  async createBuild(input: NewBuildInput): Promise<BuildRecord> {
    const created = validateCreatedEvent(input)
    const ts = this.now()
    return this.tx(async (q) => {
      const inserted: Row[] = await q`INSERT INTO builds
        (slug, repo, ticket, branch, repo_origin, created_at, updated_at)
        VALUES (${input.slug}, ${input.repo}, ${input.ticket ?? null}, ${input.branch ?? null}, ${input.repoOrigin ?? null}, ${ts}, ${ts})
        ON CONFLICT (slug) DO NOTHING RETURNING slug`
      const row = await this.lockBuild(q, input.slug)
      if (!inserted[0]) throw new Error(`build "${input.slug}" already exists`)
      if (created === undefined) return this.currentRecord(q, row)
      await this.appendLocked(q, input.slug, created, true)
      return this.currentRecord(q, await this.lockBuild(q, input.slug))
    })
  }

  /** Current ticket identity is a read projection; event/artifact bytes remain historical. */
  private async currentRecord(q: Exec, row: Row): Promise<BuildRecord> {
    const record = this.record(row)
    if (record.ticket?.source !== 'hosted') return record
    const ticket = await this.hostedTicketRow(q, record.repo, record.ticket.id)
    const id = ticket?.readable_id
    return id ? { ...record, ticket: { ...record.ticket, id: String(id) } } : record
  }

  async getBuild(slug: string): Promise<BuildRecord | null> {
    return this.run(async (q) => {
      const rows: Row[] = await q`SELECT * FROM builds WHERE slug = ${slug}`
      return rows[0] ? this.currentRecord(q, rows[0]) : null
    })
  }

  async listBuilds(): Promise<BuildRecord[]> {
    return this.listBuildRecords()
  }

  async getRepoChangePosition(repo: string): Promise<string> {
    return this.run((q) => this.changePositionOn(q, repo))
  }

  private async changePositionOn(q: Exec, repo: string): Promise<string> {
    const rows: Row[] =
      await q`SELECT position::text AS position FROM repo_change_positions WHERE repo = ${repo}`
    return rows[0] ? String(rows[0].position) : '0'
  }

  async listBuildsForRepo(repo: string): Promise<BuildRecord[]> {
    return this.listBuildRecords(repo)
  }

  async listOpenBuilds(repo: string): Promise<OpenBuild[]> {
    // A missing open_builds table (a server running before its migration)
    // fails the read; it is never answered by listing every build.
    const records = await this.listBuildRecords(repo, true)
    const digests = await readPersistedBuildDigests(this, repo, records)
    return records.map((record) => ({
      record,
      digest: digests.get(record.slug)!,
    }))
  }

  async listBuildsChangedSince(
    repo: string,
    position: string,
    opts?: ChangedBuildsOptions,
  ): Promise<ChangedBuilds> {
    parseChangePosition(position)
    if (!opts?.wake) return this.run((q) => this.changedBuildsOn(q, repo, position))
    return this.run(async (q) => {
      const rows: Row[] = await q.unsafe(WAKE_FEED_SQL, [repo, position])
      return {
        position: String(rows[0]?.head ?? '0'),
        builds: rows.flatMap((row) =>
          row.slug === null || row.slug === undefined
            ? []
            : [{ slug: String(row.slug), position: String(row.position) }],
        ),
      }
    })
  }

  async getRepoWakeHead(repo: string): Promise<string> {
    return this.run(async (q) => {
      const rows: Row[] =
        await q`SELECT position::text AS position FROM repo_wake_positions WHERE repo = ${repo}`
      return rows[0] ? String(rows[0].position) : '0'
    })
  }

  async listWorkBuilds(repo: string, query?: WorkBuildQuery): Promise<WorkBuild[]> {
    const { sql: text, params } = workBuildsQuery(repo, resolveWorkBuildQuery(query))
    return this.run(async (q) => {
      const rows = (await q.unsafe(text, params)) as unknown as WorkBuildRow[]
      return rows.flatMap((row) => workBuildFromRow(row) ?? [])
    })
  }

  async listRelatedBuilds(repo: string, query: RelatedBuildQuery): Promise<RelatedBuild[]> {
    const { sql: text, params } = relatedBuildsQuery(repo, resolveRelatedBuildQuery(query))
    return this.run(async (q) =>
      ((await q.unsafe(text, params)) as { slug: string }[]).map((row) => ({ slug: row.slug })),
    )
  }

  async listLandings(repo: string, query: LandingQuery): Promise<LandingEntry[]> {
    const { sql: text, params } = landingsQuery(repo, resolveLandingQuery(query))
    return this.run(async (q) =>
      (
        (await q.unsafe(text, params)) as { slug: string; sha: string; contribution: unknown }[]
      ).map(landingFromRow),
    )
  }

  async getRepoReadiness(repo: string) {
    return this.run(async (q) => {
      const rows = (await q.unsafe(READINESS_SQL, [repo])) as { head: string; ever_node: boolean }[]
      return { head: rows[0]?.head ?? '0', everNode: rows[0]?.ever_node ?? false }
    })
  }

  async getRepoLandingRevision(repo: string): Promise<string> {
    return this.run(async (q) => {
      const rows = (await q.unsafe(LANDING_REVISION_SQL, [repo])) as { revision: string }[]
      return rows[0] ? String(rows[0].revision) : '0'
    })
  }

  async recordSlotIdle(repo: string, slug: string, verdict: SlotIdleVerdict): Promise<boolean> {
    const { position, rules } = resolveSlotIdle(verdict)
    return this.tx(async (tx) => {
      // Every event write, from any binary, locks this facts row in its first
      // trigger before it moves the build's change position (see
      // `wake-index.ts`). Holding it, no write can move the position, and an
      // in-flight one has committed, so the position read below is current.
      // This takes only that one lock, in the writers' order: no deadlock.
      const [facts] = (await tx`SELECT is_open FROM build_dispatch_facts
        WHERE slug = ${slug} AND repo = ${repo} FOR UPDATE`) as { is_open: boolean }[]
      if (!facts?.is_open) return false
      const [current] = (await tx`SELECT position::text AS position FROM build_change_positions
        WHERE slug = ${slug}`) as { position: string }[]
      if (current?.position !== position) return false
      await tx`UPDATE build_dispatch_facts SET slot_idle_rules = ${rules} WHERE slug = ${slug}`
      return true
    })
  }

  /** The feed query; shared by the public method and the rollup advance, which
   * runs it on its own transaction. */
  private async changedBuildsOn(q: Exec, repo: string, position: string): Promise<ChangedBuilds> {
    // One statement, so the head and the changed rows share a snapshot.
    const rows: Row[] = await q`SELECT h.head, c.slug, c.position::text AS position
      FROM (SELECT COALESCE((SELECT position FROM repo_change_positions WHERE repo = ${repo}), 0)::text AS head) h
      LEFT JOIN build_change_positions c ON c.repo = ${repo} AND c.position > ${position}::bigint
      ORDER BY c.position`
    return {
      position: String(rows[0]?.head ?? '0'),
      builds: rows.flatMap((row) =>
        row.slug === null || row.slug === undefined
          ? []
          : [{ slug: String(row.slug), position: String(row.position) }],
      ),
    }
  }

  async listBuildsPage(repo: string, opts: BuildPageOptions = {}): Promise<BuildPage> {
    const limit = resolveBuildPageLimit(opts.limit)
    const filters = resolveBuildPageFilters(opts)
    const cursor =
      opts.cursor === undefined
        ? undefined
        : requireBuildPageCursorOrder(decodeBuildPageCursor(opts.cursor), filters)
    if (cursor && !POSTGRES_TIMESTAMP_TEXT.test(cursor.at))
      throw new BuildFeedValidationError('malformed build page cursor')
    if (hasBuildPageFilters(filters))
      return this.listFilteredBuildsPage(repo, limit, filters, cursor)
    // The first page starts below every real key, so both pages are one
    // backward range scan of builds_repo_created_slug, limit + 1 rows; the
    // extra row decides `next`. The cursor keeps created_at's exact text, so
    // microsecond rows neither repeat nor drop.
    const at = cursor?.at ?? 'infinity'
    const after = cursor?.slug ?? ''
    return this.run(async (q) => {
      const rows: Row[] = !(await this.hasReadableTicketSchema(q))
        ? await q`SELECT *, created_at::text AS cursor_at FROM builds
          WHERE repo = ${repo} AND (created_at, slug) < (${at}::timestamptz, ${after})
          ORDER BY created_at DESC, slug DESC LIMIT ${limit + 1}`
        : await q`SELECT b.*, b.created_at::text AS cursor_at, t.readable_id AS projected_ticket_id
          FROM (
            SELECT * FROM builds
            WHERE repo = ${repo} AND (created_at, slug) < (${at}::timestamptz, ${after})
            ORDER BY created_at DESC, slug DESC LIMIT ${limit + 1}
          ) b
          LEFT JOIN LATERAL (
            SELECT readable_id FROM ab_tickets
            WHERE b.ticket->>'source' = 'hosted' AND repo = b.repo
              AND (id = b.ticket->>'id' OR lower(readable_id) = lower(b.ticket->>'id'))
            LIMIT 1
          ) t ON true
          ORDER BY b.created_at DESC, b.slug DESC`
      const page = rows.slice(0, limit)
      const last = page.at(-1)
      return {
        builds: page.map((row) => this.projectedRecord(row)),
        next:
          rows.length > limit && last
            ? encodeBuildPageCursor({
                order: 'created',
                at: String(last.cursor_at),
                slug: String(last.slug),
              })
            : null,
      }
    })
  }

  private async listFilteredBuildsPage(
    repo: string,
    limit: number,
    filters: BuildPageFilters,
    cursor: BuildPageCursor | undefined,
  ): Promise<BuildPage> {
    const order = buildPageOrder(filters)
    const { sql: candidates, params } = filteredBuildPageQuery(repo, limit + 1, filters, cursor)
    return this.run(async (q) => {
      const rows: Row[] = !(await this.hasReadableTicketSchema(q))
        ? await q.unsafe(candidates, params)
        : await q.unsafe(
            `SELECT p.*, t.readable_id AS projected_ticket_id FROM (${candidates}) p
            LEFT JOIN LATERAL (
              SELECT readable_id FROM ab_tickets
              WHERE p.ticket->>'source' = 'hosted' AND repo = p.repo
                AND (id = p.ticket->>'id' OR lower(readable_id) = lower(p.ticket->>'id'))
              LIMIT 1
            ) t ON true
            ORDER BY p.page_key DESC, p.slug DESC`,
            params,
          )
      const page = rows.slice(0, limit)
      const last = page.at(-1)
      return {
        builds: page.map((row) => this.projectedRecord(row)),
        next:
          rows.length > limit && last
            ? encodeBuildPageCursor({
                order,
                at: String(last.cursor_at),
                slug: String(last.slug),
              })
            : null,
      }
    })
  }

  async listMergedBuildsPage(
    repo: string,
    opts: MergedBuildPageOptions = {},
  ): Promise<MergedBuildPage> {
    const limit = resolveBuildPageLimit(opts.limit)
    const window = resolveMergedBuildWindow(opts)
    const cursor = opts.cursor === undefined ? undefined : requireMergedCursor(opts.cursor)
    if (cursor && !POSTGRES_TIMESTAMP_TEXT.test(cursor.at))
      throw new BuildFeedValidationError('malformed build page cursor')
    const { sql: candidates, params } = mergedBuildPageQuery(repo, limit + 1, window, cursor)
    return this.run(async (q) => {
      const rows: Row[] = !(await this.hasReadableTicketSchema(q))
        ? await q.unsafe(candidates, params)
        : await q.unsafe(
            `SELECT p.*, t.readable_id AS projected_ticket_id FROM (${candidates}) p
            LEFT JOIN LATERAL (
              SELECT readable_id FROM ab_tickets
              WHERE p.ticket->>'source' = 'hosted' AND repo = p.repo
                AND (id = p.ticket->>'id' OR lower(readable_id) = lower(p.ticket->>'id'))
              LIMIT 1
            ) t ON true
            ORDER BY p.page_key DESC, p.slug DESC`,
            params,
          )
      const page = rows.slice(0, limit)
      const last = page.at(-1)
      return {
        builds: page.map((row): MergedBuild => {
          const target = parseListingTarget(row.listing_target)
          return {
            record: this.projectedRecord(row),
            mergedAt: iso(row.page_key),
            kind: row.listing_node ? 'node' : 'leaf',
            ...(row.listing_pr_number !== null &&
            row.listing_pr_number !== undefined &&
            row.listing_pr_url !== null &&
            row.listing_pr_url !== undefined
              ? {
                  pr: {
                    number: Number(row.listing_pr_number),
                    url: String(row.listing_pr_url),
                  },
                }
              : {}),
            ...(target ? { target } : {}),
          }
        }),
        next:
          rows.length > limit && last
            ? encodeBuildPageCursor({
                order: 'merged',
                at: String(last.cursor_at),
                slug: String(last.slug),
              })
            : null,
      }
    })
  }

  private async listBuildRecords(repo?: string, open = false): Promise<BuildRecord[]> {
    return this.run(async (q) => {
      if (!(await this.hasReadableTicketSchema(q))) {
        const rows: Row[] =
          repo === undefined
            ? await q`SELECT * FROM builds ORDER BY created_at, slug`
            : open
              ? await q`SELECT b.* FROM open_builds o JOIN builds b ON b.slug = o.slug
          WHERE o.repo = ${repo} ORDER BY b.created_at, b.slug`
              : await q`SELECT * FROM builds WHERE repo = ${repo} ORDER BY created_at, slug`
        return rows.map((row) => this.record(row))
      }
      const rows: Row[] = open
        ? await q`SELECT b.*, t.readable_id AS projected_ticket_id
        FROM (SELECT bb.* FROM open_builds o JOIN builds bb ON bb.slug = o.slug
          WHERE o.repo = ${repo}) b
        LEFT JOIN LATERAL (
          SELECT readable_id FROM ab_tickets
          WHERE b.ticket->>'source' = 'hosted' AND repo = b.repo
            AND (id = b.ticket->>'id' OR lower(readable_id) = lower(b.ticket->>'id'))
          LIMIT 1
        ) t ON true
        ORDER BY b.created_at, b.slug`
        : repo === undefined
          ? await q`SELECT b.*, t.readable_id AS projected_ticket_id FROM builds b
        LEFT JOIN LATERAL (
          SELECT readable_id FROM ab_tickets
          WHERE b.ticket->>'source' = 'hosted' AND repo = b.repo
            AND (id = b.ticket->>'id' OR lower(readable_id) = lower(b.ticket->>'id'))
          LIMIT 1
        ) t ON true
        ORDER BY b.created_at, b.slug`
          : await q`SELECT b.*, t.readable_id AS projected_ticket_id
        FROM (SELECT * FROM builds WHERE repo = ${repo}) b
        LEFT JOIN LATERAL (
          SELECT readable_id FROM ab_tickets
          WHERE b.ticket->>'source' = 'hosted' AND repo = b.repo
            AND (id = b.ticket->>'id' OR lower(readable_id) = lower(b.ticket->>'id'))
          LIMIT 1
        ) t ON true
        ORDER BY b.created_at, b.slug`
      return rows.map((row) => this.projectedRecord(row))
    })
  }

  /** A listing row's record with its current readable ticket id, when the
   * lateral projection found one. */
  private projectedRecord(row: Row): BuildRecord {
    const record = this.record(row)
    return record.ticket && row.projected_ticket_id
      ? {
          ...record,
          ticket: { ...record.ticket, id: String(row.projected_ticket_id) },
        }
      : record
  }

  async getNodeRewrite(slug: string, previous?: string, beforePrevious?: string) {
    if (!(await this.getBuild(slug))) throw new Error(`unknown build "${slug}"`)
    const rows: Row[] = await this.run((q) =>
      beforePrevious !== undefined
        ? q`SELECT payload FROM events WHERE type = 'node.rewritten'
          AND build = ${slug} AND seq < (
            SELECT seq FROM events WHERE type = 'node.rewritten' AND build = ${slug}
              AND payload->>'previous' = ${beforePrevious} ORDER BY seq DESC LIMIT 1
          ) ORDER BY seq DESC LIMIT 1`
        : previous === undefined
          ? q`SELECT payload FROM events WHERE type = 'node.rewritten'
          AND build = ${slug} ORDER BY seq DESC LIMIT 1`
          : q`SELECT payload FROM events WHERE type = 'node.rewritten'
          AND build = ${slug} AND payload->>'previous' = ${previous}
          ORDER BY seq DESC LIMIT 1`,
    )
    return rows[0]
      ? (json(rows[0].payload) as Extract<
          import('@defrex/autobuild/plugin-sdk').AbEvent,
          { type: 'node.rewritten' }
        >['payload'])
      : null
  }

  async getRepoBuildDigests(repo: string): Promise<Map<string, BuildDigest>> {
    const records = await this.run(async (q) => {
      const rows: Row[] =
        await q`SELECT * FROM builds WHERE repo = ${repo} ORDER BY created_at, slug`
      return rows.map((row) => this.record(row))
    })
    return readPersistedBuildDigests(this, repo, records)
  }

  private async appendLocked(
    q: Exec,
    slug: string,
    event: EventWrite,
    alreadyLocked = false,
  ): Promise<EventEnvelope> {
    if (!alreadyLocked) await this.lockBuild(q, slug)
    const tails: Row[] =
      await q`SELECT COALESCE(MAX(seq), 0) AS seq FROM events WHERE build = ${slug}`
    const seq = num(tails[0]?.seq) + 1
    const ts = this.now()
    await q`INSERT INTO events (build, seq, ts, actor, type, payload, compatibility)
      VALUES (${slug}, ${seq}, ${ts}, ${event.actor}, ${event.type}, ${event.payload}, ${event.compatibility ?? null})`
    await q`UPDATE builds SET updated_at = ${ts} WHERE slug = ${slug}`
    await this.maintainOptimization(q, {
      build: slug,
      seq,
      ts,
      actor: event.actor,
      type: event.type,
      payload: event.payload,
    } as AbEvent)
    return {
      build: slug,
      seq,
      ts,
      actor: event.actor,
      type: event.type,
      payload: event.payload,
      compatibility: event.compatibility,
    }
  }

  /**
   * Keep a node's persisted optimization state current inside the append
   * transaction (SPEC §7.2). The build row is already locked, so the facts
   * row is read and written in the builds → facts lock order: one
   * primary-key read, and for a node whose state is behind, one read of
   * exactly the missing fold-type rows.
   */
  private async maintainOptimization(q: Exec, appended: AbEvent): Promise<void> {
    const rows: Row[] = await q`SELECT node, optimization_state AS state,
      optimization_version AS version,
      optimization_written_through AS written_through,
      optimization_folded_through AS folded_through
      FROM build_dispatch_facts WHERE slug = ${appended.build}`
    const row = rows[0]
    const nullable = (value: unknown) => (value === null || value === undefined ? null : num(value))
    const facts = row && {
      node: row.node === true,
      state: row.state,
      version: nullable(row.version),
      writtenThrough: nullable(row.written_through),
      foldedThrough: nullable(row.folded_through),
    }
    const plan = planOptimizationMaintenance(facts, appended)
    if (!plan.fold) return
    const gap: Row[] = await q.unsafe(OPTIMIZATION_GAP_SQL, [
      appended.build,
      plan.afterSeq,
      plan.beforeSeq,
    ])
    const update = applyOptimizationMaintenance(
      plan,
      gap.map(
        (event) =>
          ({
            build: appended.build,
            seq: num(event.seq),
            ts: iso(event.ts),
            actor: json(event.actor),
            type: String(event.type),
            payload: json(event.payload),
          }) as AbEvent,
      ),
      structuredClone(appended),
      facts!.writtenThrough,
    )
    await q`UPDATE build_dispatch_facts SET optimization_state = ${update.state},
      optimization_version = ${update.version},
      optimization_folded_through = ${update.foldedThrough},
      optimization_due = ${update.due}
      WHERE slug = ${appended.build}`
  }

  async append<T extends EventType>(slug: string, event: EventWrite<T>): Promise<EventEnvelope<T>> {
    const validated = validateEventWrite(event)
    return (await this.tx((q) => this.appendLocked(q, slug, validated))) as EventEnvelope<T>
  }

  async appendIfCurrent<T extends EventType>(
    slug: string,
    expectedSeq: number,
    event: EventWrite<T>,
  ): Promise<EventEnvelope<T> | null> {
    validateExpectedSeq(expectedSeq)
    const validated = validateEventWrite(event)
    return this.tx(async (q) => {
      await this.lockBuild(q, slug)
      const tails: Row[] =
        await q`SELECT COALESCE(MAX(seq), 0) AS seq FROM events WHERE build = ${slug}`
      if (num(tails[0]?.seq) !== expectedSeq) return null
      return (await this.appendLocked(q, slug, validated, true)) as EventEnvelope<T>
    })
  }

  private async prepare(artifact: ArtifactInput, repo: string): Promise<PreparedArtifact> {
    if (!artifact.kind) throw new Error('artifact kind is required')
    const bytes = toBytes(artifact.content)
    const blobRef = contentHash(bytes)
    await this.reserveBlobs(repo, [blobRef])
    return {
      bytes,
      kind: artifact.kind,
      blobRef,
      metadata: structuredClone(artifact.metadata ?? {}),
    }
  }

  private async reserveBlobs(repo: string, refs: readonly string[]): Promise<void> {
    const context = hostedProjectContext()
    if (context) {
      const generation = context.get(repo)
      if (!generation) throw new Error('project not registered')
      await reserveProjectBlobs(this.sql, { repo, generation }, refs)
    } else {
      await this.sql.begin(async (tx) => {
        await tx`SELECT pg_advisory_xact_lock_shared(${PROJECT_BLOB_LOCK})`
        for (const ref of new Set(refs))
          await tx`INSERT INTO project_blob_ownership (repo,blob_ref) VALUES (${repo},${ref}) ON CONFLICT DO NOTHING`
      })
    }
  }

  private async artifactRepo(kind: 'build' | 'session', id: string): Promise<string> {
    return this.run(async (q) => {
      const rows =
        kind === 'build'
          ? await q`SELECT repo FROM builds WHERE slug = ${id}`
          : await q`SELECT repo FROM sessions WHERE id = ${id}`
      if (!rows[0]) throw new Error(`unknown ${kind} "${id}"`)
      return String(rows[0].repo)
    })
  }

  private async uploadPrepared(q: Exec, artifact: PreparedArtifact): Promise<void> {
    if (!artifact.bytes) return
    await q`SELECT pg_advisory_xact_lock_shared(${PROJECT_BLOB_LOCK})`
    await this.blobs.put(artifact.blobRef, artifact.bytes)
  }

  private async depositBuildLocked(
    q: Exec,
    slug: string,
    artifact: PreparedArtifact,
    lockedKinds: Map<string, number>,
    opts: { prune?: boolean } = { prune: true },
  ): Promise<ArtifactMeta> {
    await this.uploadPrepared(q, artifact)
    let revision = lockedKinds.get(artifact.kind)
    if (revision === undefined) {
      const tails: Row[] = await q`SELECT COALESCE(MAX(revision), -1) AS revision
        FROM artifacts WHERE build = ${slug} AND kind = ${artifact.kind}`
      revision = num(tails[0]?.revision) + 1
    }
    lockedKinds.set(artifact.kind, revision + 1)
    const createdAt = this.now()
    await q`INSERT INTO artifacts (build, kind, revision, blob_ref, metadata, created_at)
      VALUES (${slug}, ${artifact.kind}, ${revision}, ${artifact.blobRef}, ${artifact.metadata}, ${createdAt})`
    if (opts.prune) await this.pruneBuildLocked(q, slug, artifact.kind)
    await q`UPDATE builds SET updated_at = ${createdAt} WHERE slug = ${slug}`
    return {
      build: slug,
      kind: artifact.kind,
      revision,
      blobRef: artifact.blobRef,
      metadata: artifact.metadata,
      createdAt,
    }
  }

  /** Deposit-time retention (store/retention.ts), inside the same locked
   * transaction as the deposit: drop revisions past the bound for
   * retention-managed kinds. The pruned values are store-assigned nonnegative
   * integers (re-checked by `revisionsToPrune`), so the IN list expands
   * safely. Non-family kinds are never touched. */
  private async pruneBuildLocked(q: Exec, slug: string, kind: string): Promise<void> {
    if (!isRetentionManagedKind(kind)) return
    const rows: Row[] =
      await q`SELECT revision FROM artifacts WHERE build = ${slug} AND kind = ${kind}`
    const pruned = revisionsToPrune(
      rows.map((row) => num(row.revision)),
      this.maxRevisions,
    )
    if (pruned.length === 0) return
    await q.unsafe(
      `DELETE FROM artifacts WHERE build = $1 AND kind = $2 AND revision IN (${pruned.join(', ')})`,
      [slug, kind],
    )
  }

  private async pruneRepoLocked(q: Exec, repo: string, kind: string): Promise<void> {
    if (!isRetentionManagedKind(kind)) return
    const rows: Row[] =
      await q`SELECT revision FROM repo_artifacts WHERE repo = ${repo} AND kind = ${kind}`
    const pruned = revisionsToPrune(
      rows.map((row) => num(row.revision)),
      this.maxRevisions,
    )
    if (pruned.length === 0) return
    await q.unsafe(
      `DELETE FROM repo_artifacts WHERE repo = $1 AND kind = $2 AND revision IN (${pruned.join(', ')})`,
      [repo, kind],
    )
  }

  async appendWithArtifacts<T extends EventType>(
    slug: string,
    artifacts: ArtifactInput[],
    makeEvent: (deposited: ArtifactMeta[]) => EventWrite<T>,
  ): Promise<{ event: EventEnvelope<T>; artifacts: ArtifactMeta[] }> {
    const prepared: PreparedArtifact[] = []
    for (const artifact of artifacts)
      prepared.push(await this.prepare(artifact, await this.artifactRepo('build', slug)))
    return this.tx(async (q) => {
      await this.lockBuild(q, slug)
      // Ordering invariant (AUT-322): the batch event is validated BEFORE
      // any retention prune runs. Deposits land unpruned, validation gates
      // the whole batch, and only then does one prune per distinct batch
      // kind execute — still inside this locked transaction. A same-kind
      // batch whose prune scope covers a sibling therefore never deletes
      // that sibling before the batch's event is validated. Pruning once
      // per kind (not per deposit) is equivalent: `revisionsToPrune` is a
      // pure function of the full post-batch revision set.
      const revisions = new Map<string, number>()
      const deposited: ArtifactMeta[] = []
      for (const artifact of prepared) {
        deposited.push(
          await this.depositBuildLocked(q, slug, artifact, revisions, {
            prune: false,
          }),
        )
      }
      const validated = validateEventWrite(makeEvent(structuredClone(deposited)))
      for (const kind of new Set(deposited.map((meta) => meta.kind))) {
        await this.pruneBuildLocked(q, slug, kind)
      }
      const event = (await this.appendLocked(q, slug, validated, true)) as EventEnvelope<T>
      return { event, artifacts: deposited }
    })
  }

  async appendWithArtifactsIfCurrent<T extends EventType>(
    slug: string,
    expectedSeq: number,
    artifacts: ArtifactInput[],
    makeEvent: (deposited: ArtifactMeta[]) => EventWrite<T>,
  ): Promise<{ event: EventEnvelope<T>; artifacts: ArtifactMeta[] } | null> {
    validateExpectedSeq(expectedSeq)
    const prepared: PreparedArtifact[] = []
    for (const artifact of artifacts)
      prepared.push(await this.prepare(artifact, await this.artifactRepo('build', slug)))
    return this.tx(async (q) => {
      await this.lockBuild(q, slug)
      const tails: Row[] =
        await q`SELECT COALESCE(MAX(seq), 0) AS seq FROM events WHERE build = ${slug}`
      if (num(tails[0]?.seq) !== expectedSeq) return null
      // Ordering invariant (AUT-322): the batch event is validated BEFORE
      // any retention prune runs. Deposits land unpruned, validation gates
      // the whole batch, and only then does one prune per distinct batch
      // kind execute — still inside this locked transaction. A same-kind
      // batch whose prune scope covers a sibling therefore never deletes
      // that sibling before the batch's event is validated. Pruning once
      // per kind (not per deposit) is equivalent: `revisionsToPrune` is a
      // pure function of the full post-batch revision set.
      const revisions = new Map<string, number>()
      const deposited: ArtifactMeta[] = []
      for (const artifact of prepared) {
        deposited.push(
          await this.depositBuildLocked(q, slug, artifact, revisions, {
            prune: false,
          }),
        )
      }
      const validated = validateEventWrite(makeEvent(structuredClone(deposited)))
      for (const kind of new Set(deposited.map((meta) => meta.kind))) {
        await this.pruneBuildLocked(q, slug, kind)
      }
      const event = (await this.appendLocked(q, slug, validated, true)) as EventEnvelope<T>
      return { event, artifacts: deposited }
    })
  }

  async getEvents(
    slug: string,
    sinceSeq = 0,
    opts?: { waitSeconds?: number; signal?: AbortSignal },
  ): Promise<AbEvent[]> {
    const page = await this.getBuildEventPage(slug, sinceSeq, opts)
    if (page.hasMore) throw new IncompleteEventReadError(sinceSeq, page.cursor)
    return page.events
  }

  async putArtifact(slug: string, artifact: ArtifactInput): Promise<ArtifactMeta> {
    const prepared = await this.prepare(artifact, await this.artifactRepo('build', slug))
    return this.tx(async (q) => {
      await this.lockBuild(q, slug)
      return this.depositBuildLocked(q, slug, prepared, new Map())
    })
  }

  private artifactMeta(row: Row): ArtifactMeta {
    return {
      build: String(row.build),
      kind: String(row.kind),
      revision: num(row.revision),
      blobRef: String(row.blob_ref),
      metadata: json(row.metadata),
      createdAt: iso(row.created_at),
    }
  }

  async getArtifact(slug: string, kind: string, rev?: number): Promise<Artifact | null> {
    if (!(await this.getBuild(slug))) throw new Error(`unknown build "${slug}"`)
    const rows: Row[] = await this.run((q) =>
      rev === undefined
        ? q`SELECT * FROM artifacts WHERE build = ${slug} AND kind = ${kind} ORDER BY revision DESC LIMIT 1`
        : q`SELECT * FROM artifacts WHERE build = ${slug} AND kind = ${kind} AND revision = ${rev}`,
    )
    const row = rows[0]
    if (!row) return null
    const content = await this.blobs.get(String(row.blob_ref))
    return content ? { meta: this.artifactMeta(row), content } : null
  }

  async getLatestArtifactMeta(slug: string, kind: string): Promise<ArtifactMeta | null> {
    if (!(await this.getBuild(slug))) throw new Error(`unknown build "${slug}"`)
    // The (build, kind, revision) primary key supports this reverse LIMIT 1 scan.
    const rows: Row[] = await this.run(
      (q) =>
        q`SELECT build, kind, revision, blob_ref, metadata, created_at FROM artifacts
        WHERE build = ${slug} AND kind = ${kind} ORDER BY revision DESC LIMIT 1`,
    )
    return rows[0] ? this.artifactMeta(rows[0]) : null
  }

  async listArtifacts(slug: string, kind?: string): Promise<ArtifactMeta[]> {
    if (!(await this.getBuild(slug))) throw new Error(`unknown build "${slug}"`)
    const rows: Row[] = await this.run((q) =>
      kind === undefined
        ? q`SELECT * FROM artifacts WHERE build = ${slug} ORDER BY kind, revision`
        : q`SELECT * FROM artifacts WHERE build = ${slug} AND kind = ${kind} ORDER BY kind, revision`,
    )
    return rows.map((row) => this.artifactMeta(row))
  }

  private async claim(
    table: 'builds' | 'repo_streams',
    key: string,
    holder: string,
    ttlMs: number,
  ): Promise<boolean> {
    return this.tx(async (q) => {
      const row = table === 'builds' ? await this.lockBuild(q, key) : await this.lockRepo(q, key)
      const now = this.clock().getTime()
      const held =
        row.lease_holder &&
        row.lease_holder !== holder &&
        row.lease_expires_at &&
        Date.parse(iso(row.lease_expires_at)) > now
      if (held) return false
      const expires = new Date(now + ttlMs).toISOString()
      const nowIso = new Date(now).toISOString()
      if (table === 'builds')
        await q`UPDATE builds SET lease_holder=${holder}, lease_expires_at=${expires}, lease_ttl_ms=${ttlMs}, updated_at=${nowIso} WHERE slug=${key}`
      else
        await q`UPDATE repo_streams SET lease_holder=${holder}, lease_expires_at=${expires}, lease_ttl_ms=${ttlMs}, updated_at=${nowIso} WHERE repo=${key}`
      return true
    })
  }

  async claimNodeWriter(slug: string, holder: string, ttlMs: number): Promise<boolean> {
    return this.tx(async (q) => {
      const row = await this.lockBuild(q, slug)
      const now = this.clock().getTime()
      if (
        row.node_writer_holder &&
        row.node_writer_holder !== holder &&
        row.node_writer_expires_at &&
        Date.parse(iso(row.node_writer_expires_at)) > now
      )
        return false
      const expires = new Date(now + ttlMs).toISOString()
      await q`UPDATE builds SET node_writer_holder=${holder}, node_writer_expires_at=${expires}, node_writer_ttl_ms=${ttlMs}, updated_at=${new Date(now).toISOString()} WHERE slug=${slug}`
      return true
    })
  }
  async renewNodeWriter(slug: string, holder: string): Promise<boolean> {
    return this.tx(async (q) => {
      const row = await this.lockBuild(q, slug)
      const now = this.clock().getTime()
      if (
        row.node_writer_holder !== holder ||
        !row.node_writer_expires_at ||
        Date.parse(iso(row.node_writer_expires_at)) <= now
      )
        return false
      const expires = new Date(now + num(row.node_writer_ttl_ms)).toISOString()
      await q`UPDATE builds SET node_writer_expires_at=${expires}, updated_at=${new Date(now).toISOString()} WHERE slug=${slug}`
      return true
    })
  }
  async releaseNodeWriter(slug: string, holder: string): Promise<void> {
    await this.tx(async (q) => {
      await this.lockBuild(q, slug)
      await q`UPDATE builds SET node_writer_holder=NULL, node_writer_expires_at=NULL, node_writer_ttl_ms=NULL, updated_at=${this.now()} WHERE slug=${slug} AND node_writer_holder=${holder}`
    })
  }
  async claimLease(slug: string, holder: string, ttlMs: number): Promise<boolean> {
    return this.claim('builds', slug, holder, ttlMs)
  }
  async beginRepoTick(repo: string, holder: string): Promise<string | null> {
    return this.tx(async (q) => {
      const row = await this.lockRepo(q, repo)
      if (
        row.lease_holder !== holder ||
        !row.lease_expires_at ||
        Date.parse(iso(row.lease_expires_at)) <= this.clock().getTime()
      )
        return null
      const startedAt = this.now()
      const previous = row.tick as RepoTickObservation | undefined
      const tick: RepoTickObservation = {
        run: holder,
        open: { startedAt },
        ...(previous?.finished ? { finished: previous.finished } : {}),
      }
      await q`UPDATE repo_streams SET tick=${tick}, updated_at=${startedAt} WHERE repo=${repo}`
      return startedAt
    })
  }

  async finishRepoTick(
    repo: string,
    holder: string,
    completion: RepoTickCompletion,
    events: RepositoryEventWrite[],
  ): Promise<RepoTickFinish | null> {
    const validated = validateTickFinish(holder, completion, events)
    return this.tx(async (q) => {
      const row = await this.lockRepo(q, repo)
      if (
        row.lease_holder !== holder ||
        !row.lease_expires_at ||
        Date.parse(iso(row.lease_expires_at)) <= this.clock().getTime()
      )
        return null
      const previous = row.tick as RepoTickObservation | undefined
      if (previous?.run !== holder || !previous.open) throw new Error('no open repository tick')
      const completedAt = this.now()
      const envelopes: RepositoryEvent[] = []
      for (const event of validated)
        envelopes.push(
          (await this.appendRepoLocked(q, repo, event, true, completedAt)) as RepositoryEvent,
        )
      const observation: RepoTickObservation = {
        run: holder,
        finished: {
          ...completion,
          run: holder,
          startedAt: previous.open.startedAt,
          completedAt,
        },
      }
      await q`UPDATE repo_streams SET tick=${observation}, updated_at=${completedAt} WHERE repo=${repo}`
      return { observation, events: envelopes }
    })
  }

  async claimRepoLease(repo: string, holder: string, ttlMs: number): Promise<boolean> {
    return this.claim('repo_streams', repo, holder, ttlMs)
  }

  private async beat(
    table: 'builds' | 'repo_streams',
    key: string,
    holder: string,
  ): Promise<boolean> {
    return this.tx(async (q) => {
      const row = table === 'builds' ? await this.lockBuild(q, key) : await this.lockRepo(q, key)
      const now = this.clock().getTime()
      if (
        row.lease_holder !== holder ||
        !row.lease_expires_at ||
        Date.parse(iso(row.lease_expires_at)) <= now
      )
        return false
      const expires = new Date(now + num(row.lease_ttl_ms)).toISOString()
      const nowIso = new Date(now).toISOString()
      if (table === 'builds')
        await q`UPDATE builds SET lease_expires_at=${expires}, heartbeat_at=${nowIso}, updated_at=${nowIso} WHERE slug=${key}`
      else
        await q`UPDATE repo_streams SET lease_expires_at=${expires}, heartbeat_at=${nowIso}, updated_at=${nowIso} WHERE repo=${key}`
      return true
    })
  }

  async heartbeat(slug: string, holder: string): Promise<boolean> {
    return this.beat('builds', slug, holder)
  }
  async heartbeatRepo(repo: string, holder: string): Promise<boolean> {
    return this.beat('repo_streams', repo, holder)
  }

  private async release(
    table: 'builds' | 'repo_streams',
    key: string,
    holder: string,
  ): Promise<void> {
    await this.tx(async (q) => {
      const row = table === 'builds' ? await this.lockBuild(q, key) : await this.lockRepo(q, key)
      if (row.lease_holder !== holder) return
      const now = this.now()
      if (table === 'builds')
        await q`UPDATE builds SET lease_holder=NULL, lease_expires_at=NULL, lease_ttl_ms=NULL, updated_at=${now} WHERE slug=${key}`
      else
        await q`UPDATE repo_streams SET lease_holder=NULL, lease_expires_at=NULL, lease_ttl_ms=NULL, updated_at=${now} WHERE repo=${key}`
    })
  }

  async releaseLease(slug: string, holder: string): Promise<void> {
    return this.release('builds', slug, holder)
  }
  async releaseRepoLease(repo: string, holder: string): Promise<void> {
    return this.release('repo_streams', repo, holder)
  }

  // ── Operator sessions (SPEC §7.1.1 — a third resource kind) ─────────

  private async lockSession(q: Exec, id: string): Promise<Row> {
    const rows: Row[] = await q`SELECT * FROM sessions WHERE id = ${id} FOR UPDATE`
    const row = rows[0]
    if (!row) throw new Error(`unknown session "${id}"`)
    return row
  }

  private sessionRecord(row: Row): SessionRecord {
    return {
      id: String(row.id),
      repo: String(row.repo),
      operator: String(row.operator),
      ...(row.title !== null && row.title !== undefined ? { title: String(row.title) } : {}),
      createdAt: iso(row.created_at),
      updatedAt: iso(row.updated_at),
    }
  }

  async createSession(input: NewSessionInput): Promise<SessionRecord> {
    const operator = normalizeOperator(input.operator)
    if (!input.repo) throw new Error('repo is required')
    const ts = this.now()
    const id = `os_${crypto.randomUUID()}`
    // The record and its first fact land together: `session.created` (seq 1,
    // actor the operator) commits in the same transaction as the insert (D6).
    const validated = validateSessionEventWrite({
      actor: humanActor(operator),
      type: 'session.created',
      payload: input.title !== undefined ? { title: input.title } : {},
    })
    return this.tx(async (q) => {
      // Store-assigned monotonic creation sequence (the listSessions
      // same-timestamp tiebreak): the sequence is concurrency-safe and never
      // repeats, so ties order by assignment. Sessions are never deleted, so
      // the counter is never reused.
      await q`INSERT INTO sessions (id, repo, operator, title, creation_seq, created_at, updated_at)
        VALUES (${id}, ${input.repo}, ${operator}, ${input.title ?? null}, nextval('sessions_creation_seq'), ${ts}, ${ts})`
      await q`INSERT INTO session_events (session, seq, ts, actor, type, payload)
        VALUES (${id}, 1, ${ts}, ${validated.actor}, ${validated.type}, ${validated.payload})`
      return this.sessionRecord(await this.lockSession(q, id))
    })
  }

  async getSession(id: string): Promise<SessionRecord | null> {
    return this.run(async (q) => {
      const rows: Row[] = await q`SELECT * FROM sessions WHERE id = ${id}`
      return rows[0] ? this.sessionRecord(rows[0]) : null
    })
  }

  async listSessions(repo: string): Promise<SessionRecord[]> {
    // Pinned tiebreak (store/types.ts): createdAt ascending, then the
    // store-assigned monotonic creation sequence — never the random id.
    return this.run(async (q) => {
      const rows: Row[] =
        await q`SELECT * FROM sessions WHERE repo = ${repo} ORDER BY created_at, creation_seq`
      return rows.map((row) => this.sessionRecord(row))
    })
  }

  private async appendSessionLocked(
    q: Exec,
    id: string,
    event: SessionEventWrite,
    alreadyLocked = false,
  ): Promise<SessionEventEnvelope> {
    if (!alreadyLocked) await this.lockSession(q, id)
    const tails: Row[] =
      await q`SELECT COALESCE(MAX(seq), 0) AS seq FROM session_events WHERE session = ${id}`
    const seq = num(tails[0]?.seq) + 1
    const ts = this.now()
    await q`INSERT INTO session_events (session, seq, ts, actor, type, payload)
      VALUES (${id}, ${seq}, ${ts}, ${event.actor}, ${event.type}, ${event.payload})`
    await q`UPDATE sessions SET updated_at = ${ts} WHERE id = ${id}`
    return {
      session: id,
      seq,
      ts,
      actor: event.actor,
      type: event.type,
      payload: event.payload,
    }
  }

  async appendSessionEvent<T extends SessionEventType>(
    id: string,
    event: SessionEventWrite<T>,
  ): Promise<SessionEventEnvelope<T>> {
    const validated = validateSessionEventWrite(event)
    return (await this.tx((q) =>
      this.appendSessionLocked(q, id, validated),
    )) as SessionEventEnvelope<T>
  }

  async appendSessionEventIfCurrent<T extends SessionEventType>(
    id: string,
    expectedSeq: number,
    event: SessionEventWrite<T>,
  ): Promise<SessionEventEnvelope<T> | null> {
    validateExpectedSeq(expectedSeq)
    const validated = validateSessionEventWrite(event)
    return (await this.sql.begin(async (tx) => {
      // The session advisory lock serializes this comparison and append
      // against every concurrent writer of the session, exactly as
      // `appendSessionEvent` serializes two plain appends.
      await this.lockSession(tx, id)
      const tails: Row[] =
        await tx`SELECT COALESCE(MAX(seq), 0) AS seq FROM session_events WHERE session = ${id}`
      if (num(tails[0]?.seq) !== expectedSeq) return null
      return this.appendSessionLocked(tx, id, validated, true)
    })) as SessionEventEnvelope<T> | null
  }

  async getSessionEvents(
    id: string,
    sinceSeq = 0,
    opts?: { waitSeconds?: number; signal?: AbortSignal },
  ): Promise<SessionEvent[]> {
    const read = async (): Promise<SessionEvent[]> => {
      if (!(await this.getSession(id))) throw new Error(`unknown session "${id}"`)
      const rows: Row[] = await this.run(
        (q) =>
          q`SELECT * FROM session_events WHERE session = ${id} AND seq > ${sinceSeq} ORDER BY seq`,
      )
      return rows.map((row) => ({
        session: String(row.session),
        seq: num(row.seq),
        ts: iso(row.ts),
        actor: json(row.actor),
        type: String(row.type),
        payload: json(row.payload),
      })) as SessionEvent[]
    }
    return readEventsWithWait({
      read,
      waitSeconds: opts?.waitSeconds,
      signal: opts?.signal,
      // Hosted budget: no held event request polls the database faster than
      // once per second (AUT-334, AUT-381), so append-to-wake is typically
      // under one second — worst case one poll interval plus the query
      // round-trip.
      pollMs: EVENT_WAIT_POLL_MS,
    })
  }

  private async depositSessionLocked(
    q: Exec,
    id: string,
    artifact: PreparedArtifact,
    revisions: Map<string, number>,
  ): Promise<SessionArtifactMeta> {
    await this.uploadPrepared(q, artifact)
    let revision = revisions.get(artifact.kind)
    if (revision === undefined) {
      const tails: Row[] =
        await q`SELECT COALESCE(MAX(revision), -1) AS revision FROM session_artifacts WHERE session=${id} AND kind=${artifact.kind}`
      revision = num(tails[0]?.revision) + 1
    }
    revisions.set(artifact.kind, revision + 1)
    const createdAt = this.now()
    await q`INSERT INTO session_artifacts (session, kind, revision, blob_ref, metadata, created_at)
      VALUES (${id}, ${artifact.kind}, ${revision}, ${artifact.blobRef}, ${artifact.metadata}, ${createdAt})`
    await q`UPDATE sessions SET updated_at = ${createdAt} WHERE id = ${id}`
    return {
      session: id,
      kind: artifact.kind,
      revision,
      blobRef: artifact.blobRef,
      metadata: artifact.metadata,
      createdAt,
    }
  }

  async appendSessionWithArtifacts<T extends SessionEventType>(
    id: string,
    artifacts: ArtifactInput[],
    makeEvent: (deposited: SessionArtifactMeta[]) => SessionEventWrite<T>,
  ): Promise<{
    event: SessionEventEnvelope<T>
    artifacts: SessionArtifactMeta[]
  }> {
    const prepared: PreparedArtifact[] = []
    for (const artifact of artifacts)
      prepared.push(await this.prepare(artifact, await this.artifactRepo('session', id)))
    // Same shape as `appendWithArtifacts`: deposits land unpruned inside one
    // locked transaction, the batch event is validated before any commit of
    // the caller-visible state, and an invalid event throws, rolling back
    // every deposit (D6). Session artifacts are not retention-managed.
    return this.tx(async (q) => {
      await this.lockSession(q, id)
      const revisions = new Map<string, number>()
      const deposited: SessionArtifactMeta[] = []
      for (const artifact of prepared) {
        deposited.push(await this.depositSessionLocked(q, id, artifact, revisions))
      }
      const validated = validateSessionEventWrite(makeEvent(structuredClone(deposited)))
      const event = (await this.appendSessionLocked(
        q,
        id,
        validated,
        true,
      )) as SessionEventEnvelope<T>
      return { event, artifacts: deposited }
    })
  }

  async putSessionArtifact(id: string, artifact: ArtifactInput): Promise<SessionArtifactMeta> {
    const prepared = await this.prepare(artifact, await this.artifactRepo('session', id))
    return this.tx(async (q) => {
      await this.lockSession(q, id)
      return this.depositSessionLocked(q, id, prepared, new Map())
    })
  }

  private sessionArtifactMeta(row: Row): SessionArtifactMeta {
    return {
      session: String(row.session),
      kind: String(row.kind),
      revision: num(row.revision),
      blobRef: String(row.blob_ref),
      metadata: json(row.metadata),
      createdAt: iso(row.created_at),
    }
  }

  async getSessionArtifact(
    id: string,
    kind: string,
    rev?: number,
  ): Promise<SessionArtifact | null> {
    if (!(await this.getSession(id))) throw new Error(`unknown session "${id}"`)
    const rows: Row[] = await this.run((q) =>
      rev === undefined
        ? q`SELECT * FROM session_artifacts WHERE session = ${id} AND kind = ${kind} ORDER BY revision DESC LIMIT 1`
        : q`SELECT * FROM session_artifacts WHERE session = ${id} AND kind = ${kind} AND revision = ${rev}`,
    )
    const row = rows[0]
    if (!row) return null
    const content = await this.blobs.get(String(row.blob_ref))
    return content ? { meta: this.sessionArtifactMeta(row), content } : null
  }

  async listSessionArtifacts(id: string, kind?: string): Promise<SessionArtifactMeta[]> {
    if (!(await this.getSession(id))) throw new Error(`unknown session "${id}"`)
    const rows: Row[] = await this.run((q) =>
      kind === undefined
        ? q`SELECT * FROM session_artifacts WHERE session = ${id} ORDER BY kind, revision`
        : q`SELECT * FROM session_artifacts WHERE session = ${id} AND kind = ${kind} ORDER BY kind, revision`,
    )
    return rows.map((row) => this.sessionArtifactMeta(row))
  }

  async ensureRepo(repo: string): Promise<RepositoryRecord> {
    if (!repo) throw new Error('repo is required')
    const ts = this.now()
    return this.tx(async (q) => {
      await q`INSERT INTO repo_streams (repo, created_at, updated_at)
        VALUES (${repo}, ${ts}, ${ts}) ON CONFLICT (repo) DO NOTHING`
      return this.repoRecord(await this.lockRepo(q, repo))
    })
  }

  async getScanCadence(repo: string): Promise<ScanCadence | null> {
    return this.run(async (q) => {
      const [row] = await q`SELECT value FROM scan_cadence WHERE repo=${repo}`
      return row ? (scanCadenceSchema.safeParse(row.value).data ?? null) : null
    })
  }
  async putScanCadence(
    repo: string,
    input: ScanCadence,
    allowClockRollback = false,
  ): Promise<void> {
    const cadence = scanCadenceSchema.parse(input)
    await this.tx(async (q) => {
      await this.lockRepo(q, repo)
      await q`INSERT INTO scan_cadence (repo,value) VALUES (${repo},${cadence})
        ON CONFLICT(repo) DO UPDATE SET value=EXCLUDED.value
        WHERE COALESCE(scan_cadence.value->>'scanSeq' <> ${String(cadence.scanSeq)}
          OR ${allowClockRollback}
          OR scan_cadence.value->>'startedAt' <= ${cadence.startedAt}, true)`
    })
  }

  async upsertOperatorPresence(
    repo: string,
    input: OperatorIdentity,
    signal?: AbortSignal,
  ): Promise<OperatorPresence> {
    signal?.throwIfAborted()
    if (!repo) throw new Error('repo is required')
    const identity = operatorIdentitySchema.parse(input)
    return this.tx(async (q) => {
      signal?.throwIfAborted()
      const rows = await q`INSERT INTO operator_presence (repo,id,host,pid,started_at,heartbeat_at)
        VALUES (${repo},${identity.id},${identity.host},${identity.pid},${identity.startedAt},${this.now()})
        ON CONFLICT (repo,id) DO UPDATE SET host=EXCLUDED.host,pid=EXCLUDED.pid,
        heartbeat_at=GREATEST(operator_presence.heartbeat_at,EXCLUDED.heartbeat_at)
        RETURNING repo,id,host,pid,started_at,heartbeat_at`
      const row = rows[0]!
      return operatorPresenceSchema.parse({
        repo: row.repo,
        id: row.id,
        host: row.host,
        pid: row.pid,
        startedAt: iso(row.started_at),
        heartbeatAt: iso(row.heartbeat_at),
      })
    })
  }

  async removeOperatorPresence(repo: string, id: string): Promise<void> {
    id = operatorIdentitySchema.shape.id.parse(id)
    await this.tx(async (q) => {
      await q`DELETE FROM operator_presence WHERE repo=${repo} AND id=${id}`
    })
  }

  async listOperatorPresence(repo: string): Promise<OperatorPresence[]> {
    return this.run(async (q) => {
      const rows = await q`SELECT * FROM operator_presence WHERE repo=${repo}
        AND heartbeat_at>${new Date(this.clock().getTime() - OPERATOR_PRESENCE_TTL_MS).toISOString()} ORDER BY id`
      return rows.map((row) =>
        operatorPresenceSchema.parse({
          repo: row.repo,
          id: row.id,
          host: row.host,
          pid: row.pid,
          startedAt: iso(row.started_at),
          heartbeatAt: iso(row.heartbeat_at),
        }),
      )
    })
  }

  async getRepo(repo: string): Promise<RepositoryRecord | null> {
    return repositoryRead(this, repo, () =>
      this.run(async (q) => {
        const rows: Row[] = await q`SELECT * FROM repo_streams WHERE repo=${repo}`
        recordRepositoryExistence(this, repo, !!rows[0])
        return rows[0] ? this.repoRecord(rows[0]) : null
      }),
    )
  }

  private async appendRepoLocked(
    q: Exec,
    repo: string,
    event: RepositoryEventWrite,
    alreadyLocked = false,
    ts = this.now(),
  ): Promise<RepositoryEventEnvelope> {
    if (!alreadyLocked) await this.lockRepo(q, repo)
    const tails: Row[] =
      await q`SELECT COALESCE(MAX(seq), 0) AS seq FROM repo_events WHERE repo=${repo}`
    const seq = num(tails[0]?.seq) + 1
    await q`INSERT INTO repo_events (repo, seq, ts, actor, type, payload, compatibility) VALUES (${repo},${seq},${ts},${event.actor},${event.type},${event.payload},${event.compatibility ?? null})`
    await q`UPDATE repo_streams SET updated_at=${ts} WHERE repo=${repo}`
    return {
      repo,
      seq,
      ts,
      actor: event.actor,
      type: event.type,
      payload: event.payload,
      compatibility: event.compatibility,
    }
  }

  async appendRepo<T extends RepositoryEventType>(
    repo: string,
    event: RepositoryEventWrite<T>,
  ): Promise<RepositoryEventEnvelope<T>> {
    const validated = validateRepositoryEventWrite(event)
    return (await this.tx((q) =>
      this.appendRepoLocked(q, repo, validated),
    )) as RepositoryEventEnvelope<T>
  }

  async appendRepoIfCurrent<T extends RepositoryEventType>(
    repo: string,
    expectedSeq: number,
    event: RepositoryEventWrite<T>,
  ): Promise<RepositoryEventEnvelope<T> | null> {
    validateExpectedSeq(expectedSeq)
    const validated = validateRepositoryEventWrite(event)
    return this.tx(async (q) => {
      // The row lock serializes this comparison with every repository append
      // (transaction-scoped: the pooled URL forbids session state).
      await this.lockRepo(q, repo)
      const tails: Row[] =
        await q`SELECT COALESCE(MAX(seq), 0) AS seq FROM repo_events WHERE repo=${repo}`
      if (num(tails[0]?.seq) !== expectedSeq) return null
      return (await this.appendRepoLocked(q, repo, validated, true)) as RepositoryEventEnvelope<T>
    })
  }

  private async depositRepoLocked(
    q: Exec,
    repo: string,
    artifact: PreparedArtifact,
    revisions: Map<string, number>,
    opts: { prune?: boolean } = { prune: true },
  ): Promise<RepositoryArtifactMeta> {
    await this.uploadPrepared(q, artifact)
    let revision = revisions.get(artifact.kind)
    if (revision === undefined) {
      const tails: Row[] =
        await q`SELECT COALESCE(MAX(revision), -1) AS revision FROM repo_artifacts WHERE repo=${repo} AND kind=${artifact.kind}`
      revision = num(tails[0]?.revision) + 1
    }
    revisions.set(artifact.kind, revision + 1)
    const createdAt = this.now()
    await q`INSERT INTO repo_artifacts (repo,kind,revision,blob_ref,metadata,created_at) VALUES (${repo},${artifact.kind},${revision},${artifact.blobRef},${artifact.metadata},${createdAt})`
    if (opts.prune) await this.pruneRepoLocked(q, repo, artifact.kind)
    await q`UPDATE repo_streams SET updated_at=${createdAt} WHERE repo=${repo}`
    return {
      repo,
      kind: artifact.kind,
      revision,
      blobRef: artifact.blobRef,
      metadata: artifact.metadata,
      createdAt,
    }
  }

  async appendRepoWithArtifacts<T extends RepositoryEventType>(
    repo: string,
    artifacts: ArtifactInput[],
    makeEvent: (deposited: RepositoryArtifactMeta[]) => RepositoryEventWrite<T>,
  ): Promise<{
    event: RepositoryEventEnvelope<T>
    artifacts: RepositoryArtifactMeta[]
  }> {
    const prepared: PreparedArtifact[] = []
    for (const artifact of artifacts) prepared.push(await this.prepare(artifact, repo))
    return this.tx(async (q) => {
      await this.lockRepo(q, repo)
      // Ordering invariant (AUT-322): same shape as `appendWithArtifacts` —
      // deposit unpruned, validate the batch event, then prune once per
      // distinct batch kind, all inside this locked transaction. Validation
      // provably precedes any retention deletion.
      const revisions = new Map<string, number>()
      const deposited: RepositoryArtifactMeta[] = []
      for (const artifact of prepared)
        deposited.push(
          await this.depositRepoLocked(q, repo, artifact, revisions, {
            prune: false,
          }),
        )
      const validated = validateRepositoryEventWrite(makeEvent(structuredClone(deposited)))
      for (const kind of new Set(deposited.map((meta) => meta.kind))) {
        await this.pruneRepoLocked(q, repo, kind)
      }
      const event = (await this.appendRepoLocked(
        q,
        repo,
        validated,
        true,
      )) as RepositoryEventEnvelope<T>
      return { event, artifacts: deposited }
    })
  }

  async getRepoEvents(
    repo: string,
    sinceSeq = 0,
    opts?: { waitSeconds?: number; signal?: AbortSignal },
  ): Promise<RepositoryEvent[]> {
    return this.getRepositoryTail(repo, sinceSeq, opts)
  }

  async getRepoHighWater(repo: string): Promise<number> {
    if (!(await this.getRepo(repo))) throw new Error(`unknown repo "${repo}"`)
    const rows: Row[] = await this.run(
      (q) => q`SELECT COALESCE(MAX(seq), 0) AS seq FROM repo_events WHERE repo=${repo}`,
    )
    return num(rows[0]?.seq ?? 0)
  }

  /** SQLSTATE 42P01: a database that has not run the additive snapshot
   * migration. Never cached, so a later `postgres:migrate` starts working
   * without a restart. */
  private static missingSnapshotTable(error: unknown): boolean {
    const code =
      (error as { code?: string; errno?: string }).errno ?? (error as { code?: string }).code
    return code === '42P01'
  }

  /** Service-owned publication; no public client write endpoint. */
  async syncDispatchPlacement(
    repo: string,
    input: DispatchPlacementFact,
  ): Promise<DispatchPlacement> {
    const desired = dispatchPlacementFactSchema.parse(input)
    const admission = await captureProject(this.sql, repo)
    return this.tx(async (q) => {
      await admitProject(q, admission)
      const ts = this.now()
      await q`INSERT INTO repo_streams (repo, created_at, updated_at) VALUES (${repo}, ${ts}, ${ts}) ON CONFLICT (repo) DO NOTHING`
      await this.lockRepo(q, repo)
      const current = await this.placementValue(q, repo)
      const value = current.value as DispatchPlacement
      if (value.status === 'known' && JSON.stringify(value.placement) === JSON.stringify(desired))
        return value
      await this.appendRepoLocked(
        q,
        repo,
        validateRepositoryEventWrite({
          type: 'dispatcher.placement-set',
          actor: { kind: 'kernel' },
          payload: desired,
        }),
        true,
      )
      return (await this.placementValue(q, repo)).value as DispatchPlacement
    })
  }

  /** Call only under the repository row lock. Initialization and publication
   * use the same canonical reducer key and executor, with mandatory persistence. */
  private async placementValue(q: Exec, repo: string): Promise<ReducerValue> {
    const scope = { kind: 'repo', repo } as const
    const { key, identity, reducer, entry } = resolveReducerValue(scope, {
      reducer: 'dispatchPlacement',
    })
    const [tail] = await q`SELECT COALESCE(MAX(seq),0) AS seq FROM repo_events WHERE repo=${repo}`
    const boundary = num(tail?.seq ?? 0)
    const [saved] =
      await q`SELECT version, cursor, state FROM reducer_snapshots WHERE scope_kind='repo' AND scope_key=${repo} AND reducer=${key}`
    const state = saved ? (json(saved.state) as { identity?: string; acc?: unknown }) : undefined
    if (
      saved &&
      (num(saved.version) !== reducer.version ||
        state?.identity !== identity ||
        !entry.validate(state.acc) ||
        num(saved.cursor) > boundary)
    )
      throw new Error('invalid canonical dispatch placement reduction')
    let acc = saved ? state!.acc : reducer.initial()
    let cursor = saved ? num(saved.cursor) : 0
    if (cursor < boundary) {
      const rows: Row[] =
        await q`SELECT * FROM repo_events WHERE repo=${repo} AND seq>${cursor} AND seq<=${boundary} ORDER BY seq`
      const events = rows.map((row) => ({
        repo,
        seq: num(row.seq),
        ts: iso(row.ts),
        actor: json(row.actor),
        type: String(row.type),
        payload: json(row.payload),
        ...(row.compatibility ? { compatibility: json(row.compatibility) } : {}),
      })) as RepositoryEvent[]
      for (const event of events) {
        if (event.seq !== ++cursor) throw new Error('noncontiguous reducer log')
      }
      if (cursor !== boundary) throw new Error('incomplete reducer log')
      acc = reducer.advance(acc, entry.adapt(events))
    }
    if (!saved || num(saved.cursor) !== cursor) {
      const encoded = JSON.stringify({ identity, acc })
      await q`INSERT INTO reducer_snapshots (scope_kind,scope_key,reducer,version,cursor,state,updated_at)
        VALUES ('repo',${repo},${key},${reducer.version},${cursor},${encoded}::jsonb,${this.now()})
        ON CONFLICT(scope_kind,scope_key,reducer) DO UPDATE SET version=EXCLUDED.version,cursor=EXCLUDED.cursor,state=EXCLUDED.state,updated_at=EXCLUDED.updated_at`
    }
    return {
      version: reducer.version,
      cursor,
      value: entry.value(reducer.finish(acc)),
      catalogIdentity: READ_CATALOG_IDENTITY,
    }
  }

  async getReducerValue(
    scope: ReducerValueScope,
    request: ReducerValueRequest,
  ): Promise<ReducerValue> {
    if (scope.kind === 'rollup') return readRollupValue(scope, request, this.rollupStorage(scope))
    if (scope.kind === 'repo' && request.reducer === 'dispatchPlacement') {
      resolveReducerValue(scope, request)
      return this.tx(async (q) => {
        await this.lockRepo(q, scope.repo)
        return this.placementValue(q, scope.repo)
      })
    }
    // Reject invalid requests before touching storage.
    resolveReducerValue(scope, request)
    if (request.reducer === 'buildStreamSeed' || request.reducer === 'repositoryAttention')
      return this.tx(async (q) => {
        await lockSeed(q, scope)
        return this.readSeedValue(q, scope, request)
      })
    return readReducerValue(scope, request, {
      highWater: async () => {
        const tail = await this.valueTail(scope)
        if (tail === undefined) throw new Error('unknown reducer scope')
        return tail
      },
      events: async (since, through) => {
        const key = scope.kind === 'build' ? scope.slug : scope.repo
        const rows: Row[] =
          scope.kind === 'build'
            ? await this.run(
                (q) =>
                  q`SELECT * FROM events WHERE build=${key} AND seq>${since} AND seq<=${through} ORDER BY seq`,
              )
            : await this.run(
                (q) =>
                  q`SELECT * FROM repo_events WHERE repo=${key} AND seq>${since} AND seq<=${through} ORDER BY seq`,
              )
        return rows.map((row) => ({
          ...(scope.kind === 'build' ? { build: key } : { repo: key }),
          seq: num(row.seq),
          ts: iso(row.ts),
          actor: json(row.actor),
          type: String(row.type),
          payload: json(row.payload),
          ...(row.compatibility ? { compatibility: json(row.compatibility) } : {}),
        })) as (AbEvent | RepositoryEvent)[]
      },
      put: (key, snapshot) => this.putSnapshot(scope, key, snapshot),
      read: (key) => this.run((q) => this.valueRowOn(q, scope, key)),
      repair: (key, observed, snapshot) =>
        this.tx((q) => this.repairValueOn(q, scope, key, observed, snapshot)),
    })
  }

  /** One saved value row, with the exact stored bytes as its token. */
  private async valueRowOn(
    q: Exec,
    scope: SnapshotScope,
    key: string,
  ): Promise<ValueCacheRow | null> {
    const scopeKey = scope.kind === 'build' ? scope.slug : scope.repo
    const rows: Row[] =
      await q`SELECT version, cursor, state, state::text AS raw FROM reducer_snapshots WHERE scope_kind=${scope.kind} AND scope_key=${scopeKey} AND reducer=${key}`
    const row = rows[0]
    if (!row) return null
    let state: unknown = null
    try {
      state = json(row.state)
    } catch {
      /* malformed JSON cache string */
    }
    return {
      snapshot: { version: num(row.version), cursor: num(row.cursor), state },
      token: String(row.raw),
    }
  }

  /** The conditional repair of a saved value row the reader observed. */
  private async repairValueOn(
    q: Exec,
    scope: SnapshotScope,
    key: string,
    observed: ValueCacheRow,
    snapshot: ReducerSnapshot,
  ): Promise<boolean> {
    const scopeKey = scope.kind === 'build' ? scope.slug : scope.repo
    const rows: Row[] =
      await q`UPDATE reducer_snapshots SET version=${snapshot.version}::integer, cursor=${snapshot.cursor}::bigint, state=${JSON.stringify(snapshot.state)}::jsonb, updated_at=${this.now()}::timestamptz WHERE scope_kind=${scope.kind} AND scope_key=${scopeKey} AND reducer=${key} AND version=${observed.snapshot.version}::integer AND cursor=${observed.snapshot.cursor}::bigint AND state::text=${observed.token}
      AND (${observed.snapshot.cursor}::bigint <= ${snapshot.cursor}::bigint OR ${observed.snapshot.cursor}::bigint > CASE WHEN ${scope.kind}='build' THEN COALESCE((SELECT MAX(seq) FROM events WHERE build=${scopeKey}),0) ELSE COALESCE((SELECT MAX(seq) FROM repo_events WHERE repo=${scopeKey}),0) END)
      AND ${snapshot.cursor}::bigint <= CASE WHEN ${scope.kind}='build' THEN COALESCE((SELECT MAX(seq) FROM events WHERE build=${scopeKey}),0) ELSE COALESCE((SELECT MAX(seq) FROM repo_events WHERE repo=${scopeKey}),0) END RETURNING 1`
    return rows.length > 0
  }

  /** A build's named-value storage bound to one transaction's executor: the
   * same SQL as `getReducerValue` and `putSnapshot`, so a rollup advance can
   * read and save cold build values without touching the pool. */
  private txValueStorage(q: Exec, scope: { kind: 'build'; slug: string }): ReducerValueStorage {
    return {
      highWater: async () => {
        const rows: Row[] =
          await q`SELECT (SELECT COALESCE(MAX(seq),0) FROM events WHERE build=${scope.slug}) AS tail FROM builds WHERE slug=${scope.slug}`
        if (!rows[0]) throw new Error('unknown reducer scope')
        return num(rows[0].tail)
      },
      read: (key) => this.valueRowOn(q, scope, key),
      events: async (since, through) => {
        const rows: Row[] =
          await q`SELECT * FROM events WHERE build=${scope.slug} AND seq>${since} AND seq<=${through} ORDER BY seq`
        return rows.map((row) => this.eventRow(row, scope))
      },
      put: (key, snapshot) => this.putSnapshotOn(q, scope, key, snapshot),
      repair: (key, observed, snapshot) => this.repairValueOn(q, scope, key, observed, snapshot),
    }
  }

  /** The rollup engine's port (SPEC §7.7). The fast path reads outside any
   * transaction, so an idle read opens none. An advance runs in one
   * transaction holding a transaction-scoped advisory lock per rollup key
   * (pooler-safe: no session state), and every query of it — head, feed,
   * contributions, cold build-value reads and saves, and the conditional
   * commit — runs on that transaction's executor. It never waits on the
   * pool, so it completes on a single-connection pool. */
  private rollupStorage(scope: RollupScope): RollupStorage {
    const repo = scope.repo
    return {
      now: () => this.clock(),
      // One connection executes statements sequentially.
      buildReadConcurrency: 1,
      head: () => this.getRepoChangePosition(repo),
      read: (key) => this.run((q) => this.rollupRowOn(q, repo, key)),
      serialize: (key, run) =>
        this.tx(async (q) => {
          await q`SELECT pg_advisory_xact_lock(hashtextextended(${`rollup:${repo}:${key}`}, 0))`
          return run(this.rollupAdvanceOn(q, repo))
        }),
    }
  }

  private async rollupRowOn(q: Exec, repo: string, key: string): Promise<RollupRow | null> {
    const rows: Row[] =
      await q`SELECT version, state, state::text AS raw FROM reducer_snapshots WHERE scope_kind='rollup' AND scope_key=${repo} AND reducer=${key}`
    const row = rows[0]
    if (!row) return null
    let state: unknown = null
    try {
      state = json(row.state)
    } catch {
      /* malformed row: a miss */
    }
    return { version: num(row.version), state, token: String(row.raw) }
  }

  private rollupAdvanceOn(q: Exec, repo: string): RollupAdvance {
    return {
      head: () => this.changePositionOn(q, repo),
      read: (key) => this.rollupRowOn(q, repo, key),
      changed: (since) => this.changedBuildsOn(q, repo, since),
      buildValue: async (slug, request) => {
        const scope = { kind: 'build', slug } as const
        const exists: Row[] = await q`SELECT 1 FROM builds WHERE slug=${slug}`
        if (!exists[0]) return null
        return readReducerValue(scope, request, this.txValueStorage(q, scope))
      },
      contributions: async (key, slugs) => {
        const found = new Map<string, unknown>()
        if (slugs.length === 0) return found
        const rows: Row[] =
          await q`SELECT scope_key, state FROM reducer_snapshots WHERE scope_kind='build' AND reducer=${key} AND scope_key = ANY(${q.array([...slugs], 'text')})`
        for (const row of rows) {
          try {
            found.set(String(row.scope_key), json(row.state))
          } catch {
            found.set(String(row.scope_key), null) // malformed: the engine recomputes
          }
        }
        return found
      },
      commit: async (key, observed, row, contributionKey, writes) => {
        const state = JSON.stringify(row.state)
        const now = this.now()
        const written: Row[] =
          observed === null
            ? await q`INSERT INTO reducer_snapshots (scope_kind, scope_key, reducer, version, cursor, state, updated_at)
                VALUES ('rollup', ${repo}, ${key}, ${row.version}::integer, 0, ${state}::jsonb, ${now}::timestamptz)
                ON CONFLICT (scope_kind, scope_key, reducer) DO NOTHING RETURNING 1`
            : await q`UPDATE reducer_snapshots SET version=${row.version}::integer, cursor=0, state=${state}::jsonb, updated_at=${now}::timestamptz
                WHERE scope_kind='rollup' AND scope_key=${repo} AND reducer=${key} AND state::text=${observed} RETURNING 1`
        if (!written[0]) return false
        const upserts = [...writes].filter(([, contribution]) => contribution !== null)
        const deletes = [...writes].filter(([, contribution]) => contribution === null)
        if (upserts.length)
          await q`INSERT INTO reducer_snapshots (scope_kind, scope_key, reducer, version, cursor, state, updated_at)
            SELECT 'build', t.slug, ${contributionKey}, ${row.version}::integer, 0, t.state::jsonb, ${now}::timestamptz
            FROM unnest(${q.array(
              upserts.map(([slug]) => slug),
              'text',
            )}, ${q.array(
              upserts.map(([, contribution]) => JSON.stringify(contribution)),
              'text',
            )}) AS t(slug, state)
            ON CONFLICT (scope_kind, scope_key, reducer) DO UPDATE SET
              version = EXCLUDED.version, cursor = 0, state = EXCLUDED.state, updated_at = EXCLUDED.updated_at`
        if (deletes.length)
          await q`DELETE FROM reducer_snapshots WHERE scope_kind='build' AND reducer=${contributionKey}
            AND scope_key = ANY(${q.array(
              deletes.map(([slug]) => slug),
              'text',
            )})`
        return true
      },
      renew: async () => {},
    }
  }

  private async seedHead(q: Exec, scope: SnapshotScope): Promise<number> {
    const key = scope.kind === 'build' ? scope.slug : scope.repo
    const rows: Row[] =
      scope.kind === 'build'
        ? await q`SELECT (SELECT COALESCE(MAX(seq),0) FROM events WHERE build=${key}) AS tail FROM builds WHERE slug=${key}`
        : await q`SELECT (SELECT COALESCE(MAX(seq),0) FROM repo_events WHERE repo=${key}) AS tail FROM repo_streams WHERE repo=${key}`
    if (!rows[0]) throw new Error('unknown reducer scope')
    return num(rows[0].tail)
  }

  private async readSeedValue(
    q: Exec,
    scope: SnapshotScope,
    request: ReducerValueRequest,
  ): Promise<ReducerValue> {
    const { key } = resolveReducerValue(scope, request)
    const fresh = await admitSeed(q, scope, key)
    const storage = seedValueStorage(q, scope)
    try {
      if (!fresh && !(await storage.read(key)))
        throw new CheckpointIntegrityError('missing canonical stream seed')
      return await readReducerValue(scope, request, storage)
    } catch (error) {
      if (error instanceof CheckpointIntegrityError) throw error
      throw new CheckpointIntegrityError(
        `stream-seed storage/reduction failed: ${error instanceof Error ? error.message : String(error)}`,
        { cause: error },
      )
    }
  }

  private eventRow(row: Row, scope: SnapshotScope): AbEvent | RepositoryEvent {
    return {
      ...(scope.kind === 'build' ? { build: scope.slug } : { repo: scope.repo }),
      seq: num(row.seq),
      ts: iso(row.ts),
      actor: json(row.actor),
      type: String(row.type),
      payload: json(row.payload),
      ...(row.compatibility ? { compatibility: json(row.compatibility) } : {}),
    } as AbEvent | RepositoryEvent
  }

  async getStreamSeed(scope: SnapshotScope, cursor: number): Promise<ReducerValue> {
    validateEventCursor(cursor)
    return this.tx(async (q) => {
      assertResumeWindow(scope, cursor, await this.seedHead(q, scope))
      await lockSeed(q, scope)
      const request = {
        reducer: scope.kind === 'build' ? 'buildStreamSeed' : 'repositoryAttention',
      }
      const current = await this.readSeedValue(q, scope, request)
      assertResumeWindow(scope, cursor, current.cursor)
      const { key, identity, reducer, entry } = resolveReducerValue(scope, request)
      const snapshot = await loadSeed(q, scope, key, cursor)
      const state = snapshot.state as {
        identity?: unknown
        acc?: unknown
      } | null
      if (
        snapshot.cursor !== cursor ||
        snapshot.version !== reducer.version ||
        state?.identity !== identity ||
        !entry.validate(state.acc)
      )
        throw new CheckpointIntegrityError('corrupt stream-seed checkpoint')
      return {
        ...current,
        cursor,
        value: entry.value(reducer.finish(state.acc)),
      }
    })
  }

  async getBuildEventPage(
    slug: string,
    since = 0,
    opts?: EventReadOptions,
  ): Promise<EventPage<AbEvent>> {
    validateEventCursor(since)
    if (opts?.through !== undefined) validateEventCursor(opts.through)
    let hasMore = false
    const events = await readEventsWithWait({
      read: async () => {
        if (!(await this.getBuild(slug))) throw new Error(`unknown build "${slug}"`)
        const rows: Row[] = await this.run(
          (q) =>
            q`SELECT * FROM events WHERE build=${slug} AND seq>${since} AND seq<=${opts?.through ?? Number.MAX_SAFE_INTEGER} ORDER BY seq LIMIT ${BUILD_EVENT_PAGE_SIZE + 1}`,
        )
        hasMore = rows.length > BUILD_EVENT_PAGE_SIZE
        return rows
          .slice(0, BUILD_EVENT_PAGE_SIZE)
          .map((row) => this.eventRow(row, { kind: 'build', slug }) as AbEvent)
      },
      waitSeconds: opts?.waitSeconds,
      signal: opts?.signal,
      pollMs: EVENT_WAIT_POLL_MS,
    })
    return { events, cursor: events.at(-1)?.seq ?? since, hasMore }
  }

  async getRepositoryTail(
    repo: string,
    since = 0,
    opts?: EventReadOptions,
  ): Promise<RepositoryEvent[]> {
    if (opts?.through !== undefined) validateEventCursor(opts.through)
    validateEventCursor(since)
    return readEventsWithWait({
      read: async () => {
        const head = await this.getRepoHighWater(repo)
        assertResumeWindow({ kind: 'repo', repo }, since, head)
        const through = Math.min(head, opts?.through ?? head)
        const rows: Row[] = await this.run(
          (q) =>
            q`SELECT * FROM repo_events WHERE repo=${repo} AND seq>${since} AND seq<=${through} ORDER BY seq`,
        )
        return rows.map((row) => this.eventRow(row, { kind: 'repo', repo }) as RepositoryEvent)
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
    if (!(await this.getRepo(repo))) throw new Error(`unknown repo "${repo}"`)
    const rows: Row[] = await this.run(
      (q) =>
        q`SELECT * FROM repo_events WHERE repo=${repo} AND seq<${before} AND type LIKE 'harvest.%' ORDER BY seq DESC LIMIT ${BUILD_EVENT_PAGE_SIZE + 1}`,
    )
    const events = rows
      .slice(0, BUILD_EVENT_PAGE_SIZE)
      .map((row) => this.eventRow(row, { kind: 'repo', repo }) as RepositoryEvent)
    return {
      events,
      cursor: events.at(-1)?.seq ?? before,
      hasMore: rows.length > BUILD_EVENT_PAGE_SIZE,
    }
  }

  private async valueTail(scope: SnapshotScope): Promise<number | undefined> {
    const key = scope.kind === 'build' ? scope.slug : scope.repo
    if (scope.kind === 'repo' && hasRepositoryReadContext()) {
      if (knownRepositoryExists(this, key) === false) return undefined
      const rows: Row[] = await this.run(
        (q) => q`SELECT COALESCE(MAX(seq),0) AS tail FROM repo_events WHERE repo=${key}`,
      )
      const tail = num(rows[0]?.tail ?? 0)
      // A nonempty journal proves its FK parent exists, without an unlocked
      // record read before a delegated harvest mutation takes its own lock.
      if (tail > 0) recordRepositoryExistence(this, key, true)
      else if (knownRepositoryExists(this, key) === undefined && !(await this.getRepo(key)))
        return undefined
      return tail
    }
    const rows: Row[] =
      scope.kind === 'build'
        ? await this.run(
            (q) =>
              q`SELECT (SELECT COALESCE(MAX(seq),0) FROM events WHERE build=${key}) AS tail FROM builds WHERE slug=${key}`,
          )
        : await this.run(
            (q) =>
              q`SELECT (SELECT COALESCE(MAX(seq),0) FROM repo_events WHERE repo=${key}) AS tail FROM repo_streams WHERE repo=${key}`,
          )
    return rows[0] ? num(rows[0].tail) : undefined
  }

  async getReducerSnapshot(
    scope: SnapshotScope,
    reducer: string,
    version: number,
  ): Promise<ReducerSnapshot | null> {
    assertPublicSnapshotReducer(reducer)
    const key = scope.kind === 'build' ? scope.slug : scope.repo
    const repoExists =
      scope.kind === 'repo' && hasRepositoryReadContext()
        ? (knownRepositoryExists(this, key) ?? (await this.getRepo(key)) !== null)
        : undefined
    try {
      const rows: Row[] = await this.run(
        (q) => q`SELECT s.version, s.cursor, s.state FROM reducer_snapshots s
          WHERE s.scope_kind=${scope.kind} AND s.scope_key=${key} AND s.reducer=${reducer}
            AND s.version=${version}
            AND s.cursor <= CASE WHEN ${scope.kind}='build'
              THEN COALESCE((SELECT MAX(seq) FROM events WHERE build=${key}), 0)
              ELSE COALESCE((SELECT MAX(seq) FROM repo_events WHERE repo=${key}), 0) END
            AND CASE WHEN ${scope.kind}='build'
              THEN EXISTS (SELECT 1 FROM builds WHERE slug=${key})
              ELSE ${
                repoExists === undefined
                  ? this.sql`EXISTS (SELECT 1 FROM repo_streams WHERE repo=${key})`
                  : this.sql`${repoExists}::boolean`
              } END`,
      )
      const row = rows[0]
      if (row === undefined) return null
      return {
        version: num(row.version),
        cursor: num(row.cursor),
        state: json(row.state),
      }
    } catch (error) {
      if (PostgresBuildStore.missingSnapshotTable(error)) return null
      throw error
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
    const key = scope.kind === 'build' ? scope.slug : scope.repo
    const repoExists =
      scope.kind === 'repo' && hasRepositoryReadContext()
        ? (knownRepositoryExists(this, key) ?? (await this.getRepo(key)) !== null)
        : undefined
    try {
      return await this.tx((q) => this.putSnapshotOn(q, scope, reducer, snapshot, repoExists))
    } catch (error) {
      if (PostgresBuildStore.missingSnapshotTable(error)) return false
      throw error
    }
  }

  /** The monotone snapshot upsert on one executor. `repoExists` replaces the
   * repository existence guard with a request-scoped answer when known. */
  private async putSnapshotOn(
    q: Exec,
    scope: SnapshotScope,
    reducer: string,
    snapshot: ReducerSnapshot,
    repoExists?: boolean,
  ): Promise<boolean> {
    const key = scope.kind === 'build' ? scope.slug : scope.repo
    const state = JSON.stringify(snapshot.state ?? null)
    // Tail bounds and never-decrease guards remain atomic. Outside a request
    // the existence guard is atomic too; request-scoped reuse is safe because
    // repository journals have no deletion API.
    const rows: Row[] = await q`INSERT INTO reducer_snapshots
        (scope_kind, scope_key, reducer, version, cursor, state, updated_at)
      SELECT ${scope.kind}, ${key}, ${reducer}, ${snapshot.version}::integer,
        ${snapshot.cursor}::bigint, ${state}::jsonb, ${this.now()}::timestamptz
      WHERE ${snapshot.cursor}::bigint <= CASE WHEN ${scope.kind}='build'
          THEN COALESCE((SELECT MAX(seq) FROM events WHERE build=${key}), 0)
          ELSE COALESCE((SELECT MAX(seq) FROM repo_events WHERE repo=${key}), 0) END
        AND CASE WHEN ${scope.kind}='build'
          THEN EXISTS (SELECT 1 FROM builds WHERE slug=${key})
          ELSE ${
            repoExists === undefined
              ? this.sql`EXISTS (SELECT 1 FROM repo_streams WHERE repo=${key})`
              : this.sql`${repoExists}::boolean`
          } END
      ON CONFLICT (scope_kind, scope_key, reducer) DO UPDATE SET
        version = EXCLUDED.version, cursor = EXCLUDED.cursor,
        state = EXCLUDED.state, updated_at = EXCLUDED.updated_at
      WHERE EXCLUDED.version >= reducer_snapshots.version AND (EXCLUDED.cursor > reducer_snapshots.cursor
        OR (EXCLUDED.cursor = reducer_snapshots.cursor
          AND EXCLUDED.version > reducer_snapshots.version))
      RETURNING 1 AS written`
    return rows.length > 0
  }

  async getRepoStateEvents(repo: string): Promise<RepositoryEvent[]> {
    if (!(await this.getRepo(repo))) throw new Error(`unknown repo "${repo}"`)
    // Two queries, mirroring the oracle's derivation: the latest run-started
    // anchor (indexed by repo_events_type_repo_seq, v8 — without it MAX(seq)
    // over the repo's run-started facts degrades to a scan of the repo's
    // whole PK range, exactly the cost being removed), then one select of
    // durable types plus the tail from that anchor.
    //
    // `this.run` is deliberately non-transactional (a pinned pooled
    // connection, no BEGIN), so the probe and the select each get their own
    // READ COMMITTED snapshot — a concurrent append of the journal's first
    // `dispatcher.run-started` between them would be invisible to the probe,
    // absent from the durable-only selection, yet present in the journal by
    // the time this method returns (AUT-551). The shared helper below closes
    // that window with a one-shot anchor re-check on the durable-only
    // outcome: a durable-only result is returned only when the journal was
    // anchor-free as of the final probe. When the probe *does* find an
    // anchor, the anchored select's `seq >= anchor` arm is
    // monotone-inclusive, so any later run-started is picked up by that same
    // select; an append after the final re-probe is an ordinary post-read
    // concurrent append, not this race.
    const durableList = [...REPOSITORY_STATE_EVENT_TYPES]
    return readRepoStateEventsWithAnchorRecheck(
      async () => {
        // The probe below is an aggregate: MAX() always returns exactly one row —
        // NULL when the journal has no run-started fact — so the empty-journal
        // signal is that NULL, tested explicitly here via `no_anchor`, never row
        // absence. The NULL/undefined anchor must never be bound into `seq >= $2`
        // (in either dialect the comparison is never true, so the durable-only
        // outcome would then survive only by accident), and the no-anchor case
        // must not degenerate into `seq >= 0`, which would select the whole
        // journal. The `anchor === undefined` branch below is the durable-only
        // path.
        const probe = (
          await this.run(
            (q) =>
              q`SELECT MAX(seq) AS seq, MAX(seq) IS NULL AS no_anchor FROM repo_events WHERE repo=${repo} AND type='dispatcher.run-started'`,
          )
        )[0]
        return probe?.no_anchor ? undefined : num(probe?.seq)
      },
      async (anchor) => {
        const bindings: (string | number)[] = [repo]
        const bind = (value: string | number) => {
          bindings.push(value)
          return `$${bindings.length}`
        }
        const durable = `type IN (${durableList.map(bind).join(', ')})`
        const latestTypes = REPOSITORY_LATEST_EVENT_TYPES.map(bind)
        const latest = latestTypes.map(
          (type) =>
            `(type = ${type} AND seq = (SELECT seq FROM repo_events WHERE repo = $1 AND type = ${type} ORDER BY seq DESC LIMIT 1))`,
        )
        const tail =
          anchor === undefined
            ? []
            : [`(seq >= ${bind(anchor)} AND type NOT IN (${latestTypes.join(', ')}))`]
        const rows: Row[] = await this.run((q) =>
          q.unsafe(
            `SELECT * FROM repo_events WHERE repo = $1 AND (${[durable, ...tail, ...latest].join(' OR ')}) ORDER BY seq`,
            bindings,
          ),
        )
        return rows.map((row) => ({
          repo: String(row.repo),
          seq: num(row.seq),
          ts: iso(row.ts),
          actor: json(row.actor),
          type: String(row.type),
          payload: json(row.payload),
          ...(row.compatibility ? { compatibility: json(row.compatibility) } : {}),
        })) as RepositoryEvent[]
      },
    )
  }

  async putRepoArtifact(repo: string, artifact: ArtifactInput): Promise<RepositoryArtifactMeta> {
    const prepared = await this.prepare(artifact, repo)
    return this.tx(async (q) => {
      await this.lockRepo(q, repo)
      return this.depositRepoLocked(q, repo, prepared, new Map())
    })
  }

  private repoArtifactMeta(row: Row): RepositoryArtifactMeta {
    return {
      repo: String(row.repo),
      kind: String(row.kind),
      revision: num(row.revision),
      blobRef: String(row.blob_ref),
      metadata: json(row.metadata),
      createdAt: iso(row.created_at),
    }
  }

  async getRepoArtifact(
    repo: string,
    kind: string,
    rev?: number,
  ): Promise<RepositoryArtifact | null> {
    if (!(await this.getRepo(repo))) throw new Error(`unknown repo "${repo}"`)
    const rows: Row[] = await this.run((q) =>
      rev === undefined
        ? q`SELECT * FROM repo_artifacts WHERE repo=${repo} AND kind=${kind} ORDER BY revision DESC LIMIT 1`
        : q`SELECT * FROM repo_artifacts WHERE repo=${repo} AND kind=${kind} AND revision=${rev}`,
    )
    const row = rows[0]
    if (!row) return null
    const content = await this.blobs.get(String(row.blob_ref))
    return content ? { meta: this.repoArtifactMeta(row), content } : null
  }

  async listRepoArtifacts(repo: string, kind?: string): Promise<RepositoryArtifactMeta[]> {
    if (!(await this.getRepo(repo))) throw new Error(`unknown repo "${repo}"`)
    const rows: Row[] = await this.run((q) =>
      kind === undefined
        ? q`SELECT * FROM repo_artifacts WHERE repo=${repo} ORDER BY kind,revision`
        : q`SELECT * FROM repo_artifacts WHERE repo=${repo} AND kind=${kind} ORDER BY kind,revision`,
    )
    return rows.map((row) => this.repoArtifactMeta(row))
  }

  async ticketAssetLimits(_repo: string): Promise<TicketAssetLimits> {
    return { ...DEFAULT_TICKET_ASSET_LIMITS }
  }

  private ticketAssetMeta(row: Row): TicketAssetMeta {
    return {
      repo: String(row.repo),
      ticketId: String(row.ticket_id),
      kind: String(row.kind),
      name: String(row.name),
      revision: num(row.revision),
      layout: String(row.layout) as TicketAssetMeta['layout'],
      size: num(row.size),
      entries: json<TicketAssetEntry[]>(row.manifest),
      createdAt: iso(row.created_at),
    }
  }

  private readableTicketSchema = false

  /** Ticket tables are an independently migrated, optional store extension. */
  private async hasReadableTicketSchema(q: Exec): Promise<boolean> {
    if (!this.readableTicketSchema) {
      const tables: Row[] = await q`SELECT to_regclass('ab_ticket_schema_migrations') AS tickets`
      if (!tables[0]?.tickets) return false
      const markers: Row[] =
        await q`SELECT version FROM ab_ticket_schema_migrations WHERE singleton = true`
      if (Number(markers[0]?.version ?? 0) < 3) return false
      // Cache only presence: a store opened before migration must discover a later upgrade.
      this.readableTicketSchema = true
    }
    return true
  }

  private async hostedTicketRow(q: Exec, repo: string, id: string): Promise<Row | undefined> {
    if (!(await this.hasReadableTicketSchema(q))) return undefined
    const rows: Row[] = await q`SELECT id, readable_id FROM ab_tickets
      WHERE repo = ${repo} AND (id = ${id} OR lower(readable_id) = lower(${id}))`
    return rows[0]
  }

  private async currentAssetMeta(q: Exec, row: Row): Promise<TicketAssetMeta> {
    const meta = this.ticketAssetMeta(row)
    const ticket = await this.hostedTicketRow(q, meta.repo, meta.ticketId)
    return ticket?.readable_id ? { ...meta, ticketId: String(ticket.readable_id) } : meta
  }

  private async ticketStorageKey(q: Exec, repo: string, id: string): Promise<string> {
    return String((await this.hostedTicketRow(q, repo, id))?.id ?? id)
  }

  async putTicketAsset(
    repo: string,
    ticketId: string,
    asset: TicketAssetInput,
  ): Promise<TicketAssetMeta> {
    const size = validateTicketAssetInput(asset)
    await this.reserveBlobs(
      repo,
      asset.entries
        .filter((entry) => entry.type === 'file')
        .map((entry) => contentHash(entry.content)),
    )
    return this.tx(async (q) => {
      await q`SELECT pg_advisory_xact_lock_shared(${PROJECT_BLOB_LOCK})`
      const entries = await storeTicketAssetBlobs(this.blobs, asset.entries)
      const manifest = JSON.stringify(entries)
      const key = await this.ticketStorageKey(q, repo, ticketId)
      // Serialize revision assignment per (repo, ticket, kind, name).
      await q`SELECT pg_advisory_xact_lock(hashtextextended(${JSON.stringify([repo, key, asset.kind, asset.name])}, 0))`
      const tails: Row[] =
        await q`SELECT COALESCE(MAX(revision), -1) AS revision FROM ticket_assets WHERE repo=${repo} AND ticket_id=${key} AND kind=${asset.kind} AND name=${asset.name}`
      const revision = num(tails[0]?.revision) + 1
      const createdAt = this.now()
      await q`INSERT INTO ticket_assets (repo,ticket_id,kind,name,revision,layout,manifest,size,removed,created_at) VALUES (${repo},${key},${asset.kind},${asset.name},${revision},${asset.layout},${manifest}::jsonb,${size},false,${createdAt})`
      const display = await this.currentAssetMeta(q, {
        repo,
        ticket_id: key,
        kind: asset.kind,
        name: asset.name,
        revision,
        layout: asset.layout,
        size,
        manifest: entries,
        created_at: createdAt,
      })
      return {
        repo,
        ticketId: display.ticketId,
        kind: asset.kind,
        name: asset.name,
        revision,
        layout: asset.layout,
        size,
        entries,
        createdAt,
      }
    })
  }

  async getTicketAsset(
    repo: string,
    ticketId: string,
    kind: string,
    name: string,
    rev?: number,
  ): Promise<TicketAsset | null> {
    const rows: Row[] = await this.run(async (q) => {
      const key = await this.ticketStorageKey(q, repo, ticketId)
      return rev === undefined
        ? q`SELECT * FROM ticket_assets WHERE repo=${repo} AND ticket_id=${key} AND kind=${kind} AND name=${name} ORDER BY revision DESC LIMIT 1`
        : q`SELECT * FROM ticket_assets WHERE repo=${repo} AND ticket_id=${key} AND kind=${kind} AND name=${name} AND revision=${rev}`
    })
    const row = rows[0]
    if (!row || row.removed === true) return null
    return loadTicketAsset(this.blobs, await this.run((q) => this.currentAssetMeta(q, row)))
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
    return this.run(async (q) => {
      // One ticket lookup gives both the storage key and the readable id.
      const ticket = await this.hostedTicketRow(q, repo, ticketId)
      const key = String(ticket?.id ?? ticketId)
      const display = ticket?.readable_id ? String(ticket.readable_id) : ticketId
      if (opts?.revisions) {
        const rows: Row[] =
          await q`SELECT * FROM ticket_assets WHERE repo=${repo} AND ticket_id=${key} AND removed = false ORDER BY kind, name, revision`
        return rows.map((row) =>
          summarizeTicketAsset({
            ...this.ticketAssetMeta(row),
            ticketId: display,
          }),
        )
      }
      // Current assets: a loose index scan over the primary key visits each
      // (kind, name) head once. Each seek starts past every revision of the
      // previous name (or every row of the previous kind), so the work is
      // independent of retained history, and no manifest leaves the database.
      // Do not rewrite the next-name step as a row-value or OR predicate: those
      // constrain only (repo, ticket_id) and walk the history they skip here.
      const rows: Row[] = await q`
        WITH RECURSIVE names AS (
          (SELECT kind, name FROM ticket_assets
            WHERE repo = ${repo} AND ticket_id = ${key}
            ORDER BY kind, name LIMIT 1)
          UNION ALL
          SELECT n.kind, n.name FROM names p CROSS JOIN LATERAL (
            (SELECT kind, name FROM ticket_assets
              WHERE repo = ${repo} AND ticket_id = ${key} AND kind = p.kind AND name > p.name
              ORDER BY name LIMIT 1)
            UNION ALL
            (SELECT kind, name FROM ticket_assets
              WHERE repo = ${repo} AND ticket_id = ${key} AND kind > p.kind
              ORDER BY kind, name LIMIT 1)
            LIMIT 1) n
        )
        SELECT h.kind, h.name, h.revision, h.layout, h.size, h.created_at, h.file_count, h.dir_count
        FROM names CROSS JOIN LATERAL (
          SELECT a.kind, a.name, a.revision, a.layout, a.size, a.created_at, a.removed,
            (SELECT count(*) FROM jsonb_array_elements(m.entries) e WHERE e->>'type' = 'file') AS file_count,
            (SELECT count(*) FROM jsonb_array_elements(m.entries) e WHERE e->>'type' = 'dir') AS dir_count
          FROM ticket_assets a
          -- The manifest is written as an encoded JSON text, which lands as a
          -- jsonb string scalar; decode it here as json() does on read.
          CROSS JOIN LATERAL (SELECT CASE jsonb_typeof(a.manifest)
            WHEN 'string' THEN (a.manifest #>> '{}')::jsonb ELSE a.manifest END AS entries) m
          WHERE a.repo = ${repo} AND a.ticket_id = ${key} AND a.kind = names.kind AND a.name = names.name
          ORDER BY a.revision DESC LIMIT 1) h
        WHERE NOT h.removed
        ORDER BY h.kind, h.name`
      return rows.map(
        (row): TicketAssetSummary => ({
          repo,
          ticketId: display,
          kind: String(row.kind),
          name: String(row.name),
          revision: num(row.revision),
          layout: String(row.layout) as TicketAssetSummary['layout'],
          size: num(row.size),
          fileCount: num(row.file_count),
          dirCount: num(row.dir_count),
          createdAt: iso(row.created_at),
        }),
      )
    })
  }

  async removeTicketAsset(
    repo: string,
    ticketId: string,
    kind: string,
    name: string,
  ): Promise<TicketAssetMeta | null> {
    return this.tx(async (q) => {
      const key = await this.ticketStorageKey(q, repo, ticketId)
      await q`SELECT pg_advisory_xact_lock(hashtextextended(${JSON.stringify([repo, key, kind, name])}, 0))`
      const rows: Row[] =
        await q`SELECT * FROM ticket_assets WHERE repo=${repo} AND ticket_id=${key} AND kind=${kind} AND name=${name} ORDER BY revision DESC LIMIT 1`
      const latest = rows[0]
      if (!latest || latest.removed === true) return null
      await q`INSERT INTO ticket_assets (repo,ticket_id,kind,name,revision,layout,manifest,size,removed,created_at) VALUES (${repo},${key},${kind},${name},${num(latest.revision) + 1},${String(latest.layout)},${'[]'}::jsonb,0,true,${this.now()})`
      return this.currentAssetMeta(q, latest)
    })
  }

  subscribe(slug: string, opts: SubscribeOptions, onEvent: (event: AbEvent) => void): Unsubscribe {
    return pollingSubscribe(
      async (since) => (await this.getBuildEventPage(slug, since)).events,
      opts,
      onEvent,
    )
  }

  // ── Streams (SPEC §7.6 — the third primitive) ───────────────────────────

  private async lockStream(q: Exec, streamId: string): Promise<Row> {
    const rows: Row[] = await q`SELECT * FROM streams WHERE id = ${streamId} FOR UPDATE`
    const row = rows[0]
    if (!row) throw new Error(`unknown stream "${streamId}"`)
    return row
  }

  private streamScopeOf(row: Row): StreamScope {
    if (row.scope_kind === 'build' && row.build !== null) {
      return { kind: 'build', build: String(row.build) }
    }
    if (row.scope_kind === 'repo' && row.repo !== null) {
      return { kind: 'repo', repo: String(row.repo) }
    }
    if (row.scope_kind === 'session' && row.session !== null) {
      return { kind: 'session', session: String(row.session) }
    }
    throw new Error(`stream "${String(row.id)}" has an unreadable scope`)
  }

  private streamRecord(row: Row): StreamRecord {
    const record: StreamRecord = {
      id: String(row.id),
      scope: this.streamScopeOf(row),
      label: String(row.label),
      format: String(row.format) as StreamRecord['format'],
      status: String(row.status) as StreamRecord['status'],
      createdAt: iso(row.created_at),
      ...(row.closed_at ? { closedAt: iso(row.closed_at) } : {}),
      ...(row.outcome ? { outcome: String(row.outcome) as StreamRecord['outcome'] } : {}),
      ...(row.artifact_kind && row.artifact_revision !== null && row.artifact_blob_ref
        ? {
            artifact: {
              kind: String(row.artifact_kind),
              revision: num(row.artifact_revision),
              blobRef: String(row.artifact_blob_ref),
            },
          }
        : {}),
    }
    return record
  }

  /** Deposit-path, count-based chunk retention (SPEC §7.6), inside the
   * create's locked transaction: keep every closed stream's chunks except
   * the most recently closed one in this scope (closedAt, then id).
   * Records, finalized artifacts, and open streams are never touched. */
  private async pruneStreamChunksLocked(q: Exec, scope: StreamScope): Promise<void> {
    const owner =
      scope.kind === 'build' ? scope.build : scope.kind === 'repo' ? scope.repo : scope.session
    const rows: Row[] = await q`
      SELECT id FROM streams
      WHERE status = 'closed' AND scope_kind = ${scope.kind}
        AND (
          (scope_kind = 'build' AND build = ${scope.kind === 'build' ? owner : null})
          OR (scope_kind = 'repo' AND repo = ${scope.kind === 'repo' ? owner : null})
          OR (scope_kind = 'session' AND session = ${scope.kind === 'session' ? owner : null})
        )
      ORDER BY closed_at DESC, id DESC OFFSET 1`
    for (const row of rows) {
      await q`DELETE FROM stream_chunks WHERE stream = ${String(row.id)}`
    }
  }

  async createStream(scope: StreamScope, label: string): Promise<StreamRecord> {
    if (!label) throw new Error('stream label is required')
    const id = `st_${crypto.randomUUID()}`
    const ts = this.now()
    return this.tx(async (q) => {
      if (scope.kind === 'build') await this.lockBuild(q, scope.build)
      else if (scope.kind === 'repo') await this.lockRepo(q, scope.repo)
      else await this.lockSession(q, scope.session)
      await this.pruneStreamChunksLocked(q, scope)
      // Store-assigned monotonic creation sequence (the listStreams
      // same-timestamp tiebreak): the sequence is concurrency-safe and never
      // repeats, so ties order by assignment. Streams are never deleted
      // (retention prunes stream_chunks only), so the counter is never reused.
      await q`INSERT INTO streams
        (id, scope_kind, build, repo, session, label, format, status, creation_seq, created_at)
        VALUES (${id}, ${scope.kind}, ${scope.kind === 'build' ? scope.build : null},
          ${scope.kind === 'repo' ? scope.repo : null},
          ${scope.kind === 'session' ? scope.session : null},
          ${label}, ${STREAM_FORMAT}, 'open', nextval('streams_creation_seq'), ${ts})`
      return this.streamRecord(await this.lockStream(q, id))
    })
  }

  async appendStreamParts(streamId: string, parts: StreamPart[]): Promise<StreamChunk> {
    validateStreamParts(parts)
    const bytes = serializedBatchSize(parts)
    if (bytes > STREAM_BATCH_MAX_BYTES) throw new StreamBatchTooLargeError(bytes)
    return this.tx(async (q) => {
      const row = await this.lockStream(q, streamId)
      if (String(row.status) === 'closed') throw new StreamClosedError(streamId)
      const tails: Row[] =
        await q`SELECT COALESCE(MAX(seq), 0) AS seq FROM stream_chunks WHERE stream = ${streamId}`
      const chunk: StreamChunk = {
        stream: streamId,
        seq: num(tails[0]?.seq) + 1,
        ts: this.now(),
        parts: structuredClone(parts),
      }
      await q`INSERT INTO stream_chunks (stream, seq, ts, parts)
        VALUES (${streamId}, ${chunk.seq}, ${chunk.ts}, ${JSON.stringify(chunk.parts)})`
      return chunk
    })
  }

  async readStream(
    streamId: string,
    opts?: { since?: number; waitSeconds?: number; signal?: AbortSignal },
  ): Promise<StreamRead> {
    const read = async (): Promise<StreamRead> => {
      // Record and chunks are one coherent read: both statements run on the
      // same pinned connection, and the retry re-executes the pair together.
      const { row, chunks } = await this.run(async (q) => {
        const rows: Row[] = await q`SELECT * FROM streams WHERE id = ${streamId}`
        const row = rows[0]
        if (!row) throw new Error(`unknown stream "${streamId}"`)
        const chunks: Row[] = await q`SELECT * FROM stream_chunks
          WHERE stream = ${streamId} AND seq > ${opts?.since ?? 0} ORDER BY seq`
        return { row, chunks }
      })
      const record = this.streamRecord(row)
      return {
        chunks: chunks.map((chunk) => ({
          stream: String(chunk.stream),
          seq: num(chunk.seq),
          ts: iso(chunk.ts),
          parts: json<StreamPart[]>(chunk.parts),
        })),
        status: record.status,
        ...(record.outcome !== undefined ? { outcome: record.outcome } : {}),
        ...(record.artifact !== undefined ? { artifact: record.artifact } : {}),
      }
    }
    return readStreamWithWait({
      read,
      waitSeconds: opts?.waitSeconds,
      signal: opts?.signal,
    })
  }

  async closeStream(streamId: string, outcome: StreamOutcome): Promise<StreamRecord> {
    for (let attempt = 0; attempt < 8; attempt++) {
      const { row, chunkRows } = await this.run(async (q) => {
        const [row] = await q`SELECT * FROM streams WHERE id = ${streamId}`
        if (!row) throw new Error(`unknown stream "${streamId}"`)
        const chunkRows =
          await q`SELECT * FROM stream_chunks WHERE stream = ${streamId} ORDER BY seq`
        return { row, chunkRows }
      })
      if (String(row.status) === 'closed') return this.streamRecord(row)
      const scope = this.streamScopeOf(row)
      const assembled = await assembleUIMessageDocument(
        chunkRows.flatMap((chunk) => json<StreamPart[]>(chunk.parts)),
      )
      const closeInput = streamArtifactInput(
        String(row.id),
        scope,
        String(row.label),
        outcome,
        assembled.document,
        chunkRows.length,
        assembled.droppedPartCount,
      )
      const closeRef = contentHash(toBytes(closeInput.content))
      const repo =
        scope.kind === 'repo'
          ? scope.repo
          : scope.kind === 'build'
            ? await this.artifactRepo('build', scope.build)
            : await this.artifactRepo('session', scope.session)
      await this.reserveBlobs(repo, [closeRef])
      const result = await this.tx(async (q) => {
        await q`SELECT pg_advisory_xact_lock_shared(${PROJECT_BLOB_LOCK})`
        await this.blobs.put(closeRef, toBytes(closeInput.content))
        const fresh = await this.lockStream(q, streamId)
        if (String(fresh.status) === 'closed') return this.streamRecord(fresh)
        const [count] = await q`SELECT count(*) AS n FROM stream_chunks WHERE stream = ${streamId}`
        if (Number(count?.n) !== chunkRows.length) return null
        const meta =
          scope.kind === 'build'
            ? await this.depositBuildLocked(
                q,
                scope.build,
                {
                  kind: closeInput.kind,
                  blobRef: closeRef,
                  metadata: structuredClone(closeInput.metadata),
                },
                new Map(),
              )
            : scope.kind === 'repo'
              ? await this.depositRepoLocked(
                  q,
                  scope.repo,
                  {
                    kind: closeInput.kind,
                    blobRef: closeRef,
                    metadata: structuredClone(closeInput.metadata),
                  },
                  new Map(),
                )
              : await this.depositSessionLocked(
                  q,
                  scope.session,
                  {
                    kind: closeInput.kind,
                    blobRef: closeRef,
                    metadata: structuredClone(closeInput.metadata),
                  },
                  new Map(),
                )
        await q`UPDATE streams
        SET status = 'closed', outcome = ${outcome}, closed_at = ${meta.createdAt},
          artifact_kind = ${meta.kind}, artifact_revision = ${meta.revision},
          artifact_blob_ref = ${meta.blobRef}
        WHERE id = ${streamId}`
        return this.streamRecord(await this.lockStream(q, streamId))
      })
      if (result) return result
    }
    throw new Error('stream changed repeatedly during finalization; retry close')
  }

  async getStream(streamId: string): Promise<StreamRecord | null> {
    return this.run(async (q) => {
      const rows: Row[] = await q`SELECT * FROM streams WHERE id = ${streamId}`
      return rows[0] ? this.streamRecord(rows[0]) : null
    })
  }

  async listStreams(scope: StreamScope): Promise<StreamRecord[]> {
    const owner =
      scope.kind === 'build' ? scope.build : scope.kind === 'repo' ? scope.repo : scope.session
    // Pinned tiebreak (store/types.ts): createdAt ascending, then the
    // store-assigned monotonic creation sequence — never the random id.
    return this.run(async (q) => {
      const rows: Row[] = await q`
        SELECT * FROM streams
        WHERE scope_kind = ${scope.kind}
          AND (
            (scope_kind = 'build' AND build = ${scope.kind === 'build' ? owner : null})
            OR (scope_kind = 'repo' AND repo = ${scope.kind === 'repo' ? owner : null})
            OR (scope_kind = 'session' AND session = ${scope.kind === 'session' ? owner : null})
          )
        ORDER BY created_at, creation_seq`
      return rows.map((row) => this.streamRecord(row))
    })
  }

  async close(): Promise<void> {
    await this.sql.close()
  }
}

export async function openPostgresBuildStore(
  url: string,
  blobs: BlobStore,
  options: {
    clock?: Clock
    retention?: { maxRevisions?: number }
    /** Supplies the shared pool's cap (`AB_POSTGRES_POOL_MAX`); defaults to `process.env`. */
    env?: Record<string, string | undefined>
  } = {},
): Promise<PostgresBuildStore> {
  const sql = sharedPostgresPool(url, options.env)
  try {
    await assertSchema(sql)
    return new PostgresBuildStore(sql, {
      blobs,
      ...(options.clock ? { clock: options.clock } : {}),
      ...(options.retention ? { retention: options.retention } : {}),
    })
  } catch (error) {
    await sql.close()
    throw error
  }
}
