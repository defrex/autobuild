import { READINESS_FACT_EVENT_TYPES } from '../readiness'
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
  DISPATCH_FACT_V3_EVENT_TYPES,
  foldDispatchEvent,
  initialDispatchFacts,
  OPTIMIZATION_FOLD_EVENT_TYPES,
  WORK_BUILD_COLUMNS,
  workDuties,
  type DispatchFacts,
} from '../dispatch-facts'
import {
  confirmedLanding,
  foldLandingEvent,
  initialLandingFacts,
  LANDING_FACT_EVENT_TYPES,
  transportedBy,
  type LandingFacts,
} from '../landing-facts'
import type { LandingEntry, ResolvedLandingQuery } from '../landing-index'
import type { ResolvedRelatedBuildQuery, ResolvedWorkBuildQuery } from '../wake-index'

export const DISPATCH_FACTS_TRIGGER_VERSION = 5

const V = `_v${DISPATCH_FACTS_TRIGGER_VERSION}`
const ISO = (value: string) => `strftime('%Y-%m-%dT%H:%M:%fZ', ${value})`
const J = (path: string) => `json_extract(NEW.payload, '${path}')`
const TEXT = (path: string) => `NULLIF(${J(path)}, '')`
/** A payload string at `path`, or NULL when it is absent or not a string. */
const STR = (path: string) =>
  `CASE WHEN json_type(NEW.payload, '${path}') = 'text' THEN ${J(path)} END`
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
/** Record the nodes `paths` name as the build's node targets (insert-only). */
const NODE_TARGETS = (...paths: string[]) =>
  `INSERT OR IGNORE INTO build_node_targets(slug, repo, node)
 SELECT b.slug, b.repo, t.node FROM builds b JOIN (${paths.map((path) => `SELECT ${STR(path)} AS node`).join(' UNION ALL ')}) t
 WHERE b.slug = NEW.build AND t.node IS NOT NULL;`

/** Clear the entered ticket wait. */
const WAIT_CLEARED = `wait_id = NULL, wait_escalation = NULL`

/** The v3 columns, added to an older table before the DDL's indexes name them. */
export const DISPATCH_FACTS_V3_COLUMNS: readonly [string, string][] = [
  ['wait_pending', 'INTEGER NOT NULL DEFAULT 0'],
  ['wait_id', 'TEXT'],
  ['wait_escalation', 'TEXT'],
  ['pr_live', 'INTEGER NOT NULL DEFAULT 0'],
  ['node_target', 'TEXT'],
  ['ticket_id', 'TEXT'],
  ['slot_idle_rules', 'TEXT'],
]

/** The confirmed landing's SHA for a landing-facts row `r`, else NULL (the
 * `confirmedLanding` rule). */
const LANDED_SHA = (r: string) => `CASE WHEN ${r}.merged_sha IS NOT NULL AND ${r}.aborted = 0
 AND ${r}.pr_closed = 0 AND (${r}.node = 0 OR ${r}.contribution_landing = ${r}.merged_sha)
 THEN ${r}.merged_sha END`
/** A confirmed node landing's contribution JSON, else NULL. */
const LANDED_CONTRIBUTION = (r: string) =>
  `CASE WHEN ${r}.node = 1 AND (${LANDED_SHA(r)}) IS NOT NULL THEN COALESCE(${r}.contribution, '[]') END`
