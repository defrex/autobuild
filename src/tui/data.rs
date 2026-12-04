//! Read-only Board snapshot loader and live transcript file tailer for the TUI.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::fs;
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, bail};

use crate::board::{
    Board, BoardChangeSnapshot, Build, BuildTelemetry, Channel, ChannelUnread, Message,
    REPO_CHANNELS, SpecialistJob, Ticket, TurnRun, VerifyReceipt, build_channel_id,
};
use crate::config::{Config, DirectorMode, board_db_path};
use crate::stream::{TurnStreamEvent, read_transcript_events_from_offset};

const MAX_LIVE_EVENTS: usize = 200;
const MAX_CHANNEL_MESSAGES: i64 = 100;

#[derive(Debug, Clone)]
pub struct TuiChannelSummary {
    pub id: String,
    pub kind: String,
    pub build_id: Option<String>,
    pub pinned_summary: Option<String>,
    pub unread_count: i64,
    pub mention_count: i64,
    pub attention: bool,
    pub attention_reasons: Vec<&'static str>,
}

#[derive(Debug, Clone)]
pub struct TuiBuildDetail {
    pub build: Build,
    pub ticket: Option<Ticket>,
    pub latest_receipt: Option<VerifyReceipt>,
    pub specialist_jobs: Vec<SpecialistJob>,
    pub turn_runs: Vec<TurnRun>,
}

#[derive(Debug, Clone)]
pub struct TuiDataSnapshot {
    pub repo_name: String,
    pub base_branch: String,
    pub director_mode: String,
    pub builds: Vec<Build>,
    pub build_telemetry: BTreeMap<String, BuildTelemetry>,
    pub tickets: Vec<Ticket>,
    pub channels: Vec<TuiChannelSummary>,
    pub active_turn_runs: Vec<TurnRun>,
    pub pending_wake_count: usize,
    pub selected_channel_id: Option<String>,
    pub selected_channel_pinned_summary: Option<String>,
    pub selected_channel_messages: Vec<Message>,
    pub selected_build_detail: Option<TuiBuildDetail>,
    pub tailed_turn: Option<TurnRun>,
    pub live_events: Vec<TurnStreamEvent>,
}

pub enum TuiPollUpdate {
    Unchanged,
    Full(Box<TuiDataSnapshot>),
    LiveEventsOnly {
        tailed_turn: Option<Box<TurnRun>>,
        live_events: Vec<TurnStreamEvent>,
    },
}

/// Strictly read-only loader that polls SQLite [`BoardChangeSnapshot`] and tails the
/// active in-flight turn's transcript file incrementally.
///
/// Never advances `user` read cursors or acknowledges wakes.
pub struct TuiDataLoader {
    repo_root: PathBuf,
    db_path: PathBuf,
    last_snapshot: Option<BoardChangeSnapshot>,
    last_config_token: Option<(String, String)>,
    last_selected_build: Option<String>,
    last_selected_channel: Option<String>,
    tailed_turn: Option<TurnRun>,
    transcript_offset: u64,
    live_events: VecDeque<TurnStreamEvent>,
}

impl TuiDataLoader {
    pub fn new(repo_root: PathBuf) -> Self {
        let db_path = board_db_path(&repo_root);
        Self {
            repo_root,
            db_path,
            last_snapshot: None,
            last_config_token: None,
            last_selected_build: None,
            last_selected_channel: None,
            tailed_turn: None,
            transcript_offset: 0,
            live_events: VecDeque::new(),
        }
    }

