pub mod queries;

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result};
use chrono::Utc;
use rusqlite::{Connection, ErrorCode, Transaction, TransactionBehavior};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

const SCHEMA_SQL: &str = include_str!("schema.sql");

const TURN_RUN_TOKEN_COLUMNS: &[(&str, &str)] = &[
    ("input_tokens", "INTEGER"),
    ("output_tokens", "INTEGER"),
    ("cached_tokens", "INTEGER"),
    ("total_tokens", "INTEGER"),
];

pub const REPO_CHANNELS: &[&str] = &["general", "intake", "merges", "escalations"];

#[derive(Debug)]
pub struct Board {
    path: PathBuf,
    conn: Connection,
}

impl Board {
    pub fn open(db_path: &Path) -> Result<Self> {
        if let Some(parent) = db_path.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("failed to create {}", parent.display()))?;
        }
        let conn = Connection::open(db_path)
            .with_context(|| format!("failed to open board db at {}", db_path.display()))?;
        conn.busy_timeout(Duration::from_millis(5000))?;
        enable_wal_with_retry(&conn)?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        Ok(Self {
            path: db_path.to_path_buf(),
            conn,
        })
    }

    pub fn open_and_init(db_path: &Path) -> Result<Self> {
        let mut board = Self::open(db_path)?;
        board.migrate()?;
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
        if Self::schema_is_current(&self.conn)? {
            return Ok(());
        }
        let tx = self.write_tx()?;
        tx.execute_batch(SCHEMA_SQL)
            .context("failed to apply Board SQLite schema")?;
        let missing = Self::missing_turn_run_columns(&tx)?;
        for (col, decl) in missing {
            tx.execute(
                &format!("ALTER TABLE turn_runs ADD COLUMN {col} {decl}"),
                [],
            )
            .with_context(|| format!("failed to add column `{col}` to turn_runs"))?;
        }
        tx.commit()?;
        Ok(())
    }

    fn schema_is_current(conn: &Connection) -> Result<bool> {
        let has_core_schema: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'counters')
                AND EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'index' AND name = 'idx_turn_runs_started')",
            [],
            |r| r.get(0),
        )?;
        if !has_core_schema {
            return Ok(false);
        }
        Ok(Self::missing_turn_run_columns(conn)?.is_empty())
    }

    fn missing_turn_run_columns(conn: &Connection) -> Result<Vec<(&'static str, &'static str)>> {
        let mut stmt = conn.prepare("PRAGMA table_info(turn_runs)")?;
        let existing: HashSet<String> = stmt
            .query_map([], |row| row.get::<_, String>(1))?
            .collect::<rusqlite::Result<HashSet<_>>>()?;
        Ok(TURN_RUN_TOKEN_COLUMNS
            .iter()
            .copied()
            .filter(|(col, _)| !existing.contains(*col))
            .collect())
    }

    pub fn seed_default_channels(&mut self) -> Result<()> {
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

fn enable_wal_with_retry(conn: &Connection) -> Result<()> {
    for attempt in 0..40 {
        let mode: std::result::Result<String, rusqlite::Error> =
            conn.pragma_query_value(None, "journal_mode", |r| r.get(0));
        match mode {
            Ok(m) if m.eq_ignore_ascii_case("wal") => return Ok(()),
            Ok(_) => {}
            Err(rusqlite::Error::SqliteFailure(err, _))
                if matches!(
                    err.code,
                    ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked
                ) && attempt < 39 =>
            {
                thread::sleep(Duration::from_millis(25));
                continue;
            }
            Err(e) => return Err(e.into()),
        }

        match conn.pragma_update(None, "journal_mode", "WAL") {
            Ok(()) => return Ok(()),
            Err(rusqlite::Error::SqliteFailure(err, _))
                if matches!(
                    err.code,
                    ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked
                ) && attempt < 39 =>
            {
                thread::sleep(Duration::from_millis(25));
            }
            Err(e) => return Err(e.into()),
        }
    }
    conn.pragma_update(None, "journal_mode", "WAL")?;
    Ok(())
}

pub fn build_channel_id(slug: &str) -> String {
    format!("build-{slug}")
}

pub fn normalize_channel_id(input: &str) -> String {
    input.trim().trim_start_matches('#').to_string()
}

pub fn new_turn_id() -> String {
    format!("trn_{}", &Uuid::new_v4().simple().to_string()[..12])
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
    pub pinned_summary: Option<String>,
    pub created_at: String,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct PostOptions {
    /// Suppress enqueuing any wake targeting `lead:<slug>` for this message.
    pub suppress_lead_wake: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Attachment {
    pub kind: String,
    pub reference: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Message {
    pub id: i64,
    pub channel_id: String,
    pub thread_id: Option<i64>,
    pub author: String,
    pub body: String,
    pub mentions: Vec<String>,
    pub attachments: Vec<Attachment>,
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Ticket {
    pub id: String,
    pub title: String,
    pub body: String,
    pub status: String,
    pub target_branch: String,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Build {
    pub id: String,
    pub slug: String,
    pub ticket_id: Option<String>,
    pub target_branch: String,
    pub branch: String,
    pub worktree_path: String,
    pub status: String,
    pub stage: String,
    pub summary: String,
    pub head_sha: Option<String>,
    pub verify_receipt_id: Option<String>,
    pub verify_sha: Option<String>,
    pub verify_status: String,
    pub blocked_reason: Option<String>,
    pub turns_used: i64,
    pub turns_budget: i64,
    pub merge_approved_by: Option<String>,
    pub merge_approved_sha: Option<String>,
    pub merge_approved_at: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AbortBuildStats {
    pub build: Build,
    pub cancelled_jobs: usize,
    pub cancelled_wakes: usize,
    pub cancelled_timers: usize,
    pub lease_released: bool,
    pub ticket_reset: bool,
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

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Wake {
    pub id: i64,
    pub target: String,
    pub reason: String,
    pub channel_id: Option<String>,
    pub message_id: Option<i64>,
    pub status: String,
    pub created_at: String,
    pub processed_at: Option<String>,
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

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SpecialistJob {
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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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
}

/// Compact per-table digests of retained Board rows used by `/api/events`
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
}
