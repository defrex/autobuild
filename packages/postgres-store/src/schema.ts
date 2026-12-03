import { bootstrapStreamSeeds } from './stream-seed-bootstrap'
import { STREAM_SEED_SCHEMA_DDL } from './stream-seeds'
import { PROJECT_LIFECYCLE_DDL } from './project-lifecycle-schema'
import { PostgresProjectRegistry } from './projects'
import { ensureDispatchFacts } from './wake-index'
import { ensureWebhookKeys } from './webhook-keys-schema'
import type { PostgresEnv } from './env'
import type { BlobStore } from '@defrex/autobuild/plugin-sdk'
import {
  migrateLegacyTickets,
  migrateReadableTickets,
  READABLE_TICKET_CONSTRAINTS,
} from './ticket-migration'
import { SQL } from 'bun'
import {
  AUTH_SCHEMA_CHECKSUM,
  AUTH_SCHEMA_DDL,
  AUTH_SCHEMA_V1_CHECKSUM,
  AUTH_SCHEMA_V2_CHECKSUM,
  AUTH_SCHEMA_V3_CHECKSUM,
  AUTH_SCHEMA_VERSION,
  assertAuthSchema,
} from './auth-schema'

export const SCHEMA_VERSION = 23
export const MIGRATE_COMMAND = 'bun run postgres:migrate (from a pinned Autobuild release checkout)'

/** The frozen v3 DDL, kept verbatim so a deployed v3 marker's checksum can be
 * recognized and upgraded in place (see migratePostgres). */
export const SCHEMA_V3_DDL = `
CREATE TABLE IF NOT EXISTS ab_schema_migrations (
  singleton boolean PRIMARY KEY DEFAULT true CHECK (singleton),
  version integer NOT NULL,
  checksum text NOT NULL,
  applied_at timestamptz NOT NULL
);
CREATE TABLE IF NOT EXISTS builds (
  slug text PRIMARY KEY, repo text NOT NULL, ticket jsonb, branch text,
  created_at timestamptz NOT NULL, updated_at timestamptz NOT NULL,
  lease_holder text, lease_expires_at timestamptz, lease_ttl_ms bigint,
  heartbeat_at timestamptz
);
CREATE TABLE IF NOT EXISTS events (
  build text NOT NULL REFERENCES builds(slug) ON DELETE CASCADE,
  seq bigint NOT NULL, ts timestamptz NOT NULL, actor jsonb NOT NULL,
  type text NOT NULL, payload jsonb NOT NULL, PRIMARY KEY (build, seq)
);
CREATE TABLE IF NOT EXISTS artifacts (
  build text NOT NULL REFERENCES builds(slug) ON DELETE CASCADE,
  kind text NOT NULL, revision bigint NOT NULL, blob_ref text NOT NULL,
  metadata jsonb NOT NULL, created_at timestamptz NOT NULL,
  PRIMARY KEY (build, kind, revision)
);
CREATE TABLE IF NOT EXISTS repo_streams (
  repo text PRIMARY KEY, created_at timestamptz NOT NULL, updated_at timestamptz NOT NULL,
  lease_holder text, lease_expires_at timestamptz, lease_ttl_ms bigint,
  heartbeat_at timestamptz
);
CREATE TABLE IF NOT EXISTS repo_events (
  repo text NOT NULL REFERENCES repo_streams(repo) ON DELETE CASCADE,
  seq bigint NOT NULL, ts timestamptz NOT NULL, actor jsonb NOT NULL,
  type text NOT NULL, payload jsonb NOT NULL, PRIMARY KEY (repo, seq)
);
CREATE TABLE IF NOT EXISTS repo_artifacts (
  repo text NOT NULL REFERENCES repo_streams(repo) ON DELETE CASCADE,
  kind text NOT NULL, revision bigint NOT NULL, blob_ref text NOT NULL,
  metadata jsonb NOT NULL, created_at timestamptz NOT NULL,
  PRIMARY KEY (repo, kind, revision)
);
CREATE TABLE IF NOT EXISTS sessions (
  id text PRIMARY KEY,
  repo text NOT NULL,
  operator text NOT NULL,
  title text,
  created_at timestamptz NOT NULL,
  updated_at timestamptz NOT NULL
);
CREATE TABLE IF NOT EXISTS session_events (
  session text NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
  seq bigint NOT NULL, ts timestamptz NOT NULL, actor jsonb NOT NULL,
  type text NOT NULL, payload jsonb NOT NULL, PRIMARY KEY (session, seq)
);
CREATE TABLE IF NOT EXISTS session_artifacts (
  session text NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
  kind text NOT NULL, revision bigint NOT NULL, blob_ref text NOT NULL,
  metadata jsonb NOT NULL, created_at timestamptz NOT NULL,
  PRIMARY KEY (session, kind, revision)
);
CREATE TABLE IF NOT EXISTS streams (
  id text PRIMARY KEY, scope_kind text NOT NULL,
  build text REFERENCES builds(slug) ON DELETE CASCADE,
  repo text REFERENCES repo_streams(repo) ON DELETE CASCADE,
  label text NOT NULL, format text NOT NULL, status text NOT NULL,
  outcome text, artifact_kind text, artifact_revision bigint,
  artifact_blob_ref text, created_at timestamptz NOT NULL, closed_at timestamptz,
  session text REFERENCES sessions(id) ON DELETE CASCADE,
  CONSTRAINT streams_scope_kind_check CHECK (scope_kind IN ('build','repo','session')),
  CONSTRAINT streams_status_check CHECK (status IN ('open','closed')),
  CONSTRAINT streams_scope_exactly_one_check CHECK (
    (scope_kind = 'build' AND build IS NOT NULL AND repo IS NULL AND session IS NULL)
    OR (scope_kind = 'repo' AND build IS NULL AND repo IS NOT NULL AND session IS NULL)
    OR (scope_kind = 'session' AND build IS NULL AND repo IS NULL AND session IS NOT NULL)
  )
);
CREATE TABLE IF NOT EXISTS stream_chunks (
  stream text NOT NULL REFERENCES streams(id) ON DELETE CASCADE,
  seq bigint NOT NULL, ts timestamptz NOT NULL, parts jsonb NOT NULL,
  PRIMARY KEY (stream, seq)
);`.trim()
export const SCHEMA_V3_CHECKSUM = new Bun.CryptoHasher('sha256').update(SCHEMA_V3_DDL).digest('hex')

/** The frozen v2 DDL, kept verbatim so a deployed v2 marker's checksum can be
 * recognized and upgraded in place (see migratePostgres). */
export const SCHEMA_V2_DDL = `
CREATE TABLE IF NOT EXISTS ab_schema_migrations (
  singleton boolean PRIMARY KEY DEFAULT true CHECK (singleton),
  version integer NOT NULL,
  checksum text NOT NULL,
  applied_at timestamptz NOT NULL
);
CREATE TABLE IF NOT EXISTS builds (
  slug text PRIMARY KEY, repo text NOT NULL, ticket jsonb, branch text,
  created_at timestamptz NOT NULL, updated_at timestamptz NOT NULL,
  lease_holder text, lease_expires_at timestamptz, lease_ttl_ms bigint,
  heartbeat_at timestamptz
);
CREATE TABLE IF NOT EXISTS events (
  build text NOT NULL REFERENCES builds(slug) ON DELETE CASCADE,
  seq bigint NOT NULL, ts timestamptz NOT NULL, actor jsonb NOT NULL,
  type text NOT NULL, payload jsonb NOT NULL, PRIMARY KEY (build, seq)
);
CREATE TABLE IF NOT EXISTS artifacts (
  build text NOT NULL REFERENCES builds(slug) ON DELETE CASCADE,
  kind text NOT NULL, revision bigint NOT NULL, blob_ref text NOT NULL,
  metadata jsonb NOT NULL, created_at timestamptz NOT NULL,
  PRIMARY KEY (build, kind, revision)
);
CREATE TABLE IF NOT EXISTS repo_streams (
  repo text PRIMARY KEY, created_at timestamptz NOT NULL, updated_at timestamptz NOT NULL,
  lease_holder text, lease_expires_at timestamptz, lease_ttl_ms bigint,
  heartbeat_at timestamptz
);
CREATE TABLE IF NOT EXISTS repo_events (
  repo text NOT NULL REFERENCES repo_streams(repo) ON DELETE CASCADE,
  seq bigint NOT NULL, ts timestamptz NOT NULL, actor jsonb NOT NULL,
  type text NOT NULL, payload jsonb NOT NULL, PRIMARY KEY (repo, seq)
);
CREATE TABLE IF NOT EXISTS repo_artifacts (
  repo text NOT NULL REFERENCES repo_streams(repo) ON DELETE CASCADE,
  kind text NOT NULL, revision bigint NOT NULL, blob_ref text NOT NULL,
  metadata jsonb NOT NULL, created_at timestamptz NOT NULL,
  PRIMARY KEY (repo, kind, revision)
);
CREATE TABLE IF NOT EXISTS streams (
  id text PRIMARY KEY, scope_kind text NOT NULL,
  build text REFERENCES builds(slug) ON DELETE CASCADE,
  repo text REFERENCES repo_streams(repo) ON DELETE CASCADE,
  label text NOT NULL, format text NOT NULL, status text NOT NULL,
  outcome text, artifact_kind text, artifact_revision bigint,
  artifact_blob_ref text, created_at timestamptz NOT NULL, closed_at timestamptz,
  CONSTRAINT streams_scope_kind_check CHECK (scope_kind IN ('build','repo')),
  CONSTRAINT streams_status_check CHECK (status IN ('open','closed')),
  CONSTRAINT streams_scope_exactly_one_check CHECK (
    (scope_kind = 'build' AND build IS NOT NULL AND repo IS NULL)
    OR (scope_kind = 'repo' AND build IS NULL AND repo IS NOT NULL)
  )
);
CREATE TABLE IF NOT EXISTS stream_chunks (
  stream text NOT NULL REFERENCES streams(id) ON DELETE CASCADE,
  seq bigint NOT NULL, ts timestamptz NOT NULL, parts jsonb NOT NULL,
  PRIMARY KEY (stream, seq)
);`.trim()
export const SCHEMA_V2_CHECKSUM = new Bun.CryptoHasher('sha256').update(SCHEMA_V2_DDL).digest('hex')

/** The v1 DDL, kept verbatim so a deployed v1 marker's checksum can be
 * recognized and upgraded in place (see migratePostgres). */
export const SCHEMA_V1_DDL = `
CREATE TABLE IF NOT EXISTS ab_schema_migrations (
  singleton boolean PRIMARY KEY DEFAULT true CHECK (singleton),
  version integer NOT NULL,
  checksum text NOT NULL,
  applied_at timestamptz NOT NULL
);
CREATE TABLE IF NOT EXISTS builds (
  slug text PRIMARY KEY, repo text NOT NULL, ticket jsonb, branch text,
  created_at timestamptz NOT NULL, updated_at timestamptz NOT NULL,
  lease_holder text, lease_expires_at timestamptz, lease_ttl_ms bigint,
  heartbeat_at timestamptz
);
CREATE TABLE IF NOT EXISTS events (
  build text NOT NULL REFERENCES builds(slug) ON DELETE CASCADE,
  seq bigint NOT NULL, ts timestamptz NOT NULL, actor jsonb NOT NULL,
  type text NOT NULL, payload jsonb NOT NULL, PRIMARY KEY (build, seq)
);
CREATE TABLE IF NOT EXISTS artifacts (
  build text NOT NULL REFERENCES builds(slug) ON DELETE CASCADE,
  kind text NOT NULL, revision bigint NOT NULL, blob_ref text NOT NULL,
  metadata jsonb NOT NULL, created_at timestamptz NOT NULL,
  PRIMARY KEY (build, kind, revision)
);
CREATE TABLE IF NOT EXISTS repo_streams (
  repo text PRIMARY KEY, created_at timestamptz NOT NULL, updated_at timestamptz NOT NULL,
  lease_holder text, lease_expires_at timestamptz, lease_ttl_ms bigint,
  heartbeat_at timestamptz
);
CREATE TABLE IF NOT EXISTS repo_events (
  repo text NOT NULL REFERENCES repo_streams(repo) ON DELETE CASCADE,
  seq bigint NOT NULL, ts timestamptz NOT NULL, actor jsonb NOT NULL,
  type text NOT NULL, payload jsonb NOT NULL, PRIMARY KEY (repo, seq)
);
CREATE TABLE IF NOT EXISTS repo_artifacts (
  repo text NOT NULL REFERENCES repo_streams(repo) ON DELETE CASCADE,
  kind text NOT NULL, revision bigint NOT NULL, blob_ref text NOT NULL,
  metadata jsonb NOT NULL, created_at timestamptz NOT NULL,
  PRIMARY KEY (repo, kind, revision)
);`.trim()
export const SCHEMA_V1_CHECKSUM = new Bun.CryptoHasher('sha256').update(SCHEMA_V1_DDL).digest('hex')

/** The frozen v4 DDL, kept verbatim so a deployed v4 marker's checksum can be
 * recognized and upgraded in place (see migratePostgres). */
export const SCHEMA_V4_DDL = `
CREATE TABLE IF NOT EXISTS ab_schema_migrations (
  singleton boolean PRIMARY KEY DEFAULT true CHECK (singleton),
  version integer NOT NULL,
  checksum text NOT NULL,
  applied_at timestamptz NOT NULL
);
CREATE TABLE IF NOT EXISTS builds (
  slug text PRIMARY KEY, repo text NOT NULL, ticket jsonb, branch text,
  created_at timestamptz NOT NULL, updated_at timestamptz NOT NULL,
  lease_holder text, lease_expires_at timestamptz, lease_ttl_ms bigint,
  heartbeat_at timestamptz
);
CREATE TABLE IF NOT EXISTS events (
  build text NOT NULL REFERENCES builds(slug) ON DELETE CASCADE,
  seq bigint NOT NULL, ts timestamptz NOT NULL, actor jsonb NOT NULL,
  type text NOT NULL, payload jsonb NOT NULL, PRIMARY KEY (build, seq)
);
CREATE TABLE IF NOT EXISTS artifacts (
  build text NOT NULL REFERENCES builds(slug) ON DELETE CASCADE,
  kind text NOT NULL, revision bigint NOT NULL, blob_ref text NOT NULL,
  metadata jsonb NOT NULL, created_at timestamptz NOT NULL,
  PRIMARY KEY (build, kind, revision)
);
CREATE TABLE IF NOT EXISTS repo_streams (
  repo text PRIMARY KEY, created_at timestamptz NOT NULL, updated_at timestamptz NOT NULL,
  lease_holder text, lease_expires_at timestamptz, lease_ttl_ms bigint,
  heartbeat_at timestamptz
);
CREATE TABLE IF NOT EXISTS repo_events (
  repo text NOT NULL REFERENCES repo_streams(repo) ON DELETE CASCADE,
  seq bigint NOT NULL, ts timestamptz NOT NULL, actor jsonb NOT NULL,
  type text NOT NULL, payload jsonb NOT NULL, PRIMARY KEY (repo, seq)
);
CREATE TABLE IF NOT EXISTS repo_artifacts (
  repo text NOT NULL REFERENCES repo_streams(repo) ON DELETE CASCADE,
  kind text NOT NULL, revision bigint NOT NULL, blob_ref text NOT NULL,
  metadata jsonb NOT NULL, created_at timestamptz NOT NULL,
  PRIMARY KEY (repo, kind, revision)
);
CREATE SEQUENCE IF NOT EXISTS sessions_creation_seq;
CREATE TABLE IF NOT EXISTS sessions (
  id text PRIMARY KEY,
  repo text NOT NULL,
  operator text NOT NULL,
  title text,
  created_at timestamptz NOT NULL,
  updated_at timestamptz NOT NULL,
  creation_seq bigint NOT NULL
);
CREATE TABLE IF NOT EXISTS session_events (
  session text NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
  seq bigint NOT NULL, ts timestamptz NOT NULL, actor jsonb NOT NULL,
  type text NOT NULL, payload jsonb NOT NULL, PRIMARY KEY (session, seq)
);
CREATE TABLE IF NOT EXISTS session_artifacts (
  session text NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
  kind text NOT NULL, revision bigint NOT NULL, blob_ref text NOT NULL,
  metadata jsonb NOT NULL, created_at timestamptz NOT NULL,
  PRIMARY KEY (session, kind, revision)
);
CREATE TABLE IF NOT EXISTS streams (
  id text PRIMARY KEY, scope_kind text NOT NULL,
  build text REFERENCES builds(slug) ON DELETE CASCADE,
  repo text REFERENCES repo_streams(repo) ON DELETE CASCADE,
  label text NOT NULL, format text NOT NULL, status text NOT NULL,
  outcome text, artifact_kind text, artifact_revision bigint,
  artifact_blob_ref text, created_at timestamptz NOT NULL, closed_at timestamptz,
  session text REFERENCES sessions(id) ON DELETE CASCADE,
  CONSTRAINT streams_scope_kind_check CHECK (scope_kind IN ('build','repo','session')),
  CONSTRAINT streams_status_check CHECK (status IN ('open','closed')),
  CONSTRAINT streams_scope_exactly_one_check CHECK (
    (scope_kind = 'build' AND build IS NOT NULL AND repo IS NULL AND session IS NULL)
    OR (scope_kind = 'repo' AND build IS NULL AND repo IS NOT NULL AND session IS NULL)
    OR (scope_kind = 'session' AND build IS NULL AND repo IS NULL AND session IS NOT NULL)
  )
);
CREATE TABLE IF NOT EXISTS stream_chunks (
  stream text NOT NULL REFERENCES streams(id) ON DELETE CASCADE,
  seq bigint NOT NULL, ts timestamptz NOT NULL, parts jsonb NOT NULL,
  PRIMARY KEY (stream, seq)
);`.trim()
export const SCHEMA_V4_CHECKSUM = new Bun.CryptoHasher('sha256').update(SCHEMA_V4_DDL).digest('hex')

/** The frozen v5 DDL, kept verbatim so a deployed v5 marker's checksum can be
 * recognized and upgraded in place (see migratePostgres). v5 is the shape the
 * hosted service ran when the streams.creation_seq tiebreak landed without a
 * version bump; every deploy after that failed the marker check until v6. */
