import { sql } from 'drizzle-orm'
/**
 * Drizzle schema for the local SQLite BuildStore (SPEC §7.1): simple,
 * normalized, boring. Lease + heartbeat are mutable liveness columns on
 * `builds`, never events (§15.2.6). Events and artifacts store JSON in text
 * columns; bulk content lives behind the BlobStore — the database stores
 * refs (sha256 blobRef), never blobs.
 *
 * `store.ts` bootstraps these tables with inline DDL at open; that DDL must
 * be kept in lockstep with this schema (this file is the drizzle-kit source
 * of truth).
 */
import { index, integer, primaryKey, sqliteTable, text } from 'drizzle-orm/sqlite-core'
import type { Actor } from '../../events/envelope'
import type { TicketRef } from '../../ontology'
import type { TicketAssetEntry } from '../ticket-assets'
import type { StreamPart } from '../streams/types'

export const scanCadence = sqliteTable('scan_cadence', {
  repo: text('repo')
    .primaryKey()
    .references(() => repoStreams.repo, { onDelete: 'cascade' }),
  value: text('value').notNull(),
})

export const builds = sqliteTable(
  'builds',
  {
    slug: text('slug').primaryKey(),
    repo: text('repo').notNull(),
    repoOrigin: text('repo_origin'),
    ticket: text('ticket', { mode: 'json' }).$type<TicketRef>(),
    branch: text('branch'),
    createdAt: text('created_at').notNull(),
    updatedAt: text('updated_at').notNull(),
    leaseHolder: text('lease_holder'),
    leaseExpiresAt: text('lease_expires_at'),
    leaseTtlMs: integer('lease_ttl_ms'),
    nodeWriterHolder: text('node_writer_holder'),
    nodeWriterExpiresAt: text('node_writer_expires_at'),
    nodeWriterTtlMs: integer('node_writer_ttl_ms'),
    heartbeatAt: text('heartbeat_at'),
  },
  (t) => [index('builds_repo_created_slug').on(t.repo, t.createdAt, t.slug)],
)

/** The open-build set (`BuildStore.listOpenBuilds`): one row per build whose
 * latest terminal fact is not `build.completed`. Maintained by the
 * `OPEN_BUILDS_DDL` triggers inside every appending statement's transaction,
 * and backfilled once when the table is first created. */
export const openBuilds = sqliteTable(
  'open_builds',
  {
    slug: text('slug')
      .primaryKey()
      .references(() => builds.slug, { onDelete: 'cascade' }),
    repo: text('repo').notNull(),
  },
  (t) => [index('open_builds_repo_slug').on(t.repo, t.slug)],
)

export const events = sqliteTable(
  'events',
  {
    build: text('build').notNull(),
    /** Per-build, monotonic from 1, assigned in-transaction on append (§15.1). */
    seq: integer('seq').notNull(),
    ts: text('ts').notNull(),
    actor: text('actor', { mode: 'json' }).notNull().$type<Actor>(),
    type: text('type').notNull(),
    payload: text('payload', { mode: 'json' }).notNull(),
    compatibility: text('compatibility', { mode: 'json' }).$type<
      import('../../events/policy').CompatibilityMetadata
    >(),
  },
  // Mirrors the BOOTSTRAP_DDL digest-scan index (AUT-487), type-leading so the
  // digest query's cost grows with digest-relevant events, not total history.
  (t) => [
    primaryKey({ columns: [t.build, t.seq] }),
    index('events_type_build_seq').on(t.type, t.build, t.seq),
    index('events_node_rewrite_previous')
      .on(t.build, sql`json_extract(${t.payload}, '$.previous')`, t.seq)
      .where(sql`${t.type} = 'node.rewritten'`),
  ],
)

