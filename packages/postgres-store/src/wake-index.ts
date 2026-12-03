/**
 * The Postgres wake index (SPEC §7.2): the same per-build dispatch facts,
 * duty side tables, node-poll observations and per-repository wake head as
 * the SQLite adapter, kept by plpgsql triggers inside the writing
 * transaction, so an older server binary's writes keep them exact. Only the
 * persisted optimization state is folded by a current binary
 * (`appendLocked`); every writer moves `optimization_written_through`, so a
 * gap is folded once later.
 *
 * Lock order: an event write locks its build's facts row first (in
 * `ab_dispatch_event`, which fires before every other events trigger) and
 * only then moves `build_change_positions`; `recordSlotIdle` locks the facts
 * row and only reads the position, so the two never wait on each other in
 * opposite orders. The event function locks repo_readiness last, after
 * repo_landing_revisions.
 *
 * Additive and outside the core lockstep marker, like `OPEN_BUILDS_DDL`.
 * Event types are tested inside the functions, never in `WHEN` or
 * `UPDATE OF` clauses (see `BUILD_LISTING_DDL`). Functions and triggers carry
 * a version suffix: a binary replaces only lower versions and leaves higher
 * ones to the newer binary that installed them.
 */
import {
  READINESS_FACT_EVENT_TYPES,
  confirmedLanding,
  foldLandingEvent,
  initialLandingFacts,
  LANDING_FACT_EVENT_TYPES,
  transportedBy,
  type LandingEntry,
  type LandingFacts,
  type ResolvedLandingQuery,
  DISPATCH_FACT_EVENT_TYPES,
  DISPATCH_FACT_V3_EVENT_TYPES,
  foldDispatchEvent,
  foldOptimizationFacts,
  initialDispatchFacts,
  isWakeBuildEventType,
  OPTIMIZATION_FOLD_EVENT_TYPES,
  OPTIMIZATION_STATE_VERSION,
  POLLING_IGNORED_PREFIXES,
  POLLING_IGNORED_TYPES,
  POLLING_OBSERVATION_TYPES,
  QUIET_BUILD_EVENT_TYPES,
  sqlTextList,
  WAKE_REPOSITORY_EVENT_TYPES,
  WORK_BUILD_COLUMNS,
  workDuties,
  type AbEvent,
  type DispatchFacts,
  type ResolvedRelatedBuildQuery,
  type ResolvedWorkBuildQuery,
} from '@defrex/autobuild/store-adapter'
import type { SQL } from 'bun'

export const DISPATCH_FACTS_TRIGGER_VERSION = 5

/** The v3 columns, added to an older table before the DDL's indexes name them. */
export const DISPATCH_FACTS_V3_COLUMNS: readonly [string, string][] = [
  ['wait_pending', 'boolean NOT NULL DEFAULT false'],
  ['wait_id', 'text'],
  ['wait_escalation', 'text'],
  ['pr_live', 'boolean NOT NULL DEFAULT false'],
  ['node_target', 'text'],
  ['ticket_id', 'text'],
  ['slot_idle_rules', 'text'],
]

const V = `_v${DISPATCH_FACTS_TRIGGER_VERSION}`
const FACTS = 'UPDATE build_dispatch_facts SET'
const LANDING = 'UPDATE build_landing_facts SET'
const ROW = 'WHERE slug = NEW.build'
/** A payload string at a JSON path, or NULL when absent or not a string. */
const STR = (path: string) =>
  `CASE WHEN jsonb_typeof(pl #> '{${path}}') = 'string' THEN pl #>> '{${path}}' END`
/** Record the nodes the paths name as the build's node targets. */
const NODE_TARGETS = (...paths: string[]) =>
  `INSERT INTO build_node_targets(slug, repo, node)
  SELECT NEW.build, r, t.node FROM (${paths.map((path) => `SELECT ${STR(path)} AS node`).join(' UNION ALL ')}) t
  WHERE t.node IS NOT NULL ON CONFLICT DO NOTHING;`
const SECONDS = (path: string) => `make_interval(secs => (pl->>'${path}')::double precision)`

const trigger = (name: string, table: string, timing: string, fn: string) =>
  `DROP TRIGGER IF EXISTS ab_dispatch_${name}${V} ON ${table};
CREATE TRIGGER ab_dispatch_${name}${V} ${timing} ON ${table} FOR EACH ROW EXECUTE FUNCTION ab_dispatch_${fn}${V}();`

/** Advance the repository's change counter to a fresh position `p` and
 * stamp it as the build's wake position (SPEC §7.2). */
const WAKE = `INSERT INTO repo_change_positions(repo, position) VALUES (r, 1)
  ON CONFLICT(repo) DO UPDATE SET position = repo_change_positions.position + 1
  RETURNING position INTO p;
  ${FACTS} wake_position = p ${ROW};
  UPDATE build_change_positions SET position = GREATEST(position, p) ${ROW};
  INSERT INTO repo_wake_positions(repo, position) VALUES (r, p)
  ON CONFLICT(repo) DO UPDATE SET position = GREATEST(repo_wake_positions.position, EXCLUDED.position);`

/** Record a SHA the kernel published for the build, carrying its current
 * work membership; one keyed insert. */
const PUBLISH = (sha: string) => `IF NULLIF(${sha}, '') IS NOT NULL THEN
   INSERT INTO build_published_shas(slug, repo, sha, work) SELECT NEW.build, r, lower(${sha}), f.work
   FROM build_dispatch_facts f WHERE f.slug = NEW.build ON CONFLICT DO NOTHING;
  END IF;`

/**
 * The tables, indexes, functions and triggers. Pure text; a change to it
 * must bump `DISPATCH_FACTS_TRIGGER_VERSION`, which makes every binary
 * replace lower-version triggers.
 */