export const SCHEMA_V5_DDL = `
CREATE TABLE IF NOT EXISTS ab_schema_migrations (
  singleton boolean PRIMARY KEY DEFAULT true CHECK (singleton),
  version integer NOT NULL,
  checksum text NOT NULL,
  applied_at timestamptz NOT NULL
);
CREATE TABLE IF NOT EXISTS builds (
  slug text PRIMARY KEY, repo text NOT NULL, ticket jsonb, branch text,
  created_at timestamptz NOT NULL, updated_at timestamptz NOT NULL,
  lease_holder text, lease_expires_at timestamptz, lease_ttl_ms bigint,
  heartbeat_at timestamptz, repo_origin text
);
CREATE TABLE IF NOT EXISTS events (
  build text NOT NULL REFERENCES builds(slug) ON DELETE CASCADE,
  seq bigint NOT NULL, ts timestamptz NOT NULL, actor jsonb NOT NULL,
  type text NOT NULL, payload jsonb NOT NULL, PRIMARY KEY (build, seq)
);
CREATE TABLE IF NOT EXISTS artifacts (
  build text NOT NULL REFERENCES builds(slug) ON DELETE CASCADE,
  kind text NOT NULL, revision bigint NOT NULL, blob_ref text NOT NULL,
  metadata jsonb NOT NULL, created_at timestamptz NOT NULL,
  PRIMARY KEY (build, kind, revision)
);
CREATE TABLE IF NOT EXISTS repo_streams (
  repo text PRIMARY KEY, created_at timestamptz NOT NULL, updated_at timestamptz NOT NULL,
  lease_holder text, lease_expires_at timestamptz, lease_ttl_ms bigint,
  heartbeat_at timestamptz
);
CREATE TABLE IF NOT EXISTS repo_events (
  repo text NOT NULL REFERENCES repo_streams(repo) ON DELETE CASCADE,
  seq bigint NOT NULL, ts timestamptz NOT NULL, actor jsonb NOT NULL,
  type text NOT NULL, payload jsonb NOT NULL, PRIMARY KEY (repo, seq)
);
CREATE TABLE IF NOT EXISTS repo_artifacts (
  repo text NOT NULL REFERENCES repo_streams(repo) ON DELETE CASCADE,
  kind text NOT NULL, revision bigint NOT NULL, blob_ref text NOT NULL,
  metadata jsonb NOT NULL, created_at timestamptz NOT NULL,
  PRIMARY KEY (repo, kind, revision)
);
CREATE SEQUENCE IF NOT EXISTS sessions_creation_seq;
CREATE TABLE IF NOT EXISTS sessions (
  id text PRIMARY KEY,
  repo text NOT NULL,
  operator text NOT NULL,
  title text,
  created_at timestamptz NOT NULL,
  updated_at timestamptz NOT NULL,
  creation_seq bigint NOT NULL
);
CREATE TABLE IF NOT EXISTS session_events (
  session text NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
  seq bigint NOT NULL, ts timestamptz NOT NULL, actor jsonb NOT NULL,
  type text NOT NULL, payload jsonb NOT NULL, PRIMARY KEY (session, seq)
);
CREATE TABLE IF NOT EXISTS session_artifacts (
  session text NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
  kind text NOT NULL, revision bigint NOT NULL, blob_ref text NOT NULL,
  metadata jsonb NOT NULL, created_at timestamptz NOT NULL,
  PRIMARY KEY (session, kind, revision)
);
CREATE TABLE IF NOT EXISTS streams (
  id text PRIMARY KEY, scope_kind text NOT NULL,
  build text REFERENCES builds(slug) ON DELETE CASCADE,
  repo text REFERENCES repo_streams(repo) ON DELETE CASCADE,
  label text NOT NULL, format text NOT NULL, status text NOT NULL,
  outcome text, artifact_kind text, artifact_revision bigint,
  artifact_blob_ref text, created_at timestamptz NOT NULL, closed_at timestamptz,
  session text REFERENCES sessions(id) ON DELETE CASCADE,
  CONSTRAINT streams_scope_kind_check CHECK (scope_kind IN ('build','repo','session')),
  CONSTRAINT streams_status_check CHECK (status IN ('open','closed')),
  CONSTRAINT streams_scope_exactly_one_check CHECK (
    (scope_kind = 'build' AND build IS NOT NULL AND repo IS NULL AND session IS NULL)
    OR (scope_kind = 'repo' AND build IS NULL AND repo IS NOT NULL AND session IS NULL)
    OR (scope_kind = 'session' AND build IS NULL AND repo IS NULL AND session IS NOT NULL)
  )
);
CREATE TABLE IF NOT EXISTS stream_chunks (
  stream text NOT NULL REFERENCES streams(id) ON DELETE CASCADE,
  seq bigint NOT NULL, ts timestamptz NOT NULL, parts jsonb NOT NULL,
  PRIMARY KEY (stream, seq)
);`.trim()
export const SCHEMA_V5_CHECKSUM = new Bun.CryptoHasher('sha256').update(SCHEMA_V5_DDL).digest('hex')

/** The frozen v6 DDL, kept verbatim so a deployed v6 marker's checksum can be
 * recognized and upgraded in place (see migratePostgres). v6 is the shape the
 * hosted service ran immediately before the build-digest scan index (v7). */
export const SCHEMA_V6_DDL = `
CREATE TABLE IF NOT EXISTS ab_schema_migrations (
  singleton boolean PRIMARY KEY DEFAULT true CHECK (singleton),
  version integer NOT NULL,
  checksum text NOT NULL,
  applied_at timestamptz NOT NULL
);
CREATE TABLE IF NOT EXISTS builds (
  slug text PRIMARY KEY, repo text NOT NULL, ticket jsonb, branch text,
  created_at timestamptz NOT NULL, updated_at timestamptz NOT NULL,
  lease_holder text, lease_expires_at timestamptz, lease_ttl_ms bigint,
  heartbeat_at timestamptz, repo_origin text
);
CREATE TABLE IF NOT EXISTS events (
  build text NOT NULL REFERENCES builds(slug) ON DELETE CASCADE,
  seq bigint NOT NULL, ts timestamptz NOT NULL, actor jsonb NOT NULL,
  type text NOT NULL, payload jsonb NOT NULL, PRIMARY KEY (build, seq)
);
CREATE TABLE IF NOT EXISTS artifacts (
  build text NOT NULL REFERENCES builds(slug) ON DELETE CASCADE,
  kind text NOT NULL, revision bigint NOT NULL, blob_ref text NOT NULL,
  metadata jsonb NOT NULL, created_at timestamptz NOT NULL,
  PRIMARY KEY (build, kind, revision)
);
CREATE TABLE IF NOT EXISTS repo_streams (
  repo text PRIMARY KEY, created_at timestamptz NOT NULL, updated_at timestamptz NOT NULL,
  lease_holder text, lease_expires_at timestamptz, lease_ttl_ms bigint,
  heartbeat_at timestamptz
);
CREATE TABLE IF NOT EXISTS repo_events (
  repo text NOT NULL REFERENCES repo_streams(repo) ON DELETE CASCADE,
  seq bigint NOT NULL, ts timestamptz NOT NULL, actor jsonb NOT NULL,
  type text NOT NULL, payload jsonb NOT NULL, PRIMARY KEY (repo, seq)
);
CREATE TABLE IF NOT EXISTS repo_artifacts (
  repo text NOT NULL REFERENCES repo_streams(repo) ON DELETE CASCADE,
  kind text NOT NULL, revision bigint NOT NULL, blob_ref text NOT NULL,
  metadata jsonb NOT NULL, created_at timestamptz NOT NULL,
  PRIMARY KEY (repo, kind, revision)
);
CREATE SEQUENCE IF NOT EXISTS sessions_creation_seq;
CREATE TABLE IF NOT EXISTS sessions (
  id text PRIMARY KEY,
  repo text NOT NULL,
  operator text NOT NULL,
  title text,
  created_at timestamptz NOT NULL,
  updated_at timestamptz NOT NULL,
  creation_seq bigint NOT NULL
);
CREATE TABLE IF NOT EXISTS session_events (
  session text NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
  seq bigint NOT NULL, ts timestamptz NOT NULL, actor jsonb NOT NULL,
  type text NOT NULL, payload jsonb NOT NULL, PRIMARY KEY (session, seq)
);
CREATE TABLE IF NOT EXISTS session_artifacts (
  session text NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
  kind text NOT NULL, revision bigint NOT NULL, blob_ref text NOT NULL,
  metadata jsonb NOT NULL, created_at timestamptz NOT NULL,
  PRIMARY KEY (session, kind, revision)
);
CREATE SEQUENCE IF NOT EXISTS streams_creation_seq;
CREATE TABLE IF NOT EXISTS streams (
  id text PRIMARY KEY, scope_kind text NOT NULL,
  build text REFERENCES builds(slug) ON DELETE CASCADE,
  repo text REFERENCES repo_streams(repo) ON DELETE CASCADE,
  label text NOT NULL, format text NOT NULL, status text NOT NULL,
  outcome text, artifact_kind text, artifact_revision bigint,
  artifact_blob_ref text, created_at timestamptz NOT NULL, closed_at timestamptz,
  session text REFERENCES sessions(id) ON DELETE CASCADE,
  creation_seq bigint NOT NULL,
  CONSTRAINT streams_scope_kind_check CHECK (scope_kind IN ('build','repo','session')),
  CONSTRAINT streams_status_check CHECK (status IN ('open','closed')),
  CONSTRAINT streams_scope_exactly_one_check CHECK (
    (scope_kind = 'build' AND build IS NOT NULL AND repo IS NULL AND session IS NULL)
    OR (scope_kind = 'repo' AND build IS NULL AND repo IS NOT NULL AND session IS NULL)
    OR (scope_kind = 'session' AND build IS NULL AND repo IS NULL AND session IS NOT NULL)
  )
);
CREATE TABLE IF NOT EXISTS stream_chunks (
  stream text NOT NULL REFERENCES streams(id) ON DELETE CASCADE,
  seq bigint NOT NULL, ts timestamptz NOT NULL, parts jsonb NOT NULL,
  PRIMARY KEY (stream, seq)
);`.trim()
export const SCHEMA_V6_CHECKSUM = new Bun.CryptoHasher('sha256').update(SCHEMA_V6_DDL).digest('hex')

/** The frozen v7 DDL, kept verbatim so a deployed v7 marker's checksum can be
 * recognized and upgraded in place (see migratePostgres). v7 is the shape the
 * hosted service ran immediately before the repository-journal state-read
 * index (v8, AUT-489). Frozen pre-trimmed (the V1–V6 pattern): a deployed
 * marker's checksum is taken over the trimmed DDL, so an untrimmed constant
 * would hash surrounding whitespace no deployed database ever carried and the
 * promotion branch would never match. */
export const SCHEMA_V7_DDL = `
CREATE TABLE IF NOT EXISTS ab_schema_migrations (
  singleton boolean PRIMARY KEY DEFAULT true CHECK (singleton),
  version integer NOT NULL,
  checksum text NOT NULL,
  applied_at timestamptz NOT NULL
);
CREATE TABLE IF NOT EXISTS builds (
  slug text PRIMARY KEY, repo text NOT NULL, ticket jsonb, branch text,
  created_at timestamptz NOT NULL, updated_at timestamptz NOT NULL,
  lease_holder text, lease_expires_at timestamptz, lease_ttl_ms bigint,
  heartbeat_at timestamptz, repo_origin text
);
CREATE TABLE IF NOT EXISTS events (
  build text NOT NULL REFERENCES builds(slug) ON DELETE CASCADE,
  seq bigint NOT NULL, ts timestamptz NOT NULL, actor jsonb NOT NULL,
  type text NOT NULL, payload jsonb NOT NULL, PRIMARY KEY (build, seq)
);
CREATE TABLE IF NOT EXISTS artifacts (
  build text NOT NULL REFERENCES builds(slug) ON DELETE CASCADE,
  kind text NOT NULL, revision bigint NOT NULL, blob_ref text NOT NULL,
  metadata jsonb NOT NULL, created_at timestamptz NOT NULL,
  PRIMARY KEY (build, kind, revision)
);
CREATE TABLE IF NOT EXISTS repo_streams (
  repo text PRIMARY KEY, created_at timestamptz NOT NULL, updated_at timestamptz NOT NULL,
  lease_holder text, lease_expires_at timestamptz, lease_ttl_ms bigint,
  heartbeat_at timestamptz
);
CREATE TABLE IF NOT EXISTS repo_events (
  repo text NOT NULL REFERENCES repo_streams(repo) ON DELETE CASCADE,
  seq bigint NOT NULL, ts timestamptz NOT NULL, actor jsonb NOT NULL,
  type text NOT NULL, payload jsonb NOT NULL, PRIMARY KEY (repo, seq)
);
CREATE TABLE IF NOT EXISTS repo_artifacts (
  repo text NOT NULL REFERENCES repo_streams(repo) ON DELETE CASCADE,
  kind text NOT NULL, revision bigint NOT NULL, blob_ref text NOT NULL,
  metadata jsonb NOT NULL, created_at timestamptz NOT NULL,
  PRIMARY KEY (repo, kind, revision)
);
CREATE SEQUENCE IF NOT EXISTS sessions_creation_seq;
CREATE TABLE IF NOT EXISTS sessions (
  id text PRIMARY KEY,
  repo text NOT NULL,
  operator text NOT NULL,
  title text,
  created_at timestamptz NOT NULL,
  updated_at timestamptz NOT NULL,
  creation_seq bigint NOT NULL
);
CREATE TABLE IF NOT EXISTS session_events (
  session text NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
  seq bigint NOT NULL, ts timestamptz NOT NULL, actor jsonb NOT NULL,
  type text NOT NULL, payload jsonb NOT NULL, PRIMARY KEY (session, seq)
);
CREATE TABLE IF NOT EXISTS session_artifacts (
  session text NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
  kind text NOT NULL, revision bigint NOT NULL, blob_ref text NOT NULL,
  metadata jsonb NOT NULL, created_at timestamptz NOT NULL,
  PRIMARY KEY (session, kind, revision)
);
CREATE SEQUENCE IF NOT EXISTS streams_creation_seq;
CREATE TABLE IF NOT EXISTS streams (
  id text PRIMARY KEY, scope_kind text NOT NULL,
  build text REFERENCES builds(slug) ON DELETE CASCADE,
  repo text REFERENCES repo_streams(repo) ON DELETE CASCADE,
  label text NOT NULL, format text NOT NULL, status text NOT NULL,
  outcome text, artifact_kind text, artifact_revision bigint,
  artifact_blob_ref text, created_at timestamptz NOT NULL, closed_at timestamptz,
  session text REFERENCES sessions(id) ON DELETE CASCADE,
  creation_seq bigint NOT NULL,
  CONSTRAINT streams_scope_kind_check CHECK (scope_kind IN ('build','repo','session')),
  CONSTRAINT streams_status_check CHECK (status IN ('open','closed')),
  CONSTRAINT streams_scope_exactly_one_check CHECK (
    (scope_kind = 'build' AND build IS NOT NULL AND repo IS NULL AND session IS NULL)
    OR (scope_kind = 'repo' AND build IS NULL AND repo IS NOT NULL AND session IS NULL)
    OR (scope_kind = 'session' AND build IS NULL AND repo IS NULL AND session IS NOT NULL)
  )
);
CREATE TABLE IF NOT EXISTS stream_chunks (
  stream text NOT NULL REFERENCES streams(id) ON DELETE CASCADE,
  seq bigint NOT NULL, ts timestamptz NOT NULL, parts jsonb NOT NULL,
  PRIMARY KEY (stream, seq)
);

-- The build-digest scan index (AUT-487): type-leading, so the digest query's
-- cost grows with the observation/terminal events themselves, not with total
-- history. Created idempotently so pre-v7 databases gain it on migrate.
CREATE INDEX IF NOT EXISTS events_type_build_seq ON events (type, build, seq);`.trim()
export const SCHEMA_V7_CHECKSUM = new Bun.CryptoHasher('sha256').update(SCHEMA_V7_DDL).digest('hex')

/** The frozen v8 DDL, kept verbatim so a deployed v8 marker's checksum can be
 * recognized and upgraded in place (see migratePostgres). v8 is the shape the
 * hosted service ran immediately before ticket assets (v9). Frozen pre-trimmed
 * (the V1–V7 pattern): a deployed marker's checksum is taken over the trimmed
 * DDL. */
