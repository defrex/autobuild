pub mod actor;
pub mod assignments;
pub mod briefing;
pub mod changes;
pub mod chat_agents;
pub mod coordination;
pub mod specialists;

use crate::context::CheckoutBinding;
pub use changes::{BuildCoordination, Change, NewChange, require_single_change_tx};
pub(crate) mod director_migration;
pub use director_migration::load as load_active_config;
pub(crate) mod evidence;
pub mod failover;
pub mod finalize;
pub mod forge;
pub mod health;
pub mod hooks;
pub mod instances;
pub mod lifecycle;
pub mod mechanical_upgrade;
pub mod overrides;
pub mod queries;
pub mod restart;
pub mod role_circuit_breakers;
pub mod schedules;
pub mod settings;
pub(crate) mod terminal;
pub(crate) use settings::read_identity;
pub mod skill_upgrade;

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use chrono::Utc;
use rusqlite::config::DbConfig;
use rusqlite::{Connection, ErrorCode, OptionalExtension, Transaction, TransactionBehavior};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub use actor::{
    EXTERNAL_AGENT_ACTOR, EXTERNAL_AGENT_MARKER, external_agent_name, external_agent_suffix,
    external_mention_target, format_author_code, format_author_plain, is_external_agent_actor,
    normalize_external_actor, validate_external_agent_name,
};

const SCHEMA_SQL: &str = include_str!("schema.sql");

/// Single source of truth for the `tickets` table columns and constraints (used by both
/// fresh DB creation and online migration rebuilds).
const TICKETS_TABLE_COLUMNS_SQL: &str = "\
    id TEXT PRIMARY KEY,\n\
    title TEXT NOT NULL,\n\
    body TEXT NOT NULL DEFAULT '',\n\
    status TEXT NOT NULL CHECK (status IN ('triage', 'icebox', 'ready', 'in_progress', 'done', 'closed')),\n\
    target_branch TEXT NOT NULL,\n\
    labels_json TEXT NOT NULL DEFAULT '[]',\n\
    priority TEXT NOT NULL DEFAULT 'normal' CHECK (priority IN ('urgent', 'high', 'normal', 'low')),\n\
    assignees_json TEXT NOT NULL DEFAULT '[]',\n\
    blocked_by_json TEXT NOT NULL DEFAULT '[]',\n\
    blockers_resolved INTEGER NOT NULL DEFAULT 1,\n\
    unresolved_blockers_json TEXT NOT NULL DEFAULT '[]',\n\
    kind TEXT NOT NULL DEFAULT 'work' CHECK (kind IN ('work', 'node')),\n\
    parent_id TEXT,\n\
    external_url TEXT,\n\
    source TEXT NOT NULL DEFAULT 'local',\n\
    created_at TEXT NOT NULL,\n\
    updated_at TEXT NOT NULL";

/// Canonical `tickets` column order paired with SQL default expressions used when migrating
/// older databases whose `tickets` table is missing additive columns.
const TICKETS_COLUMNS: &[(&str, &str)] = &[
    ("id", "''"),
    ("title", "''"),
    ("body", "''"),
    ("status", "'triage'"),
    ("target_branch", "''"),
    ("labels_json", "'[]'"),
    ("priority", "'normal'"),
    ("assignees_json", "'[]'"),
    ("blocked_by_json", "'[]'"),
    ("blockers_resolved", "1"),
    ("unresolved_blockers_json", "'[]'"),
    ("kind", "'work'"),
    ("parent_id", "NULL"),
    ("external_url", "NULL"),
    ("source", "'local'"),
    ("created_at", "''"),
    ("updated_at", "''"),
];

const TICKETS_REQUIRED_ADDITIVE_COLUMNS: &[&str] = &[
    "labels_json",
    "priority",
    "assignees_json",
    "blocked_by_json",
    "blockers_resolved",
    "unresolved_blockers_json",
    "kind",
    "parent_id",
    "external_url",
    "source",
];

fn tickets_table_ddl(table_name: &str, if_not_exists: bool) -> String {
    let ine = if if_not_exists { "IF NOT EXISTS " } else { "" };
    format!("CREATE TABLE {ine}{table_name} (\n{TICKETS_TABLE_COLUMNS_SQL}\n);")
}

pub const TICKET_STATUSES: &[&str] =
    &["triage", "icebox", "ready", "in_progress", "done", "closed"];
pub const TICKET_PRIORITIES: &[&str] = &["urgent", "high", "normal", "low"];
pub const TICKET_KINDS: &[&str] = &["work", "node"];

pub fn validate_ticket_status(status: &str) -> Result<()> {
    if TICKET_STATUSES.contains(&status) {
        Ok(())
    } else {
        bail!(
            "invalid ticket status `{status}`; expected one of: {}",
            TICKET_STATUSES.join(", ")
        )
    }
}

pub fn validate_ticket_priority(priority: &str) -> Result<()> {
    if TICKET_PRIORITIES.contains(&priority) {
        Ok(())
    } else {
        bail!(
            "invalid ticket priority `{priority}`; expected one of: {}",
            TICKET_PRIORITIES.join(", ")
        )
    }
}

pub fn validate_ticket_kind(kind: &str) -> Result<()> {
    if TICKET_KINDS.contains(&kind) {
        Ok(())
    } else {
        bail!(
            "invalid ticket kind `{kind}`; expected one of: {}",
            TICKET_KINDS.join(", ")
        )
    }
}

/// Trims, rejects blank entries, and deduplicates `values` case-insensitively while preserving
/// first-seen order and casing.
pub fn dedup_case_insensitive(values: &[String], field: &str) -> Result<Vec<String>> {
    let mut out = Vec::with_capacity(values.len());
    let mut seen = HashSet::new();
    for raw in values {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            bail!("{field} entry must not be empty or blank");
        }
        let key = trimmed.to_lowercase();
        if seen.insert(key) {
            out.push(trimmed.to_string());
        }
    }
    Ok(out)
}

/// Unions explicit caller labels with extra default labels (e.g. `[tickets].create_labels`),
/// deduplicating case-insensitively while preserving caller labels and casing first.
pub fn merge_labels_case_insensitive(
    explicit: &[String],
    defaults: &[String],
) -> Result<Vec<String>> {
    let mut combined = Vec::with_capacity(explicit.len() + defaults.len());
    combined.extend_from_slice(explicit);
    combined.extend_from_slice(defaults);
    dedup_case_insensitive(&combined, "label")
}

/// Nullable additive `turn_runs` columns, migrated online with `ALTER TABLE ... ADD COLUMN`.
const TURN_RUN_ADDITIVE_COLUMNS: &[(&str, &str)] = &[
    ("input_tokens", "INTEGER"),
    ("output_tokens", "INTEGER"),
    ("cached_tokens", "INTEGER"),
    ("total_tokens", "INTEGER"),
    ("override_scope", "TEXT"),
    // T-41 (ADR 010): outcome, native session capture, resume linkage, delivery record,
    // supervisor/lease ownership, recorded process identity, and reconciliation holds.
    ("outcome", "TEXT"),
    ("outcome_cause", "TEXT"),
    ("runner_session_id", "TEXT"),
    ("session_source", "TEXT"),
    ("resumed_from_turn_id", "TEXT REFERENCES turn_runs(id)"),
    ("prompt_delivery", "TEXT"),
    ("supervisor_holder", "TEXT"),
    ("lease_holder", "TEXT"),
    ("proc_pgid", "INTEGER"),
    ("proc_starttime", "INTEGER"),
    ("proc_boot_id", "TEXT"),
    ("reconcile_hold", "TEXT"),
    ("reconcile_note", "TEXT"),
    // T-58: versioned JSON launch facts of a reactive Director turn (`DirectorLaunchFacts`).
    ("director_launch", "TEXT"),
    // ADR 009 amendment: effective launch args (JSON array, NULL when empty) and the per-build /
    // per-spawn layers that contributed (`OverrideLayers` JSON, NULL when none).
    ("runner_args", "TEXT"),
    ("override_layers", "TEXT"),
];

/// Nullable additive `builds` columns (T-63 forge PR linkage, `docs/design/forge.md` §3.1).
const BUILD_ADDITIVE_COLUMNS: &[(&str, &str)] = &[
    ("pr_url", "TEXT"),
    ("pr_number", "INTEGER"),
    (
        "pr_state",
        "TEXT CHECK (pr_state IS NULL OR pr_state IN ('draft', 'open', 'merged', 'closed'))",
    ),
    ("pr_head_sha", "TEXT"),
    // JSON `ApprovalContext` recorded when a forge merge is queued (auto-merge / merge
    // queue); moved into the finalization journal by the commit that lands the build.
    ("merge_approval_json", "TEXT"),
];

/// Nullable additive `channels` columns (ADR 027 §4 archiving).
const CHANNEL_ADDITIVE_COLUMNS: &[(&str, &str)] = &[("archived_at", "TEXT")];

/// Nullable additive `wakes` columns (T-41 durable wake ownership).
const WAKE_ADDITIVE_COLUMNS: &[(&str, &str)] = &[(
    "claimed_by_turn_id",
    "TEXT REFERENCES turn_runs(id) ON DELETE SET NULL",
)];

/// Single source of truth for the `specialist_jobs` column list and constraints.
///
/// Lineage constraints are NULL-safe: every operand is an `IS` / `IS NOT NULL` boolean, so each
/// `CHECK` branch yields 0 or 1 and never NULL (which SQLite would accept).
const SPECIALIST_JOBS_TABLE_COLUMNS_SQL: &str = "    id TEXT PRIMARY KEY,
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
    spawn_override TEXT,
    instance_id TEXT REFERENCES instances(id),
    change_id TEXT REFERENCES changes(id),
    launch_home TEXT,
    CHECK ((retry_mode IS NULL) IS (retry_of_job_id IS NULL)),
    CHECK (CASE WHEN retry_mode IS 'resume'
                THEN retry_of_job_id IS NOT NULL
                 AND resume_of_job_id IS NOT NULL
                 AND resume_of_job_id IS retry_of_job_id
                ELSE resume_of_job_id IS NULL END)";

