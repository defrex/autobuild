pub mod queries;

use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result};
use chrono::Utc;
use rusqlite::{Connection, Transaction, TransactionBehavior};
use serde::{Deserialize, Serialize};

const SCHEMA_SQL: &str = include_str!("schema.sql");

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
        conn.pragma_update(None, "journal_mode", "WAL")?;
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
        self.conn
            .execute_batch(SCHEMA_SQL)
            .context("failed to apply Board SQLite schema")?;
        Ok(())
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

pub fn build_channel_id(slug: &str) -> String {
    format!("build-{slug}")
}

pub fn normalize_channel_id(input: &str) -> String {
    input.trim().trim_start_matches('#').to_string()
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

#[derive(Debug, Clone, Serialize, Deserialize)]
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
}