export const SCHEMA_V8_DDL = `
CREATE TABLE IF NOT EXISTS ab_schema_migrations (
  singleton boolean PRIMARY KEY DEFAULT true CHECK (singleton),
  version integer NOT NULL,
  checksum text NOT NULL,
  applied_at timestamptz NOT NULL
);
CREATE TABLE IF NOT EXISTS builds (
  slug text PRIMARY KEY, repo text NOT NULL, ticket jsonb, branch text,
  created_at timestamptz NOT NULL, updated_at timestamptz NOT NULL,
  lease_holder text, lease_expires_at timestamptz, lease_ttl_ms bigint,
  heartbeat_at timestamptz, repo_origin text
);
CREATE TABLE IF NOT EXISTS events (
  build text NOT NULL REFERENCES builds(slug) ON DELETE CASCADE,
  seq bigint NOT NULL, ts timestamptz NOT NULL, actor jsonb NOT NULL,
  type text NOT NULL, payload jsonb NOT NULL, PRIMARY KEY (build, seq)
);
CREATE TABLE IF NOT EXISTS artifacts (
  build text NOT NULL REFERENCES builds(slug) ON DELETE CASCADE,
  kind text NOT NULL, revision bigint NOT NULL, blob_ref text NOT NULL,
  metadata jsonb NOT NULL, created_at timestamptz NOT NULL,
  PRIMARY KEY (build, kind, revision)
);
CREATE TABLE IF NOT EXISTS repo_streams (
  repo text PRIMARY KEY, created_at timestamptz NOT NULL, updated_at timestamptz NOT NULL,
  lease_holder text, lease_expires_at timestamptz, lease_ttl_ms bigint,
  heartbeat_at timestamptz
);
CREATE TABLE IF NOT EXISTS repo_events (
  repo text NOT NULL REFERENCES repo_streams(repo) ON DELETE CASCADE,
  seq bigint NOT NULL, ts timestamptz NOT NULL, actor jsonb NOT NULL,
  type text NOT NULL, payload jsonb NOT NULL, PRIMARY KEY (repo, seq)
);
CREATE TABLE IF NOT EXISTS repo_artifacts (
  repo text NOT NULL REFERENCES repo_streams(repo) ON DELETE CASCADE,
  kind text NOT NULL, revision bigint NOT NULL, blob_ref text NOT NULL,
  metadata jsonb NOT NULL, created_at timestamptz NOT NULL,
  PRIMARY KEY (repo, kind, revision)
);
CREATE SEQUENCE IF NOT EXISTS sessions_creation_seq;
CREATE TABLE IF NOT EXISTS sessions (
  id text PRIMARY KEY,
  repo text NOT NULL,
  operator text NOT NULL,
  title text,
  created_at timestamptz NOT NULL,
  updated_at timestamptz NOT NULL,
  creation_seq bigint NOT NULL
);
CREATE TABLE IF NOT EXISTS session_events (
  session text NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
  seq bigint NOT NULL, ts timestamptz NOT NULL, actor jsonb NOT NULL,
  type text NOT NULL, payload jsonb NOT NULL, PRIMARY KEY (session, seq)
);
CREATE TABLE IF NOT EXISTS session_artifacts (
  session text NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
  kind text NOT NULL, revision bigint NOT NULL, blob_ref text NOT NULL,
  metadata jsonb NOT NULL, created_at timestamptz NOT NULL,
  PRIMARY KEY (session, kind, revision)
);
CREATE SEQUENCE IF NOT EXISTS streams_creation_seq;
CREATE TABLE IF NOT EXISTS streams (
  id text PRIMARY KEY, scope_kind text NOT NULL,
  build text REFERENCES builds(slug) ON DELETE CASCADE,
  repo text REFERENCES repo_streams(repo) ON DELETE CASCADE,
  label text NOT NULL, format text NOT NULL, status text NOT NULL,
  outcome text, artifact_kind text, artifact_revision bigint,
  artifact_blob_ref text, created_at timestamptz NOT NULL, closed_at timestamptz,
  session text REFERENCES sessions(id) ON DELETE CASCADE,
  creation_seq bigint NOT NULL,
  CONSTRAINT streams_scope_kind_check CHECK (scope_kind IN ('build','repo','session')),
  CONSTRAINT streams_status_check CHECK (status IN ('open','closed')),
  CONSTRAINT streams_scope_exactly_one_check CHECK (
    (scope_kind = 'build' AND build IS NOT NULL AND repo IS NULL AND session IS NULL)
    OR (scope_kind = 'repo' AND build IS NULL AND repo IS NOT NULL AND session IS NULL)
    OR (scope_kind = 'session' AND build IS NULL AND repo IS NULL AND session IS NOT NULL)
  )
);
CREATE TABLE IF NOT EXISTS stream_chunks (
  stream text NOT NULL REFERENCES streams(id) ON DELETE CASCADE,
  seq bigint NOT NULL, ts timestamptz NOT NULL, parts jsonb NOT NULL,
  PRIMARY KEY (stream, seq)
);

-- The build-digest scan index (AUT-487): type-leading, so the digest query's
-- cost grows with the observation/terminal events themselves, not with total
-- history. Created idempotently so pre-v7 databases gain it on migrate.
CREATE INDEX IF NOT EXISTS events_type_build_seq ON events (type, build, seq);

-- The repository-journal state read index (AUT-489): (repo, type, seq), so
-- the bounded state read's anchor query — MAX(seq) over the repo's
-- run-started facts — and its durable-type select both scan only their own
-- signal, never the repo's whole journal. Created idempotently so pre-v8
-- databases gain it on migrate.
CREATE INDEX IF NOT EXISTS repo_events_type_repo_seq ON repo_events (repo, type, seq);`.trim()
export const SCHEMA_V8_CHECKSUM = new Bun.CryptoHasher('sha256').update(SCHEMA_V8_DDL).digest('hex')

export const SCHEMA_V9_DDL = `
CREATE TABLE IF NOT EXISTS ab_schema_migrations (
  singleton boolean PRIMARY KEY DEFAULT true CHECK (singleton),
  version integer NOT NULL,
  checksum text NOT NULL,
  applied_at timestamptz NOT NULL
);
CREATE TABLE IF NOT EXISTS builds (
  slug text PRIMARY KEY, repo text NOT NULL, ticket jsonb, branch text,
  created_at timestamptz NOT NULL, updated_at timestamptz NOT NULL,
  lease_holder text, lease_expires_at timestamptz, lease_ttl_ms bigint,
  heartbeat_at timestamptz, repo_origin text
);
CREATE TABLE IF NOT EXISTS events (
  build text NOT NULL REFERENCES builds(slug) ON DELETE CASCADE,
  seq bigint NOT NULL, ts timestamptz NOT NULL, actor jsonb NOT NULL,
  type text NOT NULL, payload jsonb NOT NULL, PRIMARY KEY (build, seq)
);
CREATE TABLE IF NOT EXISTS artifacts (
  build text NOT NULL REFERENCES builds(slug) ON DELETE CASCADE,
  kind text NOT NULL, revision bigint NOT NULL, blob_ref text NOT NULL,
  metadata jsonb NOT NULL, created_at timestamptz NOT NULL,
  PRIMARY KEY (build, kind, revision)
);
CREATE TABLE IF NOT EXISTS repo_streams (
  repo text PRIMARY KEY, created_at timestamptz NOT NULL, updated_at timestamptz NOT NULL,
  lease_holder text, lease_expires_at timestamptz, lease_ttl_ms bigint,
  heartbeat_at timestamptz
);
CREATE TABLE IF NOT EXISTS repo_events (
  repo text NOT NULL REFERENCES repo_streams(repo) ON DELETE CASCADE,
  seq bigint NOT NULL, ts timestamptz NOT NULL, actor jsonb NOT NULL,
  type text NOT NULL, payload jsonb NOT NULL, PRIMARY KEY (repo, seq)
);
CREATE TABLE IF NOT EXISTS repo_artifacts (
  repo text NOT NULL REFERENCES repo_streams(repo) ON DELETE CASCADE,
  kind text NOT NULL, revision bigint NOT NULL, blob_ref text NOT NULL,
  metadata jsonb NOT NULL, created_at timestamptz NOT NULL,
  PRIMARY KEY (repo, kind, revision)
);
CREATE SEQUENCE IF NOT EXISTS sessions_creation_seq;
CREATE TABLE IF NOT EXISTS sessions (
  id text PRIMARY KEY,
  repo text NOT NULL,
  operator text NOT NULL,
  title text,
  created_at timestamptz NOT NULL,
  updated_at timestamptz NOT NULL,
  creation_seq bigint NOT NULL
);
CREATE TABLE IF NOT EXISTS session_events (
  session text NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
  seq bigint NOT NULL, ts timestamptz NOT NULL, actor jsonb NOT NULL,
  type text NOT NULL, payload jsonb NOT NULL, PRIMARY KEY (session, seq)
);
CREATE TABLE IF NOT EXISTS session_artifacts (
  session text NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
  kind text NOT NULL, revision bigint NOT NULL, blob_ref text NOT NULL,
  metadata jsonb NOT NULL, created_at timestamptz NOT NULL,
  PRIMARY KEY (session, kind, revision)
);
CREATE SEQUENCE IF NOT EXISTS streams_creation_seq;
CREATE TABLE IF NOT EXISTS streams (
  id text PRIMARY KEY, scope_kind text NOT NULL,
  build text REFERENCES builds(slug) ON DELETE CASCADE,
  repo text REFERENCES repo_streams(repo) ON DELETE CASCADE,
  label text NOT NULL, format text NOT NULL, status text NOT NULL,
  outcome text, artifact_kind text, artifact_revision bigint,
  artifact_blob_ref text, created_at timestamptz NOT NULL, closed_at timestamptz,
  session text REFERENCES sessions(id) ON DELETE CASCADE,
  creation_seq bigint NOT NULL,
  CONSTRAINT streams_scope_kind_check CHECK (scope_kind IN ('build','repo','session')),
  CONSTRAINT streams_status_check CHECK (status IN ('open','closed')),
  CONSTRAINT streams_scope_exactly_one_check CHECK (
    (scope_kind = 'build' AND build IS NOT NULL AND repo IS NULL AND session IS NULL)
    OR (scope_kind = 'repo' AND build IS NULL AND repo IS NOT NULL AND session IS NULL)
    OR (scope_kind = 'session' AND build IS NULL AND repo IS NULL AND session IS NOT NULL)
  )
);
CREATE TABLE IF NOT EXISTS stream_chunks (
  stream text NOT NULL REFERENCES streams(id) ON DELETE CASCADE,
  seq bigint NOT NULL, ts timestamptz NOT NULL, parts jsonb NOT NULL,
  PRIMARY KEY (stream, seq)
);

-- The build-digest scan index (AUT-487): type-leading, so the digest query's
-- cost grows with the observation/terminal events themselves, not with total
-- history. Created idempotently so pre-v7 databases gain it on migrate.
CREATE INDEX IF NOT EXISTS events_type_build_seq ON events (type, build, seq);

-- The repository-journal state read index (AUT-489): (repo, type, seq), so
-- the bounded state read's anchor query — MAX(seq) over the repo's
-- run-started facts — and its durable-type select both scan only their own
-- signal, never the repo's whole journal. Created idempotently so pre-v8
-- databases gain it on migrate.
CREATE INDEX IF NOT EXISTS repo_events_type_repo_seq ON repo_events (repo, type, seq);
-- Ticket assets (SPEC §7.1): one row per revision, manifest as jsonb, file
-- bytes in the blob store. A removal is a tombstone row (removed = true, empty
-- manifest) taking the next revision. No FK to repo_streams: assets can
-- precede any repo-journal row.
CREATE TABLE IF NOT EXISTS ticket_assets (
  repo text NOT NULL, ticket_id text NOT NULL, kind text NOT NULL, name text NOT NULL,
  revision bigint NOT NULL, layout text NOT NULL, manifest jsonb NOT NULL,
  size bigint NOT NULL, removed boolean NOT NULL, created_at timestamptz NOT NULL,
  PRIMARY KEY (repo, ticket_id, kind, name, revision)
);`.trim()

export const SCHEMA_V9_CHECKSUM = new Bun.CryptoHasher('sha256').update(SCHEMA_V9_DDL).digest('hex')

export const PROJECT_SCHEMA_DDL = `
CREATE SEQUENCE IF NOT EXISTS project_journal_seq;
CREATE TABLE IF NOT EXISTS project_journal (
  seq bigint PRIMARY KEY, repo text NOT NULL,
  action text NOT NULL CHECK (action IN ('added','removed')),
  actor text NOT NULL CHECK (length(btrim(actor)) > 0),
  ts timestamptz NOT NULL
);
CREATE TABLE IF NOT EXISTS project_registry_state (
  singleton boolean PRIMARY KEY DEFAULT true CHECK (singleton),
  legacy_imported boolean NOT NULL
);`.trim()
export const SCHEMA_V10_DDL = `${SCHEMA_V9_DDL}\n${PROJECT_SCHEMA_DDL}`
export const SCHEMA_V10_CHECKSUM = new Bun.CryptoHasher('sha256')
  .update(SCHEMA_V10_DDL)
  .digest('hex')
export const CREDENTIAL_SCHEMA_DDL = `
CREATE TABLE IF NOT EXISTS project_credentials (
  id text PRIMARY KEY, digest text NOT NULL, repo text NOT NULL,
  created_at timestamptz NOT NULL, created_by text NOT NULL,
  last_used_at timestamptz, revoked_at timestamptz, expires_at timestamptz,
  purpose text NOT NULL CHECK (purpose IN ('project-owner','dispatcher'))
);`.trim()
export const SCHEMA_V11_DDL = `${SCHEMA_V10_DDL}\n${CREDENTIAL_SCHEMA_DDL}`
export const SCHEMA_V11_CHECKSUM = new Bun.CryptoHasher('sha256')
  .update(SCHEMA_V11_DDL)
  .digest('hex')
export const CONNECTION_SCHEMA_DDL = `
CREATE TABLE IF NOT EXISTS project_connections (
  id text PRIMARY KEY, repo text NOT NULL, credential_id text NOT NULL,
  digest text NOT NULL, capability_hash text NOT NULL, code text NOT NULL UNIQUE,
  created_at timestamptz NOT NULL, expires_at timestamptz NOT NULL,
  status text NOT NULL CHECK (status IN ('pending','approved','denied','expired')),
  approved_by text, polled_at timestamptz, poll_attempts integer NOT NULL DEFAULT 0
);
CREATE TABLE IF NOT EXISTS connection_lookup_limits (
  actor text PRIMARY KEY, started_at timestamptz NOT NULL, attempts integer NOT NULL
);`.trim()
export const SCHEMA_V12_DDL = `${SCHEMA_V11_DDL}\n${CONNECTION_SCHEMA_DDL}`
export const SCHEMA_V12_CHECKSUM = new Bun.CryptoHasher('sha256')
  .update(SCHEMA_V12_DDL)
  .digest('hex')
export const TICKET_POLICY_SCHEMA_DDL = `
CREATE TABLE IF NOT EXISTS project_ticket_policy (
  repo text PRIMARY KEY, registration bigint NOT NULL, policy jsonb NOT NULL,
  writer text NOT NULL, updated_at timestamptz NOT NULL
);`
export const TICKET_GRANT_SCHEMA_DDL = `
CREATE TABLE IF NOT EXISTS ticket_grants (
 id text PRIMARY KEY, digest text NOT NULL UNIQUE, repo text NOT NULL, registration bigint NOT NULL,
 execution text NOT NULL, kind text NOT NULL CHECK (kind IN ('runner','phase')),
 parent text REFERENCES ticket_grants(id), expires_at timestamptz NOT NULL, revoked_at timestamptz
);`
export const SCHEMA_V13_DDL = `${SCHEMA_V12_DDL}\n${TICKET_POLICY_SCHEMA_DDL}\n${TICKET_GRANT_SCHEMA_DDL}`
export const SCHEMA_V13_CHECKSUM = new Bun.CryptoHasher('sha256')
  .update(SCHEMA_V13_DDL)
  .digest('hex')
export const SCHEMA_V14_DDL = `${SCHEMA_V13_DDL}\nALTER TABLE repo_streams ADD COLUMN IF NOT EXISTS tick jsonb;`
export const SCHEMA_V14_CHECKSUM = new Bun.CryptoHasher('sha256')
  .update(SCHEMA_V14_DDL)
  .digest('hex')
const NODE_WRITER_DDL = `ALTER TABLE builds ADD COLUMN IF NOT EXISTS node_writer_holder text;
ALTER TABLE builds ADD COLUMN IF NOT EXISTS node_writer_expires_at timestamptz;
ALTER TABLE builds ADD COLUMN IF NOT EXISTS node_writer_ttl_ms bigint;`
export const SCHEMA_V15_DDL = `${SCHEMA_V14_DDL}\n${NODE_WRITER_DDL}`
export const SCHEMA_V15_CHECKSUM = new Bun.CryptoHasher('sha256')
  .update(SCHEMA_V15_DDL)
  .digest('hex')
const COMPATIBILITY_DDL = `ALTER TABLE events ADD COLUMN IF NOT EXISTS compatibility jsonb;
ALTER TABLE repo_events ADD COLUMN IF NOT EXISTS compatibility jsonb;`
export const SCHEMA_V16_DDL = `${SCHEMA_V15_DDL}\n${COMPATIBILITY_DDL}`
export const SCHEMA_V16_CHECKSUM = new Bun.CryptoHasher('sha256')
  .update(SCHEMA_V16_DDL)
  .digest('hex')
export const OPERATOR_PRESENCE_DDL = `CREATE TABLE IF NOT EXISTS operator_presence (
  repo text NOT NULL, id text NOT NULL, host text NOT NULL, pid integer NOT NULL,
  started_at timestamptz NOT NULL, heartbeat_at timestamptz NOT NULL, PRIMARY KEY (repo,id)
);`
export const SCHEMA_V17_DDL = `${SCHEMA_V16_DDL}\n${OPERATOR_PRESENCE_DDL}`
export const SCHEMA_V17_CHECKSUM = new Bun.CryptoHasher('sha256')
  .update(SCHEMA_V17_DDL)
  .digest('hex')
export const PROJECT_SECRETS_DDL = `
CREATE TABLE IF NOT EXISTS project_secrets (
 repo text NOT NULL, name text NOT NULL, kind text NOT NULL, owner text NOT NULL,
 set_at timestamptz NOT NULL, fingerprint text NOT NULL, payload text NOT NULL,
 generation text NOT NULL, revision bigint NOT NULL, status text NOT NULL CHECK (status IN ('ready','refreshing','failed')),
 failure_code text, last_supplied_at timestamptz, attempt_id text, attempt_deadline timestamptz,
 PRIMARY KEY (repo,name)
);
CREATE TABLE IF NOT EXISTS project_secret_keys (id text PRIMARY KEY, verifier text NOT NULL);
CREATE TABLE IF NOT EXISTS project_secret_audit (
 id text PRIMARY KEY, repo text NOT NULL, name text NOT NULL, actor text NOT NULL,
 ts timestamptz NOT NULL, action text NOT NULL CHECK (action IN ('set','remove'))
);`
export const SCHEMA_V18_DDL = `${SCHEMA_V17_DDL}\n${PROJECT_SECRETS_DDL}`
export const SCHEMA_V18_CHECKSUM = new Bun.CryptoHasher('sha256')
  .update(SCHEMA_V18_DDL)
  .digest('hex')
export const SCHEMA_V19_DDL = `${SCHEMA_V18_DDL}\n${PROJECT_LIFECYCLE_DDL}`
export const SCHEMA_V19_CHECKSUM = new Bun.CryptoHasher('sha256')
  .update(SCHEMA_V19_DDL)
  .digest('hex')
export const PROJECT_ADMISSION_INDEX_DDL =
  'CREATE INDEX IF NOT EXISTS project_journal_repo_seq ON project_journal (repo, seq DESC);'
export const SCHEMA_V20_DDL = `${SCHEMA_V19_DDL}\n${PROJECT_ADMISSION_INDEX_DDL}`
export const SCHEMA_V20_CHECKSUM = new Bun.CryptoHasher('sha256')
  .update(SCHEMA_V20_DDL)
  .digest('hex')