/// `(column, legacy-copy expression)` pairs used by the `specialist_jobs` rebuild. Columns missing
/// from a legacy table copy the default expression instead.
const SPECIALIST_JOBS_COLUMNS: &[(&str, &str)] = &[
    ("id", "id"),
    ("build_id", "build_id"),
    ("role", "role"),
    ("thread_id", "NULL"),
    ("prompt", "''"),
    ("write_access", "0"),
    ("status", "status"),
    ("exit_code", "NULL"),
    ("transcript_path", "NULL"),
    ("result_summary", "NULL"),
    ("created_at", "''"),
    ("started_at", "NULL"),
    ("ended_at", "NULL"),
    ("turn_id", "NULL"),
    ("retry_of_job_id", "NULL"),
    ("retry_mode", "NULL"),
    ("resume_of_job_id", "NULL"),
    ("assignment_updated", "0"),
    ("spawn_override", "NULL"),
    ("instance_id", "NULL"),
    ("change_id", "NULL"),
    ("launch_home", "NULL"),
];

/// Nullable additive `specialist_jobs` columns, added with `ALTER TABLE ... ADD COLUMN` after the
/// legacy rebuild step (never part of [`SPECIALIST_JOBS_REQUIRED_COLUMNS`], so they never force a
/// rebuild).
const SPECIALIST_JOB_ADDITIVE_COLUMNS: &[(&str, &str)] = &[
    // ADR 009 amendment: JSON `PartialRunnerOverride` requested by `ab spawn`.
    ("spawn_override", "TEXT"),
];

const SPECIALIST_JOBS_REQUIRED_COLUMNS: &[&str] = &[
    "turn_id",
    "retry_of_job_id",
    "retry_mode",
    "resume_of_job_id",
    "assignment_updated",
];

fn specialist_jobs_table_ddl(table_name: &str, if_not_exists: bool) -> String {
    let clause = if if_not_exists { "IF NOT EXISTS " } else { "" };
    format!("CREATE TABLE {clause}{table_name} (\n    {SPECIALIST_JOBS_TABLE_COLUMNS_SQL}\n);")
}

/// Indexes created after every migration step, because legacy tables may lack their columns.
const POST_MIGRATION_INDEXES: &[(&str, &str)] = &[
    (
        "idx_specialist_jobs_status",
        "CREATE INDEX IF NOT EXISTS idx_specialist_jobs_status ON specialist_jobs(status, created_at)",
    ),
    (
        "idx_specialist_jobs_build_role_status",
        "CREATE INDEX IF NOT EXISTS idx_specialist_jobs_build_role_status ON specialist_jobs(build_id, role, status)",
    ),
    (
        "idx_specialist_jobs_retry_of",
        "CREATE UNIQUE INDEX IF NOT EXISTS idx_specialist_jobs_retry_of ON specialist_jobs(retry_of_job_id) WHERE retry_of_job_id IS NOT NULL",
    ),
    (
        "idx_specialist_jobs_turn",
        "CREATE UNIQUE INDEX IF NOT EXISTS idx_specialist_jobs_turn ON specialist_jobs(turn_id) WHERE turn_id IS NOT NULL",
    ),
    (
        "idx_wakes_claimed_turn",
        "CREATE INDEX IF NOT EXISTS idx_wakes_claimed_turn ON wakes(claimed_by_turn_id) WHERE claimed_by_turn_id IS NOT NULL",
    ),
    (
        "idx_turn_runs_open",
        "CREATE INDEX IF NOT EXISTS idx_turn_runs_open ON turn_runs(ended_at) WHERE ended_at IS NULL",
    ),
    (
        "idx_channels_build",
        "CREATE INDEX IF NOT EXISTS idx_channels_build ON channels(build_id)",
    ),
    (
        "idx_build_finalizations_incomplete",
        "CREATE INDEX IF NOT EXISTS idx_build_finalizations_incomplete ON build_finalizations(completed_at)",
    ),
];

/// Single source of truth for the `runner_overrides` table (ADR 009), shared by fresh creation
/// and the transactional rebuild of intermediate development tables lacking the pending-failover
/// columns. A row is **pending** (`activated_at IS NULL`) only for a system Director failover
/// override that has not launched yet; pending rows carry a snapshotted `pending_ttl_seconds` and
/// no `expires_at` until the first fallback launch activates them.
const RUNNER_OVERRIDES_TABLE_COLUMNS_SQL: &str = "\
    scope TEXT PRIMARY KEY,\n\
    runner TEXT NOT NULL,\n\
    model TEXT,\n\
    args_json TEXT,\n\
    expires_at TEXT,\n\
    set_by TEXT NOT NULL,\n\
    reason TEXT NOT NULL DEFAULT '',\n\
    created_at TEXT NOT NULL,\n\
    source_turn_id TEXT,\n\
    activated_at TEXT,\n\
    pending_ttl_seconds INTEGER,\n\
    CHECK (activated_at IS NOT NULL\n\
           OR (set_by = 'system' AND pending_ttl_seconds IS NOT NULL AND expires_at IS NULL))";

/// Canonical `runner_overrides` column order paired with SQL expressions used when copying rows
/// from an intermediate table that lacks some columns. Legacy rows are activated at creation.
const RUNNER_OVERRIDES_COLUMNS: &[(&str, &str)] = &[
    ("scope", "''"),
    ("runner", "''"),
    ("model", "NULL"),
    ("args_json", "NULL"),
    ("expires_at", "NULL"),
    ("set_by", "'user'"),
    ("reason", "''"),
    ("created_at", "''"),
    ("source_turn_id", "NULL"),
    ("activated_at", "created_at"),
    ("pending_ttl_seconds", "NULL"),
];

const RUNNER_OVERRIDES_REQUIRED_COLUMNS: &[&str] = &["activated_at", "pending_ttl_seconds"];

fn runner_overrides_table_ddl(table_name: &str, if_not_exists: bool) -> String {
    let ine = if if_not_exists { "IF NOT EXISTS " } else { "" };
    format!("CREATE TABLE {ine}{table_name} (\n{RUNNER_OVERRIDES_TABLE_COLUMNS_SQL}\n);")
}

pub const REPO_CHANNELS: &[&str] = &["general", "intake", "merges", "escalations"];

/// Percent-encodes the characters that are special in an SQLite `file:` URI path.
fn escape_uri_path(path: &str) -> String {
    let mut out = String::with_capacity(path.len());
    for c in path.chars() {
        match c {
            '%' => out.push_str("%25"),
            '?' => out.push_str("%3f"),
            '#' => out.push_str("%23"),
            c => out.push(c),
        }
    }
    out
}

/// An absolute drive path with forward slashes (`C:/...`).
fn is_drive_absolute(path: &str) -> bool {
    let b = path.as_bytes();
    b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && b[2] == b'/'
}

/// The SQLite `file:` URI (without a query) for the database at `path`.
///
/// Off Windows the path is used as is, percent-encoded. On Windows (`windows`), SQLite's
/// documented absolute form is `file:///C:/...` (sqlite.org/uri.html): the `\\?\` verbatim prefix
/// `canonicalize` adds is stripped, backslashes become slashes, and a UNC path gets an empty
/// authority (`file:////srv/share/...`). Other `\\?\` device paths are only percent-encoded.
pub fn sqlite_file_uri(path: &str, windows: bool) -> String {
    if !windows {
        return format!("file:{}", escape_uri_path(path));
    }
    let stripped = if let Some(rest) = path.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else if let Some(rest) = path.strip_prefix(r"\\?\") {
        if !is_drive_absolute(&rest.replace('\\', "/")) {
            return format!("file:{}", escape_uri_path(path));
        }
        rest.to_string()
    } else {
        path.to_string()
    };
    let slashed = escape_uri_path(&stripped.replace('\\', "/"));
    if is_drive_absolute(&slashed) {
        format!("file:///{slashed}")
    } else if slashed.starts_with("//") {
        format!("file://{slashed}")
    } else {
        format!("file:{slashed}")
    }
}

/// Opens `db` through a read-only connection that never migrates or writes.
///
/// A WAL-mode database with no `-wal` file (no live writer, fully checkpointed) is opened
/// `immutable=1`, which creates no `-wal` / `-shm` side files. Otherwise (`ab up` running, or a
/// crash left a WAL) it is opened read-only against the existing side files. The caller probes
/// `db` first (it must be a regular file, never a link).
pub fn open_read_only(db: &Path) -> rusqlite::Result<Connection> {
    use rusqlite::OpenFlags;
    let wal = PathBuf::from(format!("{}-wal", db.display()));
    let conn = if wal.exists() {
        Connection::open_with_flags(
            db,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?
    } else {
        Connection::open_with_flags(
            format!(
                "{}?immutable=1",
                sqlite_file_uri(&db.to_string_lossy(), cfg!(windows))
            ),
            OpenFlags::SQLITE_OPEN_READ_ONLY
                | OpenFlags::SQLITE_OPEN_URI
                | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?
    };
    conn.busy_timeout(Duration::from_millis(1000))?;
    conn.pragma_update(None, "query_only", true)?;
    Ok(conn)
}

/// Reads the raw `supervisor` lease row from `db` without writing anything ([`open_read_only`]).
/// A database without a `leases` table (never initialized) has no lease. Does not probe `db`:
/// callers check that it is a regular file first.
pub fn read_supervisor_lease(db: &Path) -> Result<Option<Lease>> {
    let conn =
        open_read_only(db).with_context(|| format!("failed to open {} read-only", db.display()))?;
    let has_table: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'leases')",
            [],
            |r| r.get(0),
        )
        .with_context(|| format!("failed to read {}", db.display()))?;
    if !has_table {
        return Ok(None);
    }
    conn.query_row(
        "SELECT resource, holder, expires_at, acquired_at FROM leases WHERE resource = ?1",
        [lifecycle::SUPERVISOR_LEASE],
        |row| {
            Ok(Lease {
                resource: row.get(0)?,
                holder: row.get(1)?,
                expires_at: row.get(2)?,
                acquired_at: row.get(3)?,
            })
        },
    )
    .optional()
    .with_context(|| format!("failed to read the supervisor lease from {}", db.display()))
}

#[derive(Debug)]
pub struct Board {
    path: PathBuf,
    conn: Connection,
}

impl Board {
    pub fn open(db_path: &Path) -> Result<Self> {
        Self::open_with(db_path, &OpenOptions::default())
    }