export const DISPATCH_FACTS_DDL = `
CREATE TABLE IF NOT EXISTS build_dispatch_facts (
  slug text PRIMARY KEY REFERENCES builds(slug) ON DELETE CASCADE,
  repo text NOT NULL,
  wake_position bigint NOT NULL DEFAULT 0,
  node boolean NOT NULL DEFAULT false,
  is_open boolean NOT NULL DEFAULT true,
  merged_seen boolean NOT NULL DEFAULT false,
  workspace_open boolean NOT NULL DEFAULT false,
  terminal_seen boolean NOT NULL DEFAULT false,
  reclaim_pending boolean NOT NULL DEFAULT false,
  rejection_pending boolean NOT NULL DEFAULT false,
  execution_instance text,
  audit_pending boolean NOT NULL DEFAULT false,
  janitor_due timestamptz,
  node_idle_due timestamptz,
  node_command_at timestamptz,
  node_diverged_at timestamptz,
  lease_due timestamptz,
  optimization_state jsonb,
  optimization_version integer,
  optimization_written_through bigint,
  optimization_folded_through bigint,
  optimization_due timestamptz,
  pr_number bigint,
  head_sha text,
  target_branch text,
  work boolean NOT NULL DEFAULT true,
  due_at timestamptz,
  ${DISPATCH_FACTS_V3_COLUMNS.map(([name, type]) => `${name} ${type}`).join(',\n  ')}
);
ALTER TABLE build_dispatch_facts ADD COLUMN IF NOT EXISTS own_branch text,
  ADD COLUMN IF NOT EXISTS ticket_source text, ADD COLUMN IF NOT EXISTS ticket_id text;
CREATE INDEX IF NOT EXISTS build_dispatch_wake ON build_dispatch_facts(repo, wake_position);
CREATE INDEX IF NOT EXISTS build_dispatch_work ON build_dispatch_facts(repo, slug) WHERE work;
CREATE INDEX IF NOT EXISTS build_dispatch_due ON build_dispatch_facts(repo, due_at, slug) WHERE work AND due_at IS NOT NULL;
CREATE INDEX IF NOT EXISTS build_dispatch_pr ON build_dispatch_facts(repo, pr_number, slug) WHERE work;
CREATE INDEX IF NOT EXISTS build_dispatch_sha ON build_dispatch_facts(repo, head_sha, slug) WHERE work;
CREATE INDEX IF NOT EXISTS build_dispatch_branch ON build_dispatch_facts(repo, target_branch, slug) WHERE work;
CREATE INDEX IF NOT EXISTS build_dispatch_own_branch ON build_dispatch_facts(repo, own_branch, slug) WHERE work;
CREATE INDEX IF NOT EXISTS build_dispatch_ticket ON build_dispatch_facts(repo, ticket_source, ticket_id, slug) WHERE work;
CREATE TABLE IF NOT EXISTS build_published_shas (
  slug text NOT NULL REFERENCES builds(slug) ON DELETE CASCADE,
  repo text NOT NULL,
  sha text NOT NULL,
  work boolean NOT NULL,
  PRIMARY KEY (slug, sha)
);
CREATE INDEX IF NOT EXISTS build_published_sha_work ON build_published_shas(repo, sha, slug) WHERE work;
CREATE INDEX IF NOT EXISTS build_dispatch_execution ON build_dispatch_facts(repo, slug) WHERE execution_instance IS NOT NULL;
CREATE INDEX IF NOT EXISTS build_dispatch_ticket_wait ON build_dispatch_facts(repo, slug) WHERE work AND (wait_pending OR wait_id IS NOT NULL);
CREATE INDEX IF NOT EXISTS build_dispatch_node ON build_dispatch_facts(repo, slug) WHERE is_open AND node;
CREATE INDEX IF NOT EXISTS build_dispatch_open_pr ON build_dispatch_facts(repo, slug) WHERE is_open AND pr_live AND node_target IS NULL;
CREATE INDEX IF NOT EXISTS build_dispatch_slot ON build_dispatch_facts(repo, slot_idle_rules, slug) WHERE is_open;
CREATE INDEX IF NOT EXISTS build_dispatch_related_ticket ON build_dispatch_facts(repo, ticket_id, slug) WHERE ticket_id IS NOT NULL;
CREATE TABLE IF NOT EXISTS build_node_targets (
  slug text NOT NULL REFERENCES builds(slug) ON DELETE CASCADE,
  repo text NOT NULL,
  node text NOT NULL,
  PRIMARY KEY (slug, node)
);
CREATE INDEX IF NOT EXISTS build_node_targets_node ON build_node_targets(repo, node, slug);
CREATE TABLE IF NOT EXISTS build_pending_attachments (
  slug text NOT NULL REFERENCES builds(slug) ON DELETE CASCADE,
  hosted_seq bigint NOT NULL,
  PRIMARY KEY (slug, hosted_seq)
);
CREATE TABLE IF NOT EXISTS build_pending_rejections (
  slug text NOT NULL REFERENCES builds(slug) ON DELETE CASCADE,
  proposal text NOT NULL,
  PRIMARY KEY (slug, proposal)
);
CREATE TABLE IF NOT EXISTS node_poll_observations (
  slug text NOT NULL REFERENCES builds(slug) ON DELETE CASCADE,
  type text NOT NULL,
  current jsonb NOT NULL,
  at_checkpoint jsonb,
  diverged boolean NOT NULL DEFAULT true,
  PRIMARY KEY (slug, type)
);
CREATE TABLE IF NOT EXISTS repo_wake_positions (repo text PRIMARY KEY, position bigint NOT NULL);
CREATE TABLE IF NOT EXISTS build_landing_facts (
  slug text PRIMARY KEY REFERENCES builds(slug) ON DELETE CASCADE,
  repo text NOT NULL,
  node boolean NOT NULL DEFAULT false,
  merged_sha text,
  aborted boolean NOT NULL DEFAULT false,
  pr_closed boolean NOT NULL DEFAULT false,
  contribution_landing text,
  contribution jsonb,
  landed_sha text,
  landed_contribution jsonb
);
CREATE INDEX IF NOT EXISTS build_landing_sha ON build_landing_facts(repo, landed_sha, slug) WHERE landed_sha IS NOT NULL;
CREATE INDEX IF NOT EXISTS build_landing_unrecorded ON build_landing_facts(repo, slug) WHERE node AND merged_sha IS NOT NULL AND contribution_landing IS DISTINCT FROM merged_sha;
CREATE TABLE IF NOT EXISTS build_landing_transports (
  slug text NOT NULL REFERENCES builds(slug) ON DELETE CASCADE,
  repo text NOT NULL,
  identity text NOT NULL,
  PRIMARY KEY (slug, identity)
);
CREATE INDEX IF NOT EXISTS build_landing_transport ON build_landing_transports(repo, identity, slug);
CREATE TABLE IF NOT EXISTS repo_readiness (repo text PRIMARY KEY, head bigint NOT NULL DEFAULT 0, ever_node boolean NOT NULL DEFAULT false);
CREATE TABLE IF NOT EXISTS repo_landing_revisions (repo text PRIMARY KEY, revision bigint NOT NULL);
CREATE OR REPLACE FUNCTION ab_dispatch_landing_sync${V}(s text) RETURNS void LANGUAGE plpgsql AS $$
DECLARE rec record; v_sha text; v_contribution jsonb;
BEGIN
 -- Called by the event trigger after it locked the build's facts row, so
 -- landing rows are always locked after facts (the documented order).
 SELECT * INTO rec FROM build_landing_facts WHERE slug = s FOR UPDATE;
 IF NOT FOUND THEN RETURN; END IF;
 v_sha := CASE WHEN rec.merged_sha IS NOT NULL AND NOT rec.aborted AND NOT rec.pr_closed
  AND (NOT rec.node OR rec.contribution_landing = rec.merged_sha) THEN rec.merged_sha END;
 v_contribution := CASE WHEN rec.node AND v_sha IS NOT NULL THEN COALESCE(rec.contribution, '[]'::jsonb) END;
 IF v_sha IS NOT DISTINCT FROM rec.landed_sha
  AND v_contribution IS NOT DISTINCT FROM rec.landed_contribution THEN RETURN; END IF;
 DELETE FROM build_landing_transports WHERE slug = s;
 IF v_sha IS NOT NULL THEN
  INSERT INTO build_landing_transports(slug, repo, identity)
  SELECT s, rec.repo, e FROM jsonb_array_elements_text(COALESCE(v_contribution, '[]'::jsonb)) e
  UNION ALL SELECT s, rec.repo, 'build:' || s WHERE NOT rec.node
  ON CONFLICT DO NOTHING;
 END IF;
 UPDATE build_landing_facts SET landed_sha = v_sha, landed_contribution = v_contribution WHERE slug = s;
 INSERT INTO repo_landing_revisions(repo, revision) VALUES (rec.repo, 1)
 ON CONFLICT(repo) DO UPDATE SET revision = repo_landing_revisions.revision + 1;
END $$;
CREATE OR REPLACE FUNCTION ab_dispatch_derive${V}() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
 NEW.work := NEW.is_open OR (NEW.merged_seen AND NEW.workspace_open) OR NEW.reclaim_pending
  OR NEW.rejection_pending OR NEW.execution_instance IS NOT NULL OR NEW.audit_pending;
 NEW.due_at := LEAST(NEW.janitor_due, NEW.lease_due, NEW.optimization_due,
  CASE WHEN NEW.node THEN NEW.node_command_at END,
  CASE WHEN NEW.node THEN NEW.node_diverged_at END,
  CASE WHEN NEW.node THEN NEW.node_idle_due END);
 RETURN NEW;
END $$;
CREATE OR REPLACE FUNCTION ab_dispatch_build_created${V}() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE p bigint;
BEGIN
 INSERT INTO repo_change_positions(repo, position) VALUES (NEW.repo, 1)
 ON CONFLICT(repo) DO UPDATE SET position = repo_change_positions.position + 1
 RETURNING position INTO p;
 INSERT INTO build_dispatch_facts(slug, repo, wake_position, own_branch, ticket_source, ticket_id)
 VALUES (NEW.slug, NEW.repo, p, NULLIF(NEW.branch, ''), NEW.ticket->>'source', NEW.ticket->>'id')
 ON CONFLICT(slug) DO UPDATE SET wake_position = EXCLUDED.wake_position,
  own_branch = EXCLUDED.own_branch, ticket_source = EXCLUDED.ticket_source, ticket_id = EXCLUDED.ticket_id;
 UPDATE build_change_positions SET position = GREATEST(position, p) WHERE slug = NEW.slug;
 INSERT INTO repo_wake_positions(repo, position) VALUES (NEW.repo, p)
 ON CONFLICT(repo) DO UPDATE SET position = GREATEST(repo_wake_positions.position, EXCLUDED.position);
 INSERT INTO build_landing_facts(slug, repo) VALUES (NEW.slug, NEW.repo) ON CONFLICT(slug) DO NOTHING;
 RETURN NULL;
END $$;
CREATE OR REPLACE FUNCTION ab_dispatch_lease${V}() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
 IF OLD.lease_holder IS DISTINCT FROM NEW.lease_holder
  OR OLD.lease_expires_at IS DISTINCT FROM NEW.lease_expires_at THEN
  UPDATE build_dispatch_facts SET lease_due = CASE WHEN NEW.lease_holder IS NOT NULL
   THEN NEW.lease_expires_at END WHERE slug = NEW.slug;
 END IF;
 RETURN NULL;
END $$;
CREATE OR REPLACE FUNCTION ab_dispatch_published_work${V}() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
 IF OLD.work IS DISTINCT FROM NEW.work THEN
  UPDATE build_published_shas SET work = NEW.work WHERE slug = NEW.slug;
 END IF;
 RETURN NULL;
END $$;
CREATE OR REPLACE FUNCTION ab_dispatch_slot_changed${V}() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
 IF NEW.position IS DISTINCT FROM OLD.position THEN
  UPDATE build_dispatch_facts SET slot_idle_rules = NULL
  WHERE slug = NEW.slug AND slot_idle_rules IS NOT NULL;
 END IF;
 RETURN NULL;
END $$;
CREATE OR REPLACE FUNCTION ab_dispatch_open${V}() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
 IF TG_OP = 'INSERT' THEN
  INSERT INTO build_dispatch_facts(slug, repo, is_open) VALUES (NEW.slug, NEW.repo, true)
  ON CONFLICT(slug) DO UPDATE SET is_open = true;
 ELSE
  UPDATE build_dispatch_facts SET is_open = false WHERE slug = OLD.slug;
 END IF;
 RETURN NULL;
END $$;
CREATE OR REPLACE FUNCTION ab_dispatch_repo_wake${V}() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE p bigint;
BEGIN
 IF NEW.type IN (${sqlTextList(WAKE_REPOSITORY_EVENT_TYPES)}) THEN
  INSERT INTO repo_change_positions(repo, position) VALUES (NEW.repo, 1)
  ON CONFLICT(repo) DO UPDATE SET position = repo_change_positions.position + 1
  RETURNING position INTO p;
  INSERT INTO repo_wake_positions(repo, position) VALUES (NEW.repo, p)
  ON CONFLICT(repo) DO UPDATE SET position = GREATEST(repo_wake_positions.position, EXCLUDED.position);
 END IF;
 RETURN NULL;
END $$;
CREATE OR REPLACE FUNCTION ab_dispatch_event${V}() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE r text; p bigint; t text := NEW.type; pl jsonb := NEW.payload;
BEGIN
 -- Lock the facts row before anything else this write touches: this trigger
 -- sorts before every other events trigger, so each event write, from any
 -- binary, locks facts before it moves build_change_positions, the same
 -- order an idle slot verdict (recordSlotIdle) takes.
 SELECT repo INTO r FROM build_dispatch_facts ${ROW} FOR UPDATE;
 IF r IS NULL THEN RETURN NULL; END IF;
 IF t NOT IN (${sqlTextList(QUIET_BUILD_EVENT_TYPES)}) THEN
  ${WAKE}
 END IF;
 IF t = 'build.created' THEN
  ${FACTS} node = COALESCE(pl->>'kind' = 'node', false),
   target_branch = COALESCE(NULLIF(pl->>'baseBranch', ''), target_branch),
   node_target = ${STR('target,build')},
   node_command_at = CASE WHEN pl->>'kind' = 'node' THEN COALESCE(node_command_at, NEW.ts)
    ELSE node_command_at END ${ROW};
  ${NODE_TARGETS('target,build')}
 ELSIF t = 'node.parent-requested' THEN
  ${NODE_TARGETS('old,target,build', 'next,target,build')}
 ELSIF t = 'wait.requested' THEN
  ${FACTS} wait_pending = true ${ROW};
 ELSIF t = 'wait.refused' THEN
  ${FACTS} wait_pending = false ${ROW};
 ELSIF t = 'wait.entered' THEN
  ${FACTS} wait_pending = false ${ROW};
  ${FACTS} wait_id = pl->>'id', wait_escalation = pl->>'escalation'
   ${ROW} AND ${STR('id')} IS NOT NULL AND ${STR('escalation')} IS NOT NULL;
 ELSIF t = 'wait.ended' THEN
  ${FACTS} wait_id = NULL, wait_escalation = NULL ${ROW} AND wait_id = ${STR('id')};
 ELSIF t = 'escalation.answered' THEN
  ${FACTS} wait_id = NULL, wait_escalation = NULL ${ROW} AND wait_escalation = ${STR('id')};
 ELSIF t = 'escalation.raised' THEN
  IF pl->>'policyCause' = 'wait-unresolvable' THEN
   ${FACTS} wait_id = NULL, wait_escalation = NULL ${ROW};
  END IF;
 ELSIF t = 'pr.conflicted' THEN
  ${FACTS} pr_live = true ${ROW};
 ELSIF t = 'pr.closed' THEN
  ${FACTS} pr_live = false ${ROW};
 ELSIF t = 'build.completed' THEN
  ${FACTS} terminal_seen = true ${ROW};
 ELSIF t = 'build.aborted' THEN
  ${FACTS} janitor_due = CASE WHEN terminal_seen THEN janitor_due END, terminal_seen = true ${ROW};
 ELSIF t = 'pr.merged' THEN
  ${FACTS} merged_seen = true, pr_live = false ${ROW};
 ELSIF t IN ('workspace.provisioned', 'workspace.cleanup-required') THEN
  ${FACTS} workspace_open = true ${ROW};
 ELSIF t = 'workspace.released' THEN
  ${FACTS} workspace_open = false ${ROW};
 ELSIF t = 'integration.landed' THEN
  ${FACTS} audit_pending = COALESCE(pl->>'operation' <> '', false) ${ROW};
 ELSIF t = 'integration.audited' THEN
  ${FACTS} audit_pending = false ${ROW};
 ELSIF t = 'build.janitor-attempt-failed' THEN
  ${FACTS} janitor_due = (pl->>'nextAttemptAt')::timestamptz ${ROW};
 ELSIF t = 'build.janitor-recovered' THEN
  ${FACTS} janitor_due = NULL ${ROW};
 ELSIF t IN ('pr.opened', 'finalize.completed') THEN
  ${FACTS} pr_live = true, pr_number = COALESCE((pl->'pr'->>'number')::bigint, pr_number),
   head_sha = COALESCE(NULLIF(pl->'pr'->>'headSha', ''), head_sha) ${ROW};
 ELSIF t IN ('publication.requested', 'node.opened') THEN
  ${FACTS} head_sha = COALESCE(NULLIF(pl->>'sha', ''), head_sha) ${ROW};
  ${PUBLISH("pl->>'sha'")}
 ELSIF t = 'node.rewritten' THEN
  ${FACTS} head_sha = COALESCE(NULLIF(pl->>'head', ''), head_sha) ${ROW};
  ${PUBLISH("pl->>'head'")}
 ELSIF t = 'restack.completed' THEN
  ${FACTS} head_sha = COALESCE(NULLIF(pl->>'headSha', ''), head_sha) ${ROW};
 ELSIF t IN ('restack.rewritten', 'reconcile.rewritten') THEN
  ${FACTS} head_sha = COALESCE(NULLIF(pl->>'observedHead', ''), NULLIF(pl->>'headSha', ''), head_sha) ${ROW};
 ELSIF t = 'reconcile.completed' THEN
  ${FACTS} head_sha = COALESCE(NULLIF(pl->>'headSha', ''), head_sha) ${ROW} AND NOT node;
 ELSIF t = 'node.parent-accepted' THEN
  ${FACTS} target_branch = COALESCE(NULLIF(pl->'next'->>'branch', ''), target_branch),
   node_target = ${STR('next,target,build')} ${ROW} AND node;
  ${NODE_TARGETS('old,target,build', 'next,target,build')}
 ELSIF t IN ('target.moved', 'target.rewritten', 'target.rewrite-cleared') THEN
  ${FACTS} target_branch = COALESCE(NULLIF(pl->>'branch', ''), target_branch) ${ROW};
 ELSIF t = 'pr-attachment.hosted' THEN
  INSERT INTO build_pending_attachments(slug, hosted_seq) VALUES (NEW.build, NEW.seq) ON CONFLICT DO NOTHING;
  ${FACTS} reclaim_pending = true ${ROW};
 ELSIF t = 'pr-attachment.reclaimed' THEN
  DELETE FROM build_pending_attachments WHERE slug = NEW.build
   AND hosted_seq = (pl->>'hostedSeq')::bigint AND hosted_seq < NEW.seq;
  ${FACTS} reclaim_pending = EXISTS (SELECT 1 FROM build_pending_attachments ${ROW}) ${ROW};
 ELSIF t = 'execution.started' THEN
  ${FACTS} execution_instance = NULLIF(pl->>'instance', '') ${ROW};
 ELSIF t = 'execution.ended' THEN
  ${FACTS} execution_instance = CASE WHEN execution_instance = pl->>'instance' THEN NULL
   ELSE execution_instance END ${ROW};
 ELSIF t = 'attempt.settled' THEN
  IF COALESCE(NULLIF(pl->'attempt'->>'proposal', '') IS NOT NULL
   AND pl->>'outcome' NOT IN ('accepted', 'merged-unmeasured'), false) THEN
   INSERT INTO build_pending_rejections(slug, proposal) VALUES (NEW.build, pl->'attempt'->>'proposal')
   ON CONFLICT DO NOTHING;
   ${FACTS} rejection_pending = true ${ROW};
  END IF;
 ELSIF t = 'attempt.ticket-rejected' THEN
  DELETE FROM build_pending_rejections WHERE slug = NEW.build AND proposal = pl->>'proposal';
  ${FACTS} rejection_pending = EXISTS (SELECT 1 FROM build_pending_rejections ${ROW}) ${ROW};
 END IF;
 IF t IN (${sqlTextList(OPTIMIZATION_FOLD_EVENT_TYPES)}) THEN
  ${FACTS} optimization_written_through = GREATEST(COALESCE(optimization_written_through, 0), NEW.seq) ${ROW};
 END IF;
 IF t = 'node.poll-checked' THEN
  UPDATE node_poll_observations SET at_checkpoint = current, diverged = false ${ROW};
  ${FACTS} node_command_at = NULL, node_diverged_at = NULL,
   node_idle_due = CASE WHEN pl->>'unchangedSince' IS NULL OR pl->>'nodeIdlePollSeconds' IS NULL
    OR pl->>'nodeIdleAfterSeconds' IS NULL THEN NULL
    ELSE GREATEST(NEW.ts + ${SECONDS('nodeIdlePollSeconds')},
     (pl->>'unchangedSince')::timestamptz + ${SECONDS('nodeIdleAfterSeconds')}) END
   ${ROW} AND node;
 ELSIF t IN (${sqlTextList(POLLING_OBSERVATION_TYPES)}) THEN
  IF EXISTS (SELECT 1 FROM build_dispatch_facts ${ROW} AND node) THEN
   INSERT INTO node_poll_observations(slug, type, current) VALUES (NEW.build, t, pl)
   ON CONFLICT(slug, type) DO UPDATE SET current = EXCLUDED.current;
   UPDATE node_poll_observations SET diverged = (at_checkpoint IS NULL OR current IS DISTINCT FROM at_checkpoint)
   ${ROW} AND type = t;
   ${FACTS} node_diverged_at = CASE WHEN EXISTS (SELECT 1 FROM node_poll_observations ${ROW} AND diverged)
    THEN COALESCE(node_diverged_at, NEW.ts) END ${ROW};
  END IF;
 ELSIF t NOT IN (${sqlTextList(POLLING_IGNORED_TYPES)})
  AND ${POLLING_IGNORED_PREFIXES.map((prefix) => `left(t, ${prefix.length}) <> '${prefix}'`).join(' AND ')} THEN
  ${FACTS} node_command_at = NEW.ts ${ROW} AND node AND node_command_at IS NULL;
 END IF;
 IF t IN (${sqlTextList(LANDING_FACT_EVENT_TYPES)}) THEN
  IF t = 'build.created' THEN
   ${LANDING} node = COALESCE(pl->>'kind' = 'node', false) ${ROW};
  ELSIF t = 'pr.merged' THEN
   ${LANDING} merged_sha = NULLIF(${STR('sha')}, '') ${ROW};
  ELSIF t = 'pr.closed' THEN
   ${LANDING} pr_closed = true ${ROW};
  ELSIF t = 'build.completed' THEN
   ${LANDING} aborted = false ${ROW};
  ELSIF t = 'build.aborted' THEN
   ${LANDING} aborted = true ${ROW};
  ELSE
   ${LANDING} contribution_landing = NULLIF(${STR('landing')}, ''),
    contribution = CASE WHEN jsonb_typeof(pl->'identities') = 'array' THEN pl->'identities'
     ELSE '[]'::jsonb END ${ROW};
  END IF;
  PERFORM ab_dispatch_landing_sync${V}(NEW.build);
 END IF;
 -- repo_readiness is always locked last, after landing revisions.
 IF t IN (${sqlTextList(READINESS_FACT_EVENT_TYPES)}) THEN
  INSERT INTO repo_readiness(repo, head) VALUES (r, 1)
  ON CONFLICT(repo) DO UPDATE SET head = repo_readiness.head + 1;
 END IF;
 IF t = 'build.created' AND pl->>'kind' = 'node' THEN
  INSERT INTO repo_readiness(repo, ever_node) VALUES (r, true)
  ON CONFLICT(repo) DO UPDATE SET ever_node = true;
 END IF;
 RETURN NULL;
END $$;
${trigger('derive', 'build_dispatch_facts', 'BEFORE INSERT OR UPDATE', 'derive')}
${trigger('published_work', 'build_dispatch_facts', 'AFTER UPDATE', 'published_work')}
${trigger('build_created', 'builds', 'AFTER INSERT', 'build_created')}
${trigger('lease', 'builds', 'AFTER UPDATE', 'lease')}
${trigger('open', 'open_builds', 'AFTER INSERT OR DELETE', 'open')}
${trigger('repo_wake', 'repo_events', 'AFTER INSERT', 'repo_wake')}
${trigger('event', 'events', 'AFTER INSERT', 'event')}
${trigger('slot_changed', 'build_change_positions', 'AFTER UPDATE', 'slot_changed')}
`