export const DISPATCHER_CREDENTIAL_INDEX_DDL = `CREATE INDEX IF NOT EXISTS dispatcher_credentials_expiry ON project_credentials (repo, expires_at, id) WHERE purpose = 'dispatcher';
CREATE INDEX IF NOT EXISTS dispatcher_credentials_revoked ON project_credentials (repo, revoked_at, id) WHERE purpose = 'dispatcher';`
export const SCHEMA_V21_DDL = `${SCHEMA_V20_DDL}\n${DISPATCHER_CREDENTIAL_INDEX_DDL}`
export const SCHEMA_V21_CHECKSUM = new Bun.CryptoHasher('sha256')
  .update(SCHEMA_V21_DDL)
  .digest('hex')
export const SCAN_CADENCE_DDL = `CREATE TABLE IF NOT EXISTS scan_cadence (
  repo text PRIMARY KEY REFERENCES repo_streams(repo) ON DELETE CASCADE,
  value jsonb NOT NULL
);`
export const SCHEMA_V22_DDL = `${SCHEMA_V21_DDL}\n${SCAN_CADENCE_DDL}`
export const SCHEMA_V22_CHECKSUM = new Bun.CryptoHasher('sha256')
  .update(SCHEMA_V22_DDL)
  .digest('hex')
export const NODE_REWRITE_INDEX_DDL = `CREATE INDEX IF NOT EXISTS events_node_rewrite_previous
  ON events (build, (payload->>'previous'), seq) WHERE type = 'node.rewritten';`
export const SCHEMA_DDL = `${SCHEMA_V22_DDL}\n${NODE_REWRITE_INDEX_DDL}`
export const SCHEMA_CHECKSUM = new Bun.CryptoHasher('sha256').update(SCHEMA_DDL).digest('hex')

/** Ticket persistence evolves independently so deployed v1 BuildStore markers
 * remain valid while the hosted ticket tables are added. */
export const TICKET_SCHEMA_VERSION = 10
export const TICKET_SCHEMA_V1_DDL = `
CREATE TABLE IF NOT EXISTS ab_ticket_schema_migrations (
  singleton boolean PRIMARY KEY DEFAULT true CHECK (singleton),
  version integer NOT NULL, checksum text NOT NULL, applied_at timestamptz NOT NULL
);
CREATE TABLE IF NOT EXISTS ab_tickets (
  team text NOT NULL, id text NOT NULL, creation_key text,
  title text NOT NULL, body text NOT NULL, state text NOT NULL,
  labels text[] NOT NULL DEFAULT '{}', created_at timestamptz NOT NULL,
  updated_at timestamptz NOT NULL,
  PRIMARY KEY (team, id), UNIQUE (team, creation_key)
);
CREATE TABLE IF NOT EXISTS ab_ticket_comments (
  team text NOT NULL, ticket_id text NOT NULL, seq bigint NOT NULL,
  body text NOT NULL, created_at timestamptz NOT NULL,
  PRIMARY KEY (team, ticket_id, seq),
  FOREIGN KEY (team, ticket_id) REFERENCES ab_tickets(team, id) ON DELETE CASCADE
);
CREATE TABLE IF NOT EXISTS ab_ticket_blockers (
  team text NOT NULL, ticket_id text NOT NULL, blocker_id text NOT NULL,
  PRIMARY KEY (team, ticket_id, blocker_id),
  FOREIGN KEY (team, ticket_id) REFERENCES ab_tickets(team, id) ON DELETE CASCADE,
  FOREIGN KEY (team, blocker_id) REFERENCES ab_tickets(team, id) ON DELETE CASCADE,
  CHECK (ticket_id <> blocker_id)
);`.trim()
export const TICKET_SCHEMA_V1_CHECKSUM = new Bun.CryptoHasher('sha256')
  .update(TICKET_SCHEMA_V1_DDL)
  .digest('hex')
export const TICKET_SCHEMA_V2_DDL = TICKET_SCHEMA_V1_DDL.replaceAll('team', 'repo')
export const TICKET_SCHEMA_V2_CHECKSUM = new Bun.CryptoHasher('sha256')
  .update(TICKET_SCHEMA_V2_DDL)
  .digest('hex')
export const TICKET_SCHEMA_V3_DDL = TICKET_SCHEMA_V2_DDL.replace(
  'updated_at timestamptz NOT NULL,',
  'updated_at timestamptz NOT NULL, revision bigint NOT NULL DEFAULT 1,',
)
export const TICKET_SCHEMA_V3_CHECKSUM = new Bun.CryptoHasher('sha256')
  .update(TICKET_SCHEMA_V3_DDL)
  .digest('hex')
export const TICKET_STATES_DDL = `CREATE TABLE IF NOT EXISTS ab_ticket_states (
  repo text NOT NULL, name text NOT NULL, about text,
  PRIMARY KEY (repo, name),
  CHECK (length(btrim(name)) > 0),
  CHECK (about IS NULL OR (length(btrim(about)) > 0 AND position(chr(10) in about) = 0 AND position(chr(13) in about) = 0))
);`
export const TICKET_SCHEMA_V4_DDL = `${TICKET_SCHEMA_V3_DDL}\n${TICKET_STATES_DDL}`
export const TICKET_SCHEMA_V4_CHECKSUM = new Bun.CryptoHasher('sha256')
  .update(TICKET_SCHEMA_V4_DDL)
  .digest('hex')
export const TICKET_SCHEMA_V5_DDL =
  TICKET_SCHEMA_V4_DDL +
  `
ALTER TABLE ab_tickets ADD COLUMN IF NOT EXISTS readable_id text;
ALTER TABLE ab_tickets ADD COLUMN IF NOT EXISTS ticket_number bigint;
CREATE TABLE IF NOT EXISTS ab_ticket_counters (repo text PRIMARY KEY, last_number bigint NOT NULL CHECK (last_number >= 0));
` +
  READABLE_TICKET_CONSTRAINTS.trim()
export const TICKET_SCHEMA_V5_CHECKSUM = new Bun.CryptoHasher('sha256')
  .update(TICKET_SCHEMA_V5_DDL)
  .digest('hex')

const TICKET_TREE_DELTA = `
ALTER TABLE ab_tickets ADD COLUMN kind text NOT NULL DEFAULT 'work';
ALTER TABLE ab_tickets ADD COLUMN target_id text;
ALTER TABLE ab_tickets ADD CONSTRAINT ab_tickets_kind_check CHECK (kind IN ('work', 'node'));
ALTER TABLE ab_tickets ADD CONSTRAINT ab_tickets_target_fk FOREIGN KEY (repo, target_id) REFERENCES ab_tickets(repo, id);
ALTER TABLE ab_tickets ADD CONSTRAINT ab_tickets_target_self_check CHECK (target_id <> id);
CREATE INDEX ab_tickets_target_idx ON ab_tickets (repo, target_id);
`
export const TICKET_SCHEMA_V6_DDL = TICKET_SCHEMA_V5_DDL + TICKET_TREE_DELTA
export const TICKET_SCHEMA_V6_CHECKSUM = new Bun.CryptoHasher('sha256')
  .update(TICKET_SCHEMA_V6_DDL)
  .digest('hex')

/** Forge issue links: one normalized, sorted jsonb set replaced whole on write.
 * Additive, so existing rows read back with no links. */
const TICKET_ISSUE_LINKS_DELTA = `
ALTER TABLE ab_tickets ADD COLUMN issue_links jsonb NOT NULL DEFAULT '[]'::jsonb;
`
export const TICKET_SCHEMA_V7_DDL = TICKET_SCHEMA_V6_DDL + TICKET_ISSUE_LINKS_DELTA
export const TICKET_SCHEMA_V7_CHECKSUM = new Bun.CryptoHasher('sha256')
  .update(TICKET_SCHEMA_V7_DDL)
  .digest('hex')

/** Ticket priority: `urgent` or `normal`. Additive; existing rows read normal
 * and keep their revisions. */
const TICKET_PRIORITY_DELTA = `
ALTER TABLE ab_tickets ADD COLUMN priority text NOT NULL DEFAULT 'normal';
ALTER TABLE ab_tickets ADD CONSTRAINT ab_tickets_priority_check CHECK (priority IN ('urgent', 'normal'));
`
export const TICKET_SCHEMA_V8_DDL = TICKET_SCHEMA_V7_DDL + TICKET_PRIORITY_DELTA
export const TICKET_SCHEMA_V8_CHECKSUM = new Bun.CryptoHasher('sha256')
  .update(TICKET_SCHEMA_V8_DDL)
  .digest('hex')

/** Four priority levels: widens the check to `high` and `low`. Existing rows
 * hold `urgent` or `normal`, so they read and revise unchanged. */
const TICKET_PRIORITY_LEVELS_DELTA = `
ALTER TABLE ab_tickets DROP CONSTRAINT ab_tickets_priority_check;
ALTER TABLE ab_tickets ADD CONSTRAINT ab_tickets_priority_check CHECK (priority IN ('urgent', 'high', 'normal', 'low'));
`
export const TICKET_SCHEMA_V9_DDL = TICKET_SCHEMA_V8_DDL + TICKET_PRIORITY_LEVELS_DELTA
export const TICKET_SCHEMA_V9_CHECKSUM = new Bun.CryptoHasher('sha256')
  .update(TICKET_SCHEMA_V9_DDL)
  .digest('hex')

/** Completion time: stamped on entering the done state, cleared on leaving it.
 * A done row without it (written before v10) completes at `updated_at`. The
 * index serves capped completion scans per state: range, order and limit. */
const TICKET_COMPLETION_DELTA = `
ALTER TABLE ab_tickets ADD COLUMN resolved_at timestamptz;
CREATE INDEX ab_tickets_completion_idx ON ab_tickets (repo, state, (COALESCE(resolved_at, updated_at)) DESC, ticket_number DESC);
`
export const TICKET_SCHEMA_DDL = TICKET_SCHEMA_V9_DDL + TICKET_COMPLETION_DELTA
export const TICKET_SCHEMA_CHECKSUM = new Bun.CryptoHasher('sha256')
  .update(TICKET_SCHEMA_DDL)
  .digest('hex')

/** Reducer snapshots (core `store/snapshots.ts`): a cache beside the event log.
 * Deliberately outside `SCHEMA_DDL`, its marker, version and checksum, and
 * outside `EXPECTED_COLUMNS`: a deployment at the current schema keeps serving
 * across the upgrade, a new client against a database that lacks the table
 * degrades to full replay (SQLSTATE 42P01 reads as "no snapshot"), and an older
 * client never asks for it. Idempotent — `migratePostgres` creates it next to
 * the ticket tables. */
export const SNAPSHOT_SCHEMA_DDL = `
CREATE TABLE IF NOT EXISTS reducer_snapshots (
  scope_kind text NOT NULL, scope_key text NOT NULL, reducer text NOT NULL,
  version integer NOT NULL, cursor bigint NOT NULL, state jsonb NOT NULL,
  updated_at timestamptz NOT NULL,
  PRIMARY KEY (scope_kind, scope_key, reducer)
);`.trim()

type ExpectedColumn = readonly [name: string, type: string, notNull: boolean, defaultValue?: string]

const EXPECTED_COLUMNS: Record<string, readonly ExpectedColumn[]> = {
  scan_cadence: [
    ['repo', 'text', true],
    ['value', 'jsonb', true],
  ],
  project_generations: [
    ['repo', 'text', true],
    ['generation', 'text', true],
  ],
  project_deletions: [
    ['repo', 'text', true],
    ['generation', 'text', true],
    ['organization_id', 'text', false],
    ['actor', 'text', true],
    ['ts', 'timestamp with time zone', true],
  ],
  project_deletion_blobs: [
    ['repo', 'text', true],
    ['blob_ref', 'text', true],
  ],
  project_blob_ownership: [
    ['repo', 'text', true],
    ['blob_ref', 'text', true],
  ],
  project_deletion_audit: [
    ['repo', 'text', true],
    ['generation', 'text', true],
    ['actor', 'text', true],
    ['ts', 'timestamp with time zone', true],
  ],
  project_secrets: [
    ['repo', 'text', true],
    ['name', 'text', true],
    ['kind', 'text', true],
    ['owner', 'text', true],
    ['set_at', 'timestamp with time zone', true],
    ['fingerprint', 'text', true],
    ['payload', 'text', true],
    ['generation', 'text', true],
    ['revision', 'bigint', true],
    ['status', 'text', true],
    ['failure_code', 'text', false],
    ['last_supplied_at', 'timestamp with time zone', false],
    ['attempt_id', 'text', false],
    ['attempt_deadline', 'timestamp with time zone', false],
  ],
  project_secret_keys: [
    ['id', 'text', true],
    ['verifier', 'text', true],
  ],
  project_secret_audit: [
    ['id', 'text', true],
    ['repo', 'text', true],
    ['name', 'text', true],
    ['actor', 'text', true],
    ['ts', 'timestamp with time zone', true],
    ['action', 'text', true],
  ],
  operator_presence: [
    ['repo', 'text', true],
    ['id', 'text', true],
    ['host', 'text', true],
    ['pid', 'integer', true],
    ['started_at', 'timestamp with time zone', true],
    ['heartbeat_at', 'timestamp with time zone', true],
  ],
  project_connections: [
    ['id', 'text', true],
    ['repo', 'text', true],
    ['credential_id', 'text', true],
    ['digest', 'text', true],
    ['capability_hash', 'text', true],
    ['code', 'text', true],
    ['created_at', 'timestamp with time zone', true],
    ['expires_at', 'timestamp with time zone', true],
    ['status', 'text', true],
    ['approved_by', 'text', false],
    ['polled_at', 'timestamp with time zone', false],
    ['poll_attempts', 'integer', true, '0'],
  ],
  connection_lookup_limits: [
    ['actor', 'text', true],
    ['started_at', 'timestamp with time zone', true],
    ['attempts', 'integer', true],
  ],
  project_ticket_policy: [
    ['repo', 'text', true],
    ['registration', 'bigint', true],
    ['policy', 'jsonb', true],
    ['writer', 'text', true],
    ['updated_at', 'timestamp with time zone', true],
  ],
  ticket_grants: [
    ['id', 'text', true],
    ['digest', 'text', true],
    ['repo', 'text', true],
    ['registration', 'bigint', true],
    ['execution', 'text', true],
    ['kind', 'text', true],
    ['parent', 'text', false],
    ['expires_at', 'timestamp with time zone', true],
    ['revoked_at', 'timestamp with time zone', false],
  ],
  project_credentials: [
    ['id', 'text', true],
    ['digest', 'text', true],
    ['repo', 'text', true],
    ['created_at', 'timestamp with time zone', true],
    ['created_by', 'text', true],
    ['last_used_at', 'timestamp with time zone', false],
    ['revoked_at', 'timestamp with time zone', false],
    ['expires_at', 'timestamp with time zone', false],
    ['purpose', 'text', true],
  ],
  project_journal: [
    ['seq', 'bigint', true],
    ['repo', 'text', true],
    ['action', 'text', true],
    ['actor', 'text', true],
    ['ts', 'timestamp with time zone', true],
  ],
  project_registry_state: [
    ['singleton', 'boolean', true, 'true'],
    ['legacy_imported', 'boolean', true],
  ],
  ab_schema_migrations: [
    ['singleton', 'boolean', true, 'true'],
    ['version', 'integer', true],
    ['checksum', 'text', true],
    ['applied_at', 'timestamp with time zone', true],
  ],
  builds: [
    ['slug', 'text', true],
    ['repo', 'text', true],
    ['ticket', 'jsonb', false],
    ['branch', 'text', false],
    ['created_at', 'timestamp with time zone', true],
    ['updated_at', 'timestamp with time zone', true],
    ['lease_holder', 'text', false],
    ['lease_expires_at', 'timestamp with time zone', false],
    ['lease_ttl_ms', 'bigint', false],
    ['heartbeat_at', 'timestamp with time zone', false],
    // The repo_origin column rides last: the guarded v4→v5 ALTER adds it at
    // the end, so migrated and fresh databases assert identically (the
    // sessions.creation_seq and streams.session comments above).
    ['repo_origin', 'text', false],
    ['node_writer_holder', 'text', false],
    ['node_writer_expires_at', 'timestamp with time zone', false],
    ['node_writer_ttl_ms', 'bigint', false],
  ],
  events: [
    ['build', 'text', true],
    ['seq', 'bigint', true],
    ['ts', 'timestamp with time zone', true],
    ['actor', 'jsonb', true],
    ['type', 'text', true],
    ['payload', 'jsonb', true],
    ['compatibility', 'jsonb', false],
  ],
  artifacts: [
    ['build', 'text', true],
    ['kind', 'text', true],
    ['revision', 'bigint', true],
    ['blob_ref', 'text', true],
    ['metadata', 'jsonb', true],
    ['created_at', 'timestamp with time zone', true],
  ],
  ticket_assets: [
    ['repo', 'text', true],
    ['ticket_id', 'text', true],
    ['kind', 'text', true],
    ['name', 'text', true],
    ['revision', 'bigint', true],
    ['layout', 'text', true],
    ['manifest', 'jsonb', true],
    ['size', 'bigint', true],
    ['removed', 'boolean', true],
    ['created_at', 'timestamp with time zone', true],
  ],
  repo_streams: [
    ['repo', 'text', true],
    ['created_at', 'timestamp with time zone', true],
    ['updated_at', 'timestamp with time zone', true],
    ['lease_holder', 'text', false],
    ['lease_expires_at', 'timestamp with time zone', false],
    ['lease_ttl_ms', 'bigint', false],
    ['heartbeat_at', 'timestamp with time zone', false],
    ['tick', 'jsonb', false],
  ],
  repo_events: [
    ['repo', 'text', true],
    ['seq', 'bigint', true],
    ['ts', 'timestamp with time zone', true],
    ['actor', 'jsonb', true],
    ['type', 'text', true],
    ['payload', 'jsonb', true],
    ['compatibility', 'jsonb', false],
  ],
  repo_artifacts: [
    ['repo', 'text', true],
    ['kind', 'text', true],
    ['revision', 'bigint', true],
    ['blob_ref', 'text', true],
    ['metadata', 'jsonb', true],
    ['created_at', 'timestamp with time zone', true],
  ],
  sessions: [
    ['id', 'text', true],
    ['repo', 'text', true],
    ['operator', 'text', true],
    ['title', 'text', false],
    ['created_at', 'timestamp with time zone', true],
    ['updated_at', 'timestamp with time zone', true],
    // The creation-order tiebreak column rides last: the guarded v3→v4 ALTER
    // adds it at the end, so migrated and fresh databases assert identically
    // (the streams.session precedent).
    ['creation_seq', 'bigint', true],
  ],
  session_events: [
    ['session', 'text', true],
    ['seq', 'bigint', true],
    ['ts', 'timestamp with time zone', true],
    ['actor', 'jsonb', true],
    ['type', 'text', true],
    ['payload', 'jsonb', true],
  ],
  session_artifacts: [
    ['session', 'text', true],
    ['kind', 'text', true],
    ['revision', 'bigint', true],
    ['blob_ref', 'text', true],
    ['metadata', 'jsonb', true],
    ['created_at', 'timestamp with time zone', true],
  ],
  streams: [
    ['id', 'text', true],
    ['scope_kind', 'text', true],
    ['build', 'text', false],
    ['repo', 'text', false],
    ['label', 'text', true],
    ['format', 'text', true],
    ['status', 'text', true],
    ['outcome', 'text', false],
    ['artifact_kind', 'text', false],
    ['artifact_revision', 'bigint', false],
    ['artifact_blob_ref', 'text', false],
    ['created_at', 'timestamp with time zone', true],
    ['closed_at', 'timestamp with time zone', false],
    // The session column rides last-but-one and the creation-order tiebreak
    // column rides last: the guarded v2→v3 ALTER adds session at the end and
    // the guarded tiebreak ALTERs append creation_seq after it, so migrated
    // and fresh databases assert identically.
    ['session', 'text', false],
    ['creation_seq', 'bigint', true],
  ],
  stream_chunks: [
    ['stream', 'text', true],
    ['seq', 'bigint', true],
    ['ts', 'timestamp with time zone', true],
    ['parts', 'jsonb', true],
  ],
}