    /// [`Board::open`] with an explicit busy policy and WAL retry budget (runtime.md §1 "Command
    /// hooks", bounded hook connections). The busy policy is installed immediately after
    /// `Connection::open`, which takes no lock, and before the first PRAGMA, so no step of the open
    /// can wait on another connection outside the policy. [`OpenOptions::default`] reproduces
    /// [`Board::open`] exactly (5 s busy timeout, 40 x 25 ms WAL retries).
    pub fn open_with(db_path: &Path, opts: &OpenOptions<'_>) -> Result<Self> {
        if let Some(parent) = db_path.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("failed to create {}", parent.display()))?;
        }
        let conn = Connection::open(db_path)
            .with_context(|| format!("failed to open board db at {}", db_path.display()))?;
        Self::configure_connection(db_path, conn, opts, None)
    }

    /// A live Board must already exist and match the selected setup before
    /// changing journal mode, migrating or seeding any channel.
    pub(crate) fn open_bound(identity: &crate::context::Identity) -> Result<Self> {
        let db = identity.db();
        let conn = Connection::open_with_flags(
            &db,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE | rusqlite::OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )?;
        Self::configure_connection(&db, conn, &OpenOptions::default(), Some(identity))
    }

    fn configure_connection(
        db_path: &Path,
        conn: Connection,
        opts: &OpenOptions<'_>,
        identity: Option<&crate::context::Identity>,
    ) -> Result<Self> {
        opts.observe(OpenStep::Opened);
        instances::register(&conn)?;
        if opts.no_checkpoint_on_close {
            // Set before anything can fail, so dropping the connection on a failed
            // initialization never runs a checkpoint either.
            conn.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)?;
        }
        match opts.busy {
            BusyPolicy::Timeout(d) => conn.busy_timeout(d)?,
            BusyPolicy::Handler(f) => conn.busy_handler(Some(f))?,
        }
        opts.observe(OpenStep::BusyPolicyInstalled);
        if let Some(identity) = identity {
            anyhow::ensure!(
                read_identity(&conn)?.as_ref() == Some(identity),
                "Board identity changed at open"
            );
        }
        opts.observe(OpenStep::Pragma("journal_mode"));
        enable_wal_with_retry(&conn, &opts.wal_retry)?;
        opts.observe(OpenStep::Pragma("foreign_keys"));
        conn.pragma_update(None, "foreign_keys", "ON")?;
        opts.observe(OpenStep::Pragma("synchronous"));
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        Ok(Self {
            path: db_path.to_path_buf(),
            conn,
        })
    }

    pub fn open_and_init(db_path: &Path) -> Result<Self> {
        Self::open_and_init_with_roster(db_path, false)
    }

    pub fn open_and_init_with_roster(db_path: &Path, explicit: bool) -> Result<Self> {
        Self::open_with_checkouts(db_path, explicit, &[])
    }

    pub(crate) fn init_profile(db_path: &Path, bindings: &[CheckoutBinding]) -> Result<Self> {
        let mut board = Self::open(db_path)?;
        board.migrate_context(false, bindings, true)?;
        board.seed_default_channels()?;
        Ok(board)
    }
    pub(crate) fn open_for_root(db_path: &Path, explicit: bool, root: &Path) -> Result<Self> {
        let mut board = Self::open(db_path)?;
        // Do not spawn Git on every tick of an already upgraded Board.
        let bindings = if Self::table_columns(&board.conn, "builds")?.contains("worktree_path") {
            CheckoutBinding::new(root).ok()
        } else {
            None
        };
        board.migrate_as(explicit, bindings.as_slice())?;
        board.seed_default_channels()?;
        Ok(board)
    }
    pub fn open_with_checkouts(
        db_path: &Path,
        explicit: bool,
        bindings: &[CheckoutBinding],
    ) -> Result<Self> {
        let mut board = Self::open(db_path)?;
        board.migrate_as(explicit, bindings)?;
        board.seed_default_channels()?;
        Ok(board)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn conn(&self) -> &Connection {
        &self.conn
    }

    pub fn write_tx(&mut self) -> Result<Transaction<'_>> {
        self.conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .context("failed to begin immediate SQLite transaction")
    }

    pub fn migrate(&mut self) -> Result<()> {
        self.migrate_as(false, &[])
    }
    pub(crate) fn migrate_as(
        &mut self,
        explicit: bool,
        bindings: &[CheckoutBinding],
    ) -> Result<()> {
        self.migrate_context(explicit, bindings, false)
    }
    pub(crate) fn migrate_context(
        &mut self,
        explicit: bool,
        bindings: &[CheckoutBinding],
        profile: bool,
    ) -> Result<()> {
        if Self::schema_is_current(&self.conn)? {
            return Ok(());
        }
        // `PRAGMA foreign_keys` is a no-op inside an active transaction, so toggle it outside
        // `BEGIN IMMEDIATE` and unconditionally restore `ON` before returning.
        self.conn.pragma_update(None, "foreign_keys", "OFF")?;
        let res = self.migrate_inner(explicit, bindings, profile);
        let fk_res = self.conn.pragma_update(None, "foreign_keys", "ON");
        res?;
        fk_res?;
        Ok(())
    }

    fn migrate_inner(
        &mut self,
        explicit: bool,
        bindings: &[CheckoutBinding],
        profile: bool,
    ) -> Result<()> {
        let now = now_rfc3339();
        let tx = self.write_tx()?;
        if Self::schema_is_current(&tx)? {
            return Ok(());
        }
        let fresh = Self::table_columns(&tx, "builds")?.is_empty();
        let unsigned = Self::table_columns(&tx, "evidence")?.is_empty();
        anyhow::ensure!(!unsigned || !tx.prepare("SELECT 1 FROM sqlite_schema WHERE type='trigger' AND sql LIKE '%ab_change_writer_v6%'")?.exists([])?, "missing evidence schema");
        let converted = Self::table_columns(&tx, "instances")?.contains("id");
        let cols = Self::table_columns(&tx, "builds")?;
        let missing_owner = !cols.contains("project_lead_instance_id");
        let legacy = cols.contains("worktree_path");
        let changed = !Self::table_columns(&tx, "changes")?.is_empty();
        anyhow::ensure!(
            if fresh { !changed } else { legacy != changed },
            "mixed Board schema"
        );
        instances::check_owner(&tx)?;
        if legacy {
            for table in [
                "verify_receipts",
                "build_finalizations",
                "forge_events_seen",
            ] {
                anyhow::ensure!(
                    !Self::table_columns(&tx, table)?.contains("change_id"),
                    "mixed Board schema"
                );
            }
        }
        changes::drop_legacy_triggers(&tx)?;
        // Event triggers reference `builds`, `tickets` and `channels`: drop them first and
        // recreate them last, so every rebuild below runs with no trigger referencing the rebuilt
        // table. One immediate transaction, so no other connection's write lands in between.
        hooks::drop_event_triggers_tx(&tx)?;
        let channels_sql: Option<String> = tx
            .query_row(
                "SELECT sql FROM sqlite_master WHERE name = 'channels' AND type = 'table'",
                [],
                |r| r.get(0),
            )
            .optional()?;
        // Rebuild `channels` when its `kind` CHECK lacks any current kind (`custom`, ADR 024;
        // `dm`, ADR 025) or it lacks the `peer` column. The copy names its columns so `peer`
        // stays NULL on every existing row.
        if let Some(sql) = channels_sql
            && (!sql.contains("'custom'")
                || !sql.contains("'dm'")
                || !Self::table_columns(&tx, "channels")?.contains("peer"))
        {
            tx.execute_batch("DROP TABLE IF EXISTS channels_new;
                CREATE TABLE channels_new (id TEXT PRIMARY KEY, kind TEXT NOT NULL CHECK (kind IN ('repo', 'build', 'custom', 'dm')), build_id TEXT REFERENCES builds(id) ON DELETE CASCADE, peer TEXT, pinned_summary TEXT, created_at TEXT NOT NULL, archived_at TEXT);
                INSERT INTO channels_new (id, kind, build_id, pinned_summary, created_at) SELECT id, kind, build_id, pinned_summary, created_at FROM channels;
                DROP TABLE channels; ALTER TABLE channels_new RENAME TO channels;")?;
        }
        // Detect whether `ticket_intake_announcements` is being added for the first time
        // BEFORE `SCHEMA_SQL` creates it so pre-upgrade ready tickets can be backfilled once.
        let announcements_table_missing: bool = !tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'ticket_intake_announcements')",
            [],
            |r| r.get(0),
        )?;
        tx.execute_batch(&tickets_table_ddl("tickets", true))
            .context("failed to ensure tickets table")?;
        tx.execute_batch(SCHEMA_SQL)
            .context("failed to apply Board SQLite schema")?;
        tx.execute_batch(&specialist_jobs_table_ddl("specialist_jobs", true))
            .context("failed to ensure specialist_jobs table")?;
        if Self::tickets_needs_migration(&tx)? {
            Self::rebuild_tickets_table_tx(&tx)?;
        }
        tx.execute(
            "CREATE INDEX IF NOT EXISTS idx_tickets_parent_id ON tickets(parent_id)",
            [],
        )
        .context("failed to create idx_tickets_parent_id")?;
        if announcements_table_missing {
            // Backfill unblocked, unleased `ready` tickets so upgrading from a pre-T-24 DB
            // never re-announces already-ready tickets on edits or initial snapshots, while
            // leaving blocked or actively leased tickets unbackfilled so later unblocking
            // still announces once.
            tx.execute(
                "INSERT OR IGNORE INTO ticket_intake_announcements (ticket_id, announced_at)
                 SELECT id, COALESCE(NULLIF(updated_at, ''), ?1)
                 FROM tickets
                 WHERE status = 'ready'
                   AND blockers_resolved = 1
                   AND NOT EXISTS (
                       SELECT 1 FROM leases
                       WHERE resource = 'ticket:' || tickets.id
                         AND expires_at > ?1
                   )",
                rusqlite::params![now],
            )
            .context("failed to backfill ticket_intake_announcements")?;
        }
        let missing = Self::missing_turn_run_columns(&tx)?;
        for (col, decl) in missing {
            tx.execute(
                &format!("ALTER TABLE turn_runs ADD COLUMN {col} {decl}"),
                [],
            )
            .with_context(|| format!("failed to add column `{col}` to turn_runs"))?;
        }
        tx.execute_batch(&runner_overrides_table_ddl("runner_overrides", true))
            .context("failed to ensure runner_overrides table")?;
        if Self::runner_overrides_needs_rebuild(&tx)? {
            Self::rebuild_runner_overrides_table_tx(&tx)?;
        }
        for (col, decl) in
            Self::missing_additive_columns(&tx, "channels", CHANNEL_ADDITIVE_COLUMNS)?
        {
            tx.execute(&format!("ALTER TABLE channels ADD COLUMN {col} {decl}"), [])
                .with_context(|| format!("failed to add column `{col}` to channels"))?;
        }
        if legacy {
            for (col, decl) in
                Self::missing_additive_columns(&tx, "builds", BUILD_ADDITIVE_COLUMNS)?
            {
                tx.execute(&format!("ALTER TABLE builds ADD COLUMN {col} {decl}"), [])
                    .with_context(|| format!("failed to add column `{col}` to builds"))?;
            }
        }
        for (col, decl) in Self::missing_additive_columns(&tx, "wakes", WAKE_ADDITIVE_COLUMNS)? {
            tx.execute(&format!("ALTER TABLE wakes ADD COLUMN {col} {decl}"), [])
                .with_context(|| format!("failed to add column `{col}` to wakes"))?;
        }
        if Self::specialist_jobs_needs_rebuild(&tx)? {
            Self::rebuild_specialist_jobs_table_tx(&tx)?;
        }
        for (col, decl) in
            Self::missing_additive_columns(&tx, "specialist_jobs", SPECIALIST_JOB_ADDITIVE_COLUMNS)?
        {
            tx.execute(
                &format!("ALTER TABLE specialist_jobs ADD COLUMN {col} {decl}"),
                [],
            )
            .with_context(|| format!("failed to add column `{col}` to specialist_jobs"))?;
        }
        if legacy {
            changes::convert(&tx, bindings)?;
        } else {
            tx.execute_batch(include_str!("changes.sql"))?;
        }
        changes::backfill_origins(&tx)?;
        for (name, sql) in POST_MIGRATION_INDEXES {
            tx.execute(sql, [])
                .with_context(|| format!("failed to create index `{name}`"))?;
        }
        if !Self::table_columns(&tx, "tickets")?.contains("source_id") {
            tx.execute_batch(
                "ALTER TABLE tickets ADD COLUMN source_id TEXT;
 ALTER TABLE tickets ADD COLUMN canonical_id TEXT;
 UPDATE tickets SET canonical_id=id,source_id=CASE WHEN source='local' THEN 'local:board' END;",
            )?;
        }
        if !Self::table_columns(&tx, "builds")?.contains("completion_mode") {
            tx.execute_batch("ALTER TABLE builds ADD COLUMN completion_mode TEXT NOT NULL DEFAULT 'automatic' CHECK(completion_mode IN ('automatic','explicit'));
                UPDATE builds SET completion_mode='explicit' WHERE (SELECT count(*) FROM changes WHERE build_id=builds.id)!=1;")?;
        }
        tx.execute_batch(include_str!("coordination.sql"))?;
        let inconsistent = tx
            .prepare(
                "SELECT 1 FROM channels c LEFT JOIN build_channels bc
 ON bc.build_id=c.build_id AND bc.channel_id=c.id
 WHERE c.kind='build' AND bc.build_id IS NULL
 UNION ALL SELECT 1 FROM build_channels bc JOIN channels c ON c.id=bc.channel_id
 JOIN builds b ON b.id=bc.build_id JOIN builds current ON current.id=c.build_id
 WHERE c.kind!='build' OR b.ticket_id IS NOT current.ticket_id
 UNION ALL SELECT 1 FROM ticket_channels tc JOIN channels c ON c.id=tc.channel_id
 JOIN builds b ON b.id=c.build_id WHERE tc.ticket_id IS NOT b.ticket_id",
            )?
            .exists([])?;
        anyhow::ensure!(!inconsistent, "inconsistent build channel");
        // Last: the event journal (tables, index, triggers).
        instances::migrate(
            &tx,
            !profile && !converted && (!fresh || !explicit),
            missing_owner,
            profile,
        )?;
        hooks::create_event_log_tx(&tx)?;
        if unsigned {
            evidence::initialize(&tx)?;
        }
        instances::guards(&tx)?;
        anyhow::ensure!(
            Self::schema_is_current(&tx)?,
            "incomplete or mixed Board schema"
        );
        tx.commit()?;
        Ok(())
    }

    /// Rebuilds an intermediate-development `runner_overrides` table that predates the
    /// pending-failover columns so the table CHECK constraint is installed. Copied legacy rows are
    /// activated at their `created_at` (backfill happens only here, never on a current table).
    fn rebuild_runner_overrides_table_tx(tx: &Transaction<'_>) -> Result<()> {
        tx.execute("DROP TABLE IF EXISTS runner_overrides_new", [])
            .context("failed to drop stale runner_overrides_new table")?;
        tx.execute_batch(&runner_overrides_table_ddl("runner_overrides_new", false))
            .context("failed to create runner_overrides_new table")?;
        let existing = Self::table_columns(tx, "runner_overrides")?;
        let col_names: Vec<&str> = RUNNER_OVERRIDES_COLUMNS.iter().map(|(c, _)| *c).collect();
        let select_exprs: Vec<String> = RUNNER_OVERRIDES_COLUMNS
            .iter()
            .map(
                |(col, default_expr)| match (*col, existing.contains(*col)) {
                    ("activated_at", true) => "COALESCE(activated_at, created_at)".to_string(),
                    (c, true) => c.to_string(),
                    (_, false) => default_expr.to_string(),
                },
            )
            .collect();
        tx.execute(
            &format!(
                "INSERT INTO runner_overrides_new ({}) SELECT {} FROM runner_overrides",
                col_names.join(", "),
                select_exprs.join(", ")
            ),
            [],
        )
        .context("failed to copy rows into runner_overrides_new")?;
        tx.execute("DROP TABLE runner_overrides", [])
            .context("failed to drop legacy runner_overrides table")?;
        tx.execute(
            "ALTER TABLE runner_overrides_new RENAME TO runner_overrides",
            [],
        )
        .context("failed to rename runner_overrides_new to runner_overrides")?;
        Ok(())
    }

    fn runner_overrides_needs_rebuild(conn: &Connection) -> Result<bool> {
        let existing = Self::table_columns(conn, "runner_overrides")?;
        if existing.is_empty() {
            return Ok(false);
        }
        Ok(RUNNER_OVERRIDES_REQUIRED_COLUMNS
            .iter()
            .any(|c| !existing.contains(*c)))
    }

    /// Rebuilds `specialist_jobs` to add the `interrupted` status and the T-41 lineage columns.
    ///
    /// Copies rows into `specialist_jobs_new` (whose self-references already target
    /// `specialist_jobs`), drops the legacy table and renames the new one. The legacy table is never
    /// renamed away, so no other table's foreign-key DDL is rewritten. Runs with `foreign_keys`
    /// OFF (toggled by [`Board::migrate`] outside the transaction) and checks foreign keys before
    /// returning so the caller's commit never persists a dangling reference.
    fn rebuild_specialist_jobs_table_tx(tx: &Transaction<'_>) -> Result<()> {
        tx.execute("DROP TABLE IF EXISTS specialist_jobs_new", [])
            .context("failed to drop stale specialist_jobs_new table")?;
        tx.execute_batch(&specialist_jobs_table_ddl("specialist_jobs_new", false))
            .context("failed to create specialist_jobs_new table")?;
        let existing = Self::table_columns(tx, "specialist_jobs")?;
        let col_names: Vec<&str> = SPECIALIST_JOBS_COLUMNS.iter().map(|(c, _)| *c).collect();
        let select_exprs: Vec<&str> = SPECIALIST_JOBS_COLUMNS
            .iter()
            .map(|(col, default_expr)| {
                if existing.contains(*col) {
                    *col
                } else {
                    *default_expr
                }
            })
            .collect();
        let copy_sql = format!(
            "INSERT INTO specialist_jobs_new ({}) SELECT {} FROM specialist_jobs",
            col_names.join(", "),
            select_exprs.join(", ")
        );
        tx.execute(&copy_sql, [])
            .context("failed to copy rows into specialist_jobs_new")?;
        tx.execute("DROP TABLE specialist_jobs", [])
            .context("failed to drop legacy specialist_jobs table")?;
        tx.execute(
            "ALTER TABLE specialist_jobs_new RENAME TO specialist_jobs",
            [],
        )
        .context("failed to rename specialist_jobs_new to specialist_jobs")?;
        let mut fk_stmt = tx.prepare("PRAGMA foreign_key_check(specialist_jobs)")?;
        let violations: Vec<(String, i64, String, i64)> = fk_stmt
            .query_map([], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        drop(fk_stmt);
        if !violations.is_empty() {
            bail!(
                "specialist_jobs migration failed PRAGMA foreign_key_check(specialist_jobs): {} violation(s) ({violations:?})",
                violations.len()
            );
        }
        Ok(())
    }

    fn specialist_jobs_needs_rebuild(conn: &Connection) -> Result<bool> {
        let ddl: Option<String> = conn
            .query_row(
                "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'specialist_jobs'",
                [],
                |r| r.get(0),
            )
            .optional()?;
        let Some(ddl) = ddl else {
            return Ok(false);
        };
        if !ddl.contains("'interrupted'") || !ddl.contains("'fresh_continuation'") {
            return Ok(true);
        }
        let existing = Self::table_columns(conn, "specialist_jobs")?;
        Ok(SPECIALIST_JOBS_REQUIRED_COLUMNS
            .iter()
            .any(|col| !existing.contains(*col)))
    }

    fn table_columns(conn: &Connection, table: &str) -> Result<HashSet<String>> {
        let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
        let cols = stmt
            .query_map([], |row| row.get::<_, String>(1))?
            .collect::<rusqlite::Result<HashSet<_>>>()?;
        Ok(cols)
    }

    fn missing_additive_columns(
        conn: &Connection,
        table: &str,
        columns: &[(&'static str, &'static str)],
    ) -> Result<Vec<(&'static str, &'static str)>> {
        let existing = Self::table_columns(conn, table)?;
        Ok(columns
            .iter()
            .copied()
            .filter(|(col, _)| !existing.contains(*col))
            .collect())
    }

    fn rebuild_tickets_table_tx(tx: &Transaction<'_>) -> Result<()> {
        tx.execute("DROP TABLE IF EXISTS tickets_new", [])
            .context("failed to drop stale tickets_new table")?;
        tx.execute_batch(&tickets_table_ddl("tickets_new", false))
            .context("failed to create tickets_new table")?;

        let mut stmt = tx.prepare("PRAGMA table_info(tickets)")?;
        let existing_cols: HashSet<String> = stmt
            .query_map([], |row| row.get::<_, String>(1))?
            .collect::<rusqlite::Result<HashSet<_>>>()?;
        drop(stmt);

        let col_names: Vec<&str> = TICKETS_COLUMNS.iter().map(|(c, _)| *c).collect();
        let select_exprs: Vec<&str> = TICKETS_COLUMNS
            .iter()
            .map(|(col, default_expr)| {
                if existing_cols.contains(*col) {
                    *col
                } else {
                    *default_expr
                }
            })
            .collect();

        let copy_sql = format!(
            "INSERT INTO tickets_new ({}) SELECT {} FROM tickets",
            col_names.join(", "),
            select_exprs.join(", ")
        );
        tx.execute(&copy_sql, [])
            .context("failed to copy rows into tickets_new")?;
        // Never rename `tickets -> tickets_old`: under SQLite >= 3.26, renaming a referenced
        // parent table rewrites `builds`'s `REFERENCES tickets(id)` DDL to `tickets_old`.
        tx.execute("DROP TABLE tickets", [])
            .context("failed to drop legacy tickets table")?;
        tx.execute("ALTER TABLE tickets_new RENAME TO tickets", [])
            .context("failed to rename tickets_new to tickets")?;

        for fk_table in ["builds", "ticket_intake_announcements"] {
            let mut fk_stmt = tx.prepare(&format!("PRAGMA foreign_key_check({fk_table})"))?;
            let violations: Vec<(String, i64, String, i64)> = fk_stmt
                .query_map([], |row| {
                    Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            drop(fk_stmt);
            if !violations.is_empty() {
                bail!(
                    "tickets migration failed PRAGMA foreign_key_check({fk_table}): {} violation(s) ({violations:?})",
                    violations.len()
                );
            }
        }
        Ok(())
    }

    fn tickets_needs_migration(conn: &Connection) -> Result<bool> {
        let ddl: Option<String> = conn
            .query_row(
                "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'tickets'",
                [],
                |r| r.get(0),
            )
            .optional()?;
        let Some(ddl) = ddl else {
            return Ok(false);
        };
        if !ddl.contains("'icebox'") {
            return Ok(true);
        }
        let mut stmt = conn.prepare("PRAGMA table_info(tickets)")?;
        let existing: HashSet<String> = stmt
            .query_map([], |row| row.get::<_, String>(1))?
            .collect::<rusqlite::Result<HashSet<_>>>()?;
        Ok(TICKETS_REQUIRED_ADDITIVE_COLUMNS
            .iter()
            .any(|col| !existing.contains(*col)))
    }

    fn schema_is_current(conn: &Connection) -> Result<bool> {
        let coordination = "SELECT count(*) FROM sqlite_schema WHERE name IN (
 'ticket_identity','active_ticket_claim','ticket_identity_fixed',
 'guard_ticket_channels_INSERT','guard_build_channels_INSERT') HAVING count(*)=5";
        let tickets = Self::table_columns(conn, "tickets")?;
        if !tickets.contains("source_id")
            || !tickets.contains("canonical_id")
            || !conn.prepare(coordination)?.exists([])?
            || !Self::table_columns(conn, "ticket_channels")?.contains("ticket_id")
            || !Self::table_columns(conn, "build_channels")?.contains("channel_id")
        {
            return Ok(false);
        }
        let ownership_triggers = "
            SELECT count(*) FROM sqlite_schema WHERE type='trigger' AND (
                name IN ('owner_insert','owner_update','bind_reconcile_turn')
                OR (name IN ('guard_builds_INSERT','specialist_migration_fence') AND sql LIKE '%ab_change_writer_v6%')
            ) HAVING count(*)=5";
        if !instances::schema_current(conn)?
            || !Self::table_columns(conn, "specialist_jobs")?.contains("change_id")
            || !Self::table_columns(conn, "wakes")?.contains("specialist_job_id")
            || !conn
                .prepare("SELECT count(*) FROM sqlite_schema WHERE name IN ('instance_job_fixed','specialist_targets','instance_target_fixed','wake_specialist') HAVING count(*)=4")?
                .exists([])?
            || !Self::table_columns(conn, "build_terminals")?.contains("completed_at")
            || !Self::table_columns(conn, "terminal_cleanup")?.contains("result")
            || !Self::table_columns(conn, "change_pins")?.contains("pin")
            || !Self::table_columns(conn, "evidence")?.contains("tag")
            || !Self::table_columns(conn, "builds")?.contains("project_lead_instance_id")
            || !Self::table_columns(conn, "messages")?.contains("destination_instance_id")
            || !Self::table_columns(conn, "board_routing")?.contains("explicit")
            || !Self::table_columns(conn, "actor_cursors")?.contains("actor_instance_id")
            || !conn.prepare(ownership_triggers)?.exists([])?
        {
            return Ok(false);
        }
        let breaker_cols = Self::table_columns(conn, "role_circuit_breakers")?;
        if [
            "role",
            "paused",
            "paused_at",
            "reason",
            "turns_in_window",
            "window_floor_at",
            "resumed_by",
            "resumed_at",
            "updated_at",
        ]
        .iter()
        .any(|c| !breaker_cols.iter().any(|v| v == c))
        {
            return Ok(false);
        }
        let cols = Self::table_columns(conn, "schedule_state")?;
        if [
            "name",
            "config_fingerprint",
            "next_fire_at",
            "last_fired_at",
            "last_message_id",
            "fire_count",
            "updated_at",
        ]
        .iter()
        .any(|c| !cols.iter().any(|v| v == c))
        {
            return Ok(false);
        }
        let channels_current: bool = conn.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name = 'channels' AND sql LIKE '%''custom''%' AND sql LIKE '%''dm''%')", [], |r| r.get(0))?;
        if !channels_current || !Self::table_columns(conn, "channels")?.contains("peer") {
            return Ok(false);
        }
        if !Self::missing_additive_columns(conn, "channels", CHANNEL_ADDITIVE_COLUMNS)?.is_empty() {
            return Ok(false);
        }
        let has_chat_agents: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'chat_agents')",
            [],
            |r| r.get(0),
        )?;
        if !has_chat_agents {
            return Ok(false);
        }
        let has_core_schema: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'counters')
                AND EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'ticket_intake_announcements')
                AND EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'index' AND name = 'idx_turn_runs_started')
                AND EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'index' AND name = 'idx_tickets_parent_id')",
            [],
            |r| r.get(0),
        )?;
        if !has_core_schema {
            return Ok(false);
        }
        if !Self::missing_turn_run_columns(conn)?.is_empty() {
            return Ok(false);
        }
        let overrides_cols = Self::table_columns(conn, "runner_overrides")?;
        if overrides_cols.is_empty()
            || RUNNER_OVERRIDES_REQUIRED_COLUMNS
                .iter()
                .any(|c| !overrides_cols.contains(*c))
        {
            return Ok(false);
        }
        if !Self::missing_additive_columns(conn, "wakes", WAKE_ADDITIVE_COLUMNS)?.is_empty() {
            return Ok(false);
        }
        if !changes::current(conn)? {
            return Ok(false);
        }
        if !Self::missing_additive_columns(
            conn,
            "specialist_jobs",
            SPECIALIST_JOB_ADDITIVE_COLUMNS,
        )?
        .is_empty()
        {
            return Ok(false);
        }
        let has_build_overrides: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'build_runner_overrides')",
            [],
            |r| r.get(0),
        )?;
        if !has_build_overrides {
            return Ok(false);
        }
        let has_forge_tables: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'forge_events_seen')
                AND EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'build_finalizations')
                AND EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'skill_upgrade_notices')
                AND EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'mechanical_upgrade_prs')
                AND EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'board_settings')",
            [],
            |r| r.get(0),
        )?;
        if !has_forge_tables {
            return Ok(false);
        }
        let has_reconcile_requests: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'reconcile_requests')
                AND EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'index' AND name = 'idx_reconcile_requests_batch')",
            [],
            |r| r.get(0),
        )?;
        if !has_reconcile_requests {
            return Ok(false);
        }
        for (name, _) in POST_MIGRATION_INDEXES {
            let present: bool = conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'index' AND name = ?1)",
                [name],
                |r| r.get(0),
            )?;
            if !present {
                return Ok(false);
            }
        }
        if Self::specialist_jobs_needs_rebuild(conn)? {
            return Ok(false);
        }
        if !hooks::event_log_is_current(conn)? {
            return Ok(false);
        }
        Ok(!Self::tickets_needs_migration(conn)?)
    }

    fn missing_turn_run_columns(conn: &Connection) -> Result<Vec<(&'static str, &'static str)>> {
        Self::missing_additive_columns(conn, "turn_runs", TURN_RUN_ADDITIVE_COLUMNS)
    }

    pub fn seed_default_channels(&mut self) -> Result<()> {
        if self.conn.query_row(
            "SELECT NOT EXISTS (SELECT value FROM json_each(?) EXCEPT SELECT id FROM channels)",
            [serde_json::to_string(REPO_CHANNELS)?],
            |r| r.get::<_, bool>(0),
        )? {
            return Ok(());
        }
        let now = now_rfc3339();
        let tx = self.write_tx()?;
        for &ch in REPO_CHANNELS {
            tx.execute(
                "INSERT OR IGNORE INTO channels (id, kind, build_id, created_at) VALUES (?1, 'repo', NULL, ?2)",
                rusqlite::params![ch, now],
            )?;
        }
        tx.commit()?;
        Ok(())
    }
}

