/**
 * The SQLite wake index (SPEC §7.2): per-build dispatch facts, two keyed
 * duty side tables, the node-poll observation table and the per-repository
 * wake head, all kept by triggers inside the writing transaction, so every
 * writer — an older binary on the same file included — keeps them exact.
 * The one exception is the persisted optimization state, which only a
 * current binary folds (`dispatch-optimization.ts`); every writer moves its
 * `optimization_written_through`, so a gap is folded once later.
 *
 * The trigger lists are generated from `events/wake.ts`, the node-polling
 * kinds and the fact-type lists, so they cannot drift from the TypeScript
 * fold the memory store and the backfill run. Triggers carry a version
 * suffix: a binary replaces only lower versions and leaves higher ones to
 * the newer binary that wrote them.
 */
import type { Database } from 'bun:sqlite'
import type { AbEvent } from '../../events/catalog'
import {
  isWakeBuildEventType,
  QUIET_BUILD_EVENT_TYPES,
  sqlTextList,
  WAKE_REPOSITORY_EVENT_TYPES,
} from '../../events/wake'
import {
  POLLING_IGNORED_PREFIXES,
  POLLING_IGNORED_TYPES,
  POLLING_OBSERVATION_TYPES,
} from '../../kernel/node-polling'
import {
  DISPATCH_FACT_EVENT_TYPES,
  foldDispatchEvent,
  initialDispatchFacts,
  OPTIMIZATION_FOLD_EVENT_TYPES,
  WORK_BUILD_COLUMNS,
  workDuties,
  type DispatchFacts,
} from '../dispatch-facts'
import type { ResolvedWorkBuildQuery } from '../wake-index'

export const DISPATCH_FACTS_TRIGGER_VERSION = 2

const V = `_v${DISPATCH_FACTS_TRIGGER_VERSION}`
const ISO = (value: string) => `strftime('%Y-%m-%dT%H:%M:%fZ', ${value})`
const J = (path: string) => `json_extract(NEW.payload, '${path}')`
const TEXT = (path: string) => `NULLIF(${J(path)}, '')`
const FACTS = `UPDATE build_dispatch_facts SET`
const ROW = `WHERE slug = NEW.build`

/** Columns whose change recomputes `work` and `due_at`; never those two. */
const COMPONENT_COLUMNS = [
  'is_open',
  'node',
  'merged_seen',
  'workspace_open',
  'reclaim_pending',
  'rejection_pending',
  'execution_instance',
  'audit_pending',
  'janitor_due',
  'node_idle_due',
  'node_command_at',
  'node_diverged_at',
  'lease_due',
  'optimization_due',
]

const WORK_EXPR = `(is_open = 1 OR (merged_seen = 1 AND workspace_open = 1) OR reclaim_pending = 1
 OR rejection_pending = 1 OR execution_instance IS NOT NULL OR audit_pending = 1)`
const DUE_EXPR = `(SELECT MIN(v) FROM (SELECT janitor_due AS v UNION ALL SELECT lease_due
 UNION ALL SELECT optimization_due UNION ALL SELECT CASE WHEN node = 1 THEN node_command_at END
 UNION ALL SELECT CASE WHEN node = 1 THEN node_diverged_at END
 UNION ALL SELECT CASE WHEN node = 1 THEN node_idle_due END))`

const DIFFERS = (a: string, b: string) =>
  `EXISTS (SELECT fullkey, type, atom FROM json_tree(${a}) EXCEPT SELECT fullkey, type, atom FROM json_tree(${b}))`

/** The trigger for one event-type condition. */
const onEvent = (name: string, when: string, body: string) =>
  `CREATE TRIGGER IF NOT EXISTS ab_dispatch_${name}${V} AFTER INSERT ON events WHEN ${when}
 BEGIN ${body} END;`
const typeIs = (...types: string[]) =>
  types.length === 1 ? `NEW.type = '${types[0]}'` : `NEW.type IN (${sqlTextList(types)})`

/** The SHA a publication fact published, as `publishedShaOf` reads it. */
const PUBLISHED_SHA = `NULLIF(CASE WHEN NEW.type = 'node.rewritten' THEN ${J('$.head')} ELSE ${J('$.sha')} END, '')`

const ADVANCE_FOR_BUILD = `INSERT INTO repo_change_positions(repo, position) SELECT repo, 1 FROM builds WHERE slug = NEW.build
 ON CONFLICT(repo) DO UPDATE SET position = position + 1;`

/**
 * The tables, indexes and triggers. Pure text; a unit test pins its hash to
 * `DISPATCH_FACTS_TRIGGER_VERSION`, so a trigger or list change must bump the
 * version (which makes every binary replace lower-version triggers).
 */