const EXPECTED_CONSTRAINTS = [
  'project_generations|p|repo||||',
  'project_deletions|p|repo||||',
  'project_deletion_blobs|p|repo,blob_ref||||',
  'project_blob_ownership|p|repo,blob_ref||||',
  'project_deletion_audit|p|repo,generation||||',
  'project_secrets|p|repo,name||||',
  'project_secrets|c|||||',
  'project_secret_keys|p|id||||',
  'project_secret_audit|p|id||||',
  'project_secret_audit|c|||||',
  'scan_cadence|p|repo||||',
  'scan_cadence|f|repo|repo_streams|repo|c|',
  'operator_presence|p|repo,id||||',
  'project_ticket_policy|p|repo||||',
  'ticket_grants|p|id||||',
  'ticket_grants|c|||||',
  'ticket_grants|f|parent|ticket_grants|id|a|',
  'project_connections|p|id||||',
  'project_connections|c|||||',
  'connection_lookup_limits|p|actor||||',
  'project_credentials|p|id||||',
  'project_credentials|c|||||',
  'project_journal|p|seq||||',
  'project_journal|c|||||',
  'project_journal|c|||||',
  'project_registry_state|p|singleton||||',
  'project_registry_state|c|||||',
  // CHECK constraints are compared by presence only (their pg_get_expr text
  // is version-sensitive); PK/FK rows compare fully.
  'ab_schema_migrations|c|||||',
  'ab_schema_migrations|p|singleton||||',
  'artifacts|f|build|builds|slug|c|',
  'artifacts|p|build,kind,revision||||',
  'builds|p|slug||||',
  'events|f|build|builds|slug|c|',
  'events|p|build,seq||||',
  'repo_artifacts|f|repo|repo_streams|repo|c|',
  'repo_artifacts|p|repo,kind,revision||||',
  'repo_events|f|repo|repo_streams|repo|c|',
  'repo_events|p|repo,seq||||',
  'repo_streams|p|repo||||',
  'session_artifacts|f|session|sessions|id|c|',
  'session_artifacts|p|session,kind,revision||||',
  'session_events|f|session|sessions|id|c|',
  'session_events|p|session,seq||||',
  'sessions|p|id||||',
  'stream_chunks|f|stream|streams|id|c|',
  'stream_chunks|p|stream,seq||||',
  'streams|c|||||',
  'streams|c|||||',
  'streams|c|||||',
  'streams|f|build|builds|slug|c|',
  'streams|f|repo|repo_streams|repo|c|',
  'streams|f|session|sessions|id|c|',
  'streams|p|id||||',
  'ticket_assets|p|repo,ticket_id,kind,name,revision||||',
] as const

export function schemaError(detail: string): Error {
  return new Error(`PostgreSQL BuildStore schema ${detail}; run: ${MIGRATE_COMMAND}`)
}

/** The targeted cause text for a marker whose version matches the required
 * version but whose checksum does not: exactly the shape a checksum-only
 * re-pin leaves deployed databases in (AUT-548) — and also the shape of a
 * database built by a different build of the same version, which a marker
 * alone cannot distinguish, so both causes are named. The guard's failure
 * output teaches the four-step rule pre-ship; this diagnostic catches the
 * checksum-only shortcut after the fact. */
function checksumMismatchCause(version: number): string {
  return (
    `its version matches ${version}, but its checksum does not match this build's DDL — the ` +
    `current DDL was likely edited in place without bumping the version, or the database was ` +
    `built by a different build of this same version. Never edit deployed DDL; follow the ` +
    `four-step rule (freeze the previous DDL, add an upgrade branch in migratePostgres, bump ` +
    `the version, re-pin in schema-guard.test.ts) and redeploy`
  )
}

interface CatalogColumn {
  table_name: string
  column_name: string
  formatted_type: string
  not_null: boolean
  default_expression: string | null
}

interface CatalogConstraint {
  table_name: string
  constraint_type: string
  columns: unknown
  referenced_table: string | null
  referenced_columns: unknown
  delete_action: string
  check_expression: string | null
}

function stringArray(value: unknown): string[] {
  if (Array.isArray(value) && value.every((entry) => typeof entry === 'string')) return value
  throw schemaError('catalog shape is unreadable')
}

async function assertCatalogShape(sql: SQL): Promise<void> {
  const columns: CatalogColumn[] = await sql`
    SELECT c.relname AS table_name, a.attname AS column_name,
      pg_catalog.format_type(a.atttypid, a.atttypmod) AS formatted_type,
      a.attnotnull AS not_null,
      CASE WHEN ad.oid IS NULL THEN NULL ELSE pg_catalog.pg_get_expr(ad.adbin, ad.adrelid) END
        AS default_expression
    FROM pg_catalog.pg_class c
    JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
    JOIN pg_catalog.pg_attribute a ON a.attrelid = c.oid
    LEFT JOIN pg_catalog.pg_attrdef ad ON ad.adrelid = c.oid AND ad.adnum = a.attnum
    WHERE n.nspname = current_schema() AND c.relkind IN ('r', 'p')
      AND a.attnum > 0 AND NOT a.attisdropped
    ORDER BY c.relname, a.attnum`

  for (const [table, expected] of Object.entries(EXPECTED_COLUMNS)) {
    const actual = columns
      .filter((column) => column.table_name === table)
      .map((column) => [
        column.column_name,
        column.formatted_type,
        column.not_null,
        column.default_expression ?? undefined,
      ])
    const normalizedExpected = expected.map(([name, type, notNull, defaultValue]) => [
      name,
      type,
      notNull,
      defaultValue,
    ])
    if (JSON.stringify(actual) !== JSON.stringify(normalizedExpected)) {
      throw schemaError(`table ${table} is missing or mismatched`)
    }
  }

  const constraints: CatalogConstraint[] = await sql`
    SELECT owner.relname AS table_name, con.contype AS constraint_type,
      to_jsonb(ARRAY(
        SELECT attribute.attname
        FROM unnest(con.conkey) WITH ORDINALITY AS key(attnum, position)
        JOIN pg_catalog.pg_attribute attribute
          ON attribute.attrelid = con.conrelid AND attribute.attnum = key.attnum
        ORDER BY key.position
      )) AS columns,
      referenced.relname AS referenced_table,
      to_jsonb(ARRAY(
        SELECT attribute.attname
        FROM unnest(con.confkey) WITH ORDINALITY AS key(attnum, position)
        JOIN pg_catalog.pg_attribute attribute
          ON attribute.attrelid = con.confrelid AND attribute.attnum = key.attnum
        ORDER BY key.position
      )) AS referenced_columns,
      con.confdeltype AS delete_action,
      CASE WHEN con.contype = 'c' THEN pg_catalog.pg_get_expr(con.conbin, con.conrelid) ELSE NULL END
        AS check_expression
    FROM pg_catalog.pg_constraint con
    JOIN pg_catalog.pg_class owner ON owner.oid = con.conrelid
    JOIN pg_catalog.pg_namespace n ON n.oid = owner.relnamespace
    LEFT JOIN pg_catalog.pg_class referenced ON referenced.oid = con.confrelid
    WHERE n.nspname = current_schema() AND con.contype IN ('p', 'f', 'c')`
  const expectedTables = new Set(Object.keys(EXPECTED_COLUMNS))
  const actualConstraints = constraints
    .filter((constraint) => expectedTables.has(constraint.table_name))
    .map((constraint) =>
      // CHECK constraints are asserted by presence; their pg_get_expr text
      // varies across PostgreSQL versions and is not design-critical.
      constraint.constraint_type === 'c'
        ? [constraint.table_name, 'c', '', '', '', '', ''].join('|')
        : [
            constraint.table_name,
            constraint.constraint_type,
            stringArray(constraint.columns).join(','),
            constraint.referenced_table ?? '',
            stringArray(constraint.referenced_columns).join(','),
            constraint.constraint_type === 'f' ? constraint.delete_action : '',
            constraint.check_expression ?? '',
          ].join('|'),
    )
    .sort()
  if (JSON.stringify(actualConstraints) !== JSON.stringify([...EXPECTED_CONSTRAINTS].sort())) {
    throw schemaError('constraints are missing or mismatched')
  }
}

export async function assertSchema(sql: SQL): Promise<void> {
  let rows: { version: number; checksum: string }[]
  try {
    rows = await sql`SELECT version, checksum FROM ab_schema_migrations WHERE singleton = true`
  } catch (error) {
    const code =
      (error as { code?: string; errno?: string }).errno ?? (error as { code?: string }).code
    if (code === '42P01') throw schemaError('is missing')
    throw error
  }
  const marker = rows[0]
  if (!marker) throw schemaError('marker is missing')
  if (Number(marker.version) !== SCHEMA_VERSION) {
    throw schemaError(`version ${marker.version} does not match required version ${SCHEMA_VERSION}`)
  }
  if (marker.checksum !== SCHEMA_CHECKSUM) {
    throw schemaError(`checksum is mismatched: ${checksumMismatchCause(SCHEMA_VERSION)}`)
  }
  await assertCatalogShape(sql)
  const [index] = await sql`SELECT indexdef FROM pg_indexes WHERE schemaname = current_schema()
    AND tablename = 'project_journal' AND indexname = 'project_journal_repo_seq'`
  if (!index || !String(index.indexdef).endsWith('(repo, seq DESC)'))
    throw schemaError('project admission index is missing or mismatched')
  const indexes: { indexname: string; indexdef: string }[] =
    await sql`SELECT indexname, indexdef FROM pg_indexes
    WHERE schemaname = current_schema() AND tablename = 'project_credentials'
      AND indexname IN ('dispatcher_credentials_expiry', 'dispatcher_credentials_revoked')`
  for (const [name, column] of [
    ['dispatcher_credentials_expiry', 'expires_at'],
    ['dispatcher_credentials_revoked', 'revoked_at'],
  ]) {
    const definition = String(indexes.find((row) => row.indexname === name)?.indexdef ?? '')
    if (
      !definition.includes(`USING btree (repo, ${column}, id)`) ||
      !definition.endsWith("WHERE (purpose = 'dispatcher'::text)")
    )
      throw schemaError('dispatcher credential index is missing or mismatched')
  }
}

export async function assertTicketSchema(sql: SQL): Promise<void> {
  let rows: { version: number; checksum: string }[]
  try {
    rows =
      await sql`SELECT version, checksum FROM ab_ticket_schema_migrations WHERE singleton = true`
  } catch (error) {
    const code =
      (error as { code?: string; errno?: string }).errno ?? (error as { code?: string }).code
    if (code === '42P01') throw schemaError('ticket tables are missing')
    throw error
  }
  const marker = rows[0]
  if (!marker) throw schemaError('ticket marker is missing')
  if (Number(marker.version) !== TICKET_SCHEMA_VERSION) {
    throw schemaError(
      `ticket marker is incompatible: version ${marker.version} does not match required version ` +
        `${TICKET_SCHEMA_VERSION}`,
    )
  }
  if (marker.checksum !== TICKET_SCHEMA_CHECKSUM) {
    throw schemaError(
      `ticket marker is incompatible: ${checksumMismatchCause(TICKET_SCHEMA_VERSION)}`,
    )
  }
  const expected: Record<string, Array<[string, string, boolean]>> = {
    ab_ticket_schema_migrations: [
      ['singleton', 'boolean', true],
      ['version', 'integer', true],
      ['checksum', 'text', true],
      ['applied_at', 'timestamp with time zone', true],
    ],
    ab_tickets: [
      ['repo', 'text', true],
      ['id', 'text', true],
      ['creation_key', 'text', false],
      ['title', 'text', true],
      ['body', 'text', true],
      ['state', 'text', true],
      ['labels', 'text[]', true],
      ['created_at', 'timestamp with time zone', true],
      ['updated_at', 'timestamp with time zone', true],
      ['revision', 'bigint', true],
      ['readable_id', 'text', true],
      ['ticket_number', 'bigint', true],
      ['kind', 'text', true],
      ['target_id', 'text', false],
      ['issue_links', 'jsonb', true],
      ['priority', 'text', true],
      ['resolved_at', 'timestamp with time zone', false],
    ],
    ab_ticket_counters: [
      ['repo', 'text', true],
      ['last_number', 'bigint', true],
    ],
    ab_ticket_states: [
      ['repo', 'text', true],
      ['name', 'text', true],
      ['about', 'text', false],
    ],
    ab_ticket_comments: [
      ['repo', 'text', true],
      ['ticket_id', 'text', true],
      ['seq', 'bigint', true],
      ['body', 'text', true],
      ['created_at', 'timestamp with time zone', true],
    ],
    ab_ticket_blockers: [
      ['repo', 'text', true],
      ['ticket_id', 'text', true],
      ['blocker_id', 'text', true],
    ],
  }
  const columns: CatalogColumn[] = await sql`
    SELECT c.relname AS table_name, a.attname AS column_name,
      pg_catalog.format_type(a.atttypid, a.atttypmod) AS formatted_type,
      a.attnotnull AS not_null, NULL::text AS default_expression
    FROM pg_catalog.pg_class c
    JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
    JOIN pg_catalog.pg_attribute a ON a.attrelid = c.oid
    WHERE n.nspname = current_schema() AND c.relkind IN ('r', 'p')
      AND a.attnum > 0 AND NOT a.attisdropped
      AND c.relname = ANY(ARRAY['ab_ticket_schema_migrations', 'ab_tickets',
        'ab_ticket_comments', 'ab_ticket_blockers', 'ab_ticket_counters', 'ab_ticket_states'])
    ORDER BY c.relname, a.attnum`
  for (const [table, shape] of Object.entries(expected)) {
    const actual = columns
      .filter((column) => column.table_name === table)
      .map((column) => [column.column_name, column.formatted_type, column.not_null])
    if (JSON.stringify(actual) !== JSON.stringify(shape)) {
      throw schemaError(`ticket table ${table} is missing or mismatched`)
    }
  }
  const indexes =
    await sql`SELECT indexdef FROM pg_indexes WHERE schemaname = current_schema() AND tablename = 'ab_tickets' AND indexname = 'ab_tickets_readable_id_key'`
  if (
    !indexes[0] ||
    !String(indexes[0].indexdef).includes('UNIQUE INDEX') ||
    !String(indexes[0].indexdef).endsWith('(repo, lower(readable_id))')
  )
    throw schemaError('ticket readable id unique index is missing or mismatched')
  const targetIndexes =
    await sql`SELECT indexdef FROM pg_indexes WHERE schemaname = current_schema() AND tablename = 'ab_tickets' AND indexname = 'ab_tickets_target_idx'`
  if (!targetIndexes[0] || !String(targetIndexes[0].indexdef).endsWith('(repo, target_id)'))
    throw schemaError('ticket target index is missing or mismatched')
  const completionIndexes =
    await sql`SELECT indexdef FROM pg_indexes WHERE schemaname = current_schema() AND tablename = 'ab_tickets' AND indexname = 'ab_tickets_completion_idx'`
  if (
    !completionIndexes[0] ||
    !String(completionIndexes[0].indexdef).endsWith(
      '(repo, state, COALESCE(resolved_at, updated_at) DESC, ticket_number DESC)',
    )
  )
    throw schemaError('ticket completion index is missing or mismatched')
  const constraints: { table_name: string; definition: string }[] = await sql`
    SELECT c.relname AS table_name, pg_get_constraintdef(k.oid) AS definition
    FROM pg_constraint k JOIN pg_class c ON c.oid = k.conrelid
    JOIN pg_namespace n ON n.oid = c.relnamespace
    WHERE n.nspname = current_schema() AND k.contype IN ('p', 'u', 'f', 'c') AND c.relname IN ('ab_tickets', 'ab_ticket_comments', 'ab_ticket_blockers', 'ab_ticket_counters', 'ab_ticket_states')`
  const expectedConstraints: Record<string, string[]> = {
    ab_ticket_states: [
      'PRIMARY KEY (repo, name)',
      'CHECK ((length(btrim(name)) > 0))',
      'CHECK (((about IS NULL) OR ((length(btrim(about)) > 0) AND (POSITION((chr(10)) IN (about)) = 0) AND (POSITION((chr(13)) IN (about)) = 0))))',
    ],
    ab_tickets: [
      'PRIMARY KEY (repo, id)',
      'UNIQUE (repo, creation_key)',
      'UNIQUE (repo, ticket_number)',
      'CHECK ((ticket_number > 0))',
      "CHECK ((kind = ANY (ARRAY['work'::text, 'node'::text])))",
      'FOREIGN KEY (repo, target_id) REFERENCES ab_tickets(repo, id)',
      'CHECK ((target_id <> id))',
      "CHECK ((priority = ANY (ARRAY['urgent'::text, 'high'::text, 'normal'::text, 'low'::text])))",
    ],
    ab_ticket_counters: ['PRIMARY KEY (repo)', 'CHECK ((last_number >= 0))'],
    ab_ticket_comments: [
      'PRIMARY KEY (repo, ticket_id, seq)',
      'FOREIGN KEY (repo, ticket_id) REFERENCES ab_tickets(repo, id) ON DELETE CASCADE',
    ],
    ab_ticket_blockers: [
      'PRIMARY KEY (repo, ticket_id, blocker_id)',
      'FOREIGN KEY (repo, ticket_id) REFERENCES ab_tickets(repo, id) ON DELETE CASCADE',
      'FOREIGN KEY (repo, blocker_id) REFERENCES ab_tickets(repo, id) ON DELETE CASCADE',
      'CHECK ((ticket_id <> blocker_id))',
    ],
  }
  for (const [table, definitions] of Object.entries(expectedConstraints)) {
    const actual = constraints
      .filter((row) => row.table_name === table)
      .map((row) => row.definition)
      .sort()
    if (JSON.stringify(actual) !== JSON.stringify(definitions.sort()))
      throw schemaError(`ticket table ${table} constraints are missing or mismatched`)
  }
}