export const repoStreams = sqliteTable('repo_streams', {
  repo: text('repo').primaryKey(),
  createdAt: text('created_at').notNull(),
  updatedAt: text('updated_at').notNull(),
  leaseHolder: text('lease_holder'),
  leaseExpiresAt: text('lease_expires_at'),
  leaseTtlMs: integer('lease_ttl_ms'),
  heartbeatAt: text('heartbeat_at'),
  tick: text('tick', { mode: 'json' }).$type<import('../types').RepoTickObservation>(),
})

export const repoEvents = sqliteTable(
  'repo_events',
  {
    repo: text('repo').notNull(),
    seq: integer('seq').notNull(),
    ts: text('ts').notNull(),
    actor: text('actor', { mode: 'json' }).notNull().$type<Actor>(),
    type: text('type').notNull(),
    payload: text('payload', { mode: 'json' }).notNull(),
    compatibility: text('compatibility', { mode: 'json' }).$type<
      import('../../events/policy').CompatibilityMetadata
    >(),
  },
  (t) => [primaryKey({ columns: [t.repo, t.seq] })],
)

export const repoArtifacts = sqliteTable(
  'repo_artifacts',
  {
    repo: text('repo').notNull(),
    kind: text('kind').notNull(),
    revision: integer('revision').notNull(),
    blobRef: text('blob_ref').notNull(),
    metadata: text('metadata', { mode: 'json' }).notNull().$type<Record<string, unknown>>(),
    createdAt: text('created_at').notNull(),
  },
  (t) => [primaryKey({ columns: [t.repo, t.kind, t.revision] })],
)

/** Ticket assets (SPEC §7.1): one row per revision, manifest as JSON, file
 * bytes in the BlobStore. A removal is a tombstone row (`removed`, empty
 * manifest) taking the next revision. No FK to `repo_streams`: assets can
 * precede any repo-journal row. */
export const ticketAssets = sqliteTable(
  'ticket_assets',
  {
    repo: text('repo').notNull(),
    ticketId: text('ticket_id').notNull(),
    kind: text('kind').notNull(),
    name: text('name').notNull(),
    revision: integer('revision').notNull(),
    layout: text('layout').notNull().$type<'file' | 'tree'>(),
    manifest: text('manifest', { mode: 'json' }).notNull().$type<TicketAssetEntry[]>(),
    size: integer('size').notNull(),
    removed: integer('removed').notNull(),
    createdAt: text('created_at').notNull(),
  },
  (t) => [primaryKey({ columns: [t.repo, t.ticketId, t.kind, t.name, t.revision] })],
)

/** Reducer snapshots (store/snapshots.ts): a cache of one reducer's state as of
 * a log cursor, per scope (`scope_kind` build|repo, `scope_key` the slug or
 * repo). Never an authority — the log regenerates any row. */
export const reducerSnapshots = sqliteTable(
  'reducer_snapshots',
  {
    scopeKind: text('scope_kind').notNull(),
    scopeKey: text('scope_key').notNull(),
    reducer: text('reducer').notNull(),
    version: integer('version').notNull(),
    cursor: integer('cursor').notNull(),
    state: text('state').notNull(),
    updatedAt: text('updated_at').notNull(),
  },
  (t) => [primaryKey({ columns: [t.scopeKind, t.scopeKey, t.reducer] })],
)

/** Operator sessions (SPEC §7.1.1): hosted-only durable orchestrator
 * conversation state. Adapters implement the contract uniformly; nothing
 * local creates one. */
export const sessions = sqliteTable('sessions', {
  id: text('id').primaryKey(),
  repo: text('repo').notNull(),
  operator: text('operator').notNull(),
  title: text('title'),
  /** Store-assigned monotonic creation sequence (assigned in-transaction at
   * `createSession`, never reused — sessions are never deleted). The
   * `listSessions` same-timestamp tiebreak; not part of `SessionRecord`. */
  creationSeq: integer('creation_seq').notNull(),
  createdAt: text('created_at').notNull(),
  updatedAt: text('updated_at').notNull(),
})