export const DISPATCH_FACTS_DDL = `
CREATE TABLE IF NOT EXISTS build_dispatch_facts (
  slug TEXT PRIMARY KEY REFERENCES builds(slug) ON DELETE CASCADE,
  repo TEXT NOT NULL,
  wake_position INTEGER NOT NULL DEFAULT 0,
  node INTEGER NOT NULL DEFAULT 0,
  is_open INTEGER NOT NULL DEFAULT 1,
  merged_seen INTEGER NOT NULL DEFAULT 0,
  workspace_open INTEGER NOT NULL DEFAULT 0,
  terminal_seen INTEGER NOT NULL DEFAULT 0,
  reclaim_pending INTEGER NOT NULL DEFAULT 0,
  rejection_pending INTEGER NOT NULL DEFAULT 0,
  execution_instance TEXT,
  audit_pending INTEGER NOT NULL DEFAULT 0,
  janitor_due TEXT,
  node_idle_due TEXT,
  node_command_at TEXT,
  node_diverged_at TEXT,
  lease_due TEXT,
  optimization_state TEXT,
  optimization_version INTEGER,
  optimization_written_through INTEGER,
  optimization_folded_through INTEGER,
  optimization_due TEXT,
  pr_number INTEGER,
  head_sha TEXT,
  target_branch TEXT,
  work INTEGER NOT NULL DEFAULT 1,
  due_at TEXT,
  own_branch TEXT,
  ticket_source TEXT,
  ticket_id TEXT
);
CREATE INDEX IF NOT EXISTS build_dispatch_wake ON build_dispatch_facts(repo, wake_position);
CREATE INDEX IF NOT EXISTS build_dispatch_work ON build_dispatch_facts(repo, slug) WHERE work = 1;
CREATE INDEX IF NOT EXISTS build_dispatch_due ON build_dispatch_facts(repo, due_at, slug) WHERE work = 1 AND due_at IS NOT NULL;
CREATE INDEX IF NOT EXISTS build_dispatch_pr ON build_dispatch_facts(repo, pr_number, slug) WHERE work = 1;
CREATE INDEX IF NOT EXISTS build_dispatch_sha ON build_dispatch_facts(repo, head_sha, slug) WHERE work = 1;
CREATE INDEX IF NOT EXISTS build_dispatch_branch ON build_dispatch_facts(repo, target_branch, slug) WHERE work = 1;
CREATE INDEX IF NOT EXISTS build_dispatch_own_branch ON build_dispatch_facts(repo, own_branch, slug) WHERE work = 1;
CREATE INDEX IF NOT EXISTS build_dispatch_ticket ON build_dispatch_facts(repo, ticket_source, ticket_id, slug) WHERE work = 1;
CREATE TABLE IF NOT EXISTS build_published_shas (
  slug TEXT NOT NULL REFERENCES builds(slug) ON DELETE CASCADE,
  repo TEXT NOT NULL,
  sha TEXT NOT NULL,
  work INTEGER NOT NULL,
  PRIMARY KEY (slug, sha)
);
CREATE INDEX IF NOT EXISTS build_published_sha_work ON build_published_shas(repo, sha, slug) WHERE work = 1;
CREATE TABLE IF NOT EXISTS build_pending_attachments (
  slug TEXT NOT NULL REFERENCES builds(slug) ON DELETE CASCADE,
  hosted_seq INTEGER NOT NULL,
  PRIMARY KEY (slug, hosted_seq)
);
CREATE TABLE IF NOT EXISTS build_pending_rejections (
  slug TEXT NOT NULL REFERENCES builds(slug) ON DELETE CASCADE,
  proposal TEXT NOT NULL,
  PRIMARY KEY (slug, proposal)
);
CREATE TABLE IF NOT EXISTS node_poll_observations (
  slug TEXT NOT NULL REFERENCES builds(slug) ON DELETE CASCADE,
  type TEXT NOT NULL,
  current TEXT NOT NULL,
  at_checkpoint TEXT,
  diverged INTEGER NOT NULL DEFAULT 1,
  PRIMARY KEY (slug, type)
);
CREATE TABLE IF NOT EXISTS repo_wake_positions (repo TEXT PRIMARY KEY, position INTEGER NOT NULL);
CREATE TRIGGER IF NOT EXISTS ab_dispatch_builds_created${V} AFTER INSERT ON builds BEGIN
 INSERT INTO repo_change_positions(repo, position) VALUES (NEW.repo, 1)
 ON CONFLICT(repo) DO UPDATE SET position = position + 1;
 INSERT INTO build_dispatch_facts(slug, repo, wake_position, own_branch, ticket_source, ticket_id)
 SELECT NEW.slug, NEW.repo, position, NULLIF(NEW.branch, ''), json_extract(NEW.ticket, '$.source'),
  json_extract(NEW.ticket, '$.id') FROM repo_change_positions WHERE repo = NEW.repo
 ON CONFLICT(slug) DO UPDATE SET wake_position = excluded.wake_position,
  own_branch = excluded.own_branch, ticket_source = excluded.ticket_source, ticket_id = excluded.ticket_id;
 UPDATE build_change_positions SET position = MAX(position,
  (SELECT p.position FROM repo_change_positions p WHERE p.repo = NEW.repo)) WHERE slug = NEW.slug;
 INSERT INTO repo_wake_positions(repo, position)
 SELECT repo, position FROM repo_change_positions WHERE repo = NEW.repo
 ON CONFLICT(repo) DO UPDATE SET position = MAX(position, excluded.position);
 END;
${onEvent(
  'wake',
  `NEW.type NOT IN (${sqlTextList(QUIET_BUILD_EVENT_TYPES)})`,
  `${ADVANCE_FOR_BUILD}
 ${FACTS} wake_position = (SELECT p.position FROM repo_change_positions p
  WHERE p.repo = build_dispatch_facts.repo) ${ROW};
 UPDATE build_change_positions SET position = MAX(position, (SELECT p.position
  FROM repo_change_positions p WHERE p.repo = build_change_positions.repo)) ${ROW.replace('slug', 'build_change_positions.slug')};
 INSERT INTO repo_wake_positions(repo, position)
 SELECT p.repo, p.position FROM builds b JOIN repo_change_positions p ON p.repo = b.repo WHERE b.slug = NEW.build
 ON CONFLICT(repo) DO UPDATE SET position = MAX(position, excluded.position);`,
)}
${onEvent(
  'created',
  typeIs('build.created'),
  `${FACTS} node = COALESCE(${J('$.kind')} = 'node', 0),
 target_branch = COALESCE(${TEXT('$.baseBranch')}, target_branch),
 node_command_at = CASE WHEN ${J('$.kind')} = 'node' THEN COALESCE(node_command_at, ${ISO('NEW.ts')}) ELSE node_command_at END ${ROW};`,
)}
${onEvent('completed', typeIs('build.completed'), `${FACTS} terminal_seen = 1 ${ROW};`)}
${onEvent(
  'aborted',
  typeIs('build.aborted'),
  `${FACTS} janitor_due = CASE WHEN terminal_seen = 0 THEN NULL ELSE janitor_due END, terminal_seen = 1 ${ROW};`,
)}
${onEvent('merged', typeIs('pr.merged'), `${FACTS} merged_seen = 1 ${ROW};`)}
${onEvent(
  'workspace_open',
  typeIs('workspace.provisioned', 'workspace.cleanup-required'),
  `${FACTS} workspace_open = 1 ${ROW};`,
)}
${onEvent('workspace_released', typeIs('workspace.released'), `${FACTS} workspace_open = 0 ${ROW};`)}
${onEvent(
  'execution_started',
  typeIs('execution.started'),
  `${FACTS} execution_instance = ${TEXT('$.instance')} ${ROW};`,
)}
${onEvent(
  'execution_ended',
  typeIs('execution.ended'),
  `${FACTS} execution_instance = CASE WHEN execution_instance = ${J('$.instance')} THEN NULL ELSE execution_instance END ${ROW};`,
)}
${onEvent(
  'landed',
  typeIs('integration.landed'),
  `${FACTS} audit_pending = COALESCE(${J('$.operation')} <> '', 0) ${ROW};`,
)}
${onEvent('audited', typeIs('integration.audited'), `${FACTS} audit_pending = 0 ${ROW};`)}
${onEvent(
  'janitor_failed',
  typeIs('build.janitor-attempt-failed'),
  `${FACTS} janitor_due = ${ISO(J('$.nextAttemptAt'))} ${ROW};`,
)}
${onEvent('janitor_recovered', typeIs('build.janitor-recovered'), `${FACTS} janitor_due = NULL ${ROW};`)}
${onEvent(
  'pr',
  typeIs('pr.opened', 'finalize.completed'),
  `${FACTS} pr_number = COALESCE(${J('$.pr.number')}, pr_number),
 head_sha = COALESCE(${TEXT('$.pr.headSha')}, head_sha) ${ROW};`,
)}
${onEvent(
  'sha',
  typeIs('publication.requested', 'node.opened'),
  `${FACTS} head_sha = COALESCE(${TEXT('$.sha')}, head_sha) ${ROW};`,
)}
${onEvent(
  'rewritten_head',
  typeIs('node.rewritten'),
  `${FACTS} head_sha = COALESCE(${TEXT('$.head')}, head_sha) ${ROW};`,
)}
${onEvent(
  'published',
  `${typeIs('publication.requested', 'node.opened', 'node.rewritten')} AND ${PUBLISHED_SHA} IS NOT NULL`,
  `INSERT OR IGNORE INTO build_published_shas(slug, repo, sha, work)
 SELECT NEW.build, f.repo, lower(${PUBLISHED_SHA}), f.work FROM build_dispatch_facts f ${ROW.replace('slug', 'f.slug')};`,
)}
${onEvent(
  'restacked_head',
  typeIs('restack.completed'),
  `${FACTS} head_sha = COALESCE(${TEXT('$.headSha')}, head_sha) ${ROW};`,
)}
${onEvent(
  'observed_head',
  typeIs('restack.rewritten', 'reconcile.rewritten'),
  `${FACTS} head_sha = COALESCE(${TEXT('$.observedHead')}, ${TEXT('$.headSha')}, head_sha) ${ROW};`,
)}
${onEvent(
  'reconciled_head',
  typeIs('reconcile.completed'),
  `${FACTS} head_sha = COALESCE(${TEXT('$.headSha')}, head_sha) ${ROW} AND node = 0;`,
)}
${onEvent(
  'reparented',
  typeIs('node.parent-accepted'),
  `${FACTS} target_branch = COALESCE(${TEXT('$.next.branch')}, target_branch) ${ROW} AND node = 1;`,
)}
${onEvent(
  'branch',
  typeIs('target.moved', 'target.rewritten', 'target.rewrite-cleared'),
  `${FACTS} target_branch = COALESCE(${TEXT('$.branch')}, target_branch) ${ROW};`,
)}
${onEvent(
  'optimization_written',
  typeIs(...OPTIMIZATION_FOLD_EVENT_TYPES),
  `${FACTS} optimization_written_through = MAX(COALESCE(optimization_written_through, 0), NEW.seq) ${ROW};`,
)}
${onEvent(
  'hosted',
  typeIs('pr-attachment.hosted'),
  `INSERT OR IGNORE INTO build_pending_attachments(slug, hosted_seq) VALUES (NEW.build, NEW.seq);
 ${FACTS} reclaim_pending = 1 ${ROW};`,
)}
${onEvent(
  'reclaimed',
  typeIs('pr-attachment.reclaimed'),
  `DELETE FROM build_pending_attachments WHERE slug = NEW.build
  AND hosted_seq = ${J('$.hostedSeq')} AND hosted_seq < NEW.seq;
 ${FACTS} reclaim_pending = EXISTS (SELECT 1 FROM build_pending_attachments WHERE slug = NEW.build) ${ROW};`,
)}
${onEvent(
  'settled',
  `${typeIs('attempt.settled')} AND ${TEXT('$.attempt.proposal')} IS NOT NULL
 AND ${J('$.outcome')} NOT IN ('accepted', 'merged-unmeasured')`,
  `INSERT OR IGNORE INTO build_pending_rejections(slug, proposal) VALUES (NEW.build, ${J('$.attempt.proposal')});
 ${FACTS} rejection_pending = 1 ${ROW};`,
)}
${onEvent(
  'ticket_rejected',
  typeIs('attempt.ticket-rejected'),
  `DELETE FROM build_pending_rejections WHERE slug = NEW.build AND proposal = ${J('$.proposal')};
 ${FACTS} rejection_pending = EXISTS (SELECT 1 FROM build_pending_rejections WHERE slug = NEW.build) ${ROW};`,
)}
${onEvent(
  'node_command',
  `NEW.type NOT IN (${sqlTextList([...POLLING_IGNORED_TYPES, ...POLLING_OBSERVATION_TYPES])})
 AND ${POLLING_IGNORED_PREFIXES.map((prefix) => `substr(NEW.type, 1, ${prefix.length}) <> '${prefix}'`).join(' AND ')}`,
  `${FACTS} node_command_at = ${ISO('NEW.ts')} ${ROW} AND node = 1 AND node_command_at IS NULL;`,
)}
${onEvent(
  'node_observed',
  typeIs(...POLLING_OBSERVATION_TYPES),
  `INSERT INTO node_poll_observations(slug, type, current)
 SELECT NEW.build, NEW.type, json(NEW.payload) FROM build_dispatch_facts WHERE slug = NEW.build AND node = 1
 ON CONFLICT(slug, type) DO UPDATE SET current = excluded.current;
 UPDATE node_poll_observations SET diverged = (at_checkpoint IS NULL
  OR ${DIFFERS('node_poll_observations.current', 'node_poll_observations.at_checkpoint')}
  OR ${DIFFERS('node_poll_observations.at_checkpoint', 'node_poll_observations.current')})
 WHERE slug = NEW.build AND type = NEW.type;
 ${FACTS} node_diverged_at = CASE WHEN EXISTS (SELECT 1 FROM node_poll_observations
  WHERE slug = NEW.build AND diverged = 1) THEN COALESCE(node_diverged_at, ${ISO('NEW.ts')}) END
 ${ROW} AND node = 1;`,
)}
${onEvent(
  'node_checked',
  typeIs('node.poll-checked'),
  `UPDATE node_poll_observations SET at_checkpoint = current, diverged = 0 WHERE slug = NEW.build;
 ${FACTS} node_command_at = NULL, node_diverged_at = NULL,
 node_idle_due = MAX(strftime('%Y-%m-%dT%H:%M:%fZ', NEW.ts, '+' || ${J('$.nodeIdlePollSeconds')} || ' seconds'),
  strftime('%Y-%m-%dT%H:%M:%fZ', ${J('$.unchangedSince')}, '+' || ${J('$.nodeIdleAfterSeconds')} || ' seconds'))
 ${ROW} AND node = 1;`,
)}
CREATE TRIGGER IF NOT EXISTS ab_dispatch_open_inserted${V} AFTER INSERT ON open_builds BEGIN
 INSERT INTO build_dispatch_facts(slug, repo, is_open) VALUES (NEW.slug, NEW.repo, 1)
 ON CONFLICT(slug) DO UPDATE SET is_open = 1; END;
CREATE TRIGGER IF NOT EXISTS ab_dispatch_open_deleted${V} AFTER DELETE ON open_builds BEGIN
 UPDATE build_dispatch_facts SET is_open = 0 WHERE slug = OLD.slug; END;
CREATE TRIGGER IF NOT EXISTS ab_dispatch_lease${V} AFTER UPDATE OF lease_holder, lease_expires_at ON builds BEGIN
 UPDATE build_dispatch_facts SET lease_due = CASE WHEN NEW.lease_holder IS NOT NULL
  THEN ${ISO('NEW.lease_expires_at')} END WHERE slug = NEW.slug; END;
CREATE TRIGGER IF NOT EXISTS ab_dispatch_repo_wake${V} AFTER INSERT ON repo_events
 WHEN NEW.type IN (${sqlTextList(WAKE_REPOSITORY_EVENT_TYPES)}) BEGIN
 INSERT INTO repo_change_positions(repo, position) VALUES (NEW.repo, 1)
 ON CONFLICT(repo) DO UPDATE SET position = position + 1;
 INSERT INTO repo_wake_positions(repo, position)
 SELECT repo, position FROM repo_change_positions WHERE repo = NEW.repo
 ON CONFLICT(repo) DO UPDATE SET position = MAX(position, excluded.position); END;
CREATE TRIGGER IF NOT EXISTS ab_dispatch_derive_inserted${V} AFTER INSERT ON build_dispatch_facts BEGIN
 UPDATE build_dispatch_facts SET work = ${WORK_EXPR}, due_at = ${DUE_EXPR} WHERE slug = NEW.slug; END;
CREATE TRIGGER IF NOT EXISTS ab_dispatch_derive_updated${V}
 AFTER UPDATE OF ${COMPONENT_COLUMNS.join(', ')} ON build_dispatch_facts BEGIN
 UPDATE build_dispatch_facts SET work = ${WORK_EXPR}, due_at = ${DUE_EXPR} WHERE slug = NEW.slug; END;
CREATE TRIGGER IF NOT EXISTS ab_dispatch_published_work${V} AFTER UPDATE OF work ON build_dispatch_facts
 WHEN OLD.work IS NOT NEW.work BEGIN
 UPDATE build_published_shas SET work = NEW.work WHERE slug = NEW.slug; END;
`

