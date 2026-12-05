//! Board snapshot loader, per-agent live transcript tailer, and Director messaging for the TUI.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::fs::{self, File};
use std::io::{ErrorKind, Read, Seek, SeekFrom};
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, bail};

use crate::board::{
    Board, BoardChangeSnapshot, Build, Channel, Message, REPO_CHANNELS, RunnerOverride, Ticket,
    TurnRun, VerifyReceipt, Wake, build_channel_id,
};
use crate::config::board_db_path;
use crate::runner_overrides::DirectorFallbackHold;
use crate::service::Service;
use crate::stream::{TurnStreamEvent, read_transcript_events_from_offset};

use super::attachments;
use super::composer::PendingAttachment;

const MAX_LIVE_EVENTS: usize = 300;
const MAX_RAW_LINES: usize = 300;
const MAX_CHANNEL_MESSAGES: i64 = 120;
const MAX_GANTT_TURN_RUNS: i64 = 500;
const MAX_RECEIPT_LOG_BYTES: u64 = 64 * 1024;
const MAX_RECEIPT_LOG_LINES: usize = 120;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FeedLoadTarget {
    Channel(String),
    Agent(String), // turn_id
}

#[derive(Debug, Clone)]
pub struct TuiChannelSummary {
    pub id: String,
    pub kind: String,
    pub build_id: Option<String>,
    pub pinned_summary: Option<String>,
}

#[derive(Debug, Clone)]
pub struct LoadedVerifyReceipt {
    pub receipt: VerifyReceipt,
    pub log_lines: Vec<String>,
    pub log_truncated: bool,
    pub log_error: Option<String>,
}

/// Whether the Director is working on (or queued for) a reply to a message in
/// `#general`. Detached from unrelated background Director turns.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum GeneralReplyState {
    #[default]
    Idle,
    Queued,
    Replying,
}

#[derive(Debug, Clone)]
pub struct TuiDataSnapshot {
    pub builds: Vec<Build>,
    /// Chronologically ascending `turn_runs` keyed by `build.id`, driving the Gantt chart.
    pub build_turn_runs: BTreeMap<String, Vec<TurnRun>>,
    /// Build IDs that currently have a queued specialist job or pending wake waiting for a turn slot.
    pub queued_build_ids: HashSet<String>,
    pub tickets: Vec<Ticket>,
    pub channels: Vec<TuiChannelSummary>,
    pub active_turn_runs: Vec<TurnRun>,

    // Always-available Director Briefing & `#general` conversation for Build mode
    pub director_briefing: Option<String>,
    pub director_messages: Vec<Message>,
    pub director_active: bool,
    pub general_reply_state: GeneralReplyState,
    pub director_last_seen_at: Option<String>,
    /// Active runner overrides (ADR 009) and the Director fallback hold, shown in the Briefing.
    pub runner_overrides: Vec<RunnerOverride>,
    pub director_fallback_hold: Option<DirectorFallbackHold>,

    // Loaded Feed-mode content (either channel messages OR agent stream)
    pub loaded_channel_id: Option<String>,
    pub loaded_channel_pinned_summary: Option<String>,
    pub loaded_channel_messages: Vec<Message>,
    pub loaded_channel_build: Option<Build>,
    pub loaded_channel_receipt: Option<LoadedVerifyReceipt>,
    pub loaded_agent_turn: Option<TurnRun>,
    pub loaded_agent_events: Vec<TurnStreamEvent>,
    pub loaded_agent_raw_lines: Vec<String>,
}

pub enum TuiPollUpdate {
    Unchanged,
    Full(Box<TuiDataSnapshot>),
    AgentStreamOnly {
        agent_turn: Option<Box<TurnRun>>,
        events: Vec<TurnStreamEvent>,
        raw_lines: Vec<String>,
    },
}

/// Polls SQLite [`BoardChangeSnapshot`] and incrementally tails the focused `@agent`'s
/// transcript file.
///
/// Read operations never advance `user` read cursors or acknowledge wakes.
pub struct TuiDataLoader {
    repo_root: PathBuf,
    db_path: PathBuf,
    last_snapshot: Option<BoardChangeSnapshot>,
    last_feed_target: Option<FeedLoadTarget>,
    tailed_turn: Option<TurnRun>,
    transcript_offset: u64,
    live_events: VecDeque<TurnStreamEvent>,
    raw_lines: Vec<String>,
}

impl TuiDataLoader {
    pub fn new(repo_root: PathBuf) -> Self {
        let db_path = board_db_path(&repo_root);
        Self {
            repo_root,
            db_path,
            last_snapshot: None,
            last_feed_target: None,
            tailed_turn: None,
            transcript_offset: 0,
            live_events: VecDeque::new(),
            raw_lines: Vec::new(),
        }
    }

    /// Posts a message as `user` to `#general` (automatically waking `director`), first
    /// persisting any pending images under `.autobuild/artifacts/attachments/`. Images are only
    /// written on send; if the post fails, the files written for it are removed.
    pub fn post_director_message(
        &self,
        body: &str,
        pending: &[PendingAttachment],
    ) -> Result<Message> {
        self.post_channel_message("general", body, pending)
    }