export const sessionEvents = sqliteTable(
  'session_events',
  {
    session: text('session')
      .notNull()
      .references(() => sessions.id, { onDelete: 'cascade' }),
    /** Per-session, monotonic from 1, assigned in-transaction on append. */
    seq: integer('seq').notNull(),
    ts: text('ts').notNull(),
    actor: text('actor', { mode: 'json' }).notNull().$type<Actor>(),
    type: text('type').notNull(),
    payload: text('payload', { mode: 'json' }).notNull(),
  },
  (t) => [primaryKey({ columns: [t.session, t.seq] })],
)

export const sessionArtifacts = sqliteTable(
  'session_artifacts',
  {
    session: text('session')
      .notNull()
      .references(() => sessions.id, { onDelete: 'cascade' }),
    kind: text('kind').notNull(),
    revision: integer('revision').notNull(),
    blobRef: text('blob_ref').notNull(),
    metadata: text('metadata', { mode: 'json' }).notNull().$type<Record<string, unknown>>(),
    createdAt: text('created_at').notNull(),
  },
  (t) => [primaryKey({ columns: [t.session, t.kind, t.revision] })],
)

export const artifacts = sqliteTable(
  'artifacts',
  {
    build: text('build').notNull(),
    kind: text('kind').notNull(),
    /** 0-based per (build, kind) — the first deposit of a kind is rev 0 (§6.3). */
    revision: integer('revision').notNull(),
    /** sha256 content address into the BlobStore (§7.1). */
    blobRef: text('blob_ref').notNull(),
    metadata: text('metadata', { mode: 'json' }).notNull().$type<Record<string, unknown>>(),
    createdAt: text('created_at').notNull(),
  },
  (t) => [primaryKey({ columns: [t.build, t.kind, t.revision] })],
)

/** Streams (SPEC §7.6): the third primitive. Scope is fixed at create; the
 * CHECKs guarantee exactly one of build/repo/session is set, matching the
 * scope kind. */
export const streams = sqliteTable('streams', {
  id: text('id').primaryKey(),
  scopeKind: text('scope_kind').notNull(),
  build: text('build'),
  repo: text('repo'),
  session: text('session'),
  label: text('label').notNull(),
  format: text('format').notNull(),
  status: text('status').notNull(),
  outcome: text('outcome'),
  artifactKind: text('artifact_kind'),
  artifactRevision: integer('artifact_revision'),
  artifactBlobRef: text('artifact_blob_ref'),
  createdAt: text('created_at').notNull(),
  closedAt: text('closed_at'),
  /** Store-assigned monotonic creation sequence (assigned in-transaction at
   * `createStream`, never reused — streams are never deleted; retention
   * prunes `stream_chunks` only). The `listStreams` same-timestamp tiebreak;
   * not part of `StreamRecord`. */
  creationSeq: integer('creation_seq').notNull(),
})

export const streamChunks = sqliteTable(
  'stream_chunks',
  {
    stream: text('stream')
      .notNull()
      .references(() => streams.id, { onDelete: 'cascade' }),
    /** Per-stream, monotonic from 1, assigned in-transaction on append. */
    seq: integer('seq').notNull(),
    ts: text('ts').notNull(),
    parts: text('parts', { mode: 'json' }).notNull().$type<StreamPart[]>(),
  },
  (t) => [primaryKey({ columns: [t.stream, t.seq] })],
)

export const repoChangePositions = sqliteTable('repo_change_positions', {
  repo: text('repo').primaryKey(),
  position: integer('position').notNull(),
})

/** Each build's latest repository change position, written by the same
 * trigger statement that advances `repo_change_positions`. One row per build,
 * upserted in place; the changed-builds feed range-scans `(repo, position)`. */
export const buildChangePositions = sqliteTable(
  'build_change_positions',
  {
    slug: text('slug').primaryKey(),
    repo: text('repo').notNull(),
    position: integer('position').notNull(),
  },
  (t) => [index('build_change_positions_repo_position').on(t.repo, t.position)],
)