/** The wake feed: the wake head plus an index range scan, one snapshot. */
export const WAKE_FEED_SQL = `SELECT h.head AS head, f.slug AS slug, CAST(f.wake_position AS TEXT) AS position
FROM (SELECT CAST(COALESCE((SELECT position FROM repo_wake_positions WHERE repo = ?1), 0) AS TEXT) AS head) h
LEFT JOIN build_dispatch_facts f INDEXED BY build_dispatch_wake ON f.repo = ?1 AND f.wake_position > ?2
ORDER BY f.wake_position`

export const WAKE_HEAD_SQL = `SELECT CAST(position AS TEXT) AS position FROM repo_wake_positions WHERE repo = ?1`

/** The fold-type rows of one node strictly between two seqs: the gap an
 * append folds into the persisted optimization state. */
export const OPTIMIZATION_GAP_SQL = `SELECT seq, ts, actor, type, payload FROM events INDEXED BY events_type_build_seq
WHERE type IN (${sqlTextList(OPTIMIZATION_FOLD_EVENT_TYPES)}) AND build = ? AND seq > ? AND seq < ?
ORDER BY seq`

/** One `listWorkBuilds` statement per query kind, each a range of a partial
 * index over work builds only. */
export function workBuildsQuery(
  repo: string,
  query: ResolvedWorkBuildQuery,
): { sql: string; params: (string | number)[] } {
  const select = (index: string, where: string, order: string) =>
    `SELECT ${WORK_BUILD_COLUMNS} FROM build_dispatch_facts f INDEXED BY ${index}
WHERE f.repo = ? AND f.work = 1${where} ORDER BY ${order}`
  switch (query.kind) {
    case 'all':
      return { sql: select('build_dispatch_work', '', 'f.slug'), params: [repo] }
    case 'dueBy':
      return {
        sql: select(
          'build_dispatch_due',
          ' AND f.due_at IS NOT NULL AND f.due_at <= ?',
          'f.due_at, f.slug',
        ),
        params: [repo, query.value],
      }
    case 'prNumber':
      return {
        sql: select('build_dispatch_pr', ' AND f.pr_number = ?', 'f.slug'),
        params: [repo, query.value],
      }
    case 'headSha':
      return {
        sql: select('build_dispatch_sha', ' AND f.head_sha = ?', 'f.slug'),
        params: [repo, query.value],
      }
    case 'targetBranch':
      return {
        sql: select('build_dispatch_branch', ' AND f.target_branch = ?', 'f.slug'),
        params: [repo, query.value],
      }
    case 'branch':
      return {
        sql: select('build_dispatch_own_branch', ' AND f.own_branch = ?', 'f.slug'),
        params: [repo, query.value],
      }
    case 'ticket':
      return {
        sql: select(
          'build_dispatch_ticket',
          ' AND f.ticket_source = ? AND f.ticket_id = ?',
          'f.slug',
        ),
        params: [repo, query.value.source, query.value.id],
      }
    case 'publishedSha':
      return {
        sql: `SELECT ${WORK_BUILD_COLUMNS} FROM build_published_shas p INDEXED BY build_published_sha_work
JOIN build_dispatch_facts f ON f.slug = p.slug
WHERE p.repo = ? AND p.sha = ? AND p.work = 1 AND f.work = 1 ORDER BY f.slug`,
        params: [repo, query.value],
      }
  }
}