/** The guarded streams.creation_seq upgrade, shared by every pre-v7 marker
 * branch whose database carries a pre-existing streams table (v2, v3, v4, v5).
 * The idempotent full DDL above has already created the
 * streams_creation_seq sequence; the column is added only when missing, with
 * a (created_at, id)-ordered backfill — legacy same-millisecond ties are
 * genuinely unorderable, so any total order consistent with createdAt is
 * acceptable — SET NOT NULL, and the sequence positioned above the backfilled
 * values so the next nextval continues the counter without collision. */
const STREAMS_CREATION_SEQ_MIGRATION = `
  DO $$ BEGIN
    IF NOT EXISTS (
      SELECT 1 FROM information_schema.columns
      WHERE table_schema = current_schema() AND table_name = 'streams'
        AND column_name = 'creation_seq'
    ) THEN
      ALTER TABLE streams ADD COLUMN creation_seq bigint;
      WITH numbered AS (
        SELECT id, row_number() OVER (ORDER BY created_at, id) AS rn FROM streams
      )
      UPDATE streams SET creation_seq = numbered.rn
        FROM numbered WHERE streams.id = numbered.id;
      ALTER TABLE streams ALTER COLUMN creation_seq SET NOT NULL;
      PERFORM setval('streams_creation_seq',
        (SELECT COALESCE(MAX(creation_seq), 0) FROM streams) + 1, false);
    END IF;
  END $$;
`

export async function migratePostgres(
  url: string,
  options: {
    openBlobs?: () => BlobStore | Promise<BlobStore>
    legacyProjectEnv?: PostgresEnv
  } = {},
): Promise<void> {
  const sql = new SQL(url)
  try {
    await sql.begin(async (tx) => {
      await tx`SELECT pg_advisory_xact_lock(470281941)`
      await tx.unsafe(SCHEMA_V14_DDL)
      await tx.unsafe(OPERATOR_PRESENCE_DDL)
      await tx.unsafe(PROJECT_SECRETS_DDL)
      await tx.unsafe(PROJECT_LIFECYCLE_DDL)
      await tx.unsafe(PROJECT_ADMISSION_INDEX_DDL)
      await tx.unsafe(DISPATCHER_CREDENTIAL_INDEX_DDL)
      await tx.unsafe(NODE_REWRITE_INDEX_DDL)
      await tx.unsafe(TICKET_SCHEMA_V2_DDL)
      await tx.unsafe(TICKET_STATES_DDL)
      await tx.unsafe(SCAN_CADENCE_DDL)
      await tx.unsafe(SNAPSHOT_SCHEMA_DDL)
      await tx.unsafe(STREAM_SEED_SCHEMA_DDL)
      await ensureBuildChangePositions(tx as SQL)
      await ensureBuildListingFacts(tx as SQL)
      await ensureBuildListingMergeFacts(tx as SQL)
      await tx.unsafe(AUTH_SCHEMA_DDL)
      const rows: { version: number; checksum: string }[] =
        await tx`SELECT version, checksum FROM ab_schema_migrations WHERE singleton = true FOR UPDATE`
      const marker = rows[0]
      if (marker) {
        // v1–v7 → v9: the guarded builds.repo_origin column runs for EVERY
        // pre-v7 marker, before the version branches — not only in a v4
        // branch. `CREATE TABLE IF NOT EXISTS builds` does not alter an
        // existing builds table, so without this the internal assertSchema
        // below would fail on every upgraded legacy database. The ALTER is
        // guarded and idempotent, so re-running it on a v7 database (or a
        // marker that turns out to be rejected below, which rolls this
        // transaction back) is a no-op.
        await tx.unsafe(`
          DO $$ BEGIN
            IF NOT EXISTS (
              SELECT 1 FROM information_schema.columns
              WHERE table_schema = current_schema() AND table_name = 'builds'
                AND column_name = 'repo_origin'
            ) THEN
              ALTER TABLE builds ADD COLUMN repo_origin text;
            END IF;
          END $$;
        `)
        // v6 → v7: the guarded build-digest scan index (AUT-487) likewise
        // runs for EVERY pre-v7 marker (and, with the state-read index below,
        // every pre-v8 marker) — the idempotent full DDL above only
        // creates an index on a database that lacks the events table, never
        // on a pre-existing one. Guarded and idempotent (the repo_origin
        // precedent), so it is a no-op on fresh installs, on v7 reruns, and
        // on markers rejected below (which roll the transaction back).
        await tx.unsafe(
          `CREATE INDEX IF NOT EXISTS events_type_build_seq ON events (type, build, seq)`,
        )
        // v7 → v9: the guarded repository-journal state-read index (AUT-489)
        // likewise runs for EVERY pre-v8 marker — same reasoning as the
        // digest-scan index above. Guarded and idempotent, so it is a no-op
        // on fresh installs, on v8 reruns, and on markers rejected below
        // (which roll the transaction back). Indexes are not catalog-asserted,
        // so no EXPECTED_* change.
        await tx.unsafe(
          `CREATE INDEX IF NOT EXISTS repo_events_type_repo_seq ON repo_events (repo, type, seq)`,
        )
        const version = Number(marker.version)
        if (version === SCHEMA_VERSION) {
          if (marker.checksum !== SCHEMA_CHECKSUM) {
            throw schemaError(`marker is incompatible: ${checksumMismatchCause(SCHEMA_VERSION)}`)
          }
        } else if (version === 22 && marker.checksum === SCHEMA_V22_CHECKSUM) {
          await tx`UPDATE ab_schema_migrations SET version = ${SCHEMA_VERSION}, checksum = ${SCHEMA_CHECKSUM}, applied_at = ${new Date().toISOString()} WHERE singleton = true`
        } else if (version === 21 && marker.checksum === SCHEMA_V21_CHECKSUM) {
          await tx`UPDATE ab_schema_migrations SET version = ${SCHEMA_VERSION}, checksum = ${SCHEMA_CHECKSUM}, applied_at = ${new Date().toISOString()} WHERE singleton = true`
        } else if (version === 20 && marker.checksum === SCHEMA_V20_CHECKSUM) {
          await tx`UPDATE ab_schema_migrations SET version = ${SCHEMA_VERSION}, checksum = ${SCHEMA_CHECKSUM}, applied_at = ${new Date().toISOString()} WHERE singleton = true`
        } else if (version === 1 && marker.checksum === SCHEMA_V1_CHECKSUM) {
          // v1 → v9: the idempotent full DDL above already applied the deltas
          // (the stream tables and the session tables); v1 databases never had
          // a streams or sessions table, so the full DDL created them with the
          // session column, the widened CHECKs, and both creation_seq columns.
          // The guarded repo_origin ALTER and the guarded digest-scan index
          // above covered the pre-existing tables. Promote the marker in this
          // transaction.
          await tx`UPDATE ab_schema_migrations
            SET version = ${SCHEMA_VERSION}, checksum = ${SCHEMA_CHECKSUM},
              applied_at = ${new Date().toISOString()}
            WHERE singleton = true`
        } else if (version === 2 && marker.checksum === SCHEMA_V2_CHECKSUM) {
          // v2 → v9: the idempotent full DDL above created the session tables
          // (with the creation_seq column); a v2 database's streams table
          // needs the guarded session column, the widened CHECK constraints,
          // and the guarded creation_seq column (shared with v3 and v4). The
          // guarded repo_origin ALTER and the guarded digest-scan index above
          // covered the pre-existing builds and events tables.
          await tx.unsafe(`
            DO $$ BEGIN
              IF NOT EXISTS (
                SELECT 1 FROM information_schema.columns
                WHERE table_schema = current_schema() AND table_name = 'streams'
                  AND column_name = 'session'
              ) THEN
                ALTER TABLE streams
                  ADD COLUMN session text REFERENCES sessions(id) ON DELETE CASCADE;
              END IF;
            END $$;
            ALTER TABLE streams DROP CONSTRAINT IF EXISTS streams_scope_kind_check;
            ALTER TABLE streams
              ADD CONSTRAINT streams_scope_kind_check
              CHECK (scope_kind IN ('build','repo','session'));
            ALTER TABLE streams DROP CONSTRAINT IF EXISTS streams_scope_exactly_one_check;
            ALTER TABLE streams
              ADD CONSTRAINT streams_scope_exactly_one_check CHECK (
                (scope_kind = 'build' AND build IS NOT NULL AND repo IS NULL AND session IS NULL)
                OR (scope_kind = 'repo' AND build IS NULL AND repo IS NOT NULL AND session IS NULL)
                OR (scope_kind = 'session' AND build IS NULL AND repo IS NULL AND session IS NOT NULL)
              );
          `)
          await tx.unsafe(STREAMS_CREATION_SEQ_MIGRATION)
          await tx`UPDATE ab_schema_migrations
            SET version = ${SCHEMA_VERSION}, checksum = ${SCHEMA_CHECKSUM},
              applied_at = ${new Date().toISOString()}
            WHERE singleton = true`
        } else if (version === 3 && marker.checksum === SCHEMA_V3_CHECKSUM) {
          // v3 → v9: the listSessions and listStreams creation-order
          // tiebreaks (store/types.ts). The idempotent full DDL above created
          // the sessions_creation_seq and streams_creation_seq sequences; a
          // v3 database's sessions and streams tables need the guarded
          // creation_seq columns, each with a (created_at, id)-ordered
          // backfill — legacy same-millisecond ties are genuinely
          // unorderable, so any total order consistent with createdAt is
          // acceptable — SET NOT NULL, and the sequence positioned above the
          // backfilled values so the next nextval continues the counter
          // without collision. The guarded repo_origin ALTER and the guarded
          // digest-scan index above covered the pre-existing tables.
          await tx.unsafe(`
            DO $$ BEGIN
              IF NOT EXISTS (
                SELECT 1 FROM information_schema.columns
                WHERE table_schema = current_schema() AND table_name = 'sessions'
                  AND column_name = 'creation_seq'
              ) THEN
                ALTER TABLE sessions ADD COLUMN creation_seq bigint;
                WITH numbered AS (
                  SELECT id, row_number() OVER (ORDER BY created_at, id) AS rn FROM sessions
                )
                UPDATE sessions SET creation_seq = numbered.rn
                  FROM numbered WHERE sessions.id = numbered.id;
                ALTER TABLE sessions ALTER COLUMN creation_seq SET NOT NULL;
                PERFORM setval('sessions_creation_seq',
                  (SELECT COALESCE(MAX(creation_seq), 0) FROM sessions) + 1, false);
              END IF;
            END $$;
          `)
          await tx.unsafe(STREAMS_CREATION_SEQ_MIGRATION)
          await tx`UPDATE ab_schema_migrations
            SET version = ${SCHEMA_VERSION}, checksum = ${SCHEMA_CHECKSUM},
              applied_at = ${new Date().toISOString()}
            WHERE singleton = true`
        } else if (version === 4 && marker.checksum === SCHEMA_V4_CHECKSUM) {
          // v4 → v9: the listStreams creation-order tiebreak
          // (store/types.ts), mirroring the v3→v4 sessions treatment. The
          // idempotent full DDL above created the streams_creation_seq
          // sequence; a v4 database's streams table needs the guarded
          // creation_seq column, backfill, NOT NULL, and sequence continuity
          // (the shared pre-v6 streams migration). The guarded repo_origin
          // ALTER and the guarded digest-scan index above covered the
          // pre-existing tables.
          await tx.unsafe(STREAMS_CREATION_SEQ_MIGRATION)
          await tx`UPDATE ab_schema_migrations
            SET version = ${SCHEMA_VERSION}, checksum = ${SCHEMA_CHECKSUM},
              applied_at = ${new Date().toISOString()}
            WHERE singleton = true`
        } else if (version === 5 && marker.checksum === SCHEMA_V5_CHECKSUM) {
          // v5 → v9: the listStreams creation-order tiebreak (store/types.ts)
          // landed on the v5 DDL without a version bump, so the hosted
          // database carries the v5 marker with the pre-tiebreak checksum. The
          // idempotent full DDL above created the streams_creation_seq
          // sequence; a v5 database's streams table needs the guarded
          // creation_seq column, backfill, NOT NULL, and sequence continuity
          // (the shared pre-v6 streams migration). Every other pre-v7 table
          // and column already exists in a v5 database; the guarded
          // digest-scan index above covers events.
          await tx.unsafe(STREAMS_CREATION_SEQ_MIGRATION)
          await tx`UPDATE ab_schema_migrations
            SET version = ${SCHEMA_VERSION}, checksum = ${SCHEMA_CHECKSUM},
              applied_at = ${new Date().toISOString()}
            WHERE singleton = true`
        } else if (version === 6 && marker.checksum === SCHEMA_V6_CHECKSUM) {
          // v6 → v9: the guarded digest-scan index above is the v6→v7 delta;
          // every v6 table and column already exists. Promote the marker in
          // this transaction.
          await tx`UPDATE ab_schema_migrations
            SET version = ${SCHEMA_VERSION}, checksum = ${SCHEMA_CHECKSUM},
              applied_at = ${new Date().toISOString()}
            WHERE singleton = true`
        } else if (version === 7 && marker.checksum === SCHEMA_V7_CHECKSUM) {
          // v7 → v9: the guarded repository-journal state-read index above
          // is the entire delta; every v7 table and column already exists.
          // Promote the marker in this transaction.
          await tx`UPDATE ab_schema_migrations
            SET version = ${SCHEMA_VERSION}, checksum = ${SCHEMA_CHECKSUM},
              applied_at = ${new Date().toISOString()}
            WHERE singleton = true`
        } else if (version === 19 && marker.checksum === SCHEMA_V19_CHECKSUM) {
          await tx`UPDATE ab_schema_migrations SET version = ${SCHEMA_VERSION}, checksum = ${SCHEMA_CHECKSUM}, applied_at = ${new Date().toISOString()} WHERE singleton = true`
        } else if (version === 18 && marker.checksum === SCHEMA_V18_CHECKSUM) {
          await tx`UPDATE ab_schema_migrations SET version = ${SCHEMA_VERSION}, checksum = ${SCHEMA_CHECKSUM}, applied_at = ${new Date().toISOString()} WHERE singleton = true`
        } else if (version === 17 && marker.checksum === SCHEMA_V17_CHECKSUM) {
          await tx`UPDATE ab_schema_migrations SET version = ${SCHEMA_VERSION}, checksum = ${SCHEMA_CHECKSUM}, applied_at = ${new Date().toISOString()} WHERE singleton = true`
        } else if (version === 16 && marker.checksum === SCHEMA_V16_CHECKSUM) {
          await tx`UPDATE ab_schema_migrations SET version = ${SCHEMA_VERSION}, checksum = ${SCHEMA_CHECKSUM}, applied_at = ${new Date().toISOString()} WHERE singleton = true`
        } else if (version === 15 && marker.checksum === SCHEMA_V15_CHECKSUM) {
          await tx`UPDATE ab_schema_migrations SET version = ${SCHEMA_VERSION}, checksum = ${SCHEMA_CHECKSUM}, applied_at = ${new Date().toISOString()} WHERE singleton = true`
        } else if (version === 14 && marker.checksum === SCHEMA_V14_CHECKSUM) {
          await tx`UPDATE ab_schema_migrations SET version = ${SCHEMA_VERSION}, checksum = ${SCHEMA_CHECKSUM}, applied_at = ${new Date().toISOString()} WHERE singleton = true`
        } else if (version === 13 && marker.checksum === SCHEMA_V13_CHECKSUM) {
          await tx`UPDATE ab_schema_migrations SET version = ${SCHEMA_VERSION}, checksum = ${SCHEMA_CHECKSUM}, applied_at = ${new Date().toISOString()} WHERE singleton = true`
        } else if (version === 12 && marker.checksum === SCHEMA_V12_CHECKSUM) {
          await tx`UPDATE ab_schema_migrations SET version = ${SCHEMA_VERSION}, checksum = ${SCHEMA_CHECKSUM},
            applied_at = ${new Date().toISOString()} WHERE singleton = true`
        } else if (version === 11 && marker.checksum === SCHEMA_V11_CHECKSUM) {
          await tx`UPDATE ab_schema_migrations SET version = ${SCHEMA_VERSION}, checksum = ${SCHEMA_CHECKSUM},
            applied_at = ${new Date().toISOString()} WHERE singleton = true`
        } else if (version === 10 && marker.checksum === SCHEMA_V10_CHECKSUM) {
          await tx`UPDATE ab_schema_migrations
            SET version = ${SCHEMA_VERSION}, checksum = ${SCHEMA_CHECKSUM},
              applied_at = ${new Date().toISOString()} WHERE singleton = true`
        } else if (version === 9 && marker.checksum === SCHEMA_V9_CHECKSUM) {
          await tx`UPDATE ab_schema_migrations
            SET version = ${SCHEMA_VERSION}, checksum = ${SCHEMA_CHECKSUM},
              applied_at = ${new Date().toISOString()}
            WHERE singleton = true`
        } else if (version === 8 && marker.checksum === SCHEMA_V8_CHECKSUM) {
          // v8 → v9: the idempotent full DDL above created the ticket_assets
          // table, which is the entire delta (no pre-existing table changes).
          // Promote the marker in this transaction.
          await tx`UPDATE ab_schema_migrations
            SET version = ${SCHEMA_VERSION}, checksum = ${SCHEMA_CHECKSUM},
              applied_at = ${new Date().toISOString()}
            WHERE singleton = true`
        } else {
          throw schemaError('marker is incompatible')
        }
      } else {
        await tx`INSERT INTO ab_schema_migrations (singleton, version, checksum, applied_at)
          VALUES (true, ${SCHEMA_VERSION}, ${SCHEMA_CHECKSUM}, ${new Date().toISOString()})`
      }
      // Preserve historical physical column order: legacy repo_origin must
      // precede the new writer columns just as it does in fresh databases.
      await tx.unsafe(NODE_WRITER_DDL)
      await tx.unsafe(COMPATIBILITY_DDL)
      if (options.legacyProjectEnv !== undefined) {
        await new PostgresProjectRegistry(tx as SQL).initializeFromEnvInTransaction(
          options.legacyProjectEnv,
        )
      }
      const ticketRows: { version: number; checksum: string }[] =
        await tx`SELECT version, checksum FROM ab_ticket_schema_migrations WHERE singleton = true FOR UPDATE`
      const ticketMarker = ticketRows[0]
      if (
        ticketMarker &&
        Number(ticketMarker.version) === 1 &&
        ticketMarker.checksum === TICKET_SCHEMA_V1_CHECKSUM
      ) {
        await migrateLegacyTickets(tx as SQL, options.openBlobs)
        await tx`ALTER TABLE ab_tickets ADD COLUMN IF NOT EXISTS revision bigint NOT NULL DEFAULT 1`
        await migrateReadableTickets(tx as SQL, options.openBlobs)
        await tx.unsafe(TICKET_TREE_DELTA)
        await tx.unsafe(TICKET_ISSUE_LINKS_DELTA)
        await tx.unsafe(TICKET_PRIORITY_DELTA)
        await tx.unsafe(TICKET_PRIORITY_LEVELS_DELTA)
        await tx.unsafe(TICKET_COMPLETION_DELTA)
        await tx`UPDATE ab_ticket_schema_migrations SET version = ${TICKET_SCHEMA_VERSION},
          checksum = ${TICKET_SCHEMA_CHECKSUM}, applied_at = ${new Date().toISOString()} WHERE singleton = true`
      } else if (
        ticketMarker &&
        Number(ticketMarker.version) === 2 &&
        ticketMarker.checksum === TICKET_SCHEMA_V2_CHECKSUM
      ) {
        await tx`ALTER TABLE ab_tickets ADD COLUMN revision bigint NOT NULL DEFAULT 1`
        await migrateReadableTickets(tx as SQL, options.openBlobs)
        await tx.unsafe(TICKET_TREE_DELTA)
        await tx.unsafe(TICKET_ISSUE_LINKS_DELTA)
        await tx.unsafe(TICKET_PRIORITY_DELTA)
        await tx.unsafe(TICKET_PRIORITY_LEVELS_DELTA)
        await tx.unsafe(TICKET_COMPLETION_DELTA)
        await tx`UPDATE ab_ticket_schema_migrations SET version = ${TICKET_SCHEMA_VERSION}, checksum = ${TICKET_SCHEMA_CHECKSUM}, applied_at = ${new Date().toISOString()} WHERE singleton = true`
      } else if (
        ticketMarker &&
        Number(ticketMarker.version) === 3 &&
        ticketMarker.checksum === TICKET_SCHEMA_V3_CHECKSUM
      ) {
        await migrateReadableTickets(tx as SQL, options.openBlobs)
        await tx.unsafe(TICKET_TREE_DELTA)
        await tx.unsafe(TICKET_ISSUE_LINKS_DELTA)
        await tx.unsafe(TICKET_PRIORITY_DELTA)
        await tx.unsafe(TICKET_PRIORITY_LEVELS_DELTA)
        await tx.unsafe(TICKET_COMPLETION_DELTA)
        await tx`UPDATE ab_ticket_schema_migrations SET version = ${TICKET_SCHEMA_VERSION}, checksum = ${TICKET_SCHEMA_CHECKSUM}, applied_at = ${new Date().toISOString()} WHERE singleton = true`
      } else if (
        ticketMarker &&
        Number(ticketMarker.version) === 4 &&
        ticketMarker.checksum === TICKET_SCHEMA_V4_CHECKSUM
      ) {
        await migrateReadableTickets(tx as SQL, options.openBlobs)
        await tx.unsafe(TICKET_TREE_DELTA)
        await tx.unsafe(TICKET_ISSUE_LINKS_DELTA)
        await tx.unsafe(TICKET_PRIORITY_DELTA)
        await tx.unsafe(TICKET_PRIORITY_LEVELS_DELTA)
        await tx.unsafe(TICKET_COMPLETION_DELTA)
        await tx`UPDATE ab_ticket_schema_migrations SET version = ${TICKET_SCHEMA_VERSION}, checksum = ${TICKET_SCHEMA_CHECKSUM}, applied_at = ${new Date().toISOString()} WHERE singleton = true`
      } else if (
        ticketMarker &&
        Number(ticketMarker.version) === 5 &&
        ticketMarker.checksum === TICKET_SCHEMA_V5_CHECKSUM
      ) {
        await tx.unsafe(TICKET_TREE_DELTA)
        await tx.unsafe(TICKET_ISSUE_LINKS_DELTA)
        await tx.unsafe(TICKET_PRIORITY_DELTA)
        await tx.unsafe(TICKET_PRIORITY_LEVELS_DELTA)
        await tx.unsafe(TICKET_COMPLETION_DELTA)
        await tx`UPDATE ab_ticket_schema_migrations SET version = ${TICKET_SCHEMA_VERSION}, checksum = ${TICKET_SCHEMA_CHECKSUM}, applied_at = ${new Date().toISOString()} WHERE singleton = true`
      } else if (
        ticketMarker &&
        Number(ticketMarker.version) === 6 &&
        ticketMarker.checksum === TICKET_SCHEMA_V6_CHECKSUM
      ) {
        await tx.unsafe(TICKET_ISSUE_LINKS_DELTA)
        await tx.unsafe(TICKET_PRIORITY_DELTA)
        await tx.unsafe(TICKET_PRIORITY_LEVELS_DELTA)
        await tx.unsafe(TICKET_COMPLETION_DELTA)
        await tx`UPDATE ab_ticket_schema_migrations SET version = ${TICKET_SCHEMA_VERSION}, checksum = ${TICKET_SCHEMA_CHECKSUM}, applied_at = ${new Date().toISOString()} WHERE singleton = true`
      } else if (
        ticketMarker &&
        Number(ticketMarker.version) === 7 &&
        ticketMarker.checksum === TICKET_SCHEMA_V7_CHECKSUM
      ) {
        await tx.unsafe(TICKET_PRIORITY_DELTA)
        await tx.unsafe(TICKET_PRIORITY_LEVELS_DELTA)
        await tx.unsafe(TICKET_COMPLETION_DELTA)
        await tx`UPDATE ab_ticket_schema_migrations SET version = ${TICKET_SCHEMA_VERSION}, checksum = ${TICKET_SCHEMA_CHECKSUM}, applied_at = ${new Date().toISOString()} WHERE singleton = true`
      } else if (
        ticketMarker &&
        Number(ticketMarker.version) === 8 &&
        ticketMarker.checksum === TICKET_SCHEMA_V8_CHECKSUM
      ) {
        await tx.unsafe(TICKET_PRIORITY_LEVELS_DELTA)
        await tx.unsafe(TICKET_COMPLETION_DELTA)
        await tx`UPDATE ab_ticket_schema_migrations SET version = ${TICKET_SCHEMA_VERSION}, checksum = ${TICKET_SCHEMA_CHECKSUM}, applied_at = ${new Date().toISOString()} WHERE singleton = true`
      } else if (
        ticketMarker &&
        Number(ticketMarker.version) === 9 &&
        ticketMarker.checksum === TICKET_SCHEMA_V9_CHECKSUM
      ) {
        await tx.unsafe(TICKET_COMPLETION_DELTA)
        await tx`UPDATE ab_ticket_schema_migrations SET version = ${TICKET_SCHEMA_VERSION}, checksum = ${TICKET_SCHEMA_CHECKSUM}, applied_at = ${new Date().toISOString()} WHERE singleton = true`
      } else if (ticketMarker) {
        if (Number(ticketMarker.version) !== TICKET_SCHEMA_VERSION) {
          throw schemaError(
            `ticket marker is incompatible: version ${ticketMarker.version} does not match ` +
              `required version ${TICKET_SCHEMA_VERSION}`,
          )
        }
        if (ticketMarker.checksum !== TICKET_SCHEMA_CHECKSUM) {
          throw schemaError(
            `ticket marker is incompatible: ${checksumMismatchCause(TICKET_SCHEMA_VERSION)}`,
          )
        }
      } else {
        await tx`ALTER TABLE ab_tickets ADD COLUMN IF NOT EXISTS revision bigint NOT NULL DEFAULT 1`
        await migrateReadableTickets(tx as SQL, options.openBlobs)
        await tx.unsafe(TICKET_TREE_DELTA)
        await tx.unsafe(TICKET_ISSUE_LINKS_DELTA)
        await tx.unsafe(TICKET_PRIORITY_DELTA)
        await tx.unsafe(TICKET_PRIORITY_LEVELS_DELTA)
        await tx.unsafe(TICKET_COMPLETION_DELTA)
        await tx`INSERT INTO ab_ticket_schema_migrations
          (singleton, version, checksum, applied_at)
          VALUES (true, ${TICKET_SCHEMA_VERSION}, ${TICKET_SCHEMA_CHECKSUM}, ${new Date().toISOString()})`
      }
      await tx`INSERT INTO ab_ticket_states (repo, name)
        SELECT DISTINCT repo, state FROM ab_tickets ON CONFLICT DO NOTHING`
      await tx`INSERT INTO ab_ticket_states (repo, name)
        SELECT p.repo, value FROM project_ticket_policy p,
          LATERAL jsonb_each_text(p.policy->'tickets') AS field(key, value)
        WHERE key IN ('triageState', 'readyState', 'claimedState', 'doneState', 'createState', 'proposalState')
        ON CONFLICT DO NOTHING`
      await ensureTicketStateCounts(tx as SQL)
      await ensureOpenBuilds(tx as SQL)
      await ensureDispatchFacts(tx as SQL)
      await ensureWebhookKeys(tx as SQL)
      const authRows: { version: number; checksum: string }[] =
        await tx`SELECT version, checksum FROM ab_auth_schema_migrations WHERE singleton = true FOR UPDATE`
      const authMarker = authRows[0]
      // v2 → v3: the guarded oauthApplication.authenticationScheme column
      // runs for EVERY pre-v3 auth marker, before the version branches —
      // `CREATE TABLE IF NOT EXISTS "oauthApplication"` does not alter an
      // existing table, so without this the internal assertAuthSchema below
      // would fail on every upgraded v1/v2 database. Guarded and idempotent
      // (the builds.repo_origin precedent), so a no-op on fresh installs,
      // v1 upgrades (full DDL already created the column), and current-v3
      // reruns. The column rides last in the v3 DDL so fresh and migrated
      // databases assert identically.
      await tx.unsafe(`
        ALTER TABLE "oauthApplication"
          ADD COLUMN IF NOT EXISTS "authenticationScheme" text;
      `)
      if (authMarker) {
        const authVersion = Number(authMarker.version)
        if (authVersion === AUTH_SCHEMA_VERSION) {
          if (authMarker.checksum !== AUTH_SCHEMA_CHECKSUM) {
            throw schemaError(
              `auth marker is incompatible: ${checksumMismatchCause(AUTH_SCHEMA_VERSION)}`,
            )
          }
        } else if (authVersion === 1 && authMarker.checksum === AUTH_SCHEMA_V1_CHECKSUM) {
          // v1 → v3: the idempotent full DDL above already created the four
          // MCP-plugin tables with the column (CREATE TABLE IF NOT EXISTS is
          // a no-op on the existing core tables); promote the marker in this
          // transaction.
          await tx`UPDATE ab_auth_schema_migrations
            SET version = ${AUTH_SCHEMA_VERSION}, checksum = ${AUTH_SCHEMA_CHECKSUM},
              applied_at = ${new Date().toISOString()}
            WHERE singleton = true`
        } else if (
          (authVersion === 2 && authMarker.checksum === AUTH_SCHEMA_V2_CHECKSUM) ||
          (authVersion === 3 && authMarker.checksum === AUTH_SCHEMA_V3_CHECKSUM)
        ) {
          // v2 → v3: the guarded ALTER above added the column to the
          // pre-existing oauthApplication table; promote the marker in this
          // transaction.
          await tx`UPDATE ab_auth_schema_migrations
            SET version = ${AUTH_SCHEMA_VERSION}, checksum = ${AUTH_SCHEMA_CHECKSUM},
              applied_at = ${new Date().toISOString()}
            WHERE singleton = true`
        } else {
          throw schemaError('auth marker is incompatible')
        }
      } else {
        await tx`INSERT INTO ab_auth_schema_migrations
          (singleton, version, checksum, applied_at)
          VALUES (true, ${AUTH_SCHEMA_VERSION}, ${AUTH_SCHEMA_CHECKSUM}, ${new Date().toISOString()})`
      }
      await assertSchema(tx)
      await assertTicketSchema(tx)
      await assertAuthSchema(tx)
    })
    await bootstrapStreamSeeds(sql)
  } finally {
    await sql.close()
  }
}