/** Per-build listing facts behind the paged listing's filters, maintained by
 * triggers in the writing transaction (`BUILD_LISTING_DDL`): kind from
 * `build.created`, merged from the latest `build.completed` (cleared by
 * `build.reopened`), and a mirror of `builds.updated_at`. One index per filter
 * class and order makes every filtered page one bounded range scan. The merged
 * listing's facts (`BUILD_LISTING_MERGE_FACTS_DDL`) add the merge time, PR and
 * target, with one partial index in merge-time order. */
export const buildListingFacts = sqliteTable(
  'build_listing_facts',
  {
    slug: text('slug').primaryKey(),
    repo: text('repo').notNull(),
    createdAt: text('created_at').notNull(),
    updatedAt: text('updated_at').notNull(),
    node: integer('node').notNull().default(0),
    merged: integer('merged').notNull().default(0),
    // The merged listing's facts (`BUILD_LISTING_MERGE_FACTS_DDL`), appended
    // by guarded ALTERs: merge time, PR and node target JSON.
    mergedAt: text('merged_at'),
    prNumber: integer('pr_number'),
    prUrl: text('pr_url'),
    target: text('target'),
  },
  (t) => [
    index('build_listing_kind_created').on(t.repo, t.node, t.createdAt, t.slug),
    index('build_listing_merged_created')
      .on(t.repo, t.createdAt, t.slug)
      .where(sql`${t.merged} = 1`),
    index('build_listing_merged_kind_created')
      .on(t.repo, t.node, t.createdAt, t.slug)
      .where(sql`${t.merged} = 1`),
    index('build_listing_updated').on(t.repo, t.updatedAt, t.slug),
    index('build_listing_kind_updated').on(t.repo, t.node, t.updatedAt, t.slug),
    index('build_listing_merged_updated')
      .on(t.repo, t.updatedAt, t.slug)
      .where(sql`${t.merged} = 1`),
    index('build_listing_merged_kind_updated')
      .on(t.repo, t.node, t.updatedAt, t.slug)
      .where(sql`${t.merged} = 1`),
    index('build_listing_merged_at')
      .on(t.repo, t.mergedAt, t.slug)
      .where(sql`${t.mergedAt} IS NOT NULL`),
  ],
)

/** The wake index (SPEC §7.2, `DISPATCH_FACTS_DDL` in `./wake-index`): one
 * row per build with its wake position, duties, due components and forge
 * mapping, kept by triggers in the writing transaction, plus derived `work`
 * and `due_at` columns behind partial indexes over work builds. */