const VERSIONED = /^ab_dispatch_.*_v(\d+)$/

/** The highest trigger version on the file, or undefined when none. */
function installedVersion(sqlite: Database): { names: string[]; max?: number } {
  const names = (
    sqlite
      .query(
        "SELECT name FROM sqlite_master WHERE type = 'trigger' AND name LIKE 'ab\\_dispatch\\_%' ESCAPE '\\'",
      )
      .all() as { name: string }[]
  ).map((row) => row.name)
  const versions = names.flatMap((name) => {
    const match = VERSIONED.exec(name)
    return match ? [Number(match[1])] : []
  })
  return { names, ...(versions.length > 0 ? { max: Math.max(...versions) } : {}) }
}

/**
 * Install the wake index. Process start costs one `sqlite_master` lookup once
 * triggers at this version or higher exist; a newer binary's higher version
 * is left alone. Otherwise, under BEGIN IMMEDIATE with a recheck, lower
 * versions are dropped, the objects are created and, only when the tables
 * are new, existing builds are backfilled once.
 */
export function ensureDispatchFacts(sqlite: Database): void {
  const current = () => (installedVersion(sqlite).max ?? 0) >= DISPATCH_FACTS_TRIGGER_VERSION
  if (current()) return
  sqlite
    .transaction(() => {
      const installed = installedVersion(sqlite)
      if ((installed.max ?? 0) >= DISPATCH_FACTS_TRIGGER_VERSION) return
      for (const name of installed.names) sqlite.exec(`DROP TRIGGER IF EXISTS "${name}"`)
      const absent = (table: string) =>
        sqlite
          .query("SELECT 1 AS present FROM sqlite_master WHERE type = 'table' AND name = ?")
          .get(table) === null
      const fresh = absent('build_dispatch_facts')
      const beforeV2 = !fresh && absent('build_published_shas')
      if (beforeV2) addV2Columns(sqlite)
      sqlite.exec(DISPATCH_FACTS_DDL)
      if (fresh) backfillDispatchFacts(sqlite)
      else if (beforeV2) fillV2Facts(sqlite)
    })
    .immediate()
}