const LANDING = `UPDATE build_landing_facts SET`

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
  ${DISPATCH_FACTS_V3_COLUMNS.map(([name, type]) => `${name} ${type}`).join(',\n  ')}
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
CREATE INDEX IF NOT EXISTS build_dispatch_execution ON build_dispatch_facts(repo, slug) WHERE execution_instance IS NOT NULL;
CREATE INDEX IF NOT EXISTS build_dispatch_ticket_wait ON build_dispatch_facts(repo, slug) WHERE work = 1 AND (wait_pending = 1 OR wait_id IS NOT NULL);
CREATE INDEX IF NOT EXISTS build_dispatch_node ON build_dispatch_facts(repo, slug) WHERE is_open = 1 AND node = 1;
CREATE INDEX IF NOT EXISTS build_dispatch_open_pr ON build_dispatch_facts(repo, slug) WHERE is_open = 1 AND pr_live = 1 AND node_target IS NULL;
CREATE INDEX IF NOT EXISTS build_dispatch_slot ON build_dispatch_facts(repo, slot_idle_rules, slug) WHERE is_open = 1;
CREATE INDEX IF NOT EXISTS build_dispatch_related_ticket ON build_dispatch_facts(repo, ticket_id, slug) WHERE ticket_id IS NOT NULL;
CREATE TABLE IF NOT EXISTS build_node_targets (
  slug TEXT NOT NULL REFERENCES builds(slug) ON DELETE CASCADE,
  repo TEXT NOT NULL,
  node TEXT NOT NULL,
  PRIMARY KEY (slug, node)
);
CREATE INDEX IF NOT EXISTS build_node_targets_node ON build_node_targets(repo, node, slug);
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
 node_target = ${STR('$.target.build')},
 node_command_at = CASE WHEN ${J('$.kind')} = 'node' THEN COALESCE(node_command_at, ${ISO('NEW.ts')}) ELSE node_command_at END ${ROW};
 ${NODE_TARGETS('$.target.build')}`,
)}
${onEvent(
  'parent_targets',
  typeIs('node.parent-requested', 'node.parent-accepted'),
  NODE_TARGETS('$.old.target.build', '$.next.target.build'),
)}
${onEvent('wait_requested', typeIs('wait.requested'), `${FACTS} wait_pending = 1 ${ROW};`)}
${onEvent('wait_refused', typeIs('wait.refused'), `${FACTS} wait_pending = 0 ${ROW};`)}
${onEvent(
  'wait_entered',
  typeIs('wait.entered'),
  `${FACTS} wait_pending = 0 ${ROW};
 ${FACTS} wait_id = ${J('$.id')}, wait_escalation = ${J('$.escalation')}
 ${ROW} AND ${STR('$.id')} IS NOT NULL AND ${STR('$.escalation')} IS NOT NULL;`,
)}
${onEvent(
  'wait_ended',
  typeIs('wait.ended'),
  `${FACTS} ${WAIT_CLEARED} ${ROW} AND wait_id = ${STR('$.id')};`,
)}
${onEvent(
  'wait_answered',
  typeIs('escalation.answered'),
  `${FACTS} ${WAIT_CLEARED} ${ROW} AND wait_escalation = ${STR('$.id')};`,
)}
${onEvent(
  'wait_unresolvable',
  `${typeIs('escalation.raised')} AND ${J('$.policyCause')} = 'wait-unresolvable'`,
  `${FACTS} ${WAIT_CLEARED} ${ROW};`,
)}
${onEvent('pr_conflicted', typeIs('pr.conflicted'), `${FACTS} pr_live = 1 ${ROW};`)}
${onEvent('pr_closed', typeIs('pr.closed'), `${FACTS} pr_live = 0 ${ROW};`)}
${onEvent('completed', typeIs('build.completed'), `${FACTS} terminal_seen = 1 ${ROW};`)}
${onEvent(
  'aborted',
  typeIs('build.aborted'),
  `${FACTS} janitor_due = CASE WHEN terminal_seen = 0 THEN NULL ELSE janitor_due END, terminal_seen = 1 ${ROW};`,
)}
${onEvent('merged', typeIs('pr.merged'), `${FACTS} merged_seen = 1, pr_live = 0 ${ROW};`)}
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
  `${FACTS} pr_live = 1, pr_number = COALESCE(${J('$.pr.number')}, pr_number),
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
  `${FACTS} target_branch = COALESCE(${TEXT('$.next.branch')}, target_branch),
 node_target = ${STR('$.next.target.build')} ${ROW} AND node = 1;`,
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
CREATE TRIGGER IF NOT EXISTS ab_dispatch_slot_changed${V} AFTER UPDATE OF position ON build_change_positions
 WHEN NEW.position <> OLD.position BEGIN
 UPDATE build_dispatch_facts SET slot_idle_rules = NULL WHERE slug = NEW.slug AND slot_idle_rules IS NOT NULL; END;