pub fn now_rfc3339() -> String {
    Utc::now().to_rfc3339()
}

/// How a Board connection waits on another connection's lock.
#[derive(Debug, Clone, Copy)]
pub enum BusyPolicy {
    /// `sqlite3_busy_timeout` (the default: 5 s).
    Timeout(Duration),
    /// A custom `sqlite3_busy_handler` (replaces any timeout). Returning `false` makes SQLite
    /// report `SQLITE_BUSY` at once.
    Handler(fn(i32) -> bool),
}

/// Retry budget of the `journal_mode = WAL` setup in [`Board::open_with`].
pub struct RetryBudget<'a> {
    pub max_attempts: u32,
    pub backoff: Duration,
    /// Checked between attempts; `false` stops the open with [`OpenStopped`].
    pub should_continue: &'a dyn Fn() -> bool,
    /// Sleeps between attempts; returns `false` when woken by a stop (the open then stops).
    pub sleep: &'a dyn Fn(Duration) -> bool,
}

fn always_continue() -> bool {
    true
}

fn thread_sleep(d: Duration) -> bool {
    thread::sleep(d);
    true
}

impl Default for RetryBudget<'_> {
    fn default() -> Self {
        Self {
            max_attempts: 40,
            backoff: Duration::from_millis(25),
            should_continue: &always_continue,
            sleep: &thread_sleep,
        }
    }
}