/** The columns version 2 added to `build_dispatch_facts`. */
const V2_COLUMNS = ['own_branch', 'ticket_source', 'ticket_id'] as const

/** Add the version-2 columns a version-1 table lacks, before the DDL indexes
 * them (SQLite has no `ADD COLUMN IF NOT EXISTS`). */
function addV2Columns(sqlite: Database): void {
  const present = new Set(
    (
      sqlite.query("SELECT name FROM pragma_table_info('build_dispatch_facts')").all() as {
        name: string
      }[]
    ).map((row) => row.name),
  )
  for (const column of V2_COLUMNS)
    if (!present.has(column))
      sqlite.exec(`ALTER TABLE build_dispatch_facts ADD COLUMN ${column} TEXT`)
}

/**
 * The version-2 facts for existing rows, once (a migration, never a read
 * path): each build's own branch and ticket from its record, and every SHA
 * its log says the kernel published, carrying the build's current `work`.
 */
export function fillV2Facts(sqlite: Database): void {
  sqlite.exec(`UPDATE build_dispatch_facts SET
  own_branch = (SELECT NULLIF(b.branch, '') FROM builds b WHERE b.slug = build_dispatch_facts.slug),
  ticket_source = (SELECT json_extract(b.ticket, '$.source') FROM builds b WHERE b.slug = build_dispatch_facts.slug),
  ticket_id = (SELECT json_extract(b.ticket, '$.id') FROM builds b WHERE b.slug = build_dispatch_facts.slug)`)
  const sha = `NULLIF(CASE WHEN e.type = 'node.rewritten' THEN json_extract(e.payload, '$.head')
  ELSE json_extract(e.payload, '$.sha') END, '')`
  sqlite.exec(`INSERT OR IGNORE INTO build_published_shas(slug, repo, sha, work)
  SELECT e.build, f.repo, lower(${sha}), f.work FROM events e JOIN build_dispatch_facts f ON f.slug = e.build
  WHERE e.type IN ('publication.requested', 'node.opened', 'node.rewritten') AND ${sha} IS NOT NULL`)
}