CREATE TRIGGER IF NOT EXISTS ab_dispatch_derive_inserted${V} AFTER INSERT ON build_dispatch_facts BEGIN
 UPDATE build_dispatch_facts SET work = ${WORK_EXPR}, due_at = ${DUE_EXPR} WHERE slug = NEW.slug; END;
CREATE TRIGGER IF NOT EXISTS ab_dispatch_derive_updated${V}
 AFTER UPDATE OF ${COMPONENT_COLUMNS.join(', ')} ON build_dispatch_facts BEGIN
 UPDATE build_dispatch_facts SET work = ${WORK_EXPR}, due_at = ${DUE_EXPR} WHERE slug = NEW.slug; END;
CREATE TRIGGER IF NOT EXISTS ab_dispatch_published_work${V} AFTER UPDATE OF work ON build_dispatch_facts
 WHEN OLD.work IS NOT NEW.work BEGIN
 UPDATE build_published_shas SET work = NEW.work WHERE slug = NEW.slug; END;
CREATE TABLE IF NOT EXISTS build_landing_facts (
  slug TEXT PRIMARY KEY REFERENCES builds(slug) ON DELETE CASCADE,
  repo TEXT NOT NULL,
  node INTEGER NOT NULL DEFAULT 0,
  merged_sha TEXT,
  aborted INTEGER NOT NULL DEFAULT 0,
  pr_closed INTEGER NOT NULL DEFAULT 0,
  contribution_landing TEXT,
  contribution TEXT,
  landed_sha TEXT,
  landed_contribution TEXT
);
CREATE INDEX IF NOT EXISTS build_landing_sha ON build_landing_facts(repo, landed_sha, slug) WHERE landed_sha IS NOT NULL;
CREATE INDEX IF NOT EXISTS build_landing_unrecorded ON build_landing_facts(repo, slug) WHERE node = 1 AND merged_sha IS NOT NULL AND contribution_landing IS NOT merged_sha;
CREATE TABLE IF NOT EXISTS build_landing_transports (
  slug TEXT NOT NULL REFERENCES builds(slug) ON DELETE CASCADE,
  repo TEXT NOT NULL,
  identity TEXT NOT NULL,
  PRIMARY KEY (slug, identity)
);
CREATE INDEX IF NOT EXISTS build_landing_transport ON build_landing_transports(repo, identity, slug);
CREATE TABLE IF NOT EXISTS repo_readiness (repo TEXT PRIMARY KEY, head INTEGER NOT NULL DEFAULT 0, ever_node INTEGER NOT NULL DEFAULT 0);
${onEvent('readiness', typeIs(...READINESS_FACT_EVENT_TYPES), `INSERT INTO repo_readiness(repo, head) SELECT repo, 1 FROM builds WHERE slug = NEW.build ON CONFLICT(repo) DO UPDATE SET head = head + 1;`)}
${onEvent('ever_node', `NEW.type = 'build.created' AND ${J('$.kind')} = 'node'`, `INSERT INTO repo_readiness(repo, ever_node) SELECT repo, 1 FROM builds WHERE slug = NEW.build ON CONFLICT(repo) DO UPDATE SET ever_node = 1;`)}
CREATE TABLE IF NOT EXISTS repo_landing_revisions (repo TEXT PRIMARY KEY, revision INTEGER NOT NULL);
CREATE TRIGGER IF NOT EXISTS ab_dispatch_landing_build${V} AFTER INSERT ON builds BEGIN
 INSERT INTO build_landing_facts(slug, repo) VALUES (NEW.slug, NEW.repo) ON CONFLICT(slug) DO NOTHING; END;