/** The wake feed: the wake head plus an index range scan, one snapshot. */
export const WAKE_FEED_SQL = `SELECT h.head AS head, f.slug AS slug, f.wake_position::text AS position
FROM (SELECT COALESCE((SELECT position FROM repo_wake_positions WHERE repo = $1), 0)::text AS head) h
LEFT JOIN build_dispatch_facts f ON f.repo = $1 AND f.wake_position > $2::bigint
ORDER BY f.wake_position`

/** The fold-type rows of one node strictly between two seqs: the gap an
 * append folds into the persisted optimization state. */
export const OPTIMIZATION_GAP_SQL = `SELECT seq, ts, actor, type, payload FROM events
WHERE build = $1 AND seq > $2 AND seq < $3 AND type IN (${sqlTextList(OPTIMIZATION_FOLD_EVENT_TYPES)})
ORDER BY seq`

/**
 * Open builds without an idle verdict under the rules `$2`: three disjoint
 * ranges of the slot index (no verdict, and verdicts under rules sorting
 * before and after `$2`), never a `<>` or `IS DISTINCT FROM`, which a B-tree
 * cannot search as a bounded range and would scan every build recorded idle
 * under `$2`. Each joins its change position.
 */
export const SLOT_CANDIDATES_SQL = [
  'f.slot_idle_rules IS NULL',
  'f.slot_idle_rules < $2',
  'f.slot_idle_rules > $2',
]
  .map(
    (range) => `SELECT ${WORK_BUILD_COLUMNS}, c.position::text AS "changePosition"
FROM build_dispatch_facts f LEFT JOIN build_change_positions c ON c.slug = f.slug
WHERE f.repo = $1 AND f.is_open AND ${range}`,
  )
  .map((branch) => `(${branch})`)
  .join('\nUNION ALL\n')
  .concat('\nORDER BY slug')