type EventRow = { build: string; seq: number; ts: string; type: string; payload: string }

const parseRow = (row: EventRow) => ({ ...row, payload: JSON.parse(row.payload) as unknown })

/**
 * The one-time backfill (SPEC §7.2 migration rule). A build's wake position
 * is its change position when its latest write is a wake type (an unknown
 * type counts as wake; a build without events was last written by its
 * creation), else 0. The repository wake head is the greatest of them; the
 * change counter never moves. Duties, due inputs and mapping come from the
 * TypeScript fold over the relevant event types; work node builds fold their
 * whole log once for the node-poll inputs, and their optimization state once.
 */
export function backfillDispatchFacts(sqlite: Database): void {
  const builds = sqlite
    .query(
      `SELECT b.slug AS slug, b.repo AS repo, b.lease_holder AS leaseHolder, b.lease_expires_at AS leaseExpiresAt,
       CAST(COALESCE(c.position, 0) AS TEXT) AS position, o.slug IS NOT NULL AS open
       FROM builds b LEFT JOIN build_change_positions c ON c.slug = b.slug LEFT JOIN open_builds o ON o.slug = b.slug`,
    )
    .all() as {
    slug: string
    repo: string
    leaseHolder: string | null
    leaseExpiresAt: string | null
    position: string
    open: number
  }[]
  if (builds.length === 0) return
  const latest = new Map(
    (
      sqlite
        .query(
          `SELECT e.build AS build, e.type AS type FROM events e
           JOIN (SELECT build, MAX(seq) AS seq FROM events GROUP BY build) m ON m.build = e.build AND m.seq = e.seq`,
        )
        .all() as { build: string; type: string }[]
    ).map((row) => [row.build, row.type]),
  )
  const written = new Map(
    (
      sqlite
        .query(
          `SELECT build, MAX(seq) AS seq FROM events WHERE type IN (${sqlTextList(OPTIMIZATION_FOLD_EVENT_TYPES)}) GROUP BY build`,
        )
        .all() as { build: string; seq: number }[]
    ).map((row) => [row.build, row.seq]),
  )
  const facts = new Map<string, DispatchFacts>()
  for (const build of builds) {
    const fresh = initialDispatchFacts()
    fresh.open = build.open === 1
    fresh.leaseDue =
      build.leaseHolder !== null && build.leaseExpiresAt !== null
        ? new Date(Date.parse(build.leaseExpiresAt)).toISOString()
        : null
    facts.set(build.slug, fresh)
  }
  const select = sqlite.query(
    `SELECT build, seq, ts, type, payload FROM events WHERE type IN (${sqlTextList(DISPATCH_FACT_EVENT_TYPES)}) ORDER BY build, seq`,
  )
  for (const row of select.iterate() as Iterable<EventRow>) {
    const target = facts.get(row.build)
    if (target) foldDispatchEvent(target, parseRow(row), { nodePoll: false })
  }
  const workNodes = builds.filter((build) => {
    const state = facts.get(build.slug)!
    return state.node && workDuties(state).length > 0
  })
  const log = sqlite.query(
    `SELECT build, seq, ts, type, payload FROM events WHERE build = ? ORDER BY seq`,
  )
  for (const build of workNodes) {
    // A node's polling inputs depend on nearly every type, so its whole log
    // is folded once; the scalar facts fold again to the same values.
    const state = initialDispatchFacts()
    const previous = facts.get(build.slug)!
    state.open = previous.open
    state.leaseDue = previous.leaseDue
    for (const row of log.iterate(build.slug) as Iterable<EventRow>)
      foldDispatchEvent(state, parseRow(row))
    facts.set(build.slug, state)
  }
  const optimization = new Map<
    string,
    { state: unknown; version: number; due: string | null; folded: number }
  >()
  const workNodeSlugs = new Set(workNodes.map((build) => build.slug))
  const foldable = workNodes.filter((build) => written.has(build.slug))
  if (foldable.length > 0) {
    // The optimization fold loads the reducer modules, which a store open
    // otherwise never evaluates; only a file with work nodes to fold pays it.
    const module = import.meta.require(
      '../dispatch-optimization',
    ) as typeof import('../dispatch-optimization')
    const rows = sqlite.query(
      `SELECT build, seq, ts, type, payload, actor FROM events INDEXED BY events_type_build_seq
       WHERE type IN (${sqlTextList(OPTIMIZATION_FOLD_EVENT_TYPES)}) AND build = ? ORDER BY seq`,
    )
    for (const build of foldable) {
      const events = (rows.all(build.slug) as (EventRow & { actor: string })[]).map(
        (row) => ({ ...parseRow(row), actor: JSON.parse(row.actor) }) as unknown as AbEvent,
      )
      const folded = module.foldOptimizationFacts(undefined, events)
      optimization.set(build.slug, {
        state: folded.state ?? null,
        version: module.OPTIMIZATION_STATE_VERSION,
        due: folded.due,
        folded: written.get(build.slug)!,
      })
    }
  }
  const insert = sqlite.query(
    `INSERT INTO build_dispatch_facts (slug, repo, wake_position, node, is_open, merged_seen, workspace_open,
     terminal_seen, reclaim_pending, rejection_pending, execution_instance, audit_pending, janitor_due,
     node_idle_due, node_command_at, node_diverged_at, lease_due, optimization_state, optimization_version,
     optimization_written_through, optimization_folded_through, optimization_due, pr_number, head_sha, target_branch)
     VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
     ON CONFLICT(slug) DO NOTHING`,
  )
  const attachment = sqlite.query(
    'INSERT OR IGNORE INTO build_pending_attachments(slug, hosted_seq) VALUES (?, ?)',
  )
  const rejection = sqlite.query(
    'INSERT OR IGNORE INTO build_pending_rejections(slug, proposal) VALUES (?, ?)',
  )
  const observation = sqlite.query(
    'INSERT OR IGNORE INTO node_poll_observations(slug, type, current, at_checkpoint, diverged) VALUES (?, ?, ?, ?, ?)',
  )
  const heads = new Map<string, bigint>()
  for (const build of builds) {
    const state = facts.get(build.slug)!
    const type = latest.get(build.slug)
    const wake = type === undefined || isWakeBuildEventType(type) ? BigInt(build.position) : 0n
    if (wake > (heads.get(build.repo) ?? 0n)) heads.set(build.repo, wake)
    const node = workNodeSlugs.has(build.slug)
    const opt = optimization.get(build.slug)
    insert.run(
      build.slug,
      build.repo,
      wake,
      state.node ? 1 : 0,
      state.open ? 1 : 0,
      state.mergedSeen ? 1 : 0,
      state.workspaceOpen ? 1 : 0,
      state.terminalSeen ? 1 : 0,
      state.pendingAttachments.size > 0 ? 1 : 0,
      state.pendingRejections.size > 0 ? 1 : 0,
      state.executionInstance,
      state.auditPending ? 1 : 0,
      state.janitorDue,
      node ? state.nodeIdleDue : null,
      node ? state.nodeCommandAt : null,
      node ? state.nodeDivergedAt : null,
      state.leaseDue,
      opt ? JSON.stringify(opt.state) : null,
      opt ? opt.version : null,
      written.get(build.slug) ?? null,
      opt ? opt.folded : null,
      opt ? opt.due : null,
      state.prNumber,
      state.headSha,
      state.targetBranch,
    )
    for (const seq of state.pendingAttachments) attachment.run(build.slug, seq)
    for (const proposal of state.pendingRejections) rejection.run(build.slug, proposal)
    if (node)
      for (const [type, entry] of state.observations)
        observation.run(
          build.slug,
          type,
          entry.current,
          entry.atCheckpoint,
          entry.current !== entry.atCheckpoint ? 1 : 0,
        )
  }
  const head = sqlite.query(
    'INSERT INTO repo_wake_positions(repo, position) VALUES (?, ?) ON CONFLICT(repo) DO UPDATE SET position = MAX(position, excluded.position)',
  )
  for (const [repo, position] of heads) head.run(repo, position)
  fillV2Facts(sqlite)
}