/// A step of [`Board::open_with`], reported to [`OpenOptions::observer`] (tests).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpenStep {
    Opened,
    BusyPolicyInstalled,
    Pragma(&'static str),
}

/// Options of [`Board::open_with`]; the default reproduces [`Board::open`].
pub struct OpenOptions<'a> {
    pub busy: BusyPolicy,
    pub wal_retry: RetryBudget<'a>,
    /// Sets `SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE`, so closing never runs a checkpoint.
    pub no_checkpoint_on_close: bool,
    /// Test observer of the open sequence.
    pub observer: Option<&'a dyn Fn(OpenStep)>,
}

impl Default for OpenOptions<'_> {
    fn default() -> Self {
        Self {
            busy: BusyPolicy::Timeout(Duration::from_millis(5000)),
            wal_retry: RetryBudget::default(),
            no_checkpoint_on_close: false,
            observer: None,
        }
    }
}

impl OpenOptions<'_> {
    fn observe(&self, step: OpenStep) {
        if let Some(f) = self.observer {
            f(step);
        }
    }
}

/// [`Board::open_with`] gave up because its [`RetryBudget`] said to stop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OpenStopped;

impl std::fmt::Display for OpenStopped {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("board open stopped")
    }
}

impl std::error::Error for OpenStopped {}