/** `listRelatedBuilds`: a range of the node-target or ticket index. */
export function relatedBuildsQuery(
  repo: string,
  query: ResolvedRelatedBuildQuery,
): { sql: string; params: string[] } {
  return query.kind === 'childrenOf'
    ? {
        sql: 'SELECT slug FROM build_node_targets WHERE repo = $1 AND node = $2 ORDER BY slug',
        params: [repo, query.value],
      }
    : {
        sql: `SELECT slug FROM build_dispatch_facts
WHERE repo = $1 AND ticket_id = $2 AND ticket_id IS NOT NULL ORDER BY slug`,
        params: [repo, query.value],
      }
}

/** One `listWorkBuilds` statement per query kind, each a range of a partial
 * index over work builds only. */
export function workBuildsQuery(
  repo: string,
  query: ResolvedWorkBuildQuery,
): { sql: string; params: (string | number)[] } {
  const select = (where: string, order: string) =>
    `SELECT ${WORK_BUILD_COLUMNS} FROM build_dispatch_facts f
WHERE f.repo = $1 AND f.work${where} ORDER BY ${order}`
  const flag = (where: string) =>
    `SELECT ${WORK_BUILD_COLUMNS} FROM build_dispatch_facts f
WHERE f.repo = $1 AND ${where} ORDER BY f.slug`
  switch (query.kind) {
    case 'execution':
      return { sql: flag('f.execution_instance IS NOT NULL'), params: [repo] }
    case 'ticketWait':
      return {
        sql: flag('f.work AND (f.wait_pending OR f.wait_id IS NOT NULL)'),
        params: [repo],
      }
    case 'node':
      return { sql: flag('f.is_open AND f.node'), params: [repo] }
    case 'openPr':
      return { sql: flag('f.is_open AND f.pr_live AND f.node_target IS NULL'), params: [repo] }
    case 'slotCandidates':
      return { sql: SLOT_CANDIDATES_SQL, params: [repo, query.value] }
    case 'all':
      return { sql: select('', 'f.slug'), params: [repo] }
    case 'dueBy':
      return {
        sql: select(
          ' AND f.due_at IS NOT NULL AND f.due_at <= $2::timestamptz',
          'f.due_at, f.slug',
        ),
        params: [repo, query.value],
      }
    case 'prNumber':
      return { sql: select(' AND f.pr_number = $2', 'f.slug'), params: [repo, query.value] }
    case 'headSha':
      return { sql: select(' AND f.head_sha = $2', 'f.slug'), params: [repo, query.value] }
    case 'targetBranch':
      return { sql: select(' AND f.target_branch = $2', 'f.slug'), params: [repo, query.value] }
    case 'branch':
      return { sql: select(' AND f.own_branch = $2', 'f.slug'), params: [repo, query.value] }
    case 'ticket':
      return {
        sql: select(' AND f.ticket_source = $2 AND f.ticket_id = $3', 'f.slug'),
        params: [repo, query.value.source, query.value.id],
      }
    case 'publishedSha':
      // The partial index's range holds only work builds that published it.
      return {
        sql: `SELECT ${WORK_BUILD_COLUMNS} FROM build_published_shas p
JOIN build_dispatch_facts f ON f.slug = p.slug
WHERE p.repo = $1 AND p.sha = $2 AND p.work AND f.work ORDER BY p.slug`,
        params: [repo, query.value],
      }
  }
}