/** Additive per-state ticket totals for bounded `countStates` reads;
 * independent of the ticket marker. The database-side trigger keeps the
 * totals exact in the ticket write's own transaction on every mutation path,
 * including project deletion, migrations and older server binaries. An update
 * that moves a ticket touches its two count rows in `(repo, state)` order, so
 * opposite concurrent moves cannot deadlock. */
export const TICKET_STATE_COUNTS_DDL = `
CREATE TABLE IF NOT EXISTS ab_ticket_state_counts (
  repo text NOT NULL,
  state text NOT NULL,
  tickets bigint NOT NULL CHECK (tickets >= 0),
  PRIMARY KEY (repo, state)
);
CREATE OR REPLACE FUNCTION ab_ticket_state_count() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
 IF TG_OP = 'INSERT' THEN
  INSERT INTO ab_ticket_state_counts(repo, state, tickets) VALUES (NEW.repo, NEW.state, 1)
  ON CONFLICT(repo, state) DO UPDATE SET tickets = ab_ticket_state_counts.tickets + 1;
 ELSIF TG_OP = 'DELETE' THEN
  UPDATE ab_ticket_state_counts SET tickets = tickets - 1
  WHERE repo = OLD.repo AND state = OLD.state;
 ELSIF OLD.repo IS DISTINCT FROM NEW.repo OR OLD.state IS DISTINCT FROM NEW.state THEN
  IF (OLD.repo, OLD.state) < (NEW.repo, NEW.state) THEN
   UPDATE ab_ticket_state_counts SET tickets = tickets - 1
   WHERE repo = OLD.repo AND state = OLD.state;
   INSERT INTO ab_ticket_state_counts(repo, state, tickets) VALUES (NEW.repo, NEW.state, 1)
   ON CONFLICT(repo, state) DO UPDATE SET tickets = ab_ticket_state_counts.tickets + 1;
  ELSE
   INSERT INTO ab_ticket_state_counts(repo, state, tickets) VALUES (NEW.repo, NEW.state, 1)
   ON CONFLICT(repo, state) DO UPDATE SET tickets = ab_ticket_state_counts.tickets + 1;
   UPDATE ab_ticket_state_counts SET tickets = tickets - 1
   WHERE repo = OLD.repo AND state = OLD.state;
  END IF;
 END IF;
 RETURN NULL;
END $$;
DROP TRIGGER IF EXISTS ab_tickets_state_count ON ab_tickets;
CREATE TRIGGER ab_tickets_state_count AFTER INSERT OR DELETE OR UPDATE OF repo, state ON ab_tickets
FOR EACH ROW EXECUTE FUNCTION ab_ticket_state_count();
`

/** Creates the maintained per-state totals, backfilling them only when the
 * table is new. The migration transaction holds the advisory lock, and
 * `CREATE TRIGGER` blocks ticket writes until commit, so no write lands between
 * the backfill and the trigger. */
async function ensureTicketStateCounts(tx: SQL): Promise<void> {
  const [row] = (await tx`SELECT to_regclass('ab_ticket_state_counts') IS NULL AS fresh`) as {
    fresh: boolean
  }[]
  await tx.unsafe(TICKET_STATE_COUNTS_DDL)
  if (row?.fresh)
    await tx`INSERT INTO ab_ticket_state_counts (repo, state, tickets)
      SELECT repo, state, count(*) FROM ab_tickets GROUP BY repo, state`
}

/** The open-build set behind `listOpenBuilds`: one row per build whose latest
 * terminal fact is not `build.completed`. Additive and outside the core
 * lockstep marker, like REPO_CHANGE_DDL: older server binaries keep working,
 * and because the set is maintained by database triggers inside the
 * appending statement's transaction, their writes keep it exact too. A build
 * insert adds the build, `build.completed` removes it, and `build.aborted` or
 * `build.reopened` re-derive it. The event-type filter lives inside the
 * function, not in a trigger WHEN clause, so the trigger never pins the
 * `events.type` column definition. */