    pub fn post_channel_message(
        &self,
        channel_id: &str,
        body: &str,
        pending: &[PendingAttachment],
    ) -> Result<Message> {
        let trimmed = body.trim();
        if trimmed.is_empty() && pending.is_empty() {
            bail!("message cannot be empty");
        }
        let svc = Service::for_repo(self.repo_root.clone(), "user".to_string(), None)?;
        let (atts, written) = attachments::persist_attachments(&self.repo_root, pending)?;
        match svc.msg_post(channel_id, trimmed, None, &atts) {
            Ok(m) => Ok(m),
            Err(err) => {
                attachments::remove_written(&written);
                Err(err)
            }
        }
    }

    pub fn load_full(&mut self, feed_target: Option<&FeedLoadTarget>) -> Result<TuiDataSnapshot> {
        let board = Board::open(&self.db_path)?;
        let snapshot_token = board.change_snapshot("user")?;

        let all_builds = board.list_builds(true)?;
        let mut finished_seen = 0usize;
        let mut builds = Vec::with_capacity(all_builds.len());
        for b in all_builds {
            if matches!(b.status.as_str(), "merged" | "aborted") {
                if finished_seen < 50 {
                    finished_seen += 1;
                    builds.push(b);
                }
            } else {
                builds.push(b);
            }
        }

        // Single query for all recent turn_runs across builds, grouped and ordered chronologically.
        let recent_turns = board.list_turn_runs(None, MAX_GANTT_TURN_RUNS)?;
        let mut latest_director_turn_at: Option<String> = None;
        let mut build_turn_runs: BTreeMap<String, Vec<TurnRun>> = BTreeMap::new();
        for turn in recent_turns.into_iter().rev() {
            if turn.actor == "director" {
                let ts = turn.ended_at.as_ref().unwrap_or(&turn.started_at);
                if latest_director_turn_at
                    .as_deref()
                    .is_none_or(|prev| ts.as_str() > prev)
                {
                    latest_director_turn_at = Some(ts.clone());
                }
            }
            if let Some(bid) = turn.build_id.clone() {
                build_turn_runs.entry(bid).or_default().push(turn);
            }
        }
        for turns in build_turn_runs.values_mut() {
            turns.sort_by(|a, b| a.started_at.cmp(&b.started_at).then(a.id.cmp(&b.id)));
        }

        let tickets = board.list_tickets(None)?;

        let mut raw_channels = board.list_channels()?;
        raw_channels.sort_by(|a, b| channel_sort_key(a).cmp(&channel_sort_key(b)));
        let channels: Vec<TuiChannelSummary> = raw_channels
            .into_iter()
            .map(|ch| TuiChannelSummary {
                id: ch.id,
                kind: ch.kind,
                build_id: ch.build_id,
                pinned_summary: ch.pinned_summary,
            })
            .collect();

        let active_turn_runs = board.list_active_turn_runs()?;
        let pending_wakes = board.list_pending_wakes(None)?;
        let runner_overrides = board.list_runner_overrides(false)?;
        let director_fallback_hold = board
            .director_fallback_hold()?
            .as_ref()
            .map(DirectorFallbackHold::from_lease);

        let mut queued_build_ids: HashSet<String> = HashSet::new();
        for job in board.list_specialist_jobs(None, Some("queued"))? {
            queued_build_ids.insert(job.build_id);
        }
        let slug_to_id: HashMap<&str, &str> = builds
            .iter()
            .map(|b| (b.slug.as_str(), b.id.as_str()))
            .collect();
        for wake in &pending_wakes {
            if let Some((_, slug)) = wake.target.split_once(':')
                && let Some(&bid) = slug_to_id.get(slug)
            {
                queued_build_ids.insert(bid.to_string());
            }
        }

        let director_briefing = channels
            .iter()
            .find(|c| c.id == "general")
            .and_then(|c| c.pinned_summary.clone());
        let director_messages =
            board.read_messages(Some("general"), None, None, MAX_CHANNEL_MESSAGES)?;
        let director_active = active_turn_runs.iter().any(|t| t.actor == "director");
        let director_wakes = board.list_active_wakes("director")?;
        let latest_director_msg_id = director_messages
            .iter()
            .rev()
            .find(|m| m.author == "director")
            .map(|m| m.id);
        let active_director_turn_ids: HashSet<&str> = active_turn_runs
            .iter()
            .filter(|t| t.actor == "director")
            .map(|t| t.id.as_str())
            .collect();
        let general_reply_state = compute_general_reply_state(
            &director_wakes,
            &active_director_turn_ids,
            latest_director_msg_id,
        );
        let latest_director_msg_at = director_messages
            .iter()
            .rev()
            .find(|m| m.author == "director")
            .map(|m| m.created_at.clone());
        let director_last_seen_at = match (latest_director_turn_at, latest_director_msg_at) {
            (Some(a), Some(b)) => Some(if a >= b { a } else { b }),
            (a, b) => a.or(b),
        };

        let mut loaded_channel_id = None;
        let mut loaded_channel_pinned_summary = None;
        let mut loaded_channel_messages = Vec::new();
        let mut loaded_channel_build = None;
        let mut loaded_channel_receipt = None;
        let mut target_agent_turn: Option<TurnRun> = None;

        if let Some(target) = feed_target {
            match target {
                FeedLoadTarget::Channel(cid) => {
                    if let Some(ch) = channels.iter().find(|c| c.id == *cid) {
                        loaded_channel_id = Some(ch.id.clone());
                        loaded_channel_pinned_summary = ch.pinned_summary.clone();
                        loaded_channel_messages = if ch.id == "general" {
                            director_messages.clone()
                        } else {
                            board.read_messages(Some(&ch.id), None, None, MAX_CHANNEL_MESSAGES)?
                        };

                        if ch.kind == "build" || ch.id.starts_with("build-") {
                            let resolved_build = builds
                                .iter()
                                .find(|b| {
                                    ch.build_id.as_deref() == Some(b.id.as_str())
                                        || build_channel_id(&b.slug) == ch.id
                                })
                                .cloned()
                                .or_else(|| {
                                    ch.id
                                        .strip_prefix("build-")
                                        .and_then(|slug| board.get_build_by_slug(slug).ok())
                                        .flatten()
                                });

                            if let Some(build) = resolved_build {
                                let receipt = if let Some(rid) = build.verify_receipt_id.as_deref()
                                {
                                    match board.get_verify_receipt(rid)? {
                                        Some(r) => Some(r),
                                        None => board
                                            .list_verify_receipts(&build.id, 1)?
                                            .into_iter()
                                            .next(),
                                    }
                                } else {
                                    board.list_verify_receipts(&build.id, 1)?.into_iter().next()
                                };

                                if let Some(receipt) = receipt {
                                    let (log_lines, log_truncated, log_error) =
                                        read_receipt_log_excerpt(
                                            &self.repo_root,
                                            &receipt.log_path,
                                        );
                                    loaded_channel_receipt = Some(LoadedVerifyReceipt {
                                        receipt,
                                        log_lines,
                                        log_truncated,
                                        log_error,
                                    });
                                }
                                loaded_channel_build = Some(build);
                            }
                        }
                    }
                    self.sync_tailed_turn(None);
                }
                FeedLoadTarget::Agent(turn_id) => {
                    target_agent_turn = active_turn_runs
                        .iter()
                        .find(|t| t.id == *turn_id)
                        .cloned()
                        .or_else(|| board.get_turn_run(turn_id).ok().flatten());
                    self.sync_tailed_turn(target_agent_turn.clone());
                    let _ = self.poll_tailed_transcript();
                }
            }
        } else {
            self.sync_tailed_turn(None);
        }

        self.last_snapshot = Some(snapshot_token);
        self.last_feed_target = feed_target.cloned();

        Ok(TuiDataSnapshot {
            builds,
            build_turn_runs,
            queued_build_ids,
            tickets,
            channels,
            active_turn_runs,
            director_briefing,
            director_messages,
            director_active,
            general_reply_state,
            director_last_seen_at,
            runner_overrides,
            director_fallback_hold,
            loaded_channel_id,
            loaded_channel_pinned_summary,
            loaded_channel_messages,
            loaded_channel_build,
            loaded_channel_receipt,
            loaded_agent_turn: self.tailed_turn.clone().or(target_agent_turn),
            loaded_agent_events: self.live_events.iter().cloned().collect(),
            loaded_agent_raw_lines: self.raw_lines.clone(),
        })
    }

