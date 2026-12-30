CREATE UNIQUE INDEX IF NOT EXISTS ticket_identity ON tickets(source_id,canonical_id);
CREATE UNIQUE INDEX IF NOT EXISTS active_ticket_claim ON builds(ticket_id)
 WHERE ticket_id IS NOT NULL AND status NOT IN ('merged','aborted');
CREATE TRIGGER IF NOT EXISTS ticket_identity_fixed BEFORE UPDATE ON tickets
WHEN NEW.id IS NOT OLD.id OR NEW.source IS NOT OLD.source
 OR (OLD.canonical_id IS NOT NULL AND NEW.canonical_id IS NOT OLD.canonical_id)
 OR (OLD.source_id IS NOT NULL AND NEW.source_id IS NOT OLD.source_id)
BEGIN SELECT RAISE(ABORT,'immutable ticket identity'); END;
CREATE TABLE IF NOT EXISTS build_channels(
 build_id TEXT PRIMARY KEY REFERENCES builds(id) ON DELETE CASCADE,
 channel_id TEXT NOT NULL REFERENCES channels(id) ON UPDATE CASCADE ON DELETE CASCADE
);
CREATE TABLE IF NOT EXISTS ticket_channels(
 ticket_id TEXT PRIMARY KEY REFERENCES tickets(id) ON DELETE CASCADE,
 channel_id TEXT UNIQUE NOT NULL REFERENCES channels(id) ON UPDATE CASCADE ON DELETE CASCADE
);
INSERT INTO build_channels SELECT build_id,id FROM channels
 WHERE kind='build' AND build_id IS NOT NULL
 AND NOT EXISTS(SELECT 1 FROM build_channels WHERE build_id=channels.build_id);
INSERT INTO ticket_channels
 SELECT ticket_id,channel_id FROM (
 SELECT b.ticket_id,c.channel_id,row_number() OVER (PARTITION BY b.ticket_id
 ORDER BY (b.status NOT IN ('merged','aborted')) DESC,b.created_at DESC,b.id DESC) AS rank
 FROM builds b JOIN build_channels c ON c.build_id=b.id WHERE b.ticket_id IS NOT NULL
 ) WHERE rank=1
 ON CONFLICT(ticket_id) DO NOTHING;

CREATE TRIGGER IF NOT EXISTS completion_immutable BEFORE UPDATE OF completion_mode ON builds
WHEN NEW.completion_mode IS NOT OLD.completion_mode
BEGIN SELECT RAISE(ABORT,'immutable completion mode'); END;

CREATE TABLE IF NOT EXISTS start_intents (
    ticket_id TEXT PRIMARY KEY NOT NULL REFERENCES tickets(id),
    attempt TEXT UNIQUE NOT NULL,
    token TEXT UNIQUE NOT NULL,
    slug TEXT UNIQUE NOT NULL,
    request TEXT NOT NULL,
    prior_status TEXT NOT NULL,
    repository_id TEXT,
    branch TEXT,
    worktree_path TEXT UNIQUE,
    phase TEXT NOT NULL CHECK(phase IN (
        'reserved','creating','created','setup_running','setup_done',
        'tracker_writing','tracker_done','rolling_back','cleanup_failed'
    )),
    start_sha TEXT,
    worktree_pin TEXT,
    error TEXT,
    UNIQUE(repository_id,branch)
);

-- A v3 migrator drops guard_* before replaying the channel backfill. Keep a
-- separate fence so preparing its INSERT fails and rolls that migration back.
DROP TRIGGER IF EXISTS change_migration_fence;
CREATE TRIGGER change_migration_fence BEFORE INSERT ON build_channels
BEGIN SELECT ab_change_writer_v5(); END;