export const buildDispatchFacts = sqliteTable(
  'build_dispatch_facts',
  {
    slug: text('slug')
      .primaryKey()
      .references(() => builds.slug, { onDelete: 'cascade' }),
    repo: text('repo').notNull(),
    wakePosition: integer('wake_position').notNull().default(0),
    node: integer('node').notNull().default(0),
    isOpen: integer('is_open').notNull().default(1),
    mergedSeen: integer('merged_seen').notNull().default(0),
    workspaceOpen: integer('workspace_open').notNull().default(0),
    terminalSeen: integer('terminal_seen').notNull().default(0),
    reclaimPending: integer('reclaim_pending').notNull().default(0),
    rejectionPending: integer('rejection_pending').notNull().default(0),
    executionInstance: text('execution_instance'),
    auditPending: integer('audit_pending').notNull().default(0),
    janitorDue: text('janitor_due'),
    nodeIdleDue: text('node_idle_due'),
    nodeCommandAt: text('node_command_at'),
    nodeDivergedAt: text('node_diverged_at'),
    leaseDue: text('lease_due'),
    optimizationState: text('optimization_state'),
    optimizationVersion: integer('optimization_version'),
    optimizationWrittenThrough: integer('optimization_written_through'),
    optimizationFoldedThrough: integer('optimization_folded_through'),
    optimizationDue: text('optimization_due'),
    prNumber: integer('pr_number'),
    headSha: text('head_sha'),
    targetBranch: text('target_branch'),
    work: integer('work').notNull().default(1),
    dueAt: text('due_at'),
    ownBranch: text('own_branch'),
    ticketSource: text('ticket_source'),
    waitPending: integer('wait_pending').notNull().default(0),
    waitId: text('wait_id'),
    waitEscalation: text('wait_escalation'),
    prLive: integer('pr_live').notNull().default(0),
    nodeTarget: text('node_target'),
    ticketId: text('ticket_id'),
    slotIdleRules: text('slot_idle_rules'),
  },
  (t) => [
    index('build_dispatch_wake').on(t.repo, t.wakePosition),
    index('build_dispatch_work').on(t.repo, t.slug).where(sql`${t.work} = 1`),
    index('build_dispatch_due')
      .on(t.repo, t.dueAt, t.slug)
      .where(sql`${t.work} = 1 AND ${t.dueAt} IS NOT NULL`),
    index('build_dispatch_pr').on(t.repo, t.prNumber, t.slug).where(sql`${t.work} = 1`),
    index('build_dispatch_sha').on(t.repo, t.headSha, t.slug).where(sql`${t.work} = 1`),
    index('build_dispatch_branch').on(t.repo, t.targetBranch, t.slug).where(sql`${t.work} = 1`),
    index('build_dispatch_execution')
      .on(t.repo, t.slug)
      .where(sql`${t.executionInstance} IS NOT NULL`),
    index('build_dispatch_ticket_wait')
      .on(t.repo, t.slug)
      .where(sql`${t.work} = 1 AND (${t.waitPending} = 1 OR ${t.waitId} IS NOT NULL)`),
    index('build_dispatch_node').on(t.repo, t.slug).where(sql`${t.isOpen} = 1 AND ${t.node} = 1`),
    index('build_dispatch_open_pr')
      .on(t.repo, t.slug)
      .where(sql`${t.isOpen} = 1 AND ${t.prLive} = 1 AND ${t.nodeTarget} IS NULL`),
    index('build_dispatch_slot').on(t.repo, t.slotIdleRules, t.slug).where(sql`${t.isOpen} = 1`),
    index('build_dispatch_related_ticket')
      .on(t.repo, t.ticketId, t.slug)
      .where(sql`${t.ticketId} IS NOT NULL`),
    index('build_dispatch_own_branch').on(t.repo, t.ownBranch, t.slug).where(sql`${t.work} = 1`),
    index('build_dispatch_ticket')
      .on(t.repo, t.ticketSource, t.ticketId, t.slug)
      .where(sql`${t.work} = 1`),
  ],
)

/** Every node a build has targeted or moved to or from (the digest's
 * `nodeTargets` rule), insert-only, behind `listRelatedBuilds`'s children. */
export const buildNodeTargets = sqliteTable(
  'build_node_targets',
  {
    slug: text('slug')
      .notNull()
      .references(() => builds.slug, { onDelete: 'cascade' }),
    repo: text('repo').notNull(),
    node: text('node').notNull(),
  },
  (t) => [
    primaryKey({ columns: [t.slug, t.node] }),
    index('build_node_targets_node').on(t.repo, t.node, t.slug),
  ],
)

/** Every SHA the kernel published for a build, kept for the build's life;
 * `work` mirrors the build's work membership, so the lookup index holds only
 * work builds (SPEC §7.2). */
export const buildPublishedShas = sqliteTable(
  'build_published_shas',
  {
    slug: text('slug')
      .notNull()
      .references(() => builds.slug, { onDelete: 'cascade' }),
    repo: text('repo').notNull(),
    sha: text('sha').notNull(),
    work: integer('work').notNull(),
  },
  (t) => [
    primaryKey({ columns: [t.slug, t.sha] }),
    index('build_published_sha_work').on(t.repo, t.sha, t.slug).where(sql`${t.work} = 1`),
  ],
)

/** Hosted PR attachments a build has not yet reclaimed, keyed by the hosting
 * event's seq, so out-of-order reclaims settle exactly. */
