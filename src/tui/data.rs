//! Board snapshot loader, per-agent live transcript tailer, and Director messaging for the TUI.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::fs;
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, bail};

use crate::board::{
    Board, BoardChangeSnapshot, Build, Channel, Message, REPO_CHANNELS, Ticket, TurnRun,
};
use crate::config::board_db_path;
use crate::service::Service;
use crate::stream::{TurnStreamEvent, read_transcript_events_from_offset};

const MAX_LIVE_EVENTS: usize = 300;
const MAX_RAW_LINES: usize = 300;
const MAX_CHANNEL_MESSAGES: i64 = 120;
const MAX_GANTT_TURN_RUNS: i64 = 500;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FeedLoadTarget {
    Channel(String),
    Agent(String), // turn_id
}

#[derive(Debug, Clone)]
pub struct TuiChannelSummary {
    pub id: String,
    pub kind: String,
    pub pinned_summary: Option<String>,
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
    pub director_last_seen_at: Option<String>,

    // Loaded Feed-mode content (either channel messages OR agent stream)
    pub loaded_channel_id: Option<String>,
    pub loaded_channel_pinned_summary: Option<String>,
    pub loaded_channel_messages: Vec<Message>,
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

    /// Posts a message as `user` to `#general` (automatically waking `director`).
    pub fn post_director_message(&self, body: &str) -> Result<Message> {
        let trimmed = body.trim();
        if trimmed.is_empty() {
            bail!("message cannot be empty");
        }
        let svc = Service::for_repo(self.repo_root.clone(), "user".to_string(), None)?;
        svc.msg_post("general", trimmed, None, &[])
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
                pinned_summary: ch.pinned_summary,
            })
            .collect();

        let active_turn_runs = board.list_active_turn_runs()?;
        let pending_wakes = board.list_pending_wakes(None)?;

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
            director_last_seen_at,
            loaded_channel_id,
            loaded_channel_pinned_summary,
            loaded_channel_messages,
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