${onEvent('landing_created', typeIs('build.created'), `${LANDING} node = COALESCE(${J('$.kind')} = 'node', 0) ${ROW};`)}
${onEvent('landing_merged', typeIs('pr.merged'), `${LANDING} merged_sha = NULLIF(${STR('$.sha')}, '') ${ROW};`)}
${onEvent('landing_closed', typeIs('pr.closed'), `${LANDING} pr_closed = 1 ${ROW};`)}
${onEvent('landing_completed', typeIs('build.completed'), `${LANDING} aborted = 0 ${ROW};`)}
${onEvent('landing_aborted', typeIs('build.aborted'), `${LANDING} aborted = 1 ${ROW};`)}
${onEvent(
  'landing_contribution',
  typeIs('node.contribution-recorded'),
  `${LANDING} contribution_landing = NULLIF(${STR('$.landing')}, ''),
 contribution = CASE WHEN json_type(NEW.payload, '$.identities') = 'array'
  THEN json(${J('$.identities')}) ELSE '[]' END ${ROW};`,
)}
CREATE TRIGGER IF NOT EXISTS ab_dispatch_landing_sync${V} AFTER UPDATE ON build_landing_facts
 WHEN (${LANDED_SHA('NEW')}) IS NOT NEW.landed_sha OR (${LANDED_CONTRIBUTION('NEW')}) IS NOT NEW.landed_contribution BEGIN
 DELETE FROM build_landing_transports WHERE slug = NEW.slug;
 INSERT OR IGNORE INTO build_landing_transports(slug, repo, identity)
 SELECT NEW.slug, NEW.repo, j.value FROM json_each(${LANDED_CONTRIBUTION('NEW')}) j WHERE NEW.node = 1
 UNION ALL SELECT NEW.slug, NEW.repo, 'build:' || NEW.slug WHERE NEW.node = 0 AND (${LANDED_SHA('NEW')}) IS NOT NULL;
 UPDATE build_landing_facts SET landed_sha = ${LANDED_SHA('NEW')},
  landed_contribution = ${LANDED_CONTRIBUTION('NEW')} WHERE slug = NEW.slug;
 INSERT INTO repo_landing_revisions(repo, revision) VALUES (NEW.repo, 1)
 ON CONFLICT(repo) DO UPDATE SET revision = revision + 1; END;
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
  const flag = (index: string, where: string) =>
    `SELECT ${WORK_BUILD_COLUMNS} FROM build_dispatch_facts f INDEXED BY ${index}
WHERE f.repo = ? AND ${where} ORDER BY f.slug`
  switch (query.kind) {
    case 'execution':
      return {
        sql: flag('build_dispatch_execution', 'f.execution_instance IS NOT NULL'),
        params: [repo],
      }
    case 'ticketWait':
      return {
        sql: flag(
          'build_dispatch_ticket_wait',
          'f.work = 1 AND (f.wait_pending = 1 OR f.wait_id IS NOT NULL)',
        ),
        params: [repo],
      }
    case 'node':
      return { sql: flag('build_dispatch_node', 'f.is_open = 1 AND f.node = 1'), params: [repo] }
    case 'openPr':
      return {
        sql: flag(
          'build_dispatch_open_pr',
          'f.is_open = 1 AND f.pr_live = 1 AND f.node_target IS NULL',
        ),
        params: [repo],
      }
    case 'slotCandidates':
      return { sql: SLOT_CANDIDATES_SQL, params: [repo, query.value] }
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
WHERE p.repo = ? AND p.sha = ? AND p.work = 1 AND f.work = 1 ORDER BY p.slug`,
        params: [repo, query.value],
      }
  }
}

/**
 * Open builds without an idle verdict under the rules `?2`: three disjoint
 * ranges of the slot index (no verdict, and verdicts under rules sorting
 * before and after `?2`), never a `<>` that would scan every build recorded
 * idle under `?2`. Each joins its change position.
 */
export const SLOT_CANDIDATES_SQL = [
  'f.slot_idle_rules IS NULL',
  'f.slot_idle_rules < ?2',
  'f.slot_idle_rules > ?2',
]
  .map(
    (range) => `SELECT ${WORK_BUILD_COLUMNS}, CAST(c.position AS TEXT) AS "changePosition"
FROM build_dispatch_facts f INDEXED BY build_dispatch_slot
LEFT JOIN build_change_positions c ON c.slug = f.slug
WHERE f.repo = ?1 AND f.is_open = 1 AND ${range}`,
  )
  .join('\nUNION ALL\n')
  .concat('\nORDER BY slug')

/** Record an idle verdict: only while the build is open and its change
 * position is exactly `?4`. One statement, so no write lands between the
 * check and the update. */
export const SLOT_IDLE_SQL = `UPDATE build_dispatch_facts SET slot_idle_rules = ?3
WHERE slug = ?1 AND repo = ?2 AND is_open = 1
AND (SELECT position FROM build_change_positions WHERE slug = ?1) = ?4`

/** `listRelatedBuilds`: a range of the node-target or ticket index. */
export function relatedBuildsQuery(
  repo: string,
  query: ResolvedRelatedBuildQuery,
): { sql: string; params: string[] } {
  return query.kind === 'childrenOf'
    ? {
        sql: `SELECT slug FROM build_node_targets INDEXED BY build_node_targets_node
WHERE repo = ? AND node = ? ORDER BY slug`,
        params: [repo, query.value],
      }
    : {
        sql: `SELECT slug FROM build_dispatch_facts INDEXED BY build_dispatch_related_ticket
WHERE repo = ? AND ticket_id = ? ORDER BY slug`,
        params: [repo, query.value],
      }
}

const LANDING_COLUMNS = `f.slug AS slug, f.landed_sha AS sha, f.landed_contribution AS contribution`

/** `listLandings`: up to three indexed probes — by slug (the primary key),
 * by merged SHA and by transported identity — over confirmed landings, the
 * key lists bound as JSON arrays; or the unrecorded-node partial index. */
export function landingsQuery(
  repo: string,
  query: ResolvedLandingQuery,
): { sql: string; params: string[] } {
  if (query.kind === 'unrecordedNodes')
    return {
      sql: `SELECT f.slug AS slug, f.merged_sha AS sha, NULL AS contribution
FROM build_landing_facts f INDEXED BY build_landing_unrecorded
WHERE f.repo = ?1 AND f.node = 1 AND f.merged_sha IS NOT NULL AND f.contribution_landing IS NOT f.merged_sha
ORDER BY f.slug`,
      params: [repo],
    }
  const branches: string[] = []
  const params = [repo]
  // Each probe drives from its key list (CROSS JOIN fixes the join order),
  // so it costs its keys and their matches, never a range of the index.
  const probe = (keys: string[], join: string) => {
    if (keys.length === 0) return
    params.push(JSON.stringify(keys))
    branches.push(`SELECT ${LANDING_COLUMNS} FROM json_each(?${params.length}) k CROSS JOIN ${join}
AND f.landed_sha IS NOT NULL`)
  }
  probe(query.slugs, 'build_landing_facts f ON f.slug = k.value AND f.repo = ?1')
  probe(
    query.shas,
    'build_landing_facts f INDEXED BY build_landing_sha ON f.repo = ?1 AND f.landed_sha = k.value',
  )
  probe(
    query.transports,
    `build_landing_transports t INDEXED BY build_landing_transport ON t.repo = ?1 AND t.identity = k.value
CROSS JOIN build_landing_facts f ON f.slug = t.slug`,
  )
  return { sql: `${branches.join('\nUNION\n')}\nORDER BY slug`, params }
}

export const LANDING_REVISION_SQL = `SELECT CAST(revision AS TEXT) AS revision FROM repo_landing_revisions WHERE repo = ?1`

/** One landing row as the queries select it. */
export function landingFromRow(row: {
  slug: string
  sha: string
  contribution: string | null
}): LandingEntry {
  return {
    slug: row.slug,
    sha: row.sha,
    ...(row.contribution !== null
      ? { contribution: JSON.parse(row.contribution) as string[] }
      : {}),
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
      const readinessAbsent = absent('repo_readiness')
      const landingsAbsent = absent('build_landing_facts')
      if (beforeV2) addV2Columns(sqlite)
      if (!fresh) {
        // Add the v3 columns to an existing table before the DDL's indexes name them.
        const columns = new Set(
          (
            sqlite.query("SELECT name FROM pragma_table_info('build_dispatch_facts')").all() as {
              name: string
            }[]
          ).map((row) => row.name),
        )
        for (const [name, type] of DISPATCH_FACTS_V3_COLUMNS)
          if (!columns.has(name))
            sqlite.exec(`ALTER TABLE build_dispatch_facts ADD COLUMN ${name} ${type}`)
      }

      sqlite.exec(DISPATCH_FACTS_DDL)
      if (fresh) backfillDispatchFacts(sqlite)
      else {
        if (beforeV2) fillV2Facts(sqlite)
        // The v3 facts already exist from v3 on; re-running would wipe
        // recorded idle slot verdicts.
        if ((installed.max ?? 0) < 3) backfillDispatchFactsV3(sqlite)
      }
      if (landingsAbsent) backfillLandingFacts(sqlite)
      if (readinessAbsent) backfillReadiness(sqlite)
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
       CAST(COALESCE(c.position, 0) AS TEXT) AS position, o.slug IS NOT NULL AS open, ${TICKET_ID} AS ticketId
       FROM builds b LEFT JOIN build_change_positions c ON c.slug = b.slug LEFT JOIN open_builds o ON o.slug = b.slug`,
    )
    .all() as {
    slug: string
    repo: string
    leaseHolder: string | null
    leaseExpiresAt: string | null
    position: string
    open: number
    ticketId: string | null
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
     optimization_written_through, optimization_folded_through, optimization_due, pr_number, head_sha, target_branch,
     ${V3_FACT_COLUMNS.join(', ')})
     VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
     ON CONFLICT(slug) DO NOTHING`,
  )
  const target = sqlite.query(NODE_TARGET_INSERT)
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
      ...v3Values(state, build.ticketId),
    )
    for (const node of state.nodeTargets) target.run(build.slug, build.repo, node)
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

const TICKET_ID = `CASE WHEN json_valid(b.ticket) THEN json_extract(b.ticket, '$.id') END`

/** The v3 fact columns the backfills write, in `v3Values` order. */
const V3_FACT_COLUMNS = [
  'wait_pending',
  'wait_id',
  'wait_escalation',
  'pr_live',
  'node_target',
  'ticket_id',
]

const v3Values = (state: DispatchFacts, ticketId: string | null) => [
  state.waitPending ? 1 : 0,
  state.waitId,
  state.waitEscalation,
  state.prLive ? 1 : 0,
  state.nodeTarget,
  ticketId,
]

const NODE_TARGET_INSERT =
  'INSERT OR IGNORE INTO build_node_targets(slug, repo, node) VALUES (?, ?, ?)'

/**
 * The one-time v1/v2 → v3 upgrade backfill (SPEC §7.2 migration rule): the
 * ticket-wait, live-PR and node-target facts folded from the type-filtered
 * events, and the ticket id from `builds.ticket`. Writes only the v3 columns
 * and `build_node_targets`; wake positions, duties and due times are never
 * touched, and idle slot verdicts start empty.
 */
export function backfillDispatchFactsV3(sqlite: Database): void {
  const builds = sqlite
    .query(`SELECT b.slug AS slug, b.repo AS repo, ${TICKET_ID} AS ticketId FROM builds b`)
    .all() as { slug: string; repo: string; ticketId: string | null }[]
  const facts = new Map(builds.map((build) => [build.slug, initialDispatchFacts()]))
  const select = sqlite.query(
    `SELECT build, seq, ts, type, payload FROM events INDEXED BY events_type_build_seq
     WHERE type IN (${sqlTextList(DISPATCH_FACT_V3_EVENT_TYPES)}) ORDER BY build, seq`,
  )
  for (const row of select.iterate() as Iterable<EventRow>) {
    const target = facts.get(row.build)
    if (target) foldDispatchEvent(target, parseRow(row), { nodePoll: false })
  }
  const update = sqlite.query(
    `UPDATE build_dispatch_facts SET ${V3_FACT_COLUMNS.map((column) => `${column} = ?`).join(', ')},
     slot_idle_rules = NULL WHERE slug = ?`,
  )
  const target = sqlite.query(NODE_TARGET_INSERT)
  for (const build of builds) {
    const state = facts.get(build.slug)!
    update.run(...v3Values(state, build.ticketId), build.slug)
    for (const node of state.nodeTargets) target.run(build.slug, build.repo, node)
  }
}

/**
 * The one-time landing backfill (SPEC §7.2 migration rule), whenever the
 * landing tables are new: each build's landing facts folded from its
 * type-filtered events, its confirmed landing and transported identities,
 * and a landing revision of 1 for every repository with a confirmed landing.
 * Touches nothing else.
 */
export function backfillLandingFacts(sqlite: Database): void {
  const builds = sqlite.query('SELECT slug, repo FROM builds').all() as {
    slug: string
    repo: string
  }[]
  if (builds.length === 0) return
  const facts = new Map<string, LandingFacts>(
    builds.map((build) => [build.slug, initialLandingFacts()]),
  )
  const select = sqlite.query(
    `SELECT build, seq, ts, type, payload FROM events INDEXED BY events_type_build_seq
     WHERE type IN (${sqlTextList(LANDING_FACT_EVENT_TYPES)}) ORDER BY build, seq`,
  )
  for (const row of select.iterate() as Iterable<EventRow>) {
    const target = facts.get(row.build)
    if (target) foldLandingEvent(target, parseRow(row))
  }
  const insert = sqlite.query(
    `INSERT INTO build_landing_facts (slug, repo, node, merged_sha, aborted, pr_closed,
     contribution_landing, contribution, landed_sha, landed_contribution)
     VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?) ON CONFLICT(slug) DO NOTHING`,
  )
  const transport = sqlite.query(
    'INSERT OR IGNORE INTO build_landing_transports(slug, repo, identity) VALUES (?, ?, ?)',
  )
  const landed = new Set<string>()
  for (const build of builds) {
    const state = facts.get(build.slug)!
    const landing = confirmedLanding(build.slug, state)
    insert.run(
      build.slug,
      build.repo,
      state.node ? 1 : 0,
      state.mergedSha,
      state.aborted ? 1 : 0,
      state.prClosed ? 1 : 0,
      state.contributionLanding,
      state.contribution === null ? null : JSON.stringify(state.contribution),
      landing?.sha ?? null,
      landing?.contribution === undefined ? null : JSON.stringify(landing.contribution),
    )
    if (landing === undefined) continue
    landed.add(build.repo)
    for (const identity of transportedBy(landing)) transport.run(build.slug, build.repo, identity)
  }
  const revision = sqlite.query(
    'INSERT INTO repo_landing_revisions(repo, revision) VALUES (?, 1) ON CONFLICT(repo) DO NOTHING',
  )
  for (const repo of landed) revision.run(repo)
}

export const READINESS_SQL =
  'SELECT CAST(head AS TEXT) AS head, ever_node FROM repo_readiness WHERE repo = ?1'
/** SPEC §7.2: once-only migration aggregate, never a recurring read. */
export function backfillReadiness(sqlite: Database): void {
  const facts = sqlTextList(READINESS_FACT_EVENT_TYPES)
  sqlite.exec(`INSERT INTO repo_readiness(repo, head, ever_node)
 SELECT b.repo, SUM(e.type IN (${facts})), MAX(e.type = 'build.created' AND COALESCE(json_extract(e.payload, '$.kind') = 'node', 0))
 FROM events e INDEXED BY events_type_build_seq JOIN builds b ON b.slug = e.build
 WHERE e.type IN (${facts}, 'build.created') GROUP BY b.repo
 HAVING SUM(e.type IN (${facts})) > 0 OR MAX(e.type = 'build.created' AND json_extract(e.payload, '$.kind') = 'node') = 1`)
}