fn is_busy_error(err: &rusqlite::Error) -> bool {
    matches!(
        err,
        rusqlite::Error::SqliteFailure(e, _)
            if matches!(e.code, ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked)
    )
}

/// Switches `conn` to WAL within `budget`: each attempt queries `journal_mode` and, when it is not
/// WAL yet, sets it. A busy attempt is retried after `budget.backoff` while attempts remain; the
/// last attempt is a final `journal_mode = WAL` whose error is returned as-is.
pub fn enable_wal_with_retry(conn: &Connection, budget: &RetryBudget<'_>) -> Result<()> {
    let attempts = budget.max_attempts.max(1);
    let pause = || -> Result<()> {
        if !(budget.should_continue)() || !(budget.sleep)(budget.backoff) {
            return Err(OpenStopped.into());
        }
        if !(budget.should_continue)() {
            return Err(OpenStopped.into());
        }
        Ok(())
    };
    for _ in 0..attempts - 1 {
        let mode: std::result::Result<String, rusqlite::Error> =
            conn.pragma_query_value(None, "journal_mode", |r| r.get(0));
        match mode {
            Ok(m) if m.eq_ignore_ascii_case("wal") => return Ok(()),
            Ok(_) => {}
            Err(e) if is_busy_error(&e) => {
                pause()?;
                continue;
            }
            Err(e) => return Err(e.into()),
        }
        match conn.pragma_update(None, "journal_mode", "WAL") {
            Ok(()) => return Ok(()),
            Err(e) if is_busy_error(&e) => pause()?,
            Err(e) => return Err(e.into()),
        }
    }
    conn.pragma_update(None, "journal_mode", "WAL")?;
    Ok(())
}

/// The channel id of the DM with `peer` (ADR 025): `dm-<peer>` with `:` replaced by `-`.
/// This is the only id builder; code reads the peer from `channels.peer` and never parses it.
pub fn dm_channel_id(peer: &str) -> String {
    format!("dm-{}", peer.replace(':', "-"))
}

pub fn normalize_channel_id(input: &str) -> String {
    input.trim().trim_start_matches('#').to_string()
}

pub fn new_turn_id() -> String {
    format!("trn_{}", &Uuid::new_v4().simple().to_string()[..12])
}

/// Mints a Verify Receipt ID. `ab verify` mints it before creating the run's
/// log so the log can be named `verify/<receipt_id>.log` (runtime.md §4).
pub fn new_verify_receipt_id() -> String {
    format!("vfy_{}", &Uuid::new_v4().simple().to_string()[..12])
}