const LANDING_COLUMNS = 'f.slug, f.landed_sha AS sha, f.landed_contribution AS contribution'

/** `listLandings`: up to three indexed probes — by slug (the primary key),
 * by merged SHA and by transported identity — over confirmed landings, each
 * driven from its key array; or the unrecorded-node partial index. */
export function landingsQuery(
  repo: string,
  query: ResolvedLandingQuery,
): { sql: string; params: string[] } {
  if (query.kind === 'unrecordedNodes')
    return {
      sql: `SELECT f.slug, f.merged_sha AS sha, NULL::jsonb AS contribution FROM build_landing_facts f
WHERE f.repo = $1 AND f.node AND f.merged_sha IS NOT NULL
AND f.contribution_landing IS DISTINCT FROM f.merged_sha ORDER BY f.slug`,
      params: [repo],
    }
  const branches: string[] = []
  const params = [repo]
  const probe = (keys: string[], join: (key: string) => string) => {
    if (keys.length === 0) return
    params.push(JSON.stringify(keys))
    branches.push(`(SELECT ${LANDING_COLUMNS} FROM jsonb_array_elements_text($${params.length}::text::jsonb) k(key)
JOIN ${join('k.key')} AND f.landed_sha IS NOT NULL)`)
  }
  probe(query.slugs, (key) => `build_landing_facts f ON f.slug = ${key} AND f.repo = $1`)
  probe(query.shas, (key) => `build_landing_facts f ON f.repo = $1 AND f.landed_sha = ${key}`)
  probe(
    query.transports,
    (key) => `build_landing_transports t ON t.repo = $1 AND t.identity = ${key}
JOIN build_landing_facts f ON f.slug = t.slug`,
  )
  return { sql: `${branches.join('\nUNION\n')}\nORDER BY slug`, params }
}

