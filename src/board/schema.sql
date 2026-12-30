-- Autobuild 2.0 Durable Local Board Schema

CREATE TABLE IF NOT EXISTS channels (
    id TEXT PRIMARY KEY,
    kind TEXT NOT NULL CHECK (kind IN ('repo', 'build', 'custom', 'dm')),
    build_id TEXT REFERENCES builds(id) ON DELETE CASCADE,
    -- The actor the user talks to in a `dm` channel (ADR 025); NULL for every other kind.
    peer TEXT,
    pinned_summary TEXT,
    created_at TEXT NOT NULL,
    -- When the user archived this DM (ADR 027 §4); NULL while active and for every other kind.
    archived_at TEXT
);

-- The `tickets` table DDL lives in a single source of truth in `src/board/mod.rs`
-- (`TICKETS_TABLE_COLUMNS_SQL` / `tickets_table_ddl`) so fresh DB creation and
-- online migration rebuilds cannot drift. Indexes on `tickets` are created
-- post-migration in `Board::migrate`.

CREATE TABLE IF NOT EXISTS ticket_intake_announcements (
    ticket_id TEXT PRIMARY KEY REFERENCES tickets(id) ON DELETE CASCADE,
    announced_at TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS builds (
    id TEXT PRIMARY KEY,
    slug TEXT NOT NULL UNIQUE,
    completion_mode TEXT NOT NULL DEFAULT 'automatic' CHECK(completion_mode IN ('automatic','explicit')),
    ticket_id TEXT REFERENCES tickets(id),
    lead_instance_id TEXT REFERENCES instances(id),
    project_lead_instance_id TEXT REFERENCES instances(id),
    status TEXT NOT NULL CHECK (status IN ('active', 'waiting', 'blocked', 'ready_to_merge', 'merged', 'aborted')),
    stage TEXT NOT NULL,
    summary TEXT NOT NULL DEFAULT '',
    blocked_reason TEXT,
    turns_used INTEGER NOT NULL DEFAULT 0,
    turns_budget INTEGER NOT NULL,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS messages (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    channel_id TEXT NOT NULL REFERENCES channels(id) ON DELETE CASCADE,
    thread_id INTEGER REFERENCES messages(id) ON DELETE CASCADE,
    author TEXT NOT NULL,
    body TEXT NOT NULL,
    mentions_json TEXT NOT NULL DEFAULT '[]',
    attachments_json TEXT NOT NULL DEFAULT '[]',
    created_at TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_messages_channel_id ON messages(channel_id, id);
CREATE INDEX IF NOT EXISTS idx_messages_thread_id ON messages(thread_id, id);

CREATE TABLE IF NOT EXISTS verify_receipts (
    id TEXT PRIMARY KEY,
    build_id TEXT NOT NULL,
    change_id TEXT NOT NULL,
    repository_id TEXT NOT NULL,
    commit_sha TEXT NOT NULL,
    tree_sha TEXT NOT NULL,
    clean INTEGER NOT NULL,
    passed INTEGER NOT NULL,
    commands_json TEXT NOT NULL,
    log_path TEXT NOT NULL,
    created_at TEXT NOT NULL,
    FOREIGN KEY(change_id,build_id,repository_id) REFERENCES changes(id,build_id,repository_id) ON DELETE CASCADE
);

CREATE INDEX IF NOT EXISTS idx_verify_receipts_build ON verify_receipts(build_id, created_at DESC);

CREATE TABLE IF NOT EXISTS leases (
    resource TEXT PRIMARY KEY,
    holder TEXT NOT NULL,
    expires_at TEXT NOT NULL,
    acquired_at TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS wakes (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    target TEXT NOT NULL,
    reason TEXT NOT NULL,
    channel_id TEXT REFERENCES channels(id) ON DELETE CASCADE,
    message_id INTEGER REFERENCES messages(id) ON DELETE SET NULL,
    status TEXT NOT NULL CHECK (status IN ('pending', 'running', 'done')),
    created_at TEXT NOT NULL,
    processed_at TEXT
);

CREATE INDEX IF NOT EXISTS idx_wakes_status_target ON wakes(status, target, id);

CREATE TABLE IF NOT EXISTS timers (
    id TEXT PRIMARY KEY,
    target TEXT NOT NULL,
    channel_id TEXT NOT NULL REFERENCES channels(id) ON DELETE CASCADE,
    note TEXT NOT NULL,
    fire_at TEXT NOT NULL,
    status TEXT NOT NULL CHECK (status IN ('pending', 'fired', 'cancelled')),
    created_at TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_timers_pending ON timers(status, fire_at);

-- The `specialist_jobs` table DDL lives in a single source of truth in `src/board/mod.rs`
-- (`SPECIALIST_JOBS_TABLE_COLUMNS_SQL` / `specialist_jobs_table_ddl`) so fresh DB creation and the
-- online lineage/`interrupted` rebuild cannot drift. Its indexes are created post-migration in
-- `Board::migrate` because legacy tables may lack the indexed columns.

CREATE TABLE IF NOT EXISTS turn_runs (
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
);

CREATE INDEX IF NOT EXISTS idx_turn_runs_build ON turn_runs(build_id, started_at DESC);
CREATE INDEX IF NOT EXISTS idx_turn_runs_started ON turn_runs(started_at DESC);

CREATE TABLE IF NOT EXISTS actor_cursors (
    actor TEXT NOT NULL,
    channel_id TEXT NOT NULL REFERENCES channels(id) ON DELETE CASCADE,
    last_read_message_id INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (actor, channel_id)
);

CREATE TABLE IF NOT EXISTS counters (
    name TEXT PRIMARY KEY,
    value INTEGER NOT NULL
);

-- The `runner_overrides` table DDL (ADR 009) lives in `src/board/mod.rs`
-- (`RUNNER_OVERRIDES_TABLE_COLUMNS_SQL`) so fresh creation and the transactional rebuild of
-- intermediate development tables share a single definition. Scope revisions are stored in
-- `counters` as `runner_override_rev:<scope>`.

-- Per-build partial runner overrides (ADR 009 amendment). Scope is `default` or a non-Director
-- role; any of runner/model/args may be NULL (the partial-vs-wholesale rule folds them over the
-- repo-wide result). Rows of finished builds are pruned silently by the supervisor tick.
CREATE TABLE IF NOT EXISTS build_runner_overrides (
    build_id TEXT NOT NULL REFERENCES builds(id) ON DELETE CASCADE,
    scope TEXT NOT NULL,
    runner TEXT,
    model TEXT,
    args_json TEXT,
    expires_at TEXT,
    set_by TEXT NOT NULL,
    reason TEXT NOT NULL DEFAULT '',
    created_at TEXT NOT NULL,
    PRIMARY KEY (build_id, scope),
    CHECK (runner IS NOT NULL OR model IS NOT NULL OR args_json IS NOT NULL)
);

-- Administrative `ab build reconcile ... --assume-dead` requests (written by the CLI, applied only by
-- the supervisor under its own lease; see docs/design/runtime.md section 1).
CREATE TABLE IF NOT EXISTS reconcile_requests (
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

CREATE UNIQUE INDEX IF NOT EXISTS idx_reconcile_requests_pending_turn
    ON reconcile_requests(turn_id) WHERE status = 'pending';
CREATE INDEX IF NOT EXISTS idx_reconcile_requests_batch
    ON reconcile_requests(batch_id) WHERE status = 'pending';

-- T-63 (docs/design/forge.md §3.2): inbound forge event deduplication so Supervisor restarts and
-- repeated polling snapshots never re-post historical PR reviews, comments or CI transitions.
CREATE TABLE IF NOT EXISTS forge_events_seen (
    change_id TEXT NOT NULL REFERENCES changes(id) ON DELETE CASCADE,
    dedupe_key TEXT NOT NULL,
    seen_at TEXT NOT NULL,
    PRIMARY KEY(change_id,dedupe_key)
);

-- ADR 017 §4.1 (docs/design/board.md): skill-upgrade `#intake` notice deduplication, keyed on the
-- embedded skill distribution fingerprint. Written only by the Supervisor under its ownership
-- guard; rows are cleared only when detection positively finds the baseline current.
CREATE TABLE IF NOT EXISTS skill_upgrade_notices (
    fingerprint TEXT PRIMARY KEY,
    version TEXT NOT NULL,
    message_id INTEGER REFERENCES messages(id) ON DELETE SET NULL,
    posted_at TEXT NOT NULL
);

-- T-63 (docs/design/forge.md §5.1): durable finalization journal. One row per merged build,
-- inserted in the same transaction that commits `merged`; each post-commit effect is an
-- idempotent step whose Board side is a compare-and-set on its `*_state` column. Builds merged
-- before this table existed have no row and count as completely finalized.
CREATE TABLE IF NOT EXISTS build_finalizations (
    change_id TEXT PRIMARY KEY NOT NULL,
    parent_change_id TEXT,
    build_id TEXT NOT NULL,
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
    completed_at TEXT,
    CHECK ((parent_change_id IS NULL) = (parent_build_id IS NULL)),
    FOREIGN KEY(change_id,build_id) REFERENCES changes(id,build_id) ON DELETE CASCADE,
    FOREIGN KEY(parent_change_id,parent_build_id) REFERENCES changes(id,build_id)
);

-- #1599 (docs/design/board.md §2 `board_settings`): install-level Board preferences that change at
-- runtime (e.g. `display_timezone`). Additive key/value table; older clients ignore it.
-- `source` is 'detected' (seeded on boot, never overwrites) or 'set' (explicit, by `set_by`).
CREATE TABLE IF NOT EXISTS board_settings (
    key TEXT PRIMARY KEY,
    value TEXT NOT NULL,
    source TEXT NOT NULL,
    set_by TEXT,
    updated_at TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS schedule_state (
 name TEXT PRIMARY KEY, config_fingerprint TEXT NOT NULL, next_fire_at TEXT NOT NULL,
 last_fired_at TEXT, last_message_id INTEGER REFERENCES messages(id) ON DELETE SET NULL,
 fire_count INTEGER NOT NULL DEFAULT 0, updated_at TEXT NOT NULL
);

-- ADR 024: pauses survive configuration changes and supervisor restarts.
CREATE TABLE IF NOT EXISTS role_circuit_breakers (
 role TEXT PRIMARY KEY,
 paused INTEGER NOT NULL DEFAULT 0,
 paused_at TEXT,
 reason TEXT,
 turns_in_window INTEGER NOT NULL DEFAULT 0,
 window_floor_at TEXT,
 resumed_by TEXT,
 resumed_at TEXT,
 updated_at TEXT NOT NULL
);

-- ADR 027 §2: chat agents, raw harness sessions the user starts for one DM. Rows are never
-- deleted, so `<runner>-<n>` is never reused. The native session is derived from `turn_runs`.
CREATE TABLE IF NOT EXISTS chat_agents (
 peer TEXT PRIMARY KEY,
 runner TEXT NOT NULL CHECK (runner IN ('claude', 'codex', 'agy')),
 model TEXT,
 created_at TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS mechanical_upgrade_prs (
    id INTEGER PRIMARY KEY,
    binding TEXT NOT NULL,
    branch TEXT NOT NULL,
    target_branch TEXT NOT NULL,
    base_sha TEXT NOT NULL,
    head_sha TEXT NOT NULL,
    kind TEXT NOT NULL CHECK(kind IN ('binary_and_skills','skills_only')),
    version TEXT NOT NULL,
    fingerprint TEXT NOT NULL,
    auto_merged_skills_json TEXT NOT NULL,
    pm TEXT,
    package_dir_rel TEXT,
    pr_number INTEGER,
    pr_url TEXT,
    status TEXT NOT NULL CHECK(status IN ('opening','open','merged','escalated','closed')),
    revision INTEGER NOT NULL DEFAULT 0,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    auto_merge_requested_at TEXT,
    human_notified_at TEXT,
    fyi_notified_at TEXT,
    escalated_at TEXT,
    sync_status TEXT,
    CHECK(status NOT IN ('open','merged') OR (pr_number IS NOT NULL AND pr_url IS NOT NULL))
);
CREATE UNIQUE INDEX IF NOT EXISTS mechanical_active ON mechanical_upgrade_prs(branch)
    WHERE status IN ('opening','open');
CREATE INDEX IF NOT EXISTS mechanical_history ON mechanical_upgrade_prs(kind,branch,fingerprint);
CREATE INDEX IF NOT EXISTS mechanical_status ON mechanical_upgrade_prs(status);

-- IDs start with the original address so pre-upgrade turn:<id> leases
-- remain valid. Names are permanently reserved, including after retirement.
CREATE TABLE IF NOT EXISTS instances (
 id TEXT PRIMARY KEY NOT NULL,
 kind TEXT NOT NULL CHECK(kind IN ('director','lead','reactive','specialist','chat','legacy')),
 role TEXT NOT NULL,
 address TEXT NOT NULL UNIQUE,
 home TEXT NOT NULL,
 lifecycle TEXT NOT NULL CHECK(lifecycle IN ('active','disabled','retired')),
 build_id TEXT REFERENCES builds(id) ON DELETE SET NULL,
 assignment_id TEXT UNIQUE,
 is_default INTEGER NOT NULL DEFAULT 0
);
CREATE UNIQUE INDEX IF NOT EXISTS instance_default ON instances(role) WHERE is_default;
CREATE UNIQUE INDEX IF NOT EXISTS instance_lead ON instances(build_id) WHERE kind='lead';
CREATE TABLE IF NOT EXISTS instance_names (
 name TEXT PRIMARY KEY NOT NULL, instance_id TEXT NOT NULL REFERENCES instances(id)
);
CREATE TRIGGER IF NOT EXISTS instance_reserve AFTER INSERT ON instances BEGIN
 INSERT INTO instance_names VALUES(NEW.address, NEW.id);
END;

CREATE TABLE IF NOT EXISTS instance_home_pins (
 instance_id TEXT PRIMARY KEY REFERENCES instances(id),
 requested TEXT NOT NULL, home TEXT NOT NULL, dev INTEGER, ino INTEGER, hold TEXT, grants TEXT NOT NULL DEFAULT '[]'
);
CREATE TABLE IF NOT EXISTS assignments (
 id TEXT PRIMARY KEY, instance_id TEXT NOT NULL UNIQUE REFERENCES instances(id),
 requester TEXT NOT NULL, requester_instance_id TEXT REFERENCES instances(id),
 build_id TEXT REFERENCES builds(id), grants TEXT NOT NULL,
 prompt TEXT NOT NULL, channel TEXT NOT NULL REFERENCES channels(id), thread INTEGER REFERENCES messages(id),
 initial_wake INTEGER NOT NULL UNIQUE REFERENCES wakes(id),
 state TEXT NOT NULL DEFAULT 'active' CHECK(state IN ('active','terminating','terminated')),
 completed_at TEXT, result TEXT, completion_turn TEXT REFERENCES turn_runs(id)
);
CREATE TABLE IF NOT EXISTS turn_bindings (
 turn_id TEXT PRIMARY KEY REFERENCES turn_runs(id), home TEXT NOT NULL,
 requested TEXT NOT NULL, dev INTEGER, ino INTEGER, initial INTEGER NOT NULL,
 grants TEXT NOT NULL DEFAULT '[]'
);

CREATE TABLE IF NOT EXISTS specialist_targets (
 instance_id TEXT PRIMARY KEY REFERENCES instances(id),
 change_id TEXT NOT NULL REFERENCES changes(id),
 pin TEXT NOT NULL, resource TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS specialist_resource ON specialist_targets(resource);

-- Absence of a row on a signed Board never implies legacy evidence.
CREATE TABLE IF NOT EXISTS evidence (
    kind TEXT NOT NULL, subject TEXT NOT NULL, version INTEGER NOT NULL,
    tree_sha TEXT, tag BLOB NOT NULL, PRIMARY KEY(kind, subject)
);