    pub fn poll_updates(&mut self, feed_target: Option<&FeedLoadTarget>) -> Result<TuiPollUpdate> {
        let board = Board::open(&self.db_path)?;
        let curr_snapshot = board.change_snapshot("user")?;

        let target_changed = self.last_feed_target.as_ref() != feed_target;
        let board_changed = self.last_snapshot.as_ref() != Some(&curr_snapshot);

        if board_changed || target_changed {
            drop(board);
            let full = self.load_full(feed_target)?;
            return Ok(TuiPollUpdate::Full(Box::new(full)));
        }

        // Board & selection unchanged: still tail the focused `@agent`'s transcript file
        // so live streamed output appears immediately between SQLite writes.
        if self.poll_tailed_transcript() {
            return Ok(TuiPollUpdate::AgentStreamOnly {
                agent_turn: self.tailed_turn.clone().map(Box::new),
                events: self.live_events.iter().cloned().collect(),
                raw_lines: self.raw_lines.clone(),
            });
        }

        Ok(TuiPollUpdate::Unchanged)
    }

    fn sync_tailed_turn(&mut self, next_turn: Option<TurnRun>) {
        let same = match (&self.tailed_turn, &next_turn) {
            (Some(a), Some(b)) => a.id == b.id && a.transcript_path == b.transcript_path,
            (None, None) => true,
            _ => false,
        };
        if !same {
            self.tailed_turn = next_turn;
            self.transcript_offset = 0;
            self.live_events.clear();
            self.raw_lines.clear();
        } else if let Some(next) = next_turn {
            self.tailed_turn = Some(next);
        }
    }