    pub fn load_full(
        &mut self,
        selected_build: Option<&str>,
        selected_channel: Option<&str>,
    ) -> Result<TuiDataSnapshot> {
        let board = Board::open(&self.db_path)?;
        let snapshot_token = board.change_snapshot("user")?;
        let cfg = Config::load(&self.repo_root).unwrap_or_default();
        let config_token = (
            cfg.base_branch.clone(),
            director_mode_str(&cfg.director.mode).to_string(),
        );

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

        let build_telemetry = board.list_build_telemetry()?;
        let tickets = board.list_tickets(None)?;

        let mut raw_channels = board.list_channels()?;
        raw_channels.sort_by(|a, b| channel_sort_key(a).cmp(&channel_sort_key(b)));
        let unread_map: HashMap<String, ChannelUnread> = board
            .list_channel_unreads("user")?
            .into_iter()
            .map(|u| (u.channel_id.clone(), u))
            .collect();

        let channels: Vec<TuiChannelSummary> = raw_channels
            .into_iter()
            .map(|ch| {
                let (unread_count, mention_count) = unread_map
                    .get(&ch.id)
                    .map(|u| (u.unread_count, u.mention_count))
                    .unwrap_or((0, 0));
                let attention_reasons =
                    channel_attention_reasons(&ch.id, unread_count, mention_count);
                let attention = !attention_reasons.is_empty();
                TuiChannelSummary {
                    id: ch.id,
                    kind: ch.kind,
                    build_id: ch.build_id,
                    pinned_summary: ch.pinned_summary,
                    unread_count,
                    mention_count,
                    attention,
                    attention_reasons,
                }
            })
            .collect();

        let active_turn_runs = board.list_active_turn_runs()?;
        let pending_wake_count = board.list_pending_wakes(None)?.len();

        // Determine effective selected build & channel for detail view.
        let effective_build_slug: Option<String> = selected_build
            .and_then(|slug| {
                builds
                    .iter()
                    .find(|b| b.slug == slug)
                    .map(|b| b.slug.clone())
            })
            .or_else(|| {
                if selected_channel.is_none() {
                    builds.first().map(|b| b.slug.clone())
                } else {
                    None
                }
            });

        let selected_build_detail = if let Some(slug) = effective_build_slug.as_deref() {
            if let Some(build) = builds.iter().find(|b| b.slug == slug).cloned() {
                let ticket = match build.ticket_id.as_deref() {
                    Some(tid) => board.get_ticket(tid)?,
                    None => None,
                };
                let latest_receipt = board.list_verify_receipts(&build.id, 1)?.into_iter().next();
                let specialist_jobs = board.list_specialist_jobs(Some(&build.id), None)?;
                let turn_runs = board.list_turn_runs(Some(&build.id), 10)?;
                Some(TuiBuildDetail {
                    build,
                    ticket,
                    latest_receipt,
                    specialist_jobs,
                    turn_runs,
                })
            } else {
                None
            }
        } else {
            None
        };

        let effective_channel_id: Option<String> = selected_channel
            .and_then(|cid| channels.iter().find(|c| c.id == cid).map(|c| c.id.clone()))
            .or_else(|| {
                effective_build_slug
                    .as_deref()
                    .map(build_channel_id)
                    .filter(|cid| channels.iter().any(|c| c.id == *cid))
            })
            .or_else(|| channels.first().map(|c| c.id.clone()));

        let (selected_channel_pinned_summary, selected_channel_messages) =
            if let Some(cid) = effective_channel_id.as_deref() {
                let pinned = channels
                    .iter()
                    .find(|c| c.id == cid)
                    .and_then(|c| c.pinned_summary.clone());
                let msgs = board.read_messages(Some(cid), None, None, MAX_CHANNEL_MESSAGES)?;
                (pinned, msgs)
            } else {
                (None, Vec::new())
            };

        // Pick which active turn to tail: prefer an active turn belonging to the selected build,
        // otherwise fall back to the first active turn run overall.
        let target_active_turn = selected_build_detail
            .as_ref()
            .and_then(|detail| {
                active_turn_runs
                    .iter()
                    .find(|t| t.build_id.as_deref() == Some(detail.build.id.as_str()))
            })
            .or_else(|| active_turn_runs.first())
            .cloned();

        self.sync_tailed_turn(target_active_turn);
        let _ = self.poll_tailed_transcript();

        self.last_snapshot = Some(snapshot_token);
        self.last_config_token = Some(config_token);
        self.last_selected_build = selected_build.map(str::to_string);
        self.last_selected_channel = selected_channel.map(str::to_string);

        let repo_name = self
            .repo_root
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("repo")
            .to_string();

        Ok(TuiDataSnapshot {
            repo_name,
            base_branch: cfg.base_branch,
            director_mode: director_mode_str(&cfg.director.mode).to_string(),
            builds,
            build_telemetry,
            tickets,
            channels,
            active_turn_runs,
            pending_wake_count,
            selected_channel_id: effective_channel_id,
            selected_channel_pinned_summary,
            selected_channel_messages,
            selected_build_detail,
            tailed_turn: self.tailed_turn.clone(),
            live_events: self.live_events.iter().cloned().collect(),
        })
    }

    pub fn poll_updates(
        &mut self,
        selected_build: Option<&str>,
        selected_channel: Option<&str>,
    ) -> Result<TuiPollUpdate> {
        let board = Board::open(&self.db_path)?;
        let curr_snapshot = board.change_snapshot("user")?;
        let cfg = Config::load(&self.repo_root).unwrap_or_default();
        let curr_cfg = (
            cfg.base_branch,
            director_mode_str(&cfg.director.mode).to_string(),
        );

        let selection_changed = self.last_selected_build.as_deref() != selected_build
            || self.last_selected_channel.as_deref() != selected_channel;
        let board_changed = self.last_snapshot.as_ref() != Some(&curr_snapshot)
            || self.last_config_token.as_ref() != Some(&curr_cfg);

        if board_changed || selection_changed {
            drop(board);
            let full = self.load_full(selected_build, selected_channel)?;
            return Ok(TuiPollUpdate::Full(Box::new(full)));
        }

        // Board & selection unchanged: still tail the active turn transcript file
        // so live streamed output appears immediately between SQLite writes.
        if self.poll_tailed_transcript() {
            return Ok(TuiPollUpdate::LiveEventsOnly {
                tailed_turn: self.tailed_turn.clone().map(Box::new),
                live_events: self.live_events.iter().cloned().collect(),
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

fn director_mode_str(mode: &DirectorMode) -> &'static str {
    match mode {
        DirectorMode::Interactive => "interactive",
        DirectorMode::Reactive => "reactive",
    }
}

fn channel_attention_reasons(
    channel_id: &str,
    unread_count: i64,
    mention_count: i64,
) -> Vec<&'static str> {
    let mut reasons = Vec::new();
    if channel_id == "escalations" && unread_count > 0 {
        reasons.push("escalation");
    }
    if channel_id == "merges" && unread_count > 0 {
        reasons.push("merge");
    }
    if mention_count > 0 {
        reasons.push("mention");
    }
    reasons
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
