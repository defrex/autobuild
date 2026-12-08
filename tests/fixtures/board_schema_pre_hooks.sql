-- Board schema and seed rows as created by Autobuild at 456b9090 (before command hooks).
-- Generated with that build's `ab init` plus seeded rows; used by board::hooks migration tests.
PRAGMA foreign_keys=OFF;
BEGIN TRANSACTION;
CREATE TABLE tickets (
id TEXT PRIMARY KEY,
title TEXT NOT NULL,
body TEXT NOT NULL DEFAULT '',
status TEXT NOT NULL CHECK (status IN ('triage', 'icebox', 'ready', 'in_progress', 'done', 'closed')),
target_branch TEXT NOT NULL,
labels_json TEXT NOT NULL DEFAULT '[]',
priority TEXT NOT NULL DEFAULT 'normal' CHECK (priority IN ('urgent', 'high', 'normal', 'low')),
assignees_json TEXT NOT NULL DEFAULT '[]',
blocked_by_json TEXT NOT NULL DEFAULT '[]',
blockers_resolved INTEGER NOT NULL DEFAULT 1,
unresolved_blockers_json TEXT NOT NULL DEFAULT '[]',
kind TEXT NOT NULL DEFAULT 'work' CHECK (kind IN ('work', 'node')),
parent_id TEXT,
external_url TEXT,
source TEXT NOT NULL DEFAULT 'local',
created_at TEXT NOT NULL,
updated_at TEXT NOT NULL
);
INSERT INTO tickets VALUES('T-1','Seeded ticket','body','in_progress','main','[]','normal','[]','[]',1,'[]','work',NULL,NULL,'local','2026-12-01T00:00:00+00:00','2026-12-01T00:00:00+00:00');
CREATE TABLE channels (
    id TEXT PRIMARY KEY,
    kind TEXT NOT NULL CHECK (kind IN ('repo', 'build')),
    build_id TEXT REFERENCES builds(id) ON DELETE CASCADE,
    pinned_summary TEXT,
    created_at TEXT NOT NULL
);
INSERT INTO channels VALUES('general','repo',NULL,'Seeded briefing','2026-12-08T18:46:19.875469594+00:00');
INSERT INTO channels VALUES('intake','repo',NULL,NULL,'2026-12-08T18:46:19.875469594+00:00');
INSERT INTO channels VALUES('merges','repo',NULL,NULL,'2026-12-08T18:46:19.875469594+00:00');
INSERT INTO channels VALUES('escalations','repo',NULL,NULL,'2026-12-08T18:46:19.875469594+00:00');
INSERT INTO channels VALUES('build-seed','build','bld_seed',NULL,'2026-12-01T00:00:00+00:00');
CREATE TABLE ticket_intake_announcements (
    ticket_id TEXT PRIMARY KEY REFERENCES tickets(id) ON DELETE CASCADE,
    announced_at TEXT NOT NULL
);
CREATE TABLE builds (
    id TEXT PRIMARY KEY,
    slug TEXT NOT NULL UNIQUE,
    ticket_id TEXT REFERENCES tickets(id),
    target_branch TEXT NOT NULL,
    branch TEXT NOT NULL,
    worktree_path TEXT NOT NULL,
    status TEXT NOT NULL CHECK (status IN ('active', 'waiting', 'blocked', 'ready_to_merge', 'merged', 'aborted')),
    stage TEXT NOT NULL,
    summary TEXT NOT NULL DEFAULT '',
    head_sha TEXT,
    verify_receipt_id TEXT,
    verify_sha TEXT,
    verify_status TEXT NOT NULL DEFAULT 'none' CHECK (verify_status IN ('none', 'passed', 'failed', 'dirty')),
    blocked_reason TEXT,
    turns_used INTEGER NOT NULL DEFAULT 0,
    turns_budget INTEGER NOT NULL,
    merge_approved_by TEXT,
    merge_approved_sha TEXT,
    merge_approved_at TEXT,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
, pr_url TEXT, pr_number INTEGER, pr_state TEXT CHECK (pr_state IS NULL OR pr_state IN ('draft', 'open', 'merged', 'closed')), pr_head_sha TEXT, merge_approval_json TEXT);
INSERT INTO builds VALUES('bld_seed','seed','T-1','main','ab/seed','/tmp/wt','active','coding','Seeded build',NULL,NULL,NULL,'none',NULL,0,75,NULL,NULL,NULL,'2026-12-01T00:00:00+00:00','2026-12-01T00:00:00+00:00',NULL,NULL,NULL,NULL,NULL);
CREATE TABLE messages (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    channel_id TEXT NOT NULL REFERENCES channels(id) ON DELETE CASCADE,
    thread_id INTEGER REFERENCES messages(id) ON DELETE CASCADE,
    author TEXT NOT NULL,
    body TEXT NOT NULL,
    mentions_json TEXT NOT NULL DEFAULT '[]',
    attachments_json TEXT NOT NULL DEFAULT '[]',
    created_at TEXT NOT NULL
);
INSERT INTO messages VALUES(1,'build-seed',NULL,'lead:seed','seeded message','[]','[]','2026-12-01T00:00:01+00:00');
INSERT INTO messages VALUES(2,'escalations',NULL,'system','seeded escalation','[]','[]','2026-12-01T00:00:02+00:00');
CREATE TABLE verify_receipts (
    id TEXT PRIMARY KEY,
    build_id TEXT NOT NULL REFERENCES builds(id) ON DELETE CASCADE,
    commit_sha TEXT NOT NULL,
    tree_sha TEXT NOT NULL,
    clean INTEGER NOT NULL,
    passed INTEGER NOT NULL,
    commands_json TEXT NOT NULL,
    log_path TEXT NOT NULL,
    created_at TEXT NOT NULL
);
CREATE TABLE leases (
    resource TEXT PRIMARY KEY,
    holder TEXT NOT NULL,
    expires_at TEXT NOT NULL,
    acquired_at TEXT NOT NULL
);
CREATE TABLE wakes (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    target TEXT NOT NULL,
    reason TEXT NOT NULL,
    channel_id TEXT REFERENCES channels(id) ON DELETE CASCADE,
    message_id INTEGER REFERENCES messages(id) ON DELETE SET NULL,
    status TEXT NOT NULL CHECK (status IN ('pending', 'running', 'done')),
    created_at TEXT NOT NULL,
    processed_at TEXT
, claimed_by_turn_id TEXT REFERENCES turn_runs(id) ON DELETE SET NULL);
CREATE TABLE timers (
    id TEXT PRIMARY KEY,
    target TEXT NOT NULL,
    channel_id TEXT NOT NULL REFERENCES channels(id) ON DELETE CASCADE,
    note TEXT NOT NULL,
    fire_at TEXT NOT NULL,
    status TEXT NOT NULL CHECK (status IN ('pending', 'fired', 'cancelled')),
    created_at TEXT NOT NULL
);
CREATE TABLE turn_runs (
    id TEXT PRIMARY KEY,
    actor TEXT NOT NULL,
    build_id TEXT REFERENCES builds(id) ON DELETE CASCADE,
    runner TEXT NOT NULL,
    model TEXT,
    started_at TEXT NOT NULL,
    ended_at TEXT,
    exit_code INTEGER,
    duration_ms INTEGER,
    transcript_path TEXT,
    input_tokens INTEGER,
    output_tokens INTEGER,
    cached_tokens INTEGER,
    total_tokens INTEGER,
    override_scope TEXT
, outcome TEXT, outcome_cause TEXT, runner_session_id TEXT, session_source TEXT, resumed_from_turn_id TEXT REFERENCES turn_runs(id), prompt_delivery TEXT, supervisor_holder TEXT, lease_holder TEXT, proc_pgid INTEGER, proc_starttime INTEGER, proc_boot_id TEXT, reconcile_hold TEXT, reconcile_note TEXT, director_launch TEXT);
CREATE TABLE actor_cursors (
    actor TEXT NOT NULL,
    channel_id TEXT NOT NULL REFERENCES channels(id) ON DELETE CASCADE,
    last_read_message_id INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (actor, channel_id)
);
CREATE TABLE counters (
    name TEXT PRIMARY KEY,
    value INTEGER NOT NULL
);
CREATE TABLE reconcile_requests (
    id TEXT PRIMARY KEY,
    batch_id TEXT NOT NULL,
    turn_id TEXT NOT NULL REFERENCES turn_runs(id) ON DELETE CASCADE,
    actor TEXT NOT NULL,
    reason TEXT NOT NULL,
    status TEXT NOT NULL CHECK (status IN ('pending', 'applied', 'refused', 'superseded')),
    result TEXT,
    created_at TEXT NOT NULL,
    processed_at TEXT
);
CREATE TABLE forge_events_seen (
    dedupe_key TEXT PRIMARY KEY,
    build_id TEXT NOT NULL REFERENCES builds(id) ON DELETE CASCADE,
    seen_at TEXT NOT NULL
);
CREATE TABLE skill_upgrade_notices (
    fingerprint TEXT PRIMARY KEY,
    version TEXT NOT NULL,
    message_id INTEGER REFERENCES messages(id) ON DELETE SET NULL,
    posted_at TEXT NOT NULL
);
CREATE TABLE build_finalizations (
    build_id TEXT PRIMARY KEY REFERENCES builds(id) ON DELETE CASCADE,
    source TEXT NOT NULL,
    actor TEXT NOT NULL,
    merged_sha TEXT,
    sha_kind TEXT NOT NULL,
    pr_number INTEGER,
    merged_by TEXT,
    target_branch TEXT NOT NULL,
    parent_build_id TEXT,
    created_at TEXT NOT NULL,
    approval_context_json TEXT NOT NULL DEFAULT '{}',
    owed_intake_json TEXT NOT NULL DEFAULT '[]',
    cleanup_state TEXT NOT NULL DEFAULT 'pending',
    cleanup_result TEXT,
    ticket_state TEXT NOT NULL DEFAULT 'pending',
    ticket_attempts INTEGER NOT NULL DEFAULT 0,
    refresh_state TEXT NOT NULL DEFAULT 'pending',
    parent_state TEXT NOT NULL DEFAULT 'pending',
    parent_result TEXT,
    intake_state TEXT NOT NULL DEFAULT 'pending',
    notices_state TEXT NOT NULL DEFAULT 'pending',
    next_attempt_at TEXT,
    last_error TEXT,
    completed_at TEXT
);
CREATE TABLE specialist_jobs (
        id TEXT PRIMARY KEY,
    build_id TEXT NOT NULL REFERENCES builds(id) ON DELETE CASCADE,
    role TEXT NOT NULL,
    thread_id INTEGER REFERENCES messages(id) ON DELETE SET NULL,
    prompt TEXT NOT NULL,
    write_access INTEGER NOT NULL,
    status TEXT NOT NULL CHECK (status IN ('queued', 'running', 'completed', 'failed', 'cancelled', 'interrupted')),
    exit_code INTEGER,
    transcript_path TEXT,
    result_summary TEXT,
    created_at TEXT NOT NULL,
    started_at TEXT,
    ended_at TEXT,
    turn_id TEXT REFERENCES turn_runs(id) ON DELETE SET NULL,
    retry_of_job_id TEXT REFERENCES specialist_jobs(id),
    retry_mode TEXT CHECK (retry_mode IS NULL OR retry_mode IN ('resume', 'fresh_retry', 'fresh_continuation')),
    resume_of_job_id TEXT REFERENCES specialist_jobs(id),
    assignment_updated INTEGER NOT NULL DEFAULT 0,
    CHECK ((retry_mode IS NULL) IS (retry_of_job_id IS NULL)),
    CHECK (CASE WHEN retry_mode IS 'resume'
                THEN retry_of_job_id IS NOT NULL
                 AND resume_of_job_id IS NOT NULL
                 AND resume_of_job_id IS retry_of_job_id
                ELSE resume_of_job_id IS NULL END)
);
CREATE TABLE runner_overrides (
scope TEXT PRIMARY KEY,
runner TEXT NOT NULL,
model TEXT,
args_json TEXT,
expires_at TEXT,
set_by TEXT NOT NULL,
reason TEXT NOT NULL DEFAULT '',
created_at TEXT NOT NULL,
source_turn_id TEXT,
activated_at TEXT,
pending_ttl_seconds INTEGER,
CHECK (activated_at IS NOT NULL
OR (set_by = 'system' AND pending_ttl_seconds IS NOT NULL AND expires_at IS NULL))
);
DELETE FROM sqlite_sequence;
INSERT INTO sqlite_sequence VALUES('messages',2);
CREATE INDEX idx_messages_channel_id ON messages(channel_id, id);
CREATE INDEX idx_messages_thread_id ON messages(thread_id, id);
CREATE INDEX idx_verify_receipts_build ON verify_receipts(build_id, created_at DESC);
CREATE INDEX idx_wakes_status_target ON wakes(status, target, id);
CREATE INDEX idx_timers_pending ON timers(status, fire_at);
CREATE INDEX idx_turn_runs_build ON turn_runs(build_id, started_at DESC);
CREATE INDEX idx_turn_runs_started ON turn_runs(started_at DESC);
CREATE UNIQUE INDEX idx_reconcile_requests_pending_turn
    ON reconcile_requests(turn_id) WHERE status = 'pending';
CREATE INDEX idx_reconcile_requests_batch
    ON reconcile_requests(batch_id) WHERE status = 'pending';
CREATE INDEX idx_tickets_parent_id ON tickets(parent_id);
CREATE INDEX idx_specialist_jobs_status ON specialist_jobs(status, created_at);
CREATE INDEX idx_specialist_jobs_build_role_status ON specialist_jobs(build_id, role, status);
CREATE UNIQUE INDEX idx_specialist_jobs_retry_of ON specialist_jobs(retry_of_job_id) WHERE retry_of_job_id IS NOT NULL;
CREATE UNIQUE INDEX idx_specialist_jobs_turn ON specialist_jobs(turn_id) WHERE turn_id IS NOT NULL;
CREATE INDEX idx_wakes_claimed_turn ON wakes(claimed_by_turn_id) WHERE claimed_by_turn_id IS NOT NULL;
CREATE INDEX idx_turn_runs_open ON turn_runs(ended_at) WHERE ended_at IS NULL;
CREATE INDEX idx_forge_events_seen_build ON forge_events_seen(build_id);
CREATE INDEX idx_build_finalizations_incomplete ON build_finalizations(completed_at);
COMMIT;