    fn poll_tailed_transcript(&mut self) -> bool {
        let Some(turn) = self.tailed_turn.as_ref() else {
            return false;
        };
        let Some(rel_path) = turn.transcript_path.as_deref() else {
            return false;
        };
        let Ok(full_path) = resolve_artifact_path(&self.repo_root, rel_path) else {
            return false;
        };
        let Ok(meta) = fs::metadata(&full_path) else {
            return false;
        };
        let file_len = meta.len();
        if file_len < self.transcript_offset {
            self.transcript_offset = 0;
            self.live_events.clear();
            self.raw_lines.clear();
        }
        if file_len == self.transcript_offset {
            return false;
        }
        let Ok((events, next_offset)) =
            read_transcript_events_from_offset(&full_path, &turn.runner, self.transcript_offset)
        else {
            return false;
        };
        self.transcript_offset = next_offset;

        // Refresh bounded raw log tail for raw-view toggle (`r`).
        if let Ok(content) = fs::read_to_string(&full_path) {
            let all_lines: Vec<&str> = content.lines().collect();
            let start = all_lines.len().saturating_sub(MAX_RAW_LINES);
            self.raw_lines = all_lines[start..]
                .iter()
                .map(|s| (*s).to_string())
                .collect();
        }

        if events.is_empty() {
            return false;
        }
        for ev in events {
            while self.live_events.len() >= MAX_LIVE_EVENTS {
                self.live_events.pop_front();
            }
            self.live_events.push_back(ev);
        }
        true
    }
}

fn channel_sort_key(ch: &Channel) -> (u8, usize, &str) {
    if ch.kind == "repo" {
        if let Some(pos) = REPO_CHANNELS.iter().position(|&c| c == ch.id) {
            (0, pos, ch.id.as_str())
        } else {
            (1, 0, ch.id.as_str())
        }
    } else {
        (2, 0, ch.id.as_str())
    }
}

/// Validates and resolves an artifact-relative path strictly inside `<repo_root>/.autobuild/artifacts/`.
fn resolve_artifact_path(repo_root: &Path, rel_path: &str) -> Result<PathBuf> {
    if rel_path.is_empty()
        || rel_path.contains('\0')
        || rel_path.contains('\\')
        || rel_path.starts_with('/')
    {
        bail!("artifact path must be a safe relative path");
    }

    let mut normal_parts = Vec::new();
    for comp in Path::new(rel_path).components() {
        match comp {
            Component::Normal(seg) => normal_parts.push(seg),
            _ => bail!("artifact path contains forbidden components"),
        }
    }
    if normal_parts.is_empty() {
        bail!("artifact path must not be empty");
    }

    let canon_repo = fs::canonicalize(repo_root).context("failed to canonicalize repo_root")?;
    let artifacts_root = canon_repo.join(".autobuild").join("artifacts");
    let canon_artifacts = match fs::canonicalize(&artifacts_root) {
        Ok(c) => {
            if !c.starts_with(&canon_repo) {
                bail!(".autobuild/artifacts escapes repository root");
            }
            c
        }
        Err(err) if err.kind() == ErrorKind::NotFound => {
            let mut target = artifacts_root;
            for part in normal_parts {
                target.push(part);
            }
            return Ok(target);
        }
        Err(err) => return Err(err).context("failed to resolve .autobuild/artifacts"),
    };

    let mut cur = canon_artifacts.clone();
    for part in normal_parts {
        cur.push(part);
        match fs::symlink_metadata(&cur) {
            Ok(_) => {
                let canon_cur =
                    fs::canonicalize(&cur).context("cannot verify artifact path containment")?;
                if !canon_cur.starts_with(&canon_artifacts) {
                    bail!("artifact path escapes .autobuild/artifacts");
                }
            }
            Err(err) if err.kind() == ErrorKind::NotFound => break,
            Err(err) => return Err(err).context("failed to stat artifact path"),
        }
    }

    Ok(cur)
}

/// Derives whether the Director is queued or actively replying to an unanswered
/// message in `#general`, ignoring unrelated background turns (e.g., `#merges`,
/// `#intake`, timers, or health checks).
pub(crate) fn compute_general_reply_state(
    director_wakes: &[Wake],
    active_director_turn_ids: &HashSet<&str>,
    latest_director_msg_id: Option<i64>,
) -> GeneralReplyState {
    let mut has_queued = false;
    for wake in director_wakes {
        if wake.channel_id.as_deref() != Some("general") {
            continue;
        }
        let Some(msg_id) = wake.message_id else {
            continue;
        };
        if latest_director_msg_id.is_some_and(|dir_id| dir_id > msg_id) {
            continue;
        }
        if wake.status == "running" {
            let claimed_active = match wake.claimed_by_turn_id.as_deref() {
                Some(tid) => active_director_turn_ids.contains(tid),
                None => !active_director_turn_ids.is_empty(),
            };
            if claimed_active {
                return GeneralReplyState::Replying;
            }
        } else if wake.status == "pending" {
            has_queued = true;
        }
    }
    if has_queued {
        GeneralReplyState::Queued
    } else {
        GeneralReplyState::Idle
    }
}