export const LANDING_REVISION_SQL =
  'SELECT revision::text AS revision FROM repo_landing_revisions WHERE repo = $1'

/** One landing row as the queries select it. */
export function landingFromRow(row: {
  slug: string
  sha: string
  contribution: unknown
}): LandingEntry {
  const contribution =
    typeof row.contribution === 'string' ? JSON.parse(row.contribution) : row.contribution
  return {
    slug: String(row.slug),
    sha: String(row.sha),
    ...(contribution !== null && contribution !== undefined
      ? { contribution: (contribution as unknown[]).map(String) }
      : {}),
  }
}

const VERSIONED = /^ab_dispatch_.*_v(\d+)$/

/**
 * Install the wake index inside the migration transaction, which holds the
 * migration advisory lock. Later migrations cost one `pg_trigger` lookup once
 * triggers at this version or higher exist; a newer binary's higher version
 * is left alone. Otherwise lower-version triggers are dropped, the objects
 * are created and, only when the tables are new, existing builds are
 * backfilled once. `CREATE TRIGGER` blocks build and event writes until
 * commit, so none lands between the backfill and the triggers.
 */
export async function ensureDispatchFacts(tx: SQL): Promise<void> {
  const installed = (await tx`SELECT t.tgname AS name, c.relname AS "table"
    FROM pg_trigger t JOIN pg_class c ON c.oid = t.tgrelid
    WHERE NOT t.tgisinternal AND c.relnamespace = current_schema()::regnamespace
      AND t.tgname LIKE 'ab\\_dispatch\\_%'`) as { name: string; table: string }[]
  const versions = installed.flatMap(({ name }) => {
    const match = VERSIONED.exec(name)
    return match ? [Number(match[1])] : []
  })
  if (Math.max(0, ...versions) >= DISPATCH_FACTS_TRIGGER_VERSION) return
  for (const { name, table } of installed)
    await tx.unsafe(`DROP TRIGGER IF EXISTS "${name}" ON "${table}"`)
  const [row] = (await tx`SELECT to_regclass('build_dispatch_facts') IS NULL AS fresh,
    to_regclass('build_published_shas') IS NULL AS "beforeV2",
    to_regclass('repo_readiness') IS NULL AS "readinessAbsent",
    to_regclass('build_landing_facts') IS NULL AS "landingsAbsent"`) as {
    fresh: boolean
    beforeV2: boolean
    readinessAbsent: boolean
    landingsAbsent: boolean
  }[]
  // Add the v3 columns to an existing table before the DDL's indexes name them.
  if (!row?.fresh)
    for (const [name, type] of DISPATCH_FACTS_V3_COLUMNS)
      await tx.unsafe(`ALTER TABLE build_dispatch_facts ADD COLUMN IF NOT EXISTS ${name} ${type}`)
  await tx.unsafe(DISPATCH_FACTS_DDL)
  if (row?.fresh) await backfillDispatchFacts(tx)
  else {
    if (row?.beforeV2) await fillV2Facts(tx)
    // The v3 facts already exist from v3 on; re-running would wipe
    // recorded idle slot verdicts.
    if (Math.max(0, ...versions) < 3) await backfillDispatchFactsV3(tx)
  }
  if (row?.landingsAbsent) await backfillLandingFacts(tx)
  if (row?.readinessAbsent) await backfillReadiness(tx)
}

/**
 * The version-2 facts for existing rows, once, inside the migration (never a
 * read path): each build's own branch and ticket from its record, and every
 * SHA its log says the kernel published, carrying the build's current `work`.
 * Both are single server-side statements.
 */
export async function fillV2Facts(tx: SQL): Promise<void> {
  await tx.unsafe(`UPDATE build_dispatch_facts f SET own_branch = NULLIF(b.branch, ''),
    ticket_source = b.ticket->>'source', ticket_id = b.ticket->>'id'
    FROM builds b WHERE b.slug = f.slug`)
  await tx.unsafe(`INSERT INTO build_published_shas(slug, repo, sha, work)
    SELECT e.build, f.repo, lower(x.sha), f.work FROM events e
    JOIN build_dispatch_facts f ON f.slug = e.build
    CROSS JOIN LATERAL (SELECT NULLIF(CASE WHEN e.type = 'node.rewritten' THEN e.payload->>'head'
      ELSE e.payload->>'sha' END, '') AS sha) x
    WHERE e.type IN ('publication.requested', 'node.opened', 'node.rewritten') AND x.sha IS NOT NULL
    ON CONFLICT DO NOTHING`)
}

const PAGE = 5000
const iso = (value: unknown): string =>
  value instanceof Date ? value.toISOString() : new Date(String(value)).toISOString()

interface EventRow {
  build: string
  seq: number | string
  ts: unknown
  type: string
  payload: unknown
  actor?: unknown
}

const json = (value: unknown): unknown => (typeof value === 'string' ? JSON.parse(value) : value)
const asEvent = (row: EventRow) => ({
  build: row.build,
  seq: Number(row.seq),
  ts: iso(row.ts),
  type: row.type,
  payload: json(row.payload),
  ...(row.actor !== undefined ? { actor: json(row.actor) } : {}),
})

/** Every row of a type-filtered events select, paged by `(build, seq)` so
 * the migration never holds a whole log in one result. */
async function* eventPages(
  tx: SQL,
  where: string,
  params: unknown[],
  columns = 'build, seq, ts, type, payload',
): AsyncGenerator<EventRow> {
  let after: [string, number] = ['', 0]
  for (;;) {
    const at = params.length
    const rows = (await tx.unsafe(
      `SELECT ${columns} FROM events WHERE ${where} AND (build, seq) > ($${at + 1}, $${at + 2})
       ORDER BY build, seq LIMIT ${PAGE}`,
      [...params, ...after],
    )) as EventRow[]
    yield* rows
    if (rows.length < PAGE) return
    const last = rows.at(-1)!
    after = [last.build, Number(last.seq)]
  }
}

/**
 * The one-time backfill (SPEC §7.2 migration rule), the same rules as the
 * SQLite adapter's: a build's wake position is its change position when its
 * latest write is a wake type (an unknown type counts as wake; a build
 * without events was last written by its creation), else 0; the repository
 * wake head is the greatest of them and the change counter never moves.
 * Facts come from the TypeScript fold over the relevant event types; work
 * node builds fold their whole log once for the node-poll inputs, and their
 * optimization state once. Rows are inserted in batches.
 */