pub fn turn_transcript_rel_path(turn_id: &str) -> String {
    format!("runs/{turn_id}.log")
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChannelUnread {
    pub channel_id: String,
    pub unread_count: i64,
    pub mention_count: i64,
    pub latest_message_id: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Channel {
    pub id: String,
    pub kind: String,
    pub build_id: Option<String>,
    /// The DM peer for `kind = "dm"` (ADR 025); `None` for every other kind.
    #[serde(default)]
    pub peer: Option<String>,
    pub pinned_summary: Option<String>,
    pub created_at: String,
    /// When the user archived this DM (ADR 027 §4); `None` while active and for other kinds.
    #[serde(default)]
    pub archived_at: Option<String>,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct PostOptions<'a> {
    pub build_id: Option<&'a str>,
    pub recipient: Option<&'a str>,
    pub author_turn: Option<&'a str>,
    pub custom_responder: Option<&'a str>,
    pub enabled_custom_reactive_roles: &'a [String],
    /// Suppress enqueuing any wake targeting `lead:<slug>` for this message.
    pub suppress_lead_wake: bool,
    /// Suppress enqueuing any wake targeting `director` for this message.
    pub suppress_director_wake: bool,
    /// Skip `parse_mentions` on the body so untrusted content (such as ticket titles) cannot
    /// inject `@lead:*` or `@director` mentions or wakes.
    pub suppress_mentions: bool,
    /// Optional override for the default repo-channel director wake reason.
    pub director_wake_reason: Option<&'static str>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Attachment {
    pub kind: String,
    pub reference: String,
}

impl Attachment {
    /// Prompt/CLI label. `image` attachments resolve to the canonical absolute artifact path
    /// (`image: /abs/.autobuild/artifacts/attachments/img_….png`) so CLI agents can open the
    /// file; an unresolvable or escaping reference is shown raw as `image:<ref> (unresolved)`.
    /// Other kinds render as `<kind>:<reference>`.
    pub fn prompt_label(&self, repo_root: &Path) -> String {
        self.label_in_state(&crate::config::state_dir(repo_root))
    }
    pub fn label_in_state(&self, state: &Path) -> String {
        if self.kind == "image" {
            match resolve_state_artifact(state, &self.reference) {
                Ok(p) => format!("image: {}", p.display()),
                Err(_) => format!("image:{} (unresolved)", self.reference),
            }
        } else {
            format!("{}:{}", self.kind, self.reference)
        }
    }
}

/// Inline attachment labels (` [image: /abs/x.png] [receipt:vfy_1]`), empty when none.
pub fn format_attachments_inline(attachments: &[Attachment], repo_root: &Path) -> String {
    attachments
        .iter()
        .map(|a| format!(" [{}]", a.prompt_label(repo_root)))
        .collect()
}

/// Canonically resolves an `.autobuild/artifacts/`-relative reference that is being advertised
/// (prompts, CLI output). The reference must be relative with only normal components, the
/// canonical `artifacts` dir must sit inside the canonical repo, and the existing canonical
/// target must sit inside canonical `artifacts`.
pub fn resolve_artifact_ref(repo_root: &Path, rel: &str) -> Result<PathBuf> {
    let state = crate::config::state_dir(repo_root).canonicalize()?;
    anyhow::ensure!(
        state.starts_with(repo_root.canonicalize()?),
        ".autobuild escapes repository root"
    );
    resolve_state_artifact(&state, rel)
}
pub(crate) fn resolve_state_artifact(repo_root: &Path, rel: &str) -> Result<PathBuf> {
    if rel.is_empty() || rel.contains('\0') || rel.contains('\\') || rel.starts_with('/') {
        bail!("artifact reference must be a safe relative path");
    }
    let rel_path = Path::new(rel);
    if !rel_path
        .components()
        .all(|c| matches!(c, std::path::Component::Normal(_)))
    {
        bail!("artifact reference contains forbidden components");
    }
    let canon_repo = fs::canonicalize(repo_root).context("failed to canonicalize repo root")?;
    let canon_artifacts = fs::canonicalize(canon_repo.join("artifacts"))
        .context("failed to resolve .autobuild/artifacts")?;
    if !canon_artifacts.starts_with(&canon_repo) {
        bail!(".autobuild/artifacts escapes repository root");
    }
    let target = fs::canonicalize(canon_artifacts.join(rel_path))
        .context("artifact reference does not exist")?;
    if !target.starts_with(&canon_artifacts) {
        bail!("artifact reference escapes .autobuild/artifacts");
    }
    Ok(target)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Message {
    #[serde(skip)]
    pub author_instance_id: Option<String>,
    pub id: i64,
    pub channel_id: String,
    pub thread_id: Option<i64>,
    pub author: String,
    pub body: String,
    pub mentions: Vec<String>,
    pub attachments: Vec<Attachment>,
    pub created_at: String,
}

impl Message {
    /// Compare with a resolved identity while keeping the original display label.
    pub fn authored_by(&self, identity: &str) -> bool {
        self.author_instance_id.as_deref().unwrap_or(&self.author) == identity
    }
}

fn default_ticket_priority() -> String {
    "normal".to_string()
}

fn default_ticket_kind() -> String {
    "work".to_string()
}

fn default_ticket_source() -> String {
    "local".to_string()
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ticket {
    pub id: String,
    pub title: String,
    pub body: String,
    pub status: String,
    pub target_branch: String,
    #[serde(default)]
    pub labels: Vec<String>,
    #[serde(default = "default_ticket_priority")]
    pub priority: String,
    #[serde(default)]
    pub assignees: Vec<String>,
    #[serde(default)]
    pub blocked_by: Vec<String>,
    #[serde(default = "default_true")]
    pub blockers_resolved: bool,
    #[serde(default)]
    pub unresolved_blockers: Vec<String>,
    #[serde(default = "default_ticket_kind")]
    pub kind: String,
    #[serde(default)]
    pub parent_id: Option<String>,
    #[serde(default)]
    pub external_url: Option<String>,
    #[serde(default = "default_ticket_source")]
    pub source: String,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CreateTicketOptions {
    pub labels: Vec<String>,
    pub priority: Option<String>,
    pub assignees: Vec<String>,
    pub blocked_by: Vec<String>,
    pub kind: Option<String>,
    pub parent_id: Option<String>,
    pub external_url: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UpdateTicketOptions {
    pub title: Option<String>,
    pub body: Option<String>,
    pub status: Option<String>,
    pub target_branch: Option<String>,
    pub labels: Option<Vec<String>>,
    pub priority: Option<String>,
    pub assignees: Option<Vec<String>>,
    pub kind: Option<String>,
    pub parent_id: Option<Option<String>>,
    pub external_url: Option<Option<String>>,
}

#[derive(Debug, Clone)]
pub struct TicketMutationOutcome {
    pub previous: Ticket,
    pub ticket: Ticket,
    pub newly_unblocked: Vec<Ticket>,
}

#[derive(Debug, Clone)]
pub struct MergeBuildOutcome {
    pub build: Build,
    pub newly_unblocked: Vec<Ticket>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MirroredUpsertOutcome {
    pub ticket: Ticket,
    pub skipped_stale: bool,
    pub intake_announced: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SnapshotReconcileStats {
    pub upserted: usize,
    pub skipped_stale: usize,
    pub pruned: usize,
    pub announced_ids: Vec<String>,
    pub fk_pinned_ids: Vec<String>,
    pub local_collision_ids: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MirroredRemoveOutcome {
    NotFound,
    IgnoredLocal,
    Deleted,
    PinnedByBuilds {
        build_slugs: Vec<String>,
        closed_open_ticket: bool,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Build {
    #[serde(default)]
    pub completion_mode: String,
    #[serde(default)]
    pub change_count: i64,
    #[serde(skip)]
    pub repository_id: Option<String>,
    pub project_lead_instance_id: String,
    pub id: String,
    pub slug: String,
    pub ticket_id: Option<String>,
    pub target_branch: Option<String>,
    pub branch: Option<String>,
    pub worktree_path: Option<String>,
    pub status: String,
    pub stage: String,
    pub summary: String,
    pub head_sha: Option<String>,
    pub verify_receipt_id: Option<String>,
    pub verify_sha: Option<String>,
    pub verify_status: Option<String>,
    pub blocked_reason: Option<String>,
    pub turns_used: i64,
    pub turns_budget: i64,
    pub merge_approved_by: Option<String>,
    pub merge_approved_sha: Option<String>,
    pub merge_approved_at: Option<String>,
    /// Linked pull request URL (`ab build update --pr` or forge auto-attach).
    #[serde(default)]
    pub pr_url: Option<String>,
    /// Forge-native PR number.
    #[serde(default)]
    pub pr_number: Option<i64>,
    /// Cached last-observed PR state: `draft` | `open` | `merged` | `closed`.
    #[serde(default)]
    pub pr_state: Option<String>,
    /// Cached last-observed PR head SHA.
    #[serde(default)]
    pub pr_head_sha: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

impl Build {
    /// A nonempty summary when there is no implicit Git target.
    pub fn coordination_summary(&self) -> Option<String> {
        if self.change_count == 1 || self.branch.is_some() {
            return None;
        }
        Some(match self.change_count {
            0 => "Planning only · no changes or verification".into(),
            n => format!("{n} changes · select a change for Git or verification"),
        })
    }
    /// True when a PR is linked (`pr_url` or `pr_number`).
    pub fn has_pr(&self) -> bool {
        self.pr_url.is_some() || self.pr_number.is_some()
    }

    /// Compact PR label such as `PR #42 [open]` (or `PR <url> [open]` without a number).
    ///
    /// A merged build whose cached PR state is not `merged` landed locally (`--local`), so the
    /// state reads e.g. `[open; landed locally]`. This is a heuristic over cached fields; the
    /// finalization journal (`ab build show`'s `landing:` line) is authoritative.
    pub fn pr_label(&self) -> Option<String> {
        let (ident, state) = self.pr_label_parts()?;
        Some(format!("PR {ident} [{state}]"))
    }

    /// [`Self::pr_label`] without brackets (`PR #42 open`), for bracketed status lines.
    pub fn pr_inline_label(&self) -> Option<String> {
        let (ident, state) = self.pr_label_parts()?;
        Some(format!("PR {ident} {state}"))
    }

    fn pr_label_parts(&self) -> Option<(String, String)> {
        let ident = match (self.pr_number, self.pr_url.as_deref()) {
            (Some(n), _) => format!("#{n}"),
            (None, Some(url)) => url.to_string(),
            (None, None) => return None,
        };
        let state = self.pr_state.as_deref().unwrap_or("unknown");
        let state = if self.status == "merged" && self.pr_state.as_deref() != Some("merged") {
            format!("{state}; landed locally")
        } else {
            state.to_string()
        };
        Some((ident, state))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AbortBuildStats {
    #[serde(default)]
    pub warnings: Vec<String>,
    pub build: Build,
    pub cancelled_jobs: usize,
    pub cancelled_wakes: usize,
    pub cancelled_timers: usize,
    pub lease_released: bool,
    pub ticket_reset: bool,
}

/// Rows retired by [`Board::drain_build_work_tx`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DrainedWork {
    pub jobs: usize,
    pub wakes: usize,
    pub timers: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IntegrationLandingUpdate {
    pub parent: Build,
    pub previous_verify_status: String,
    pub verify_invalidated: bool,
    pub landed_children: usize,
    pub total_children: usize,
    pub active_children: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CommandResultRecord {
    pub cmd: String,
    pub exit_code: i32,
    pub duration_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VerifyReceipt {
    #[serde(default)]
    pub change_id: String,
    #[serde(default)]
    pub repository_id: String,
    pub id: String,
    pub build_id: String,
    pub commit_sha: String,
    pub tree_sha: String,
    pub clean: bool,
    pub passed: bool,
    pub commands: Vec<CommandResultRecord>,
    pub log_path: String,
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Lease {
    pub resource: String,
    pub holder: String,
    pub expires_at: String,
    pub acquired_at: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Wake {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub specialist_job_id: Option<String>,
    pub id: i64,
    pub target: String,
    pub reason: String,
    pub channel_id: Option<String>,
    pub message_id: Option<i64>,
    pub status: String,
    pub created_at: String,
    pub processed_at: Option<String>,
    /// Turn that claimed this wake (stamped in the launch transaction; cleared on requeue).
    #[serde(default)]
    pub claimed_by_turn_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Timer {
    pub id: String,
    pub target: String,
    pub channel_id: String,
    pub note: String,
    pub fire_at: String,
    pub status: String,
    pub created_at: String,
}

/// What a timer is for, as reported by `ab timer list`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TimerKind {
    /// An ordinary self-wake timer set with `ab timer set`.
    Scheduled,
    /// The Director fallback-hold cooldown timer set when the Director gives up. Owned by the
    /// hold; lift it with `ab runner clear director`, not `ab timer cancel`.
    FallbackHold,
}

/// A [`Timer`] plus its [`TimerKind`]; serializes as the flat timer fields plus `kind`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TimerEntry {
    #[serde(flatten)]
    pub timer: Timer,
    pub kind: TimerKind,
}

/// Outcome of a user-facing timer cancel ([`Board::cancel_timer_checked`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimerCancel {
    Cancelled,
    /// Unknown id, or the timer already fired or was cancelled.
    NotPending,
    /// The timer backs the active Director fallback hold; nothing changed.
    FallbackHold,
}

/// Collapses whitespace runs (including newlines) in `s` to single spaces.
pub fn collapse_whitespace(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// One `ab timer list` text line: `{id}  {status}  {target}  #{channel}  fires {fire_at}  {note}`,
/// with a hint suffix on fallback-hold timers.
pub fn format_timer_list_line(entry: &TimerEntry) -> String {
    let t = &entry.timer;
    let mut line = format!(
        "{}  {}  {}  #{}  fires {}  {}",
        t.id,
        t.status,
        t.target,
        t.channel_id,
        t.fire_at,
        collapse_whitespace(&t.note)
    );
    if entry.kind == TimerKind::FallbackHold {
        line.push_str(&format!(
            "  [fallback-hold cooldown — lift with `ab runner clear {}`]",
            t.target
        ));
    }
    line
}

/// Classifies `timer`. `hold_timer_id` is the timer id named by the active fallback-hold lease's
/// `timer:<id>` holder, if any. The cooldown note also marks expired or historical hold timers.
pub fn timer_kind(timer: &Timer, hold_timer_id: Option<&str>) -> TimerKind {
    if hold_timer_id == Some(timer.id.as_str())
        || (timer.target == crate::runner_overrides::DIRECTOR_SCOPE
            && timer.note == failover::DIRECTOR_COOLDOWN_TIMER_NOTE)
    {
        TimerKind::FallbackHold
    } else {
        TimerKind::Scheduled
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SpecialistJob {
    #[serde(default)]
    pub instance_id: String,
    #[serde(default)]
    pub change_id: Option<String>,
    pub id: String,
    pub build_id: String,
    pub role: String,
    pub thread_id: Option<i64>,
    pub prompt: String,
    pub write_access: bool,
    pub status: String,
    pub exit_code: Option<i32>,
    pub transcript_path: Option<String>,
    pub result_summary: Option<String>,
    pub created_at: String,
    pub started_at: Option<String>,
    pub ended_at: Option<String>,
    /// The job's turn (set atomically in the launch transaction).
    #[serde(default)]
    pub turn_id: Option<String>,
    /// Lineage link from a successor job to its predecessor.
    #[serde(default)]
    pub retry_of_job_id: Option<String>,
    /// `resume` | `fresh_retry` | `fresh_continuation` (NULL for an original job).
    #[serde(default)]
    pub retry_mode: Option<String>,
    /// Set exactly when `retry_mode == "resume"` (equal to `retry_of_job_id`).
    #[serde(default)]
    pub resume_of_job_id: Option<String>,
    /// Whether `ab spawn --prompt` replaced the predecessor's assignment.
    #[serde(default)]
    pub assignment_updated: bool,
    /// Per-spawn runner request (`ab spawn --runner/--model/--arg`, ADR 009 amendment), copied to
    /// every successor. Folded over the lower layers at each launch.
    #[serde(default)]
    pub spawn_override: Option<crate::runner_overrides::PartialRunnerOverride>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnUsage {
    pub input_tokens: Option<i64>,
    pub output_tokens: Option<i64>,
    pub cached_tokens: Option<i64>,
    pub total_tokens: Option<i64>,
}

impl TurnUsage {
    pub fn is_empty(&self) -> bool {
        self.input_tokens.is_none()
            && self.output_tokens.is_none()
            && self.cached_tokens.is_none()
            && self.total_tokens.is_none()
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuildTelemetry {
    pub turn_count: i64,
    pub total_duration_ms: i64,
    pub input_tokens: Option<i64>,
    pub output_tokens: Option<i64>,
    pub cached_tokens: Option<i64>,
    pub total_tokens: Option<i64>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnRun {
    pub id: String,
    pub actor: String,
    pub build_id: Option<String>,
    pub runner: String,
    pub model: Option<String>,
    pub started_at: String,
    pub ended_at: Option<String>,
    pub exit_code: Option<i32>,
    pub duration_ms: Option<i64>,
    pub transcript_path: Option<String>,
    pub input_tokens: Option<i64>,
    pub output_tokens: Option<i64>,
    pub cached_tokens: Option<i64>,
    pub total_tokens: Option<i64>,
    /// `succeeded` | `failed` | `timed_out` | `interrupted` (NULL while running or for legacy rows).
    #[serde(default)]
    pub outcome: Option<String>,
    /// `shutdown` | `lease-lost` | `orphaned` | `assumed-dead` | `timeout` | `liveness`.
    #[serde(default)]
    pub outcome_cause: Option<String>,
    /// Native CLI session/thread ID.
    #[serde(default)]
    pub runner_session_id: Option<String>,
    /// `preassigned` | `observed` | `resumed`.
    #[serde(default)]
    pub session_source: Option<String>,
    /// The interrupted turn whose native session this turn resumed.
    #[serde(default)]
    pub resumed_from_turn_id: Option<String>,
    /// JSON delivery record (see [`lifecycle::PromptDelivery`]).
    #[serde(default)]
    pub prompt_delivery: Option<String>,
    /// Lease holder of the supervisor that launched this turn.
    #[serde(default)]
    pub supervisor_holder: Option<String>,
    /// Holder of the coordinator `turn:<actor>` lease for this turn.
    #[serde(default)]
    pub lease_holder: Option<String>,
    #[serde(default)]
    pub proc_pgid: Option<i64>,
    #[serde(default)]
    pub proc_starttime: Option<i64>,
    #[serde(default)]
    pub proc_boot_id: Option<String>,
    /// Non-NULL means the orphaned turn is **held** (could not be proven dead).
    #[serde(default)]
    pub reconcile_hold: Option<String>,
    /// JSON audit of a manual `--assume-dead` resolution.
    #[serde(default)]
    pub reconcile_note: Option<String>,
    /// Repo-wide runner override scope this turn launched with (`None` when no repo-wide row
    /// applied; per-build / per-spawn layers are in `override_layers`).
    #[serde(default)]
    pub override_scope: Option<String>,
    /// Effective runner args the turn launched with (`turn_runs.runner_args`; empty for none or
    /// for rows that predate the column).
    #[serde(default)]
    pub runner_args: Vec<String>,
    /// Per-build / per-spawn layers that contributed to the launch (`None` when none did).
    #[serde(default)]
    pub override_layers: Option<crate::runner_overrides::OverrideLayers>,
    /// Reactive Director only: versioned JSON [`failover::DirectorLaunchFacts`] persisted at
    /// launch (T-58). Kept out of service/UI snapshots.
    #[serde(default, skip_serializing)]
    pub director_launch: Option<String>,
}

/// A non-build turn with the channels of the wakes it claimed (ADR 029 Agents pane).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChannelTurn {
    pub turn: TurnRun,
    /// Channels of the wakes this turn claimed (`wakes.claimed_by_turn_id`), sorted and
    /// deduplicated; empty when the turn claimed no channel wake.
    pub claimed_channels: Vec<String>,
}

/// An ephemeral Board-backed runner override (ADR 009).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunnerOverride {
    pub scope: String,
    pub runner: String,
    pub model: Option<String>,
    #[serde(default)]
    pub args: Vec<String>,
    pub expires_at: Option<String>,
    pub set_by: String,
    pub reason: String,
    pub created_at: String,
    /// Director turn whose failure produced a system failover override.
    pub source_turn_id: Option<String>,
    /// `None` only while a system Director failover override is pending its first launch.
    pub activated_at: Option<String>,
    /// Snapshot of `fallback_cooldown_seconds` taken at failover; the TTL starts at activation.
    pub pending_ttl_seconds: Option<u64>,
}

impl RunnerOverride {
    pub fn is_pending(&self) -> bool {
        self.activated_at.is_none()
    }
}

/// A per-build **partial** runner override (ADR 009 amendment, `build_runner_overrides`). Scope
/// is `default` or a non-Director role; any of `runner` / `model` / `args` may be unset.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuildRunnerOverride {
    /// Build slug (joined from `builds`).
    pub build: String,
    pub build_id: String,
    pub scope: String,
    pub runner: Option<String>,
    pub model: Option<String>,
    /// `None` = inherit args when the runner is unchanged; `Some` replaces them.
    pub args: Option<Vec<String>>,
    pub expires_at: Option<String>,
    pub set_by: String,
    pub reason: String,
    pub created_at: String,
}

impl BuildRunnerOverride {
    pub fn partial(&self) -> crate::runner_overrides::PartialRunnerOverride {
        crate::runner_overrides::PartialRunnerOverride {
            runner: self.runner.clone(),
            model: self.model.clone(),
            args: self.args.clone(),
        }
    }
}

impl TurnRun {
    /// Launch provenance, e.g. `spawn ← build coder ← repo default`; `None` for a config launch.
    pub fn override_label(&self) -> Option<String> {
        crate::runner_overrides::override_label(
            self.override_scope.as_deref(),
            self.override_layers.as_ref(),
        )
    }

    /// `↻ resumed from <turn>` when this turn resumed an interrupted turn's native session.
    pub fn resume_marker(&self) -> Option<String> {
        self.resumed_from_turn_id
            .as_deref()
            .map(|prev| format!("↻ resumed from {prev}"))
    }

    /// `<outcome>` or `<outcome>/<cause>`; `running`/`held` while the turn is open.
    pub fn outcome_label(&self) -> String {
        match (self.ended_at.as_deref(), self.outcome.as_deref()) {
            (None, _) if self.reconcile_hold.is_some() => "held".to_string(),
            (None, _) => "running".to_string(),
            (Some(_), None) => "ended".to_string(),
            (Some(_), Some(o)) => match self.outcome_cause.as_deref() {
                Some(c) => format!("{o}/{c}"),
                None => o.to_string(),
            },
        }
    }
}

impl SpecialistJob {
    /// The lineage marker for a successor job: `↻ resumes job_x`,
    /// `⟲ fresh retry of job_x (resume failed)` or `→ fresh continuation of job_x`.
    pub fn lineage_marker(&self) -> Option<String> {
        let prev = self.retry_of_job_id.as_deref()?;
        Some(match self.retry_mode.as_deref() {
            Some("resume") => format!("↻ resumes {prev}"),
            Some("fresh_retry") => format!("⟲ fresh retry of {prev} (resume failed)"),
            _ => format!("→ fresh continuation of {prev}"),
        })
    }
}

/// Compact per-table digests of retained Board rows used by TUI
/// polling to detect UI-visible changes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoardChangeSnapshot {
    pub latest_message_id: i64,
    pub message_count: i64,
    pub builds_digest: u128,
    pub tickets_digest: u128,
    pub channels_digest: u128,
    pub wakes_digest: u128,
    pub jobs_digest: u128,
    pub receipts_digest: u128,
    pub turns_digest: u128,
    pub user_cursors_digest: u128,
    /// Digest of `runner_overrides` rows plus the Director fallback hold lease.
    pub overrides_digest: u128,
    /// Digest of `board_settings` rows (0 when the table is missing).
    pub settings_digest: u128,
}

#[cfg(test)]
mod timer_tests;

/// Test helper: renames `build_id`'s new-form channel `<slug>` to the legacy `build-<slug>` form
/// (ADR 028), rewriting every row that references it. Returns the legacy id.
#[cfg(test)]
pub(crate) fn rename_build_channel_to_legacy(conn: &Connection, build_id: &str) -> Result<String> {
    let old = queries::channel_for_build_conn(conn, build_id)?.context("build has no channel")?;
    let legacy = format!("build-{old}");
    conn.pragma_update(None, "foreign_keys", "OFF")?;
    let result = (|| -> Result<()> {
        for sql in [
            "UPDATE channels SET id = ?2 WHERE id = ?1",
            "UPDATE build_channels SET channel_id=?2 WHERE channel_id=?1",
            "UPDATE ticket_channels SET channel_id=?2 WHERE channel_id=?1",
            "UPDATE messages SET channel_id = ?2 WHERE channel_id = ?1",
            "UPDATE wakes SET channel_id = ?2 WHERE channel_id = ?1",
            "UPDATE timers SET channel_id = ?2 WHERE channel_id = ?1",
            "UPDATE actor_cursors SET channel_id = ?2 WHERE channel_id = ?1",
        ] {
            conn.execute(sql, rusqlite::params![old, legacy])?;
        }
        Ok(())
    })();
    conn.pragma_update(None, "foreign_keys", "ON")?;
    result.map(|()| legacy)
}

#[cfg(test)]
mod attachment_tests {
    use super::*;

    fn repo_with_image() -> (tempfile::TempDir, PathBuf) {
        let repo = tempfile::tempdir().unwrap();
        let dir = repo.path().join(".autobuild/artifacts/attachments");
        fs::create_dir_all(&dir).unwrap();
        let img = dir.join("img_0123.png");
        fs::write(&img, b"\x89PNG").unwrap();
        let canon = fs::canonicalize(&img).unwrap();
        (repo, canon)
    }

    #[test]
    fn resolve_artifact_ref_accepts_only_contained_existing_targets() {
        let (repo, canon) = repo_with_image();
        assert_eq!(
            resolve_artifact_ref(repo.path(), "attachments/img_0123.png").unwrap(),
            canon
        );
        for bad in [
            "",
            "../x.png",
            "attachments/../../x.png",
            "/etc/passwd",
            "attachments\\img.png",
            "attachments/missing.png",
        ] {
            assert!(resolve_artifact_ref(repo.path(), bad).is_err(), "{bad:?}");
        }

        #[cfg(unix)]
        {
            let outside = tempfile::tempdir().unwrap();
            fs::write(outside.path().join("secret.png"), b"x").unwrap();
            std::os::unix::fs::symlink(
                outside.path().join("secret.png"),
                repo.path()
                    .join(".autobuild/artifacts/attachments/escape.png"),
            )
            .unwrap();
            assert!(resolve_artifact_ref(repo.path(), "attachments/escape.png").is_err());
        }
    }

    #[test]
    fn prompt_labels_resolve_images_and_show_unresolved_raw() {
        let (repo, canon) = repo_with_image();
        let good = Attachment {
            kind: "image".to_string(),
            reference: "attachments/img_0123.png".to_string(),
        };
        let bad = Attachment {
            kind: "image".to_string(),
            reference: "../escape.png".to_string(),
        };
        let receipt = Attachment {
            kind: "receipt".to_string(),
            reference: "vfy_1".to_string(),
        };
        assert_eq!(
            good.prompt_label(repo.path()),
            format!("image: {}", canon.display())
        );
        assert_eq!(
            bad.prompt_label(repo.path()),
            "image:../escape.png (unresolved)"
        );
        assert_eq!(receipt.prompt_label(repo.path()), "receipt:vfy_1");
        assert_eq!(
            format_attachments_inline(&[good, receipt], repo.path()),
            format!(" [image: {}] [receipt:vfy_1]", canon.display())
        );
        assert_eq!(format_attachments_inline(&[], repo.path()), "");
    }
}