/// Loads a bounded, sanitized tail of a Verify Receipt log file strictly inside
/// `<repo_root>/.autobuild/artifacts/`.
///
/// Always checks `metadata.is_file()` before opening so FIFOs/directories cannot hang
/// or error the UI thread, and reports missing/invalid logs via `log_error`.
pub(crate) fn read_receipt_log_excerpt(
    repo_root: &Path,
    log_path: &str,
) -> (Vec<String>, bool, Option<String>) {
    let full_path = match resolve_artifact_path(repo_root, log_path) {
        Ok(p) => p,
        Err(err) => return (Vec::new(), false, Some(format!("invalid log path: {err}"))),
    };

    let meta = match fs::metadata(&full_path) {
        Ok(m) => m,
        Err(err) => return (Vec::new(), false, Some(format!("log unavailable: {err}"))),
    };
    if !meta.is_file() {
        return (
            Vec::new(),
            false,
            Some("log path is not a regular file".to_string()),
        );
    }

    let mut file = match File::open(&full_path) {
        Ok(f) => f,
        Err(err) => {
            return (
                Vec::new(),
                false,
                Some(format!("failed to open log: {err}")),
            );
        }
    };

    let file_len = meta.len();
    let mut byte_truncated = false;
    if file_len > MAX_RECEIPT_LOG_BYTES {
        if let Err(err) = file.seek(SeekFrom::Start(file_len - MAX_RECEIPT_LOG_BYTES)) {
            return (
                Vec::new(),
                false,
                Some(format!("failed to seek log: {err}")),
            );
        }
        byte_truncated = true;
    }

    let mut buf = Vec::new();
    if let Err(err) = file.take(MAX_RECEIPT_LOG_BYTES).read_to_end(&mut buf) {
        return (
            Vec::new(),
            false,
            Some(format!("failed to read log: {err}")),
        );
    }

    let text = String::from_utf8_lossy(&buf);
    let mut raw_lines: Vec<&str> = text.lines().collect();
    if byte_truncated && raw_lines.len() > 1 {
        raw_lines.remove(0);
    }

    let line_truncated = raw_lines.len() > MAX_RECEIPT_LOG_LINES;
    let start = raw_lines.len().saturating_sub(MAX_RECEIPT_LOG_LINES);
    let sanitized: Vec<String> = raw_lines[start..]
        .iter()
        .map(|l| sanitize_log_line(l))
        .collect();

    (sanitized, byte_truncated || line_truncated, None)
}