export const buildPendingAttachments = sqliteTable(
  'build_pending_attachments',
  {
    slug: text('slug')
      .notNull()
      .references(() => builds.slug, { onDelete: 'cascade' }),
    hostedSeq: integer('hosted_seq').notNull(),
  },
  (t) => [primaryKey({ columns: [t.slug, t.hostedSeq] })],
)

/** Settled, unaccepted attempts whose ticket rejection is still owed. */
export const buildPendingRejections = sqliteTable(
  'build_pending_rejections',
  {
    slug: text('slug')
      .notNull()
      .references(() => builds.slug, { onDelete: 'cascade' }),
    proposal: text('proposal').notNull(),
  },
  (t) => [primaryKey({ columns: [t.slug, t.proposal] })],
)

/** A node's latest observation payload per type and its value at the latest
 * checkpoint, behind the idle poll's divergence component. */
export const nodePollObservations = sqliteTable(
  'node_poll_observations',
  {
    slug: text('slug')
      .notNull()
      .references(() => builds.slug, { onDelete: 'cascade' }),
    type: text('type').notNull(),
    current: text('current').notNull(),
    atCheckpoint: text('at_checkpoint'),
    diverged: integer('diverged').notNull().default(1),
  },
  (t) => [primaryKey({ columns: [t.slug, t.type] })],
)

/** Each repository's wake head: the greatest wake position. */
export const repoWakePositions = sqliteTable('repo_wake_positions', {
  repo: text('repo').primaryKey(),
  position: integer('position').notNull(),
})

/** Each build's landing facts and the confirmed landing it is indexed under
 * (`landed_sha` set only while confirmed), behind `listLandings` (SPEC §7.2). */
export const buildLandingFacts = sqliteTable(
  'build_landing_facts',
  {
    slug: text('slug')
      .primaryKey()
      .references(() => builds.slug, { onDelete: 'cascade' }),
    repo: text('repo').notNull(),
    node: integer('node').notNull().default(0),
    mergedSha: text('merged_sha'),
    aborted: integer('aborted').notNull().default(0),
    prClosed: integer('pr_closed').notNull().default(0),
    contributionLanding: text('contribution_landing'),
    contribution: text('contribution'),
    landedSha: text('landed_sha'),
    landedContribution: text('landed_contribution'),
  },
  (t) => [
    index('build_landing_sha')
      .on(t.repo, t.landedSha, t.slug)
      .where(sql`${t.landedSha} IS NOT NULL`),
    index('build_landing_unrecorded')
      .on(t.repo, t.slug)
      .where(
        sql`${t.node} = 1 AND ${t.mergedSha} IS NOT NULL AND ${t.contributionLanding} IS NOT ${t.mergedSha}`,
      ),
  ],
)

/** The identities each confirmed landing transports. */
export const buildLandingTransports = sqliteTable(
  'build_landing_transports',
  {
    slug: text('slug')
      .notNull()
      .references(() => builds.slug, { onDelete: 'cascade' }),
    repo: text('repo').notNull(),
    identity: text('identity').notNull(),
  },
  (t) => [
    primaryKey({ columns: [t.slug, t.identity] }),
    index('build_landing_transport').on(t.repo, t.identity, t.slug),
  ],
)

/** Each repository's landing revision. */
export const repoLandingRevisions = sqliteTable('repo_landing_revisions', {
  repo: text('repo').primaryKey(),
  revision: integer('revision').notNull(),
})

export const operatorPresence = sqliteTable(
  'operator_presence',
  {
    repo: text('repo').notNull(),
    id: text('id').notNull(),
    host: text('host').notNull(),
    pid: integer('pid').notNull(),
    startedAt: text('started_at').notNull(),
    heartbeatAt: text('heartbeat_at').notNull(),
  },
  (t) => [primaryKey({ columns: [t.repo, t.id] })],
)

export const repoReadiness = sqliteTable('repo_readiness', {
  repo: text('repo').primaryKey(),
  head: integer('head').notNull().default(0),
  everNode: integer('ever_node').notNull().default(0),
})