export const OPEN_BUILDS_DDL = `
CREATE TABLE IF NOT EXISTS open_builds (
  slug text PRIMARY KEY REFERENCES builds(slug) ON DELETE CASCADE,
  repo text NOT NULL
);
CREATE INDEX IF NOT EXISTS open_builds_repo_slug ON open_builds (repo, slug);
CREATE OR REPLACE FUNCTION ab_open_build_inserted() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
 INSERT INTO open_builds(slug, repo) VALUES (NEW.slug, NEW.repo) ON CONFLICT DO NOTHING;
 RETURN NULL;
END $$;
CREATE OR REPLACE FUNCTION ab_open_build_terminal() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
 IF NEW.type = 'build.completed' THEN
  DELETE FROM open_builds WHERE slug = NEW.build;
 ELSIF NEW.type IN ('build.aborted', 'build.reopened') THEN
  INSERT INTO open_builds(slug, repo)
  SELECT b.slug, b.repo FROM builds b WHERE b.slug = NEW.build AND NOT EXISTS (
   SELECT 1 FROM events c WHERE c.type = 'build.completed' AND c.build = NEW.build
    AND c.seq > COALESCE((SELECT MAX(a.seq) FROM events a
     WHERE a.type = 'build.aborted' AND a.build = NEW.build), 0))
  ON CONFLICT DO NOTHING;
 END IF;
 RETURN NULL;
END $$;
DROP TRIGGER IF EXISTS builds_open_insert ON builds;
CREATE TRIGGER builds_open_insert AFTER INSERT ON builds
FOR EACH ROW EXECUTE FUNCTION ab_open_build_inserted();
DROP TRIGGER IF EXISTS events_open_terminal ON events;
CREATE TRIGGER events_open_terminal AFTER INSERT ON events
FOR EACH ROW EXECUTE FUNCTION ab_open_build_terminal();
`

/** The one-off backfill of an existing database's open builds. It runs only
 * when the migration creates `open_builds`; no read path ever backfills. */
export const OPEN_BUILDS_BACKFILL = `INSERT INTO open_builds(slug, repo)
 SELECT b.slug, b.repo FROM builds b WHERE NOT EXISTS (
  SELECT 1 FROM events c WHERE c.type = 'build.completed' AND c.build = b.slug
   AND c.seq > COALESCE((SELECT MAX(a.seq) FROM events a
    WHERE a.type = 'build.aborted' AND a.build = b.slug), 0))
 ON CONFLICT DO NOTHING`

/** Creates the open-build set, backfilling it only when the table is new.
 * The migration transaction holds the advisory lock, and `CREATE TRIGGER`
 * blocks build and event writes until commit, so no append lands between
 * the backfill and the triggers. */
async function ensureOpenBuilds(tx: SQL): Promise<void> {
  const [row] = (await tx`SELECT to_regclass('open_builds') IS NULL AS fresh`) as {
    fresh: boolean
  }[]
  await tx.unsafe(OPEN_BUILDS_DDL)
  if (row?.fresh) await tx.unsafe(OPEN_BUILDS_BACKFILL)
}

/** Applies `REPO_CHANGE_DDL`, backfilling build positions only when
 * `build_change_positions` is new: each repository with builds advances by
 * one and every existing build is recorded at that new head, so the feed
 * over-reports pre-migration builds once and never under-reports. The
 * migration holds its transaction-scoped advisory lock, and `CREATE TRIGGER`
 * blocks build writes until commit, so none lands between the triggers and the
 * backfill. Later migrations cost one `to_regclass` lookup. */
async function ensureBuildChangePositions(tx: SQL): Promise<void> {
  const [row] = (await tx`SELECT to_regclass('build_change_positions') IS NULL AS fresh`) as {
    fresh: boolean
  }[]
  await tx.unsafe(REPO_CHANGE_DDL)
  if (!row?.fresh) return
  await tx`INSERT INTO repo_change_positions (repo, position)
    SELECT DISTINCT repo, 1 FROM builds
    ON CONFLICT (repo) DO UPDATE SET position = repo_change_positions.position + 1`
  await tx`INSERT INTO build_change_positions (slug, repo, position)
    SELECT b.slug, b.repo, p.position FROM builds b JOIN repo_change_positions p ON p.repo = b.repo
    ON CONFLICT (slug) DO UPDATE SET position = EXCLUDED.position`
}

/** Applies `BUILD_LISTING_DDL`, backfilling one facts row per existing build
 * only when `build_listing_facts` is new: kind from the latest
 * `build.created`, merged when the latest `build.completed`/`build.reopened`
 * is a merged completion. The migration's advisory lock and `CREATE TRIGGER`
 * keep build writes out until commit. Later migrations cost one `to_regclass`
 * lookup. */
async function ensureBuildListingFacts(tx: SQL): Promise<void> {
  const [row] = (await tx`SELECT to_regclass('build_listing_facts') IS NULL AS fresh`) as {
    fresh: boolean
  }[]
  await tx.unsafe(BUILD_LISTING_DDL)
  if (!row?.fresh) return
  await tx`INSERT INTO build_listing_facts (slug, repo, created_at, updated_at, node, merged)
    SELECT b.slug, b.repo, b.created_at, b.updated_at, COALESCE(k.node, false), COALESCE(m.merged, false)
    FROM builds b
    LEFT JOIN LATERAL (
      SELECT e.payload->>'kind' = 'node' AS node FROM events e
      WHERE e.type = 'build.created' AND e.build = b.slug ORDER BY e.seq DESC LIMIT 1
    ) k ON true
    LEFT JOIN LATERAL (
      SELECT e.type = 'build.completed' AND e.payload->>'outcome' = 'merged' AS merged FROM events e
      WHERE e.type IN ('build.completed', 'build.reopened') AND e.build = b.slug
      ORDER BY e.seq DESC LIMIT 1
    ) m ON true
    ON CONFLICT (slug) DO NOTHING`
}

/** Applies `BUILD_LISTING_MERGE_FACTS_DDL`, backfilling every row's merge
 * facts only when `build_listing_facts.merged_at` did not exist before it:
 * `merged_at` from the latest `build.completed` of a merged row, the PR from
 * the latest `pr.opened`/`finalize.completed`, and the target from the latest
 * `build.created` or, on a node, `node.parent-accepted`. Later migrations cost
 * one `information_schema` lookup. */
async function ensureBuildListingMergeFacts(tx: SQL): Promise<void> {
  const [row] = (await tx`SELECT NOT EXISTS (
      SELECT 1 FROM information_schema.columns
      WHERE table_schema = current_schema() AND table_name = 'build_listing_facts'
        AND column_name = 'merged_at'
    ) AS fresh`) as { fresh: boolean }[]
  await tx.unsafe(BUILD_LISTING_MERGE_FACTS_DDL)
  if (!row?.fresh) return
  await tx`UPDATE build_listing_facts f SET
    merged_at = CASE WHEN f.merged THEN (
      SELECT e.ts FROM events e WHERE e.build = f.slug AND e.type = 'build.completed'
      ORDER BY e.seq DESC LIMIT 1) END,
    pr_number = (SELECT (e.payload->'pr'->>'number')::bigint FROM events e
      WHERE e.build = f.slug AND e.type IN ('pr.opened', 'finalize.completed')
      ORDER BY e.seq DESC LIMIT 1),
    pr_url = (SELECT e.payload->'pr'->>'url' FROM events e
      WHERE e.build = f.slug AND e.type IN ('pr.opened', 'finalize.completed')
      ORDER BY e.seq DESC LIMIT 1),
    target = (SELECT NULLIF(CASE WHEN e.type = 'build.created' THEN e.payload->'target'
        ELSE e.payload->'next'->'target' END, 'null'::jsonb) FROM events e
      WHERE e.build = f.slug AND (e.type = 'build.created'
        OR (e.type = 'node.parent-accepted' AND f.node))
      ORDER BY e.seq DESC LIMIT 1)`
}

/**
 * The merged build listing's facts (`listMergedBuildsPage`) on
 * `build_listing_facts`; additive and independent of the core lockstep marker.
 * One trigger keeps them in the writing transaction of every path, including
 * an older release writing to the same database: the latest `build.completed`
 * sets `merged_at` to its `ts` when merged (else NULL), `build.reopened`
 * clears it, the latest `pr.opened` or `finalize.completed` sets the PR,
 * `build.created` sets the target and a node's `node.parent-accepted` replaces
 * it (a JSON null clears it). The function and trigger carry their own names,
 * so an older release's migrate, which recreates `ab_build_listing_event`,
 * never strips them. Event types are tested inside the function, as in
 * `BUILD_LISTING_DDL`. The partial index makes every merged page one backward
 * range scan in merge-time order.
 */
export const BUILD_LISTING_MERGE_FACTS_DDL = `
ALTER TABLE build_listing_facts ADD COLUMN IF NOT EXISTS merged_at timestamptz;
ALTER TABLE build_listing_facts ADD COLUMN IF NOT EXISTS pr_number bigint;
ALTER TABLE build_listing_facts ADD COLUMN IF NOT EXISTS pr_url text;
ALTER TABLE build_listing_facts ADD COLUMN IF NOT EXISTS target jsonb;
CREATE INDEX IF NOT EXISTS build_listing_merged_at ON build_listing_facts(repo, merged_at, slug) WHERE merged_at IS NOT NULL;
CREATE OR REPLACE FUNCTION ab_build_listing_merge_facts() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
 IF NEW.type = 'build.completed' THEN
  UPDATE build_listing_facts SET merged_at = CASE WHEN NEW.payload->>'outcome' = 'merged' THEN NEW.ts END
  WHERE slug = NEW.build;
 ELSIF NEW.type = 'build.reopened' THEN
  UPDATE build_listing_facts SET merged_at = NULL WHERE slug = NEW.build;
 ELSIF NEW.type = 'pr.opened' OR NEW.type = 'finalize.completed' THEN
  UPDATE build_listing_facts SET pr_number = (NEW.payload->'pr'->>'number')::bigint,
   pr_url = NEW.payload->'pr'->>'url' WHERE slug = NEW.build;
 ELSIF NEW.type = 'build.created' THEN
  UPDATE build_listing_facts SET target = NULLIF(NEW.payload->'target', 'null'::jsonb) WHERE slug = NEW.build;
 ELSIF NEW.type = 'node.parent-accepted' THEN
  UPDATE build_listing_facts SET target = NULLIF(NEW.payload->'next'->'target', 'null'::jsonb)
  WHERE slug = NEW.build AND node;
 END IF;
 RETURN NEW;
END $$;
DROP TRIGGER IF EXISTS events_listing_merge_facts ON events;
CREATE TRIGGER events_listing_merge_facts AFTER INSERT ON events FOR EACH ROW EXECUTE FUNCTION ab_build_listing_merge_facts();
`

/**
 * Additive listing facts behind the paged build listing's filters
 * (`kind`, `outcome: merged`, `activeSince`); independent of the core lockstep
 * marker. Triggers keep one row per build in the writing transaction of every
 * path, including an older release writing to the same database: a build
 * insert seeds it, `build.created` sets `node`, the latest `build.completed`
 * sets `merged` and `build.reopened` clears it, and each `builds.updated_at`
 * change is copied exactly. One index per filter class and order leads with
 * that class's columns (`merged`, then `node`), so a filtered page, which
 * bounds and orders by `(class columns, key, slug)`, is one backward range
 * scan of exactly that index: no other index yields that order without a
 * full sort. Hosted servers read the table, so migrate before rolling the
 * service out. The triggers test event types and `updated_at` changes inside
 * their functions, not in `WHEN` or `UPDATE OF` clauses: those make
 * `events.type` and `builds.updated_at` trigger dependencies, which would
 * block the column changes the schema-mismatch checks must still detect.
 */
export const BUILD_LISTING_DDL = `
CREATE TABLE IF NOT EXISTS build_listing_facts (
  slug text PRIMARY KEY REFERENCES builds(slug) ON DELETE CASCADE,
  repo text NOT NULL,
  created_at timestamptz NOT NULL,
  updated_at timestamptz NOT NULL,
  node boolean NOT NULL DEFAULT false,
  merged boolean NOT NULL DEFAULT false
);
CREATE INDEX IF NOT EXISTS build_listing_kind_created ON build_listing_facts(repo, node, created_at, slug);
CREATE INDEX IF NOT EXISTS build_listing_merged_created ON build_listing_facts(repo, merged, created_at, slug);
CREATE INDEX IF NOT EXISTS build_listing_merged_kind_created ON build_listing_facts(repo, merged, node, created_at, slug);
CREATE INDEX IF NOT EXISTS build_listing_updated ON build_listing_facts(repo, updated_at, slug);
CREATE INDEX IF NOT EXISTS build_listing_kind_updated ON build_listing_facts(repo, node, updated_at, slug);
CREATE INDEX IF NOT EXISTS build_listing_merged_updated ON build_listing_facts(repo, merged, updated_at, slug);
CREATE INDEX IF NOT EXISTS build_listing_merged_kind_updated ON build_listing_facts(repo, merged, node, updated_at, slug);
CREATE OR REPLACE FUNCTION ab_build_listing_seeded() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
 INSERT INTO build_listing_facts(slug, repo, created_at, updated_at)
 VALUES (NEW.slug, NEW.repo, NEW.created_at, NEW.updated_at) ON CONFLICT (slug) DO NOTHING;
 RETURN NEW;
END $$;
CREATE OR REPLACE FUNCTION ab_build_listing_touched() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
 IF OLD.updated_at IS DISTINCT FROM NEW.updated_at THEN
  UPDATE build_listing_facts SET updated_at = NEW.updated_at WHERE slug = NEW.slug;
 END IF;
 RETURN NEW;
END $$;
CREATE OR REPLACE FUNCTION ab_build_listing_event() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
 IF NEW.type = 'build.created' THEN
  UPDATE build_listing_facts SET node = COALESCE(NEW.payload->>'kind' = 'node', false) WHERE slug = NEW.build;
 ELSIF NEW.type = 'build.completed' THEN
  UPDATE build_listing_facts SET merged = COALESCE(NEW.payload->>'outcome' = 'merged', false) WHERE slug = NEW.build;
 ELSIF NEW.type = 'build.reopened' THEN
  UPDATE build_listing_facts SET merged = false WHERE slug = NEW.build;
 END IF;
 RETURN NEW;
END $$;
DROP TRIGGER IF EXISTS builds_listing_seeded ON builds;
CREATE TRIGGER builds_listing_seeded AFTER INSERT ON builds FOR EACH ROW EXECUTE FUNCTION ab_build_listing_seeded();
DROP TRIGGER IF EXISTS builds_listing_touched ON builds;
CREATE TRIGGER builds_listing_touched AFTER UPDATE ON builds FOR EACH ROW EXECUTE FUNCTION ab_build_listing_touched();
DROP TRIGGER IF EXISTS events_listing_recorded ON events;
CREATE TRIGGER events_listing_recorded AFTER INSERT ON events FOR EACH ROW EXECUTE FUNCTION ab_build_listing_event();
`

/**
 * Additive change-position plumbing; independent of the core lockstep marker.
 * Repository positions are ordered: every write below advances
 * `repo_change_positions` under its row lock, so positions are assigned in
 * commit order. Build creation and build events also record the new position
 * as the build's latest in `build_change_positions`, in the same trigger and
 * transaction, which the changed-builds feed range-scans. `ab_build_changed`
 * stays defined for an older release's triggers; if an older migrate recreates
 * `builds_repo_change` or `events_repo_change`, a write only advances the
 * counter twice, which keeps positions strictly ordered.
 */
export const REPO_CHANGE_DDL = `
CREATE TABLE IF NOT EXISTS repo_change_positions (repo text PRIMARY KEY, position bigint NOT NULL);
CREATE INDEX IF NOT EXISTS builds_repo_created_slug ON builds(repo, created_at, slug);
CREATE OR REPLACE FUNCTION ab_repo_changed() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
 INSERT INTO repo_change_positions(repo, position) VALUES (NEW.repo, 1)
 ON CONFLICT(repo) DO UPDATE SET position = repo_change_positions.position + 1;
 RETURN NEW;
END $$;
CREATE OR REPLACE FUNCTION ab_build_changed() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
 INSERT INTO repo_change_positions(repo, position)
 SELECT repo, 1 FROM builds WHERE slug = NEW.build
 ON CONFLICT(repo) DO UPDATE SET position = repo_change_positions.position + 1;
 RETURN NEW;
END $$;
DROP TRIGGER IF EXISTS builds_repo_change ON builds;
DROP TRIGGER IF EXISTS repo_events_repo_change ON repo_events;
CREATE TRIGGER repo_events_repo_change AFTER INSERT ON repo_events FOR EACH ROW EXECUTE FUNCTION ab_repo_changed();
DROP TRIGGER IF EXISTS events_repo_change ON events;
CREATE TABLE IF NOT EXISTS build_change_positions (
  slug text PRIMARY KEY REFERENCES builds(slug) ON DELETE CASCADE,
  repo text NOT NULL,
  position bigint NOT NULL
);
CREATE INDEX IF NOT EXISTS build_change_positions_repo_position ON build_change_positions(repo, position);
CREATE OR REPLACE FUNCTION ab_build_created_recorded() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE p bigint;
BEGIN
 INSERT INTO repo_change_positions(repo, position) VALUES (NEW.repo, 1)
 ON CONFLICT(repo) DO UPDATE SET position = repo_change_positions.position + 1
 RETURNING position INTO p;
 INSERT INTO build_change_positions(slug, repo, position) VALUES (NEW.slug, NEW.repo, p)
 ON CONFLICT(slug) DO UPDATE SET position = GREATEST(build_change_positions.position, EXCLUDED.position);
 RETURN NEW;
END $$;
CREATE OR REPLACE FUNCTION ab_build_event_recorded() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE r text; p bigint;
BEGIN
 SELECT repo INTO r FROM builds WHERE slug = NEW.build;
 IF r IS NULL THEN RETURN NEW; END IF;
 INSERT INTO repo_change_positions(repo, position) VALUES (r, 1)
 ON CONFLICT(repo) DO UPDATE SET position = repo_change_positions.position + 1
 RETURNING position INTO p;
 INSERT INTO build_change_positions(slug, repo, position) VALUES (NEW.build, r, p)
 ON CONFLICT(slug) DO UPDATE SET position = GREATEST(build_change_positions.position, EXCLUDED.position);
 RETURN NEW;
END $$;
DROP TRIGGER IF EXISTS builds_change_recorded ON builds;
CREATE TRIGGER builds_change_recorded AFTER INSERT ON builds FOR EACH ROW EXECUTE FUNCTION ab_build_created_recorded();
DROP TRIGGER IF EXISTS events_change_recorded ON events;
CREATE TRIGGER events_change_recorded AFTER INSERT ON events FOR EACH ROW EXECUTE FUNCTION ab_build_event_recorded();
DROP TRIGGER IF EXISTS repo_holder_change ON repo_streams;
CREATE TRIGGER repo_holder_change AFTER UPDATE OF lease_holder ON repo_streams
FOR EACH ROW WHEN (OLD.lease_holder IS DISTINCT FROM NEW.lease_holder) EXECUTE FUNCTION ab_repo_changed();
`