/// Strips complete ANSI escape sequences (CSI, OSC, DCS/PM/APC, 2-byte ESC),
/// expands `\t` to 4 spaces, and removes remaining control characters while
/// preserving all printable ASCII and valid multi-byte UTF-8.
pub(crate) fn sanitize_log_line(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut chars = line.chars().peekable();

    while let Some(ch) = chars.next() {
        if ch == '\x1b' {
            match chars.peek().copied() {
                // CSI: ESC [ <params 0x30..=0x3F>* <intermediates 0x20..=0x2F>* <final 0x40..=0x7E>
                Some('[') => {
                    chars.next();
                    for c in chars.by_ref() {
                        if ('@'..='~').contains(&c) {
                            break;
                        }
                    }
                }
                // OSC: ESC ] ... (BEL | ST)
                Some(']') => {
                    chars.next();
                    while let Some(c) = chars.next() {
                        if c == '\x07' {
                            break;
                        }
                        if c == '\x1b' && chars.peek() == Some(&'\\') {
                            chars.next();
                            break;
                        }
                    }
                }
                // DCS / SOS / PM / APC: ESC (P|X|^|_) ... ST
                Some('P' | 'X' | '^' | '_') => {
                    chars.next();
                    while let Some(c) = chars.next() {
                        if c == '\x1b' && chars.peek() == Some(&'\\') {
                            chars.next();
                            break;
                        }
                    }
                }
                // nF sequence: ESC <intermediates 0x20..=0x2F>+ <final 0x30..=0x7E>
                Some(c) if (' '..='/').contains(&c) => {
                    chars.next();
                    for c2 in chars.by_ref() {
                        if ('0'..='~').contains(&c2) {
                            break;
                        }
                    }
                }
                // 2-byte Fe/Fp/Fs sequence: ESC <0x30..=0x7E>
                Some(c) if ('0'..='~').contains(&c) => {
                    chars.next();
                }
                _ => {}
            }
            continue;
        }

        if ch == '\t' {
            out.push_str("    ");
        } else if !ch.is_control() {
            out.push(ch);
        }
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::board::CommandResultRecord;
    use crate::config::artifacts_dir;
    use tempfile::TempDir;

    fn setup_board() -> (TempDir, Board) {
        let dir = TempDir::new().unwrap();
        let art = artifacts_dir(dir.path());
        fs::create_dir_all(art.join("verify")).unwrap();
        let board = Board::open_and_init(&board_db_path(dir.path())).unwrap();
        (dir, board)
    }

    #[test]
    fn load_full_populates_build_and_receipt_only_for_build_channels() {
        let (dir, mut board) = setup_board();
        let b_with = board
            .create_build(
                "t-1-with-receipt",
                None,
                "main-v2",
                "ab/t-1-with-receipt",
                "/tmp/wt1",
                Some("11111112222222"),
                25,
            )
            .unwrap();
        let b_without = board
            .create_build(
                "t-2-no-receipt",
                None,
                "main-v2",
                "ab/t-2-no-receipt",
                "/tmp/wt2",
                Some("33333334444444"),
                25,
            )
            .unwrap();

        let log_rel = "verify/t-1.log";
        fs::write(
            artifacts_dir(dir.path()).join(log_rel),
            "==> $ cargo test\nok 10 passed\n<== exit_code=0 duration_ms=420\n",
        )
        .unwrap();
        board
            .record_verify_receipt(
                &b_with.id,
                "11111112222222",
                "aaaaaaa0000000",
                true,
                true,
                &[CommandResultRecord {
                    cmd: "cargo test".to_string(),
                    exit_code: 0,
                    duration_ms: 420,
                }],
                log_rel,
            )
            .unwrap();
        drop(board);

        let mut loader = TuiDataLoader::new(dir.path().to_path_buf());

        // Repo channel -> neither build nor receipt
        let snap_gen = loader
            .load_full(Some(&FeedLoadTarget::Channel("general".to_string())))
            .unwrap();
        assert!(snap_gen.loaded_channel_build.is_none());
        assert!(snap_gen.loaded_channel_receipt.is_none());

        // Build without receipt -> build loaded, receipt None
        let snap_no = loader
            .load_full(Some(&FeedLoadTarget::Channel(build_channel_id(
                &b_without.slug,
            ))))
            .unwrap();
        assert_eq!(
            snap_no.loaded_channel_build.as_ref().unwrap().slug,
            b_without.slug
        );
        assert!(snap_no.loaded_channel_receipt.is_none());

        // Build with receipt -> build + receipt + log lines loaded
        let snap_yes = loader
            .load_full(Some(&FeedLoadTarget::Channel(build_channel_id(
                &b_with.slug,
            ))))
            .unwrap();
        assert_eq!(
            snap_yes.loaded_channel_build.as_ref().unwrap().slug,
            b_with.slug
        );
        let loaded = snap_yes.loaded_channel_receipt.as_ref().unwrap();
        assert!(loaded.receipt.passed && loaded.receipt.clean);
        assert!(!loaded.log_truncated);
        assert!(loaded.log_error.is_none());
        assert_eq!(loaded.log_lines.len(), 3);
        assert_eq!(loaded.log_lines[0], "==> $ cargo test");
    }

    #[test]
    fn receipt_log_handles_missing_traversal_directory_and_truncation() {
        let (dir, _board) = setup_board();
        let art = artifacts_dir(dir.path());

        // 1. Missing file
        let (lines, trunc, err) = read_receipt_log_excerpt(dir.path(), "verify/missing.log");
        assert!(lines.is_empty());
        assert!(!trunc);
        assert!(err.as_deref().unwrap().contains("log unavailable"));

        // 2. Path traversal rejected
        let (lines, trunc, err) = read_receipt_log_excerpt(dir.path(), "../outside.log");
        assert!(lines.is_empty());
        assert!(!trunc);
        assert!(err.as_deref().unwrap().contains("invalid log path"));

        // 3. Directory rejected before open
        fs::create_dir_all(art.join("verify/a_dir")).unwrap();
        let (lines, trunc, err) = read_receipt_log_excerpt(dir.path(), "verify/a_dir");
        assert!(lines.is_empty());
        assert!(!trunc);
        assert!(err.as_deref().unwrap().contains("not a regular file"));

        // 4. Line-cap truncation (small file < 64 KiB, > 120 lines) sets log_truncated = true
        let many_lines: String = (0..180).map(|i| format!("line-{i:03}\n")).collect();
        fs::write(art.join("verify/many_lines.log"), &many_lines).unwrap();
        let (lines, trunc, err) = read_receipt_log_excerpt(dir.path(), "verify/many_lines.log");
        assert!(err.is_none());
        assert!(trunc, "line-capped log must set log_truncated = true");
        assert_eq!(lines.len(), MAX_RECEIPT_LOG_LINES);
        assert_eq!(lines.first().unwrap(), "line-060");
        assert_eq!(lines.last().unwrap(), "line-179");

        // 5. Byte-cap truncation (> 64 KiB with multi-byte UTF-8) stays bounded & valid UTF-8
        let mut huge = String::new();
        for i in 0..2500 {
            huge.push_str(&format!(
                "entry-{i:04}: ✓ café 日本語 — payload padding for byte cap\n"
            ));
        }
        assert!(huge.len() as u64 > MAX_RECEIPT_LOG_BYTES);
        fs::write(art.join("verify/huge_utf8.log"), &huge).unwrap();
        let (lines, trunc, err) = read_receipt_log_excerpt(dir.path(), "verify/huge_utf8.log");
        assert!(err.is_none());
        assert!(trunc);
        assert_eq!(lines.len(), MAX_RECEIPT_LOG_LINES);
        assert!(lines.last().unwrap().contains("entry-2499: ✓ café 日本語"));
    }

    #[cfg(unix)]
    #[test]
    fn receipt_log_rejects_fifo_without_blocking() {
        let (dir, _board) = setup_board();
        let fifo = artifacts_dir(dir.path()).join("verify/pipe.log");
        let status = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .expect("invoke mkfifo");
        assert!(status.success(), "mkfifo failed");

        let (lines, trunc, err) = read_receipt_log_excerpt(dir.path(), "verify/pipe.log");
        assert!(lines.is_empty());
        assert!(!trunc);
        assert!(
            err.as_deref().unwrap().contains("not a regular file"),
            "expected non-regular-file error for FIFO, got {err:?}"
        );
    }

    #[test]
    fn sanitize_log_line_strips_ansi_csi_osc_and_control_chars_preserving_utf8() {
        let raw = "\x1b[1;31mFAIL\x1b[0m\t\x1b]0;term title\x07\x1b]8;;https://example.com\x1b\\link\x1b]8;;\x1b\\ \r\x00✓ 日本語";
        assert_eq!(sanitize_log_line(raw), "FAIL    link ✓ 日本語");
        assert_eq!(sanitize_log_line("\x1b[31"), "");
    }

    fn pending_png(fill: u8) -> PendingAttachment {
        let mut bytes = b"\x89PNG\r\n\x1a\n".to_vec();
        bytes.extend_from_slice(&[fill; 32]);
        PendingAttachment {
            display_name: "image-1.png".to_string(),
            ext: "png",
            bytes,
        }
    }

    fn attachment_files(repo: &Path) -> Vec<PathBuf> {
        match fs::read_dir(artifacts_dir(repo).join("attachments")) {
            Ok(rd) => rd.map(|e| e.unwrap().path()).collect(),
            Err(_) => Vec::new(),
        }
    }

    #[test]
    fn post_director_message_persists_images_and_attaches_refs() {
        let (dir, board) = setup_board();
        drop(board);
        let loader = TuiDataLoader::new(dir.path().to_path_buf());
        let img = pending_png(3);
        let msg = loader
            .post_director_message("  look at this  ", std::slice::from_ref(&img))
            .unwrap();
        assert_eq!(msg.body, "look at this");
        assert_eq!(msg.attachments.len(), 1);
        let att = &msg.attachments[0];
        assert_eq!(att.kind, "image");
        assert!(
            att.reference.starts_with("attachments/img_"),
            "{}",
            att.reference
        );
        let resolved = crate::board::resolve_artifact_ref(dir.path(), &att.reference).unwrap();
        assert_eq!(fs::read(&resolved).unwrap(), img.bytes);

        // Image-only posts work; empty posts without images bail.
        let only = loader.post_director_message("", &[pending_png(4)]).unwrap();
        assert_eq!(only.body, "");
        assert_eq!(only.attachments.len(), 1);
        assert!(loader.post_director_message("   ", &[]).is_err());

        let svc = Service::for_repo(dir.path().to_path_buf(), "user".to_string(), None).unwrap();
        let read = svc.msg_read("general", None, None, 50).unwrap();
        assert_eq!(read.len(), 2);
        assert_eq!(read[0].attachments.len(), 1);
        assert_eq!(attachment_files(dir.path()).len(), 2);
    }

    #[test]
    fn failed_board_post_removes_written_images() {
        let (dir, board) = setup_board();
        drop(board);
        let db = board_db_path(dir.path());
        fs::remove_file(&db).unwrap();
        fs::create_dir(&db).unwrap();
        let loader = TuiDataLoader::new(dir.path().to_path_buf());
        assert!(
            loader
                .post_director_message("hi", &[pending_png(1)])
                .is_err()
        );
        assert!(attachment_files(dir.path()).is_empty(), "no orphaned files");
    }

    #[cfg(unix)]
    #[test]
    fn escaping_attachment_dirs_refuse_send_without_outside_writes() {
        use std::os::unix::fs::symlink;
        for case in ["artifacts", "attachments"] {
            let (dir, board) = setup_board();
            drop(board);
            let outside = TempDir::new().unwrap();
            let arts = artifacts_dir(dir.path());
            if case == "artifacts" {
                fs::rename(&arts, dir.path().join("old-artifacts")).unwrap();
                symlink(outside.path(), &arts).unwrap();
            } else {
                symlink(outside.path(), arts.join("attachments")).unwrap();
            }
            let loader = TuiDataLoader::new(dir.path().to_path_buf());
            let err = loader
                .post_director_message("hi", &[pending_png(1)])
                .unwrap_err();
            assert!(format!("{err:#}").contains("escapes"), "{case}: {err:#}");
            assert_eq!(fs::read_dir(outside.path()).unwrap().count(), 0, "{case}");
            let svc =
                Service::for_repo(dir.path().to_path_buf(), "user".to_string(), None).unwrap();
            assert!(svc.msg_read("general", None, None, 50).unwrap().is_empty());
        }
    }

    #[cfg(unix)]
    #[test]
    fn symlink_at_final_name_refuses_send_and_keeps_draft() {
        use crate::tui::app::{App, AppAction};
        use std::os::unix::fs::symlink;

        let (dir, board) = setup_board();
        drop(board);
        let outside = TempDir::new().unwrap();
        let attach_dir = attachments::prepare_attachments_dir(dir.path()).unwrap();
        symlink(
            outside.path().join("target.png"),
            attach_dir.join("img_evil.png"),
        )
        .unwrap();
        struct Reset;
        impl Drop for Reset {
            fn drop(&mut self) {
                attachments::force_next_attachment_name(None);
            }
        }
        let _reset = Reset;

        let loader = TuiDataLoader::new(dir.path().to_path_buf());
        attachments::force_next_attachment_name(Some("img_evil.png"));
        let err = loader
            .post_director_message("hi", &[pending_png(1)])
            .unwrap_err();
        let kind = err
            .chain()
            .find_map(|e| e.downcast_ref::<std::io::Error>())
            .map(|e| e.kind());
        eprintln!("final-name refusal io kind: {kind:?}");
        assert!(!outside.path().join("target.png").exists());
        assert_eq!(fs::read_dir(outside.path()).unwrap().count(), 0);
        let svc = Service::for_repo(dir.path().to_path_buf(), "user".to_string(), None).unwrap();
        assert!(svc.msg_read("general", None, None, 50).unwrap().is_empty());

        // Through the app-level dispatch, the same failing post keeps text and attachments.
        let mut app = App::new(None, None);
        app.handle_key(crate::tui::parse_key_sequence("i").unwrap()[0]);
        app.composer.insert_str("hi");
        app.composer.add_attachment(pending_png(1)).unwrap();
        let AppAction::SendDirectorMessage(draft) =
            app.handle_key(crate::tui::parse_key_sequence("Enter").unwrap()[0])
        else {
            panic!("expected send");
        };
        attachments::force_next_attachment_name(Some("img_evil.png"));
        let refresh = crate::tui::dispatch_director_send(&mut app, &draft, |d| {
            loader.post_director_message(&d.text, &d.attachments)
        });
        assert!(!refresh);
        assert_eq!(app.composer.text(), "hi");
        assert_eq!(app.composer.attachments().len(), 1);
        assert!(
            app.status_notice
                .as_deref()
                .unwrap()
                .contains("Send failed")
        );
        assert_eq!(fs::read_dir(outside.path()).unwrap().count(), 0);
    }

    #[test]
    fn general_reply_state_tracks_general_message_wakes_and_ignores_background_turns() {
        let mk_wake = |id: i64,
                       channel: Option<&str>,
                       msg_id: Option<i64>,
                       status: &str,
                       turn: Option<&str>| {
            Wake {
                id,
                target: "director".to_string(),
                reason: "user_message".to_string(),
                channel_id: channel.map(str::to_string),
                message_id: msg_id,
                status: status.to_string(),
                created_at: "2026-01-01T00:00:00Z".to_string(),
                processed_at: None,
                claimed_by_turn_id: turn.map(str::to_string),
            }
        };
        let active_turns: HashSet<&str> = HashSet::from(["trn_dir_1"]);

        // Unrelated background wakes (#merges, message-less health check) stay Idle.
        let bg_wakes = vec![
            mk_wake(1, Some("merges"), Some(10), "running", Some("trn_dir_1")),
            mk_wake(2, None, None, "running", Some("trn_dir_1")),
        ];
        assert_eq!(
            compute_general_reply_state(&bg_wakes, &active_turns, Some(5)),
            GeneralReplyState::Idle
        );

        // Pending `#general` message wake newer than latest director message -> Queued.
        let queued = vec![mk_wake(3, Some("general"), Some(12), "pending", None)];
        assert_eq!(
            compute_general_reply_state(&queued, &active_turns, Some(5)),
            GeneralReplyState::Queued
        );

        // Running `#general` wake claimed by active Director turn -> Replying.
        let replying = vec![mk_wake(
            3,
            Some("general"),
            Some(12),
            "running",
            Some("trn_dir_1"),
        )];
        assert_eq!(
            compute_general_reply_state(&replying, &active_turns, Some(5)),
            GeneralReplyState::Replying
        );

        // Once Director replies in `#general` with id > wake.message_id -> Idle immediately.
        assert_eq!(
            compute_general_reply_state(&replying, &active_turns, Some(13)),
            GeneralReplyState::Idle
        );

        // A follow-up user message newer than the Director's reply re-enters Queued.
        let followup = vec![
            mk_wake(3, Some("general"), Some(12), "running", Some("trn_dir_1")),
            mk_wake(4, Some("general"), Some(14), "pending", None),
        ];
        assert_eq!(
            compute_general_reply_state(&followup, &active_turns, Some(13)),
            GeneralReplyState::Queued
        );
    }
}