async function backfillDispatchFacts(tx: SQL): Promise<void> {
  const builds = (await tx`SELECT b.slug, b.repo, b.lease_holder, b.lease_expires_at,
      COALESCE(c.position, 0)::text AS position, o.slug IS NOT NULL AS open,
      b.ticket->>'id' AS ticket_id
    FROM builds b LEFT JOIN build_change_positions c ON c.slug = b.slug
    LEFT JOIN open_builds o ON o.slug = b.slug`) as {
    slug: string
    repo: string
    lease_holder: string | null
    lease_expires_at: unknown
    position: string
    open: boolean
    ticket_id: string | null
  }[]
  if (builds.length === 0) return
  const latest = new Map(
    (
      (await tx`SELECT DISTINCT ON (build) build, type FROM events ORDER BY build, seq DESC`) as {
        build: string
        type: string
      }[]
    ).map((row) => [row.build, row.type]),
  )
  const written = new Map(
    (
      (await tx.unsafe(
        `SELECT build, MAX(seq)::bigint AS seq FROM events
         WHERE type IN (${sqlTextList(OPTIMIZATION_FOLD_EVENT_TYPES)}) GROUP BY build`,
      )) as { build: string; seq: number | string }[]
    ).map((row) => [row.build, Number(row.seq)]),
  )
  const facts = new Map<string, DispatchFacts>()
  const seed = (build: (typeof builds)[number]) => {
    const fresh = initialDispatchFacts()
    fresh.open = build.open
    fresh.leaseDue =
      build.lease_holder !== null && build.lease_expires_at !== null
        ? iso(build.lease_expires_at)
        : null
    return fresh
  }
  for (const build of builds) facts.set(build.slug, seed(build))
  for await (const row of eventPages(
    tx,
    `type IN (${sqlTextList(DISPATCH_FACT_EVENT_TYPES)})`,
    [],
  )) {
    const target = facts.get(row.build)
    if (target) foldDispatchEvent(target, asEvent(row), { nodePoll: false })
  }
  const workNodes = builds.filter((build) => {
    const state = facts.get(build.slug)!
    return state.node && workDuties(state).length > 0
  })
  const optimization = new Map<string, { state: unknown; due: string | null; folded: number }>()
  for (const build of workNodes) {
    // A node's polling inputs depend on nearly every type, so its whole log
    // is folded once; the scalar facts fold again to the same values.
    const state = seed(build)
    for await (const row of eventPages(tx, 'build = $1', [build.slug], '*'))
      foldDispatchEvent(state, asEvent(row))
    facts.set(build.slug, state)
    if (!written.has(build.slug)) continue
    const events: AbEvent[] = []
    for await (const row of eventPages(
      tx,
      `build = $1 AND type IN (${sqlTextList(OPTIMIZATION_FOLD_EVENT_TYPES)})`,
      [build.slug],
      'build, seq, ts, actor, type, payload',
    ))
      events.push(asEvent(row) as unknown as AbEvent)
    const folded = foldOptimizationFacts(undefined, events)
    optimization.set(build.slug, {
      state: folded.state ?? null,
      due: folded.due,
      folded: written.get(build.slug)!,
    })
  }
  const workNodeSlugs = new Set(workNodes.map((build) => build.slug))
  const rows: Record<string, unknown>[] = []
  const attachments: { slug: string; hosted_seq: number }[] = []
  const rejections: { slug: string; proposal: string }[] = []
  const observations: Record<string, unknown>[] = []
  const targets: NodeTargetRow[] = []
  const heads = new Map<string, bigint>()
  for (const build of builds) {
    const state = facts.get(build.slug)!
    const type = latest.get(build.slug)
    const wake = type === undefined || isWakeBuildEventType(type) ? BigInt(build.position) : 0n
    if (wake > (heads.get(build.repo) ?? 0n)) heads.set(build.repo, wake)
    const node = workNodeSlugs.has(build.slug)
    const opt = optimization.get(build.slug)
    rows.push({
      slug: build.slug,
      repo: build.repo,
      wake_position: wake.toString(),
      node: state.node,
      is_open: state.open,
      merged_seen: state.mergedSeen,
      workspace_open: state.workspaceOpen,
      terminal_seen: state.terminalSeen,
      reclaim_pending: state.pendingAttachments.size > 0,
      rejection_pending: state.pendingRejections.size > 0,
      execution_instance: state.executionInstance,
      audit_pending: state.auditPending,
      janitor_due: state.janitorDue,
      node_idle_due: node ? state.nodeIdleDue : null,
      node_command_at: node ? state.nodeCommandAt : null,
      node_diverged_at: node ? state.nodeDivergedAt : null,
      lease_due: state.leaseDue,
      optimization_state: opt ? opt.state : null,
      optimization_version: opt ? OPTIMIZATION_STATE_VERSION : null,
      optimization_written_through: written.get(build.slug) ?? null,
      optimization_folded_through: opt ? opt.folded : null,
      optimization_due: opt ? opt.due : null,
      pr_number: state.prNumber,
      head_sha: state.headSha,
      target_branch: state.targetBranch,
      ...v3Row(state, build.ticket_id),
    })
    for (const node of state.nodeTargets) targets.push({ slug: build.slug, repo: build.repo, node })
    for (const seq of state.pendingAttachments)
      attachments.push({ slug: build.slug, hosted_seq: seq })
    for (const proposal of state.pendingRejections) rejections.push({ slug: build.slug, proposal })
    if (node)
      for (const [type, entry] of state.observations)
        observations.push({
          slug: build.slug,
          type,
          current: entry.current,
          at_checkpoint: entry.atCheckpoint,
          diverged: entry.current !== entry.atCheckpoint,
        })
  }
  await insertBatches(
    tx,
    `INSERT INTO build_dispatch_facts (slug, repo, wake_position, node, is_open, merged_seen,
      workspace_open, terminal_seen, reclaim_pending, rejection_pending, execution_instance,
      audit_pending, janitor_due, node_idle_due, node_command_at, node_diverged_at, lease_due,
      optimization_state, optimization_version, optimization_written_through,
      optimization_folded_through, optimization_due, pr_number, head_sha, target_branch,
      wait_pending, wait_id, wait_escalation, pr_live, node_target, ticket_id)
     SELECT * FROM jsonb_to_recordset($1::text::jsonb) AS x(slug text, repo text, wake_position bigint,
      node boolean, is_open boolean, merged_seen boolean, workspace_open boolean,
      terminal_seen boolean, reclaim_pending boolean, rejection_pending boolean,
      execution_instance text, audit_pending boolean, janitor_due timestamptz,
      node_idle_due timestamptz, node_command_at timestamptz, node_diverged_at timestamptz,
      lease_due timestamptz, optimization_state jsonb, optimization_version integer,
      optimization_written_through bigint, optimization_folded_through bigint,
      optimization_due timestamptz, pr_number bigint, head_sha text, target_branch text,
      ${V3_RECORD})
     ON CONFLICT (slug) DO NOTHING`,
    rows,
  )
  await insertNodeTargets(tx, targets)
  await insertBatches(
    tx,
    `INSERT INTO build_pending_attachments (slug, hosted_seq)
     SELECT * FROM jsonb_to_recordset($1::text::jsonb) AS x(slug text, hosted_seq bigint)
     ON CONFLICT DO NOTHING`,
    attachments,
  )
  await insertBatches(
    tx,
    `INSERT INTO build_pending_rejections (slug, proposal)
     SELECT * FROM jsonb_to_recordset($1::text::jsonb) AS x(slug text, proposal text)
     ON CONFLICT DO NOTHING`,
    rejections,
  )
  await insertBatches(
    tx,
    `INSERT INTO node_poll_observations (slug, type, current, at_checkpoint, diverged)
     SELECT slug, type, current::jsonb, at_checkpoint::jsonb, diverged
     FROM jsonb_to_recordset($1::text::jsonb) AS x(slug text, type text, current text, at_checkpoint text, diverged boolean)
     ON CONFLICT DO NOTHING`,
    observations,
  )
  await insertBatches(
    tx,
    `INSERT INTO repo_wake_positions (repo, position)
     SELECT * FROM jsonb_to_recordset($1::text::jsonb) AS x(repo text, position bigint)
     ON CONFLICT (repo) DO UPDATE SET position = GREATEST(repo_wake_positions.position, EXCLUDED.position)`,
    [...heads].map(([repo, position]) => ({ repo, position: position.toString() })),
  )
  await fillV2Facts(tx)
}

const V3_RECORD = `wait_pending boolean, wait_id text, wait_escalation text, pr_live boolean,
      node_target text, ticket_id text`

const v3Row = (state: DispatchFacts, ticketId: string | null) => ({
  wait_pending: state.waitPending,
  wait_id: state.waitId,
  wait_escalation: state.waitEscalation,
  pr_live: state.prLive,
  node_target: state.nodeTarget,
  ticket_id: ticketId,
})

interface NodeTargetRow {
  slug: string
  repo: string
  node: string
}

const insertNodeTargets = (tx: SQL, rows: NodeTargetRow[]) =>
  insertBatches(
    tx,
    `INSERT INTO build_node_targets (slug, repo, node)
     SELECT * FROM jsonb_to_recordset($1::text::jsonb) AS x(slug text, repo text, node text)
     ON CONFLICT DO NOTHING`,
    rows,
  )

/**
 * The one-time v1/v2 → v3 upgrade backfill (SPEC §7.2 migration rule): the
 * ticket-wait, live-PR and node-target facts folded from the type-filtered
 * events, and the ticket id from `builds.ticket`. Writes only the v3 columns
 * and `build_node_targets`; wake positions, duties and due times are never
 * touched, and idle slot verdicts start empty.
 */
async function backfillDispatchFactsV3(tx: SQL): Promise<void> {
  const builds = (await tx`SELECT slug, repo, ticket->>'id' AS ticket_id FROM builds`) as {
    slug: string
    repo: string
    ticket_id: string | null
  }[]
  if (builds.length === 0) return
  const facts = new Map(builds.map((build) => [build.slug, initialDispatchFacts()]))
  for await (const row of eventPages(
    tx,
    `type IN (${sqlTextList(DISPATCH_FACT_V3_EVENT_TYPES)})`,
    [],
  )) {
    const target = facts.get(row.build)
    if (target) foldDispatchEvent(target, asEvent(row), { nodePoll: false })
  }
  const rows: Record<string, unknown>[] = []
  const targets: NodeTargetRow[] = []
  for (const build of builds) {
    const state = facts.get(build.slug)!
    rows.push({ slug: build.slug, ...v3Row(state, build.ticket_id) })
    for (const node of state.nodeTargets) targets.push({ slug: build.slug, repo: build.repo, node })
  }
  await insertBatches(
    tx,
    `UPDATE build_dispatch_facts f SET wait_pending = x.wait_pending, wait_id = x.wait_id,
      wait_escalation = x.wait_escalation, pr_live = x.pr_live, node_target = x.node_target,
      ticket_id = x.ticket_id, slot_idle_rules = NULL
     FROM jsonb_to_recordset($1::text::jsonb) AS x(slug text, ${V3_RECORD})
     WHERE f.slug = x.slug`,
    rows,
  )
  await insertNodeTargets(tx, targets)
}

/**
 * The one-time landing backfill (SPEC §7.2 migration rule), whenever the
 * landing tables are new: each build's landing facts folded from its
 * type-filtered events, its confirmed landing and transported identities,
 * and a landing revision of 1 for every repository with a confirmed landing.
 * Touches nothing else.
 */
async function backfillLandingFacts(tx: SQL): Promise<void> {
  const builds = (await tx`SELECT slug, repo FROM builds`) as { slug: string; repo: string }[]
  if (builds.length === 0) return
  const facts = new Map<string, LandingFacts>(
    builds.map((build) => [build.slug, initialLandingFacts()]),
  )
  for await (const row of eventPages(
    tx,
    `type IN (${sqlTextList(LANDING_FACT_EVENT_TYPES)})`,
    [],
  )) {
    const target = facts.get(row.build)
    if (target) foldLandingEvent(target, asEvent(row))
  }
  const rows: Record<string, unknown>[] = []
  const transports: { slug: string; repo: string; identity: string }[] = []
  const landed = new Set<string>()
  for (const build of builds) {
    const state = facts.get(build.slug)!
    const landing = confirmedLanding(build.slug, state)
    rows.push({
      slug: build.slug,
      repo: build.repo,
      node: state.node,
      merged_sha: state.mergedSha,
      aborted: state.aborted,
      pr_closed: state.prClosed,
      contribution_landing: state.contributionLanding,
      contribution: state.contribution,
      landed_sha: landing?.sha ?? null,
      landed_contribution: landing?.contribution ?? null,
    })
    if (landing === undefined) continue
    landed.add(build.repo)
    for (const identity of transportedBy(landing))
      transports.push({ slug: build.slug, repo: build.repo, identity })
  }
  await insertBatches(
    tx,
    `INSERT INTO build_landing_facts (slug, repo, node, merged_sha, aborted, pr_closed,
      contribution_landing, contribution, landed_sha, landed_contribution)
     SELECT * FROM jsonb_to_recordset($1::text::jsonb) AS x(slug text, repo text, node boolean,
      merged_sha text, aborted boolean, pr_closed boolean, contribution_landing text,
      contribution jsonb, landed_sha text, landed_contribution jsonb)
     ON CONFLICT (slug) DO NOTHING`,
    rows,
  )
  await insertBatches(
    tx,
    `INSERT INTO build_landing_transports (slug, repo, identity)
     SELECT * FROM jsonb_to_recordset($1::text::jsonb) AS x(slug text, repo text, identity text)
     ON CONFLICT DO NOTHING`,
    transports,
  )
  await insertBatches(
    tx,
    `INSERT INTO repo_landing_revisions (repo, revision)
     SELECT repo, 1 FROM jsonb_to_recordset($1::text::jsonb) AS x(repo text)
     ON CONFLICT (repo) DO NOTHING`,
    [...landed].map((repo) => ({ repo })),
  )
}

const BATCH = 1000

async function insertBatches(tx: SQL, text: string, rows: readonly unknown[]): Promise<void> {
  for (let start = 0; start < rows.length; start += BATCH)
    await tx.unsafe(text, [JSON.stringify(rows.slice(start, start + BATCH))])
}

export const READINESS_SQL =
  'SELECT head::text AS head, ever_node FROM repo_readiness WHERE repo = $1'
/** SPEC §7.2: aggregate only when the readiness table is absent. */
async function backfillReadiness(tx: SQL): Promise<void> {
  const facts = sqlTextList(READINESS_FACT_EVENT_TYPES)
  await tx.unsafe(`INSERT INTO repo_readiness(repo, head, ever_node)
 SELECT b.repo, count(*) FILTER (WHERE e.type IN (${facts})), bool_or(e.type = 'build.created' AND COALESCE(e.payload->>'kind' = 'node', false))
 FROM events e JOIN builds b ON b.slug = e.build WHERE e.type IN (${facts}, 'build.created') GROUP BY b.repo
 HAVING count(*) FILTER (WHERE e.type IN (${facts})) > 0 OR bool_or(e.type = 'build.created' AND e.payload->>'kind' = 'node')`)
}
