//! Board snapshot loader, per-agent live transcript tailer, and Director messaging for the TUI.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use anyhow::{Result, bail};

use crate::board::restart::LiveRestartRows;
use crate::board::{
    Board, BoardChangeSnapshot, Build, BuildRunnerOverride, Channel, Message, REPO_CHANNELS,
    RunnerOverride, Ticket, TurnRun, VerifyReceipt, Wake,
};
use crate::config::board_db_path;
use crate::runner_overrides::{DirectorFallbackHold, SpawnOverrideItem};
use crate::service::Service;
use crate::stream::{TurnStreamEvent, UsageAccumulator, read_transcript_events_from_offset};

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
    /// The DM peer for `kind = "dm"` (ADR 025), read from `channels.peer`.
    pub peer: Option<String>,
    /// When the user archived this DM (ADR 027 §4); archived chats are hidden from `CHATS`.
    pub archived_at: Option<String>,
}

#[derive(Debug, Clone)]
pub struct LoadedVerifyReceipt {
    pub receipt: VerifyReceipt,
    pub log_lines: Vec<String>,
    pub log_truncated: bool,
    pub log_error: Option<String>,
}

/// Whether a channel's responder (Director for repo channels, the build's Lead for
/// `#build-<slug>`) is working on (or queued for) a reply to a message in that channel.
/// Detached from unrelated background turns.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ChannelReplyState {
    #[default]
    Idle,
    Queued,
    Replying,
}

#[derive(Debug, Clone)]
pub struct TuiDataSnapshot {
    pub inspection: super::inspect::Rows,
    pub builds: Vec<Build>,
    /// Chronologically ascending `turn_runs` keyed by `build.id`, driving the Gantt chart.
    pub build_turn_runs: BTreeMap<String, Vec<TurnRun>>,
    /// Build IDs that currently have a queued specialist job or pending wake waiting for a turn slot.
    pub queued_build_ids: HashSet<String>,
    /// Chronological non-build turns per channel id for the Agents pane's channel rows
    /// (ADR 029; see [`attribute_channel_turns`]).
    pub channel_turns: BTreeMap<String, Vec<TurnRun>>,
    /// Non-build channels with a pending non-Lead wake (`QUEUED` on the Agents pane).
    pub queued_channels: BTreeSet<String>,
    pub tickets: Vec<Ticket>,
    pub ticket_links: BTreeMap<String, Option<String>>,
    pub channels: Vec<TuiChannelSummary>,
    pub active_turn_runs: Vec<TurnRun>,
    /// Enabled reactive custom roles `(name, description)` the user can DM (ADR 025 §2).
    pub project_leads: Vec<crate::service::ProjectLeadStatus>,
    pub explicit_roster: bool,
    pub dm_reactive_roles: Vec<(String, String)>,
    /// Chat harnesses the user can start a chat agent on (ADR 027 §2).
    pub dm_harnesses: Vec<DmHarness>,
    /// Every chat agent `peer -> (runner, model)`, archived or not (ADR 027).
    pub chat_agents: BTreeMap<String, (String, Option<String>)>,

    pub intake: Option<ReplyResponder>,
    /// Last intake activity for the Pinned header in general.
    pub director_last_seen_at: Option<String>,
    /// Active runner overrides (ADR 009) and the Director fallback hold, shown in the Briefing.
    pub runner_overrides: Vec<RunnerOverride>,
    /// Active per-build overrides and per-spawn jobs (ADR 009 amendment).
    pub build_runner_overrides: Vec<BuildRunnerOverride>,
    pub spawn_runner_overrides: Vec<SpawnOverrideItem>,
    pub director_fallback_hold: Option<DirectorFallbackHold>,
    /// These rows are compared separately because change_snapshot omits them.
    pub mechanical_prs: Vec<crate::board::mechanical_upgrade::MechanicalUpgradePr>,
    /// The Board's stored display timezone (`interface.md` §2): every absolute HH:MM renders here.
    pub display_tz: chrono_tz::Tz,
    /// `board_settings.supervisor_runtime` and `restart_request` (ADR 021 §4), for the top-bar
    /// restart badge. Changes bump `settings_digest`, so the normal poll reloads them.
    pub supervisor_runtime: Option<crate::board::restart::SupervisorRuntime>,
    pub restart_request: Option<crate::board::restart::RestartRequest>,

    // Loaded Channels-tab content (either channel messages OR agent stream)
    pub loaded_channel_id: Option<String>,
    pub loaded_channel_pinned_summary: Option<String>,
    pub loaded_channel_messages: Vec<Message>,
    pub loaded_channel_build: Option<Build>,
    pub loaded_channel_receipt: Option<LoadedVerifyReceipt>,
    /// Wake-backed reply state of the loaded channel (Idle when it has no responder).
    pub loaded_channel_reply_state: ChannelReplyState,
    pub channel_config: std::collections::BTreeMap<String, crate::config::ChannelConfig>,
    pub loaded_agent_turn: Option<TurnRun>,
    pub loaded_agent_events: Vec<TurnStreamEvent>,
    pub loaded_agent_raw_lines: Vec<String>,
    /// Absolute index (within the tailed transcript) of `loaded_agent_events[0]`.
    pub loaded_agent_events_base: u64,
    /// Bumped whenever the tailed transcript's events and raw lines are reset.
    pub loaded_agent_epoch: u32,
    /// Absolute line number of `loaded_agent_raw_lines[0]` in the transcript file.
    pub loaded_agent_raw_start: u64,
    /// Running token total of the tailed transcript (`None` until it reports any usage).
    pub loaded_agent_live_tokens: Option<i64>,
}

/// Window position of a tailed agent transcript, used to anchor selections to content.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct AgentStreamPos {
    pub events_base: u64,
    pub epoch: u32,
    pub raw_start: u64,
}

pub enum TuiPollUpdate {
    Unchanged,
    Full(Box<TuiDataSnapshot>),
    AgentStreamOnly {
        agent_turn: Option<Box<TurnRun>>,
        events: Vec<TurnStreamEvent>,
        raw_lines: Vec<String>,
        pos: AgentStreamPos,
        /// Running token total of the tailed transcript (`None` until it reports any usage).
        live_tokens: Option<i64>,
    },
}

/// Polls SQLite [`BoardChangeSnapshot`] and incrementally tails the focused `@agent`'s
/// transcript file.
///
/// Read operations never advance `user` read cursors or acknowledge wakes.
pub struct TuiDataLoader {
    pub(super) profile: Option<super::Profile>,
    pub(super) read_only: bool,
    repo_root: PathBuf,
    db_path: PathBuf,
    channel_config: std::collections::BTreeMap<String, crate::config::ChannelConfig>,
    dm_reactive_roles: Vec<(String, String)>,
    dm_harnesses: Vec<DmHarness>,
    /// Which chat harnesses are offered: all built-ins (deterministic headless and test
    /// renders) or those found on a `PATH` captured once at live startup (ADR 027 §2).
    harness_probe: HarnessProbe,
    last_snapshot: Option<BoardChangeSnapshot>,
    last_feed_target: Option<FeedLoadTarget>,
    tailed_turn: Option<TurnRun>,
    transcript_offset: u64,
    live_events: VecDeque<TurnStreamEvent>,
    raw_lines: Vec<String>,
    /// Events popped from the front of `live_events` since the last reset.
    events_base: u64,
    /// Bumped whenever `live_events` / `raw_lines` are cleared.
    transcript_epoch: u32,
    /// Absolute line number of `raw_lines[0]`.
    raw_lines_start: u64,
    /// Every `Usage` event of the tailed transcript, including the per-step ones that never
    /// enter `live_events`.
    live_usage: UsageAccumulator,
    /// `live_usage`'s running total, `None` until a `Usage` event has been seen.
    live_tokens: Option<i64>,
    last_mechanical_prs: Vec<crate::board::mechanical_upgrade::MechanicalUpgradePr>,
    /// The live restart rows of the last full load. A supervisor dying changes no Board row,
    /// so `poll_updates` re-checks liveness against this (#1613).
    last_restart_rows: Option<LiveRestartRows>,
}

impl TuiDataLoader {
    pub fn new(repo_root: PathBuf) -> Self {
        let db_path = board_db_path(&repo_root);
        Self {
            profile: None,
            read_only: false,
            repo_root,
            db_path,
            channel_config: Default::default(),
            dm_reactive_roles: Vec::new(),
            dm_harnesses: Vec::new(),
            harness_probe: HarnessProbe::AllBuiltIn,
            last_snapshot: None,
            last_feed_target: None,
            tailed_turn: None,
            transcript_offset: 0,
            live_events: VecDeque::new(),
            raw_lines: Vec::new(),
            events_base: 0,
            transcript_epoch: 0,
            raw_lines_start: 0,
            live_usage: UsageAccumulator::new(),
            live_tokens: None,
            last_restart_rows: None,
            last_mechanical_prs: vec![],
        }
    }

    fn stream_pos(&self) -> AgentStreamPos {
        AgentStreamPos {
            events_base: self.events_base,
            epoch: self.transcript_epoch,
            raw_start: self.raw_lines_start,
        }
    }

    /// Drops the tailed transcript window and starts a new epoch.
    fn reset_transcript(&mut self) {
        self.transcript_offset = 0;
        self.live_events.clear();
        self.raw_lines.clear();
        self.events_base = 0;
        self.raw_lines_start = 0;
        self.live_usage = UsageAccumulator::new();
        self.live_tokens = None;
        self.transcript_epoch = self.transcript_epoch.wrapping_add(1);
    }

    /// Appends one parsed event to the live window and reports whether anything visible or
    /// token-related changed.
    ///
    /// - Every `Usage` event feeds the running token total; per-step ones
    ///   (`final_total: false`) are then dropped, so they take no window slot and never split a
    ///   delta run.
    /// - A `Text { delta: true }` right after another one is appended to it in place (likewise
    ///   `Thinking { delta: true }`). Merging never pushes, so it never evicts, and the merged
    ///   event keeps its absolute index.
    /// - Anything else is pushed, evicting from the front at [`MAX_LIVE_EVENTS`].
    fn push_live_event(&mut self, ev: TurnStreamEvent) -> bool {
        let mut changed = false;
        if matches!(ev, TurnStreamEvent::Usage { .. }) {
            self.live_usage.ingest_event(&ev);
            let total = self.live_usage.finish().total_tokens;
            if total != self.live_tokens {
                self.live_tokens = total;
                changed = true;
            }
        }
        match (self.live_events.back_mut(), ev) {
            (
                _,
                TurnStreamEvent::Usage {
                    final_total: false, ..
                },
            ) => return changed,
            (
                Some(TurnStreamEvent::Text {
                    text: back,
                    delta: true,
                }),
                TurnStreamEvent::Text { text, delta: true },
            )
            | (
                Some(TurnStreamEvent::Thinking {
                    text: back,
                    delta: true,
                }),
                TurnStreamEvent::Thinking { text, delta: true },
            ) => {
                back.push_str(&text);
            }
            (_, ev) => {
                while self.live_events.len() >= MAX_LIVE_EVENTS {
                    self.live_events.pop_front();
                    self.events_base += 1;
                }
                self.live_events.push_back(ev);
            }
        }
        true
    }

    /// Posts a message as `user` to `channel_id` (a `#general` post wakes `director`), first
    /// persisting any pending images under `.autobuild/artifacts/attachments/`. Images are only
    /// written on send; if the post fails, the files written for it are removed.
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
        if let Some(ctx) = &self.profile {
            let _gate = ctx.writer()?;
            let mut board = ctx.open_existing()?;
            let (atts, written) = attachments::persist_in(&ctx.identity.state, pending, true)?;
            return board
                .profile_post(ctx.current(), channel_id, None, "user", trimmed, &atts)
                .inspect_err(|_| attachments::remove_written(&written));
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

    /// Opens (creating if needed) the user's DM with `peer` (`ab dm open` semantics, ADR 025)
    /// and returns its channel id. Record mode only: the live loop runs [`open_dm`] off the UI
    /// thread.
    pub fn open_dm(&self, peer: &str) -> Result<String> {
        open_dm(&self.repo_root, peer)
    }

    /// Starts a chat agent (`ab dm new` semantics, ADR 027) and returns `(peer, channel id)`.
    /// Record mode only, like [`Self::open_dm`].
    pub fn new_chat(&self, runner: &str, model: Option<&str>) -> Result<(String, String)> {
        new_chat(&self.repo_root, runner, model)
    }

    /// Archives the chat with `peer` (`ab dm archive` semantics). Record mode only.
    pub fn archive_dm(&self, peer: &str) -> Result<String> {
        archive_dm(&self.repo_root, peer)
    }

    /// Sets how chat harnesses are discovered. Only the live loop probes `PATH` (once, at
    /// startup); headless renders, record mode and tests keep [`HarnessProbe::AllBuiltIn`].
    pub fn set_harness_probe(&mut self, probe: HarnessProbe) {
        self.harness_probe = probe;
    }

    pub fn load_full(&mut self, feed_target: Option<&FeedLoadTarget>) -> Result<TuiDataSnapshot> {
        let (board, config) = if let Some(ctx) = &self.profile {
            self.db_path = ctx.identity.db();
            (
                ctx.open_existing()?,
                Service::for_profile_spawn(ctx, "user".into()).config,
            )
        } else {
            let config = crate::board::director_migration::load(&self.repo_root)?;
            if !self.read_only {
                let _gate = crate::context::RuntimeContext::legacy(&self.repo_root)?.writer()?;
                let mut board =
                    Board::open_for_root(&self.db_path, config.explicit_seed(), &self.repo_root)?;
                board.sync_instances(&config, &self.repo_root)?;
                board.ensure_custom_channels(&config.channels)?;
            }
            anyhow::ensure!(self.db_path.exists(), "missing Board");
            (Board::open(&self.db_path)?, config)
        };
        let inspection = super::inspect::Rows::load(&board, self.profile.is_some())?;
        self.channel_config = active_channel_config(&config);
        if let Some(ctx) = &self.profile {
            self.dm_reactive_roles = inspection
                .agents
                .iter()
                .filter(|a| {
                    matches!(a["kind"].as_str(), Some("director" | "reactive"))
                        && board
                            .profile_target(ctx.current(), a["address"].as_str().unwrap())
                            .is_ok()
                })
                .map(|a| {
                    (
                        a["address"].as_str().unwrap().into(),
                        a["home"].as_str().unwrap().into(),
                    )
                })
                .collect();
            self.dm_harnesses.clear();
        } else {
            self.dm_reactive_roles = dm_reactive_roles(&config);
            self.dm_harnesses = dm_harnesses(&config, &self.harness_probe);
        }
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
        // Channel rows share the Gantt's turn horizon: the oldest of the recent turns.
        let channel_turns_since = recent_turns.last().map(|t| t.started_at.clone());
        let intake = board.intake_instance()?.map(|i| ReplyResponder {
            actor: i.id,
            label: i.address,
        });
        let intake_id = intake.as_ref().map(|r| r.actor.as_str());
        let mut latest_director_turn_at: Option<String> = None;
        let mut build_turn_runs: BTreeMap<String, Vec<TurnRun>> = BTreeMap::new();
        for turn in recent_turns.into_iter().rev() {
            if Some(turn.actor.as_str()) == intake_id {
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
        let mut ticket_links = BTreeMap::new();
        let mut stmt = board
            .conn()
            .prepare("SELECT id,source_id,canonical_id FROM tickets WHERE source_id IS NOT NULL")?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            use crate::tickets::identity::{SourceId, TicketKey};
            let key = TicketKey(SourceId(row.get(1)?), row.get(2)?);
            let id: String = row.get(0)?;
            ticket_links.insert(key.link(), Some(id.clone()));
            ticket_links
                .entry(key.1)
                .and_modify(|v| *v = None)
                .or_insert(Some(id));
        }

        let mut raw_channels = board.list_channels()?;
        // Resolve immutable peer bindings before projecting the UI. Keep the
        // historical peer and channel ID intact in the Board.
        let mut peers=board.conn().prepare("SELECT i.address FROM channels c JOIN instances i ON i.id=c.peer_instance_id WHERE c.id=?")?;
        for ch in raw_channels.iter_mut().filter(|c| c.kind == "dm") {
            use rusqlite::OptionalExtension;
            if let Some(address) = peers.query_row([&ch.id], |r| r.get(0)).optional()? {
                ch.peer = Some(address)
            }
        }
        raw_channels.retain(|c| {
            c.kind != "custom" || self.channel_config.get(&c.id).is_some_and(|c| c.enabled)
        });
        raw_channels.sort_by(|a, b| channel_sort_key(a).cmp(&channel_sort_key(b)));
        let channels: Vec<TuiChannelSummary> = raw_channels
            .into_iter()
            .map(|ch| TuiChannelSummary {
                id: ch.id,
                kind: ch.kind,
                build_id: ch.build_id,
                pinned_summary: ch.pinned_summary,
                peer: ch.peer,
                archived_at: ch.archived_at,
            })
            .collect();
        let chat_agents: BTreeMap<String, (String, Option<String>)> = board
            .list_chat_agents()?
            .into_iter()
            .map(|a| (a.peer, (a.runner, a.model)))
            .collect();

        let channel_turns = match channel_turns_since.as_deref() {
            Some(since) => attribute_channel_turns(
                intake_id,
                board.list_channel_turns(since, MAX_GANTT_TURN_RUNS)?,
                &channels,
                &self.channel_config,
            ),
            None => BTreeMap::new(),
        };
        let queued_channels = board.list_queued_channels()?;

        let active_turn_runs = board.list_active_turn_runs()?;
        let pending_wakes = board.list_pending_wakes(None)?;
        let runner_overrides = board.list_runner_overrides(false)?;
        let build_runner_overrides = board.list_build_runner_overrides(None, false)?;
        let spawn_runner_overrides = board
            .list_active_spawn_overrides(None)?
            .into_iter()
            .filter_map(|a| {
                Some(SpawnOverrideItem {
                    build: a.build.slug,
                    role: a.job.role,
                    job_id: a.job.id,
                    requested: a.job.spawn_override?,
                })
            })
            .collect();
        let display_tz = board.display_timezone()?.tz;
        let mechanical_prs = board.list_open_mechanical_upgrade_prs()?;
        // Out-of-process view (#1613): a dead or replaced supervisor's rows read as absent.
        let restart_rows = board.live_restart_rows()?;
        let LiveRestartRows {
            supervisor_runtime,
            restart_request,
        } = restart_rows.clone();
        let director_fallback_hold = if config.roster.is_some() {
            None
        } else {
            board.director_fallback_hold()?
        }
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
            // Only Lead wakes queue a build; `external:<name>` (ADR 019) and others never do.
            if let Some(slug) = wake.target.strip_prefix("lead:")
                && let Some(&bid) = slug_to_id.get(slug)
            {
                queued_build_ids.insert(bid.to_string());
            }
        }

        let latest_director_msg_id = match intake_id {
            Some(id) => board.latest_message_id_by_author_since("general", id, 0)?,
            None => None,
        };
        let latest_director_msg_at = latest_director_msg_id
            .map(|id| board.get_message(id))
            .transpose()?
            .flatten()
            .map(|m| m.created_at);
        let director_last_seen_at = match (latest_director_turn_at, latest_director_msg_at) {
            (Some(a), Some(b)) => Some(if a >= b { a } else { b }),
            (a, b) => a.or(b),
        };

        let mut loaded_channel_id = None;
        let mut loaded_channel_pinned_summary = None;
        let mut loaded_channel_messages = Vec::new();
        let mut loaded_channel_build = None;
        let mut loaded_channel_receipt = None;
        let mut loaded_channel_reply_state = ChannelReplyState::Idle;
        let mut target_agent_turn: Option<TurnRun> = None;

        if let Some(target) = feed_target {
            match target {
                FeedLoadTarget::Channel(cid) => {
                    if let Some(ch) = channels.iter().find(|c| c.id == *cid) {
                        loaded_channel_id = Some(ch.id.clone());
                        loaded_channel_pinned_summary = ch.pinned_summary.clone();
                        loaded_channel_messages =
                            board.read_recent_messages(Some(&ch.id), None, MAX_CHANNEL_MESSAGES)?;
                        // ADR 028: a build channel resolves to its build through the stored
                        // link; builds past the finished cap are looked up directly.
                        let resolved_build = match (ch.kind.as_str(), ch.build_id.as_deref()) {
                            ("build", Some(bid)) => match builds.iter().find(|b| b.id == bid) {
                                Some(b) => Some(b.clone()),
                                None => board.get_build_by_slug(bid)?,
                            },
                            _ => None,
                        };
                        loaded_channel_reply_state = if let Some(r) = reply_responder_for_channel(
                            intake.as_ref(),
                            &ch.id,
                            ch.peer.as_deref(),
                            resolved_build.as_ref().map(|b| b.slug.as_str()),
                            &self.channel_config,
                        ) {
                            let actor_id = resolved_build
                                .as_ref()
                                .and_then(|b| inspection.build(&b.id))
                                .and_then(|v| v["lead_instance_id"].as_str())
                                .map(str::to_owned)
                                .unwrap_or(crate::board::instances::canonical(
                                    board.conn(),
                                    &r.actor,
                                )?);
                            let actor = actor_id.as_str();
                            let wakes = board.list_active_wakes(actor)?;
                            let latest = if ch.id == "general" {
                                latest_director_msg_id
                            } else {
                                board.latest_message_id_by_author_since(&ch.id, actor, 0)?
                            };
                            compute_channel_reply_state(
                                &ch.id,
                                actor,
                                &wakes,
                                &active_turn_runs,
                                latest,
                            )
                        } else {
                            ChannelReplyState::Idle
                        };

                        if let Some(mut build) = resolved_build {
                            let changes = board.list_changes(&build.id)?;
                            let mut receipt = None;
                            let mut labels = Vec::new();
                            for c in &changes {
                                let e = board.inspect_evidence(c, false);
                                let status = match e["integrity"].as_str() {
                                    Some("valid") if e["clean"] == false => "dirty",
                                    Some("valid") if e["passed"] == true => "passed",
                                    Some("valid") => "failed",
                                    Some("invalid") => "invalid",
                                    _ => "none",
                                };
                                let label = if e["stale"] == true {
                                    format!("{status} (stale)")
                                } else {
                                    status.into()
                                };
                                if changes.len() == 1 {
                                    build.verify_status = Some(label);
                                    if e["integrity"] == "valid"
                                        && let Some(id) = &c.verify_receipt_id
                                    {
                                        receipt = board.get_receipt(id).ok().flatten();
                                    }
                                } else {
                                    labels.push(format!("{} {label}", c.name));
                                }
                            }
                            if !labels.is_empty() {
                                build.verify_status = Some(labels.join(", "));
                            }
                            if let Some(receipt) = receipt {
                                let (log_lines, log_truncated, log_error) =
                                    read_receipt_log_excerpt(
                                        board.path().parent().unwrap(),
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
        self.last_restart_rows = Some(restart_rows);
        self.last_mechanical_prs.clone_from(&mechanical_prs);

        Ok(TuiDataSnapshot {
            inspection,
            builds,
            build_turn_runs,
            queued_build_ids,
            channel_turns,
            queued_channels,
            tickets,
            ticket_links,
            channels,
            active_turn_runs,
            intake,
            director_last_seen_at,
            runner_overrides,
            build_runner_overrides,
            spawn_runner_overrides,
            director_fallback_hold,
            display_tz,
            mechanical_prs,
            supervisor_runtime,
            restart_request,
            loaded_channel_id,
            loaded_channel_pinned_summary,
            loaded_channel_messages,
            loaded_channel_build,
            loaded_channel_receipt,
            loaded_channel_reply_state,
            channel_config: self.channel_config.clone(),
            project_leads: crate::service::project_lead_status(&board, &config)?,
            explicit_roster: config.roster.is_some(),
            dm_reactive_roles: self.dm_reactive_roles.clone(),
            dm_harnesses: self.dm_harnesses.clone(),
            chat_agents,
            loaded_agent_turn: self.tailed_turn.clone().or(target_agent_turn),
            loaded_agent_events: self.live_events.iter().cloned().collect(),
            loaded_agent_raw_lines: self.raw_lines.clone(),
            loaded_agent_events_base: self.events_base,
            loaded_agent_epoch: self.transcript_epoch,
            loaded_agent_raw_start: self.raw_lines_start,
            loaded_agent_live_tokens: self.live_tokens,
        })
    }

    pub fn poll_updates(&mut self, feed_target: Option<&FeedLoadTarget>) -> Result<TuiPollUpdate> {
        let (board, config_changed) = if let Some(ctx) = &self.profile {
            (ctx.open_existing()?, false)
        } else {
            let _gate = crate::context::RuntimeContext::legacy(&self.repo_root)?.writer()?;
            let config = crate::board::director_migration::load(&self.repo_root)?;
            (
                Board::open(&self.db_path)?,
                active_channel_config(&config) != self.channel_config
                    || dm_reactive_roles(&config) != self.dm_reactive_roles
                    || dm_harnesses(&config, &self.harness_probe) != self.dm_harnesses,
            )
        };
        let curr_snapshot = board.change_snapshot("user")?;
        let target_changed = self.last_feed_target.as_ref() != feed_target || config_changed;
        let board_changed = self.last_snapshot.as_ref() != Some(&curr_snapshot);
        // Checked before the transcript tail, so a streaming `@agent` never masks a supervisor
        // dying (which changes no Board row) behind `AgentStreamOnly` (#1613).
        let restart_rows_changed = !board_changed
            && !target_changed
            && self.last_restart_rows.as_ref() != Some(&board.live_restart_rows()?);

        if board_changed
            || target_changed
            || restart_rows_changed
            || self.last_mechanical_prs != board.list_open_mechanical_upgrade_prs()?
        {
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
                pos: self.stream_pos(),
                live_tokens: self.live_tokens,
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
            self.reset_transcript();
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
        let Ok(full_path) =
            crate::board::resolve_state_artifact(self.db_path.parent().unwrap(), rel_path)
        else {
            return false;
        };
        let Ok(meta) = fs::metadata(&full_path) else {
            return false;
        };
        let file_len = meta.len();
        let runner = turn.runner.clone();
        // A truncated transcript is a reset the UI must see even if nothing new parses.
        let mut changed = false;
        if file_len < self.transcript_offset {
            self.reset_transcript();
            changed = true;
        }
        if file_len == self.transcript_offset {
            return changed;
        }
        let Ok((events, next_offset)) =
            read_transcript_events_from_offset(&full_path, &runner, self.transcript_offset)
        else {
            return changed;
        };
        self.transcript_offset = next_offset;

        // Refresh bounded raw log tail for raw-view toggle (`r`). Raw-only changes (a partial
        // line growing, a line with no parsed event) propagate too.
        if let Ok(content) = fs::read_to_string(&full_path) {
            let all_lines: Vec<&str> = content.lines().collect();
            let start = all_lines.len().saturating_sub(MAX_RAW_LINES);
            let next: Vec<String> = all_lines[start..]
                .iter()
                .map(|s| (*s).to_string())
                .collect();
            if next != self.raw_lines || start as u64 != self.raw_lines_start {
                self.raw_lines = next;
                self.raw_lines_start = start as u64;
                changed = true;
            }
        }

        for ev in events {
            changed |= self.push_live_event(ev);
        }
        changed
    }
}

fn channel_sort_key(ch: &Channel) -> (u8, usize, &str) {
    if ch.kind == "repo" {
        if let Some(pos) = REPO_CHANNELS.iter().position(|&c| c == ch.id) {
            (0, pos, ch.id.as_str())
        } else {
            (1, 0, ch.id.as_str())
        }
    } else if ch.kind == "custom" {
        (1, 0, ch.id.as_str())
    } else if ch.kind == "dm" {
        (3, 0, ch.id.as_str())
    } else {
        (2, 0, ch.id.as_str())
    }
}

/// The actor whose reply a channel's inline indicator tracks, mirroring post wake routing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplyResponder {
    /// Wake target / turn actor / message author (`director` or `lead:<slug>`).
    pub actor: String,
    /// Short label shown in the indicator (`director`, `lead`, or the custom role name).
    pub label: String,
}

impl ReplyResponder {
    pub(crate) fn legacy() -> Self {
        Self {
            actor: "director".into(),
            label: "director".into(),
        }
    }
}

/// `Service::dm_open` as `user` for the repository at `repo_root`; returns the DM channel id.
pub(super) fn profile_dm(
    ctx: &crate::context::RuntimeContext,
    op: &super::dm::DmOp,
) -> Result<(String, String)> {
    let _guard = ctx.writer()?;
    let mut board = ctx.open_existing()?;
    match op {
        super::dm::DmOp::Open(peer) => {
            let id = board.profile_target(ctx.current(), peer)?;
            let ch = board.ensure_dm_channel(&id)?;
            board.unarchive_dm(&id)?;
            Ok((peer.clone(), ch))
        }
        super::dm::DmOp::Archive { peer, .. } => {
            let id = crate::board::instances::recipient(board.conn(), peer)?;
            Ok((peer.clone(), board.archive_dm(&id)?.channel.id))
        }
        super::dm::DmOp::New { .. } => bail!("Use dm new --dir PATH on a profile Board"),
    }
}

pub(crate) fn open_dm(repo_root: &Path, peer: &str) -> Result<String> {
    let svc = Service::for_repo(repo_root.to_path_buf(), "user".to_string(), None)?;
    Ok(svc.dm_open(peer)?.id)
}

/// `Service::dm_new` as `user`: starts a chat agent and returns `(peer, channel id)` (ADR 027).
pub(crate) fn new_chat(
    repo_root: &Path,
    runner: &str,
    model: Option<&str>,
) -> Result<(String, String)> {
    let svc = Service::for_repo(repo_root.to_path_buf(), "user".to_string(), None)?;
    let (agent, channel) = svc.dm_new(runner, model)?;
    Ok((agent.peer, channel.id))
}

/// `Service::dm_archive` as `user`; returns the archived channel id (ADR 027 §4).
pub(crate) fn archive_dm(repo_root: &Path, peer: &str) -> Result<String> {
    let svc = Service::for_repo(repo_root.to_path_buf(), "user".to_string(), None)?;
    Ok(svc.dm_archive(peer)?.channel.id)
}

/// How Mission Control discovers chat harnesses (ADR 027 §2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HarnessProbe {
    /// Every built-in harness, regardless of `PATH` (deterministic renders and tests).
    AllBuiltIn,
    /// Harnesses whose CLI is on this `PATH`, captured once at live startup.
    Path(Option<std::ffi::OsString>),
}

/// One harness the user can start a chat agent on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DmHarness {
    /// Runner name (`claude`, `codex`, `agy`).
    pub runner: String,
    /// Product name (`Claude Code`, `Codex`, `Antigravity`).
    pub label: String,
    /// Models this config already pairs with the runner: `(model, used by …)`.
    pub models: Vec<(String, String)>,
}

/// Built-in harnesses offered by `probe`, each with the models the config pairs with it
/// (ADR 027 §2): `[director]`, `[director.fallback]` and every `[roles.*]`, where a role's runner
/// inherits `[roles.default].runner` but its model is only its own (never `[roles.default]`'s,
/// which may belong to another runner).
pub(crate) fn dm_harnesses(config: &crate::config::Config, probe: &HarnessProbe) -> Vec<DmHarness> {
    let mut uses: Vec<(String, String, String)> = Vec::new();
    let mut add = |runner: &str, model: Option<&String>, at: String| {
        if let Some(m) = model.map(|m| m.trim()).filter(|m| !m.is_empty()) {
            uses.push((runner.to_string(), m.to_string(), at));
        }
    };
    if let Some(roles) = &config.roster {
        for (name, role) in roles.iter() {
            add(
                &role.launch.runner,
                role.launch.model.as_ref(),
                format!("roles.{name}"),
            );
            if let Some(f) = role.project_lead.as_ref().and_then(|p| p.fallback.as_ref()) {
                add(
                    &f.runner,
                    f.model.as_ref(),
                    format!("roles.{name}.fallback"),
                );
            }
        }
    } else {
        add(
            &config.director.runner,
            config.director.model.as_ref(),
            "director".into(),
        );
        if let Some(f) = &config.director.fallback {
            add(&f.runner, f.model.as_ref(), "director.fallback".into());
        }
        let default_runner = config
            .roles
            .get("default")
            .and_then(|r| r.runner.clone())
            .unwrap_or_else(|| "claude".into());
        for (name, role) in &config.roles {
            let runner = role.runner.as_deref().unwrap_or(&default_runner);
            add(runner, role.model.as_ref(), format!("roles.{name}"));
        }
    }
    crate::board::chat_agents::CHAT_HARNESSES
        .iter()
        .filter(|(runner, _)| match probe {
            HarnessProbe::AllBuiltIn => true,
            HarnessProbe::Path(path) => {
                crate::doctor::runners::find_on_path(runner, path.as_deref()).is_some()
            }
        })
        .map(|(runner, label)| {
            let mut models: Vec<(String, String)> = Vec::new();
            for (r, m, at) in &uses {
                if r != runner {
                    continue;
                }
                match models.iter_mut().find(|(mm, _)| mm == m) {
                    Some((_, w)) => {
                        w.push_str(", ");
                        w.push_str(at);
                    }
                    None => models.push((m.clone(), at.clone())),
                }
            }
            DmHarness {
                runner: (*runner).into(),
                label: (*label).into(),
                models,
            }
        })
        .collect()
}

/// Enabled reactive custom roles as `(name, description)`, in name order: the DM-able roles of
/// the New chat picker (ADR 025 §2).
pub(crate) fn dm_reactive_roles(config: &crate::config::Config) -> Vec<(String, String)> {
    config
        .enabled_reactive_names()
        .into_iter()
        .map(|name| {
            let description = config
                .custom_reactive(&name)
                .and_then(|r| r.description.as_deref())
                .unwrap_or("")
                .trim()
                .to_string();
            (name, description)
        })
        .collect()
}

/// Configured channels with each `responder` narrowed to the *active* one: a disabled or removed
/// reactive custom role responder becomes `None` (no auto-responder while disabled, ADR 024).
pub(crate) fn active_channel_config(
    config: &crate::config::Config,
) -> std::collections::BTreeMap<String, crate::config::ChannelConfig> {
    config
        .channels
        .iter()
        .map(|(name, c)| {
            let mut c = c.clone();
            c.responder = config.active_channel_responder(name).map(str::to_string);
            (name.clone(), c)
        })
        .collect()
}

/// Maps a channel to its responder: repo channels (`#general`, `#intake`, `#merges`,
/// `#escalations`) and enabled custom director channels → Director; enabled custom channels with
/// an active reactive custom role responder → that role; a build's channel (`lead_slug` = the
/// slug of the build linked through `channels.build_id`, ADR 028) → `lead:<slug>`;
/// a DM (`peer` = its `channels.peer`, ADR 025) → the peer (`lead` label for `lead:<slug>`);
/// anything else → `None`. `configured` holds [`active_channel_config`] responders.
pub(crate) fn reply_responder_for_channel(
    intake: Option<&ReplyResponder>,
    channel_id: &str,
    peer: Option<&str>,
    lead_slug: Option<&str>,
    configured: &std::collections::BTreeMap<String, crate::config::ChannelConfig>,
) -> Option<ReplyResponder> {
    if let Some(slug) = lead_slug.filter(|s| !s.is_empty()) {
        return Some(ReplyResponder {
            actor: format!("lead:{slug}"),
            label: "lead".to_string(),
        });
    }
    if let Some(peer) = peer {
        return Some(ReplyResponder {
            actor: peer.to_string(),
            label: if peer.starts_with("lead:") {
                "lead".to_string()
            } else {
                peer.to_string()
            },
        });
    }
    if REPO_CHANNELS.contains(&channel_id) {
        return intake.cloned();
    }
    if let Some(responder) = configured
        .get(channel_id)
        .filter(|c| c.enabled)
        .and_then(|c| c.responder.as_deref())
    {
        return Some(ReplyResponder {
            actor: responder.to_string(),
            label: responder.to_string(),
        });
    }
    None
}

/// Attributes non-build turns to channels for the Agents pane (ADR 029). A turn belongs to every
/// channel of the wakes it claimed. A turn that claimed none falls back to its agent's home:
/// `#general` for the Director (not its chat), else every channel whose *active* responder
/// (`configured` = [`active_channel_config`]) is the actor, else the chat whose peer is the
/// actor. Anything else is dropped. Unknown or archived channel ids are kept; the renderer only
/// draws rows for channels it lists.
pub(crate) fn attribute_channel_turns(
    intake: Option<&str>,
    turns: Vec<crate::board::ChannelTurn>,
    channels: &[TuiChannelSummary],
    configured: &BTreeMap<String, crate::config::ChannelConfig>,
) -> BTreeMap<String, Vec<TurnRun>> {
    let mut out: BTreeMap<String, Vec<TurnRun>> = BTreeMap::new();
    for ct in turns {
        let homes: Vec<String> = if !ct.claimed_channels.is_empty() {
            ct.claimed_channels
        } else if Some(ct.turn.actor.as_str()) == intake {
            vec!["general".to_string()]
        } else {
            let responder_channels: Vec<String> = configured
                .iter()
                .filter(|(_, c)| {
                    c.enabled && c.responder.as_deref() == Some(ct.turn.actor.as_str())
                })
                .map(|(id, _)| id.clone())
                .collect();
            if !responder_channels.is_empty() {
                responder_channels
            } else {
                channels
                    .iter()
                    .filter(|c| c.kind == "dm" && c.peer.as_deref() == Some(ct.turn.actor.as_str()))
                    .map(|c| c.id.clone())
                    .collect()
            }
        };
        for home in homes {
            out.entry(home).or_default().push(ct.turn.clone());
        }
    }
    for turns in out.values_mut() {
        turns.sort_by(|a, b| a.started_at.cmp(&b.started_at).then(a.id.cmp(&b.id)));
    }
    out
}

/// The id of `build_id`'s build channel among `channels` (ADR 028: matched by the stored link,
/// so both `<slug>` and legacy `build-<slug>` names resolve).
pub(crate) fn build_channel_in(channels: &[TuiChannelSummary], build_id: &str) -> Option<String> {
    channels
        .iter()
        .find(|c| c.kind == "build" && c.build_id.as_deref() == Some(build_id))
        .map(|c| c.id.clone())
}

/// Derives whether `responder` is queued or actively replying to an unanswered message in
/// `channel_id`, ignoring unrelated background turns (other channels, timers, health checks).
///
/// A wake counts only when it targets `responder`, is scoped to `channel_id`, carries a
/// `message_id`, and that message is strictly newer than the responder's latest message in
/// the channel. A running wake claimed by an active responder turn → Replying; a running wake
/// not yet stamped with its claiming turn → Replying if any responder turn is active, else
/// Queued (covers the claim → launch gap); a pending wake → Queued.
pub(crate) fn compute_channel_reply_state(
    channel_id: &str,
    responder: &str,
    wakes: &[Wake],
    active_turns: &[TurnRun],
    latest_responder_msg_id: Option<i64>,
) -> ChannelReplyState {
    let responder_turn_ids: HashSet<&str> = active_turns
        .iter()
        .filter(|t| t.actor == responder)
        .map(|t| t.id.as_str())
        .collect();
    let mut has_queued = false;
    for wake in wakes {
        if wake.target != responder || wake.channel_id.as_deref() != Some(channel_id) {
            continue;
        }
        let Some(msg_id) = wake.message_id else {
            continue;
        };
        if latest_responder_msg_id.is_some_and(|latest| latest >= msg_id) {
            continue;
        }
        match wake.status.as_str() {
            "running" => match wake.claimed_by_turn_id.as_deref() {
                Some(tid) => {
                    if responder_turn_ids.contains(tid) {
                        return ChannelReplyState::Replying;
                    }
                }
                None => {
                    if !responder_turn_ids.is_empty() {
                        return ChannelReplyState::Replying;
                    }
                    has_queued = true;
                }
            },
            "pending" => has_queued = true,
            _ => {}
        }
    }
    if has_queued {
        ChannelReplyState::Queued
    } else {
        ChannelReplyState::Idle
    }
}

/// Loads a bounded, sanitized tail of a Verify Receipt log file strictly inside
/// `<board_state>/artifacts/`.
///
/// Always checks `metadata.is_file()` before opening so FIFOs/directories cannot hang
/// or error the UI thread, and reports missing/invalid logs via `log_error`.
pub fn read_receipt_log_excerpt(
    board_state: &Path,
    log_path: &str,
) -> (Vec<String>, bool, Option<String>) {
    let full_path = match crate::board::resolve_state_artifact(board_state, log_path) {
        Ok(p) => p,
        Err(err)
            if err
                .downcast_ref::<std::io::Error>()
                .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound) =>
        {
            return (Vec::new(), false, Some(format!("log unavailable: {err}")));
        }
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

    #[test]
    fn custom_channels_refresh_without_database_change() {
        let (dir, _) = setup_board();
        fs::write(
            dir.path().join("autobuild.toml"),
            "[channels.zebra]\n[channels.feedback]\nresponder='director'\n",
        )
        .unwrap();
        let mut loader = TuiDataLoader::new(dir.path().into());
        let snapshot = loader.load_full(None).unwrap();
        let custom: Vec<_> = snapshot
            .channels
            .iter()
            .filter(|c| c.kind == "custom")
            .map(|c| c.id.as_str())
            .collect();
        assert_eq!(custom, ["feedback", "zebra"]);
        let service = Service::for_repo(dir.path().into(), "user".into(), None).unwrap();
        service
            .msg_pin_summary("feedback", "Pinned feedback")
            .unwrap();
        service
            .msg_post("feedback", "Please review", None, &[])
            .unwrap();
        let target = FeedLoadTarget::Channel("feedback".into());
        let snapshot = loader.load_full(Some(&target)).unwrap();
        assert_eq!(
            snapshot.loaded_channel_reply_state,
            ChannelReplyState::Queued
        );
        assert_eq!(
            snapshot.loaded_channel_pinned_summary.as_deref(),
            Some("Pinned feedback")
        );
        assert_eq!(
            snapshot.loaded_channel_messages.last().unwrap().author,
            "user"
        );
        service
            .msg_post("zebra", "Mention only", None, &[])
            .unwrap();
        let snapshot = loader
            .load_full(Some(&FeedLoadTarget::Channel("zebra".into())))
            .unwrap();
        assert_eq!(snapshot.loaded_channel_reply_state, ChannelReplyState::Idle);
        fs::write(
            dir.path().join("autobuild.toml"),
            "[channels.feedback]\nenabled=false\n[channels.zebra]\ndescription='changed'\n",
        )
        .unwrap();
        let TuiPollUpdate::Full(snapshot) = loader.poll_updates(None).unwrap() else {
            panic!("config-only refresh required")
        };
        assert!(!snapshot.channels.iter().any(|c| c.id == "feedback"));
        fs::write(dir.path().join("autobuild.toml"), "[channels.INVALID]\n").unwrap();
        assert!(loader.load_full(None).is_err());
        assert!(loader.channel_config.contains_key("zebra"));
    }

    /// ADR 028: the loader resolves a build channel's build through `channels.build_id`, in
    /// the new (`<slug>`) and legacy (`build-<slug>`) forms, and past the finished-build cap.
    #[test]
    fn load_full_resolves_build_channels_by_link_in_every_form() {
        let (dir, mut board) = setup_board();
        let fresh = board
            .create_build("fresh", None, "main", "ab/fresh", "/tmp/f", None, 10)
            .unwrap();
        let old = board
            .create_build("old", None, "main", "ab/old", "/tmp/o", None, 10)
            .unwrap();
        let legacy = crate::board::rename_build_channel_to_legacy(board.conn(), &old.id).unwrap();
        // `capped` finishes first, then 50 newer finished builds push it past the cap.
        let capped = board
            .create_build("capped", None, "main", "ab/capped", "/tmp/c", None, 10)
            .unwrap();
        board
            .conn()
            .execute(
                "UPDATE builds SET status='merged',updated_at=? WHERE slug=?",
                rusqlite::params![crate::board::now_rfc3339(), "capped"],
            )
            .unwrap();
        for i in 0..50 {
            let slug = format!("done-{i}");
            board
                .create_build(&slug, None, "main", "ab/x", "/tmp/x", None, 10)
                .unwrap();
            board
                .conn()
                .execute(
                    "UPDATE builds SET status='merged',updated_at=? WHERE slug=?",
                    rusqlite::params![crate::board::now_rfc3339(), &slug],
                )
                .unwrap();
        }
        drop(board);

        let mut loader = TuiDataLoader::new(dir.path().to_path_buf());
        for (channel, build) in [
            ("fresh", &fresh),
            (legacy.as_str(), &old),
            ("capped", &capped),
        ] {
            let snap = loader
                .load_full(Some(&FeedLoadTarget::Channel(channel.to_string())))
                .unwrap();
            assert_eq!(
                snap.loaded_channel_build.as_ref().map(|b| b.id.as_str()),
                Some(build.id.as_str()),
                "{channel}"
            );
        }
        let snap = loader.load_full(None).unwrap();
        assert!(
            !snap.builds.iter().any(|b| b.id == capped.id),
            "`capped` is past the finished cap"
        );
        assert_eq!(
            build_channel_in(&snap.channels, &old.id).as_deref(),
            Some("build-old")
        );
        assert_eq!(
            build_channel_in(&snap.channels, &fresh.id).as_deref(),
            Some("fresh")
        );
        assert_eq!(build_channel_in(&snap.channels, "bld_missing"), None);
    }

    fn setup_board() -> (TempDir, Board) {
        let dir = TempDir::new().unwrap();
        let art = artifacts_dir(dir.path());
        fs::create_dir_all(art.join("verify")).unwrap();
        let board = Board::open_and_init(&board_db_path(dir.path())).unwrap();
        (dir, board)
    }

    #[test]
    fn poll_refreshes_inspection_for_holds_and_pauses() -> anyhow::Result<()> {
        let (dir, mut board) = setup_board();
        let mut loader = TuiDataLoader::new(dir.path().into());
        let turn = board.start_turn_run(None, "director", None, "sh:true", None, None)?;
        loader.load_full(None)?;
        board.conn().execute(
            "UPDATE turn_runs SET reconcile_hold='orphaned' WHERE id=?",
            [&turn.id],
        )?;
        let TuiPollUpdate::Full(snapshot) = loader.poll_updates(None)? else {
            panic!("missing hold")
        };
        let director = &snapshot.inspection.agents[0];
        assert_eq!(director["held_turns"][0]["id"], turn.id);
        assert_eq!(director["recent_turns"][0]["status"], "held");
        board.conn().execute("INSERT INTO role_circuit_breakers(role,paused,reason,updated_at) VALUES('director',1,'test pause','now')",[])?;
        let TuiPollUpdate::Full(snapshot) = loader.poll_updates(None)? else {
            panic!("missing pause")
        };
        assert_eq!(snapshot.inspection.agents[0]["role_pause"], "test pause");
        Ok(())
    }

    /// Raw-only transcript changes (a partial line growing, raw rollover past the cap, a
    /// truncation) reach the UI through `poll_updates` even when no event parses, with the
    /// stream position the selection anchors on.
    #[test]
    fn poll_updates_propagates_raw_only_growth_rollover_and_truncation() {
        let (dir, mut board) = setup_board();
        let turn = board
            .start_turn_run(None, "coder:x", None, "codex", None, None)
            .unwrap();
        let log = artifacts_dir(dir.path()).join(turn.transcript_path.as_deref().unwrap());
        fs::create_dir_all(log.parent().unwrap()).unwrap();
        fs::write(&log, "plain one\npartial").unwrap();
        drop(board);

        let target = FeedLoadTarget::Agent(turn.id.clone());
        let mut loader = TuiDataLoader::new(dir.path().to_path_buf());
        let snap = loader.load_full(Some(&target)).unwrap();
        assert_eq!(snap.loaded_agent_raw_lines, vec!["plain one", "partial"]);
        let events0 = snap.loaded_agent_events.clone();
        let epoch0 = snap.loaded_agent_epoch;
        assert!(matches!(
            loader.poll_updates(Some(&target)).unwrap(),
            TuiPollUpdate::Unchanged
        ));

        let stream = |u: TuiPollUpdate| match u {
            TuiPollUpdate::AgentStreamOnly {
                events,
                raw_lines,
                pos,
                ..
            } => (events, raw_lines, pos),
            _ => panic!("expected AgentStreamOnly"),
        };

        // The last raw line grows with no new event.
        fs::write(&log, "plain one\npartial and more").unwrap();
        let (events, raw, pos) = stream(loader.poll_updates(Some(&target)).unwrap());
        assert_eq!(events, events0, "no event parsed from a partial line");
        assert_eq!(raw, vec!["plain one", "partial and more"]);
        assert_eq!((pos.raw_start, pos.epoch), (0, epoch0));

        // Raw rollover past the cap moves `raw_start`.
        let mut body = String::new();
        for i in 0..(MAX_RAW_LINES + 3) {
            body.push_str(&format!("raw {i}\n"));
        }
        fs::write(&log, &body).unwrap();
        let (_, raw, pos) = stream(loader.poll_updates(Some(&target)).unwrap());
        assert_eq!(raw.len(), MAX_RAW_LINES);
        assert_eq!(raw[0], "raw 3");
        assert_eq!(pos.raw_start, 3);
        assert_eq!(pos.epoch, epoch0);

        // Truncation bumps the transcript epoch even though nothing parses.
        fs::write(&log, "raw 0\n").unwrap();
        let (_, raw, pos) = stream(loader.poll_updates(Some(&target)).unwrap());
        assert_eq!(raw, vec!["raw 0"]);
        assert_eq!(pos.raw_start, 0);
        assert_ne!(pos.epoch, epoch0);
    }

    fn text(t: &str, delta: bool) -> TurnStreamEvent {
        TurnStreamEvent::Text {
            text: t.to_string(),
            delta,
        }
    }

    fn think(t: &str, delta: bool) -> TurnStreamEvent {
        TurnStreamEvent::Thinking {
            text: t.to_string(),
            delta,
        }
    }

    fn usage(total: i64, final_total: bool) -> TurnStreamEvent {
        TurnStreamEvent::Usage {
            usage: crate::board::TurnUsage {
                total_tokens: Some(total),
                ..Default::default()
            },
            final_total,
            message_id: None,
        }
    }

    fn window(loader: &TuiDataLoader) -> Vec<TurnStreamEvent> {
        loader.live_events.iter().cloned().collect()
    }

    #[test]
    fn live_window_coalesces_deltas_and_drops_step_usage() {
        let mut l = TuiDataLoader::new(PathBuf::from("/nonexistent"));
        // Text deltas merge in place; the base never moves.
        assert!(l.push_live_event(text("Hel", true)));
        assert!(l.push_live_event(text("lo ", true)));
        assert!(l.push_live_event(text("world", true)));
        assert_eq!(window(&l), vec![text("Hello world", true)]);
        assert_eq!(l.events_base, 0);

        // Complete (non-delta) text never merges, in either direction.
        l.push_live_event(text("full", false));
        l.push_live_event(text("next", true));
        l.push_live_event(text("block", false));
        assert_eq!(
            window(&l),
            vec![
                text("Hello world", true),
                text("full", false),
                text("next", true),
                text("block", false)
            ]
        );

        // Thinking deltas merge with each other, never with text (or text onto thinking).
        let mut l = TuiDataLoader::new(PathBuf::from("/nonexistent"));
        l.push_live_event(think("a", true));
        l.push_live_event(think("b", true));
        l.push_live_event(text("c", true));
        l.push_live_event(think("d", true));
        l.push_live_event(think("full", false));
        l.push_live_event(think("e", true));
        assert_eq!(
            window(&l),
            vec![
                think("ab", true),
                text("c", true),
                think("d", true),
                think("full", false),
                think("e", true)
            ]
        );

        // A per-step usage between deltas is dropped without splitting the run, but it still
        // reports a change (the running token total moved).
        let mut l = TuiDataLoader::new(PathBuf::from("/nonexistent"));
        l.push_live_event(text("one ", true));
        assert_eq!(l.live_tokens, None);
        assert!(l.push_live_event(usage(100, false)));
        assert_eq!(l.live_tokens, Some(100));
        l.push_live_event(text("two", true));
        assert_eq!(window(&l), vec![text("one two", true)]);
        assert!(l.push_live_event(usage(50, false)));
        assert_eq!(l.live_tokens, Some(150));
        // A final total is kept in the window and becomes authoritative.
        assert!(l.push_live_event(usage(120, true)));
        assert_eq!(l.live_tokens, Some(120));
        assert_eq!(window(&l), vec![text("one two", true), usage(120, true)]);

        // A reset clears the accumulator with the window.
        l.reset_transcript();
        assert_eq!(l.live_tokens, None);
        assert!(l.live_events.is_empty());
        l.push_live_event(usage(7, false));
        assert_eq!(l.live_tokens, Some(7));

        // Claude repeats one message's usage on each per-content-block frame: frames sharing a
        // `message_id` count once, and only growth within the message moves the total.
        let keyed = |total: i64, id: &str| TurnStreamEvent::Usage {
            usage: crate::board::TurnUsage {
                total_tokens: Some(total),
                ..Default::default()
            },
            final_total: false,
            message_id: Some(id.to_string()),
        };
        l.reset_transcript();
        assert!(l.push_live_event(keyed(100, "msg_1")));
        assert!(!l.push_live_event(keyed(100, "msg_1")));
        assert_eq!(l.live_tokens, Some(100));
        assert!(l.push_live_event(keyed(130, "msg_1")));
        assert_eq!(l.live_tokens, Some(130));
        assert!(l.push_live_event(keyed(40, "msg_2")));
        assert_eq!(l.live_tokens, Some(170));
        assert!(window(&l).is_empty());
    }

    #[test]
    fn live_window_merging_never_evicts_but_pushing_does() {
        let mut l = TuiDataLoader::new(PathBuf::from("/nonexistent"));
        for i in 0..MAX_LIVE_EVENTS - 1 {
            l.push_live_event(text(&format!("e{i}"), false));
        }
        l.push_live_event(text("x", true));
        assert_eq!(l.live_events.len(), MAX_LIVE_EVENTS);
        for _ in 0..1000 {
            l.push_live_event(text("x", true));
        }
        assert_eq!(l.live_events.len(), MAX_LIVE_EVENTS);
        assert_eq!(l.events_base, 0);
        assert_eq!(l.live_events.back(), Some(&text(&"x".repeat(1001), true)));
        // One more distinct event evicts exactly one from the front.
        l.push_live_event(text("tail", false));
        assert_eq!(l.live_events.len(), MAX_LIVE_EVENTS);
        assert_eq!(l.events_base, 1);
        assert_eq!(l.live_events.front(), Some(&text("e1", false)));
    }

    /// A growing delta run keeps its absolute index and epoch across polls (so a selection on
    /// it is cancelled by its changed content, not by a moved anchor), and live tokens follow
    /// per-step usage even when a poll appends nothing else.
    #[test]
    fn poll_updates_grow_the_last_coalesced_event_in_place() {
        let (dir, mut board) = setup_board();
        let turn = board
            .start_turn_run(None, "coder:x", None, "agy", None, None)
            .unwrap();
        let log = artifacts_dir(dir.path()).join(turn.transcript_path.as_deref().unwrap());
        fs::create_dir_all(log.parent().unwrap()).unwrap();
        let step = |fields: &str| {
            format!(
                "{{\"event\":\"step_update\",\"step_update\":{{\"step_index\":3,\"step_type\":\"agent_response\",\"state\":\"ACTIVE\",{fields}}}}}\n"
            )
        };
        let tool = r#"{"event":"step_update","step_update":{"step_index":2,"step_type":"tool","state":"ACTIVE","tool_name":"read_file","tool_info":{"parameters":{"path":"a.rs"}}}}"#;
        let mut body = format!("{tool}\n{}", step(r#""text_delta":"Hello ""#));
        fs::write(&log, &body).unwrap();
        drop(board);

        let target = FeedLoadTarget::Agent(turn.id.clone());
        let mut loader = TuiDataLoader::new(dir.path().to_path_buf());
        let snap = loader.load_full(Some(&target)).unwrap();
        assert_eq!(snap.loaded_agent_events.len(), 2);
        assert_eq!(snap.loaded_agent_live_tokens, None);
        let epoch0 = snap.loaded_agent_epoch;

        let stream = |u: TuiPollUpdate| match u {
            TuiPollUpdate::AgentStreamOnly {
                events,
                pos,
                live_tokens,
                ..
            } => (events, pos, live_tokens),
            _ => panic!("expected AgentStreamOnly"),
        };

        body.push_str(&step(r#""text_delta":"world","usage":{"total_tokens":40}"#));
        fs::write(&log, &body).unwrap();
        let (events, pos, tokens) = stream(loader.poll_updates(Some(&target)).unwrap());
        assert_eq!(events.len(), 2, "the delta merged into the last event");
        assert_eq!(events[1], text("Hello world", true));
        assert_eq!((pos.events_base, pos.epoch), (0, epoch0));
        assert_eq!(tokens, Some(40));

        // A poll that appends only per-step usage still reports the new running total.
        body.push_str(&step(r#""usage":{"total_tokens":2}"#));
        fs::write(&log, &body).unwrap();
        let (events, _, tokens) = stream(loader.poll_updates(Some(&target)).unwrap());
        assert_eq!(events.len(), 2);
        assert_eq!(tokens, Some(42));
    }

    /// A display-timezone change reaches the TUI on the normal poll path (no restart).
    #[test]
    fn poll_updates_reloads_when_the_display_timezone_changes() {
        use crate::timezone::DISPLAY_TIMEZONE_KEY;
        let (dir, mut board) = setup_board();
        board
            .seed_setting(DISPLAY_TIMEZONE_KEY, "America/Toronto")
            .unwrap();
        let mut loader = TuiDataLoader::new(dir.path().to_path_buf());
        let first = loader.load_full(None).unwrap();
        assert_eq!(first.display_tz, chrono_tz::Tz::America__Toronto);
        assert!(matches!(
            loader.poll_updates(None).unwrap(),
            TuiPollUpdate::Unchanged
        ));

        board
            .set_setting(DISPLAY_TIMEZONE_KEY, "Asia/Kolkata", "user")
            .unwrap();
        match loader.poll_updates(None).unwrap() {
            TuiPollUpdate::Full(snap) => assert_eq!(snap.display_tz, chrono_tz::Tz::Asia__Kolkata),
            _ => panic!("expected a full reload after the zone changed"),
        }
    }

    /// The restart rows (ADR 021 §4) reach the snapshot on the normal poll: `settings_digest`
    /// forces a full reload and `load_full` reads both rows.
    #[test]
    fn poll_updates_reloads_when_restart_rows_change() {
        use crate::board::lifecycle::SUPERVISOR_LEASE;
        use crate::board::restart::{RestartMode, SupervisorRuntime};
        let (dir, mut board) = setup_board();
        let mut loader = TuiDataLoader::new(dir.path().to_path_buf());
        let first = loader.load_full(None).unwrap();
        assert_eq!(first.supervisor_runtime, None);
        assert_eq!(first.restart_request, None);
        assert!(matches!(
            loader.poll_updates(None).unwrap(),
            TuiPollUpdate::Unchanged
        ));

        board
            .conn()
            .execute(
                "INSERT INTO leases (resource, holder, expires_at, acquired_at)
                 VALUES (?1, 'h1', '9999-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                rusqlite::params![SUPERVISOR_LEASE],
            )
            .unwrap();
        let rt = SupervisorRuntime::new("h1", "2.0.0", Some("2.0.1".into()));
        board.init_supervisor_runtime("h1", &rt).unwrap();
        match loader.poll_updates(None).unwrap() {
            TuiPollUpdate::Full(snap) => {
                assert_eq!(snap.supervisor_runtime, Some(rt.clone()));
                assert_eq!(snap.restart_request, None);
            }
            _ => panic!("expected a full reload after supervisor_runtime changed"),
        }

        let (req, _) = board
            .request_restart(RestartMode::WhenIdle, "director", "upgrade")
            .unwrap()
            .unwrap();
        match loader.poll_updates(None).unwrap() {
            TuiPollUpdate::Full(snap) => {
                let got = snap.restart_request.expect("restart request loaded");
                assert_eq!(got, req);
                assert_eq!(got.incarnation, rt.holder);
            }
            _ => panic!("expected a full reload after restart_request changed"),
        }
    }

    /// A supervisor dying changes no Board row: `poll_updates` still reloads within one poll,
    /// even while a focused `@agent` transcript is streaming (#1613).
    #[cfg(unix)]
    #[test]
    fn poll_updates_reloads_when_the_supervisor_dies() {
        use crate::board::lifecycle::SUPERVISOR_LEASE;
        use crate::board::restart::{RestartMode, SupervisorRuntime};
        use crate::supervisor::lifecycle::SupervisorHolder;

        /// Kills and reaps the child on drop, so a failed assertion never leaks it.
        struct ReapOnDrop(std::process::Child);
        impl ReapOnDrop {
            fn reap(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
        impl Drop for ReapOnDrop {
            fn drop(&mut self) {
                self.reap();
            }
        }

        let (dir, mut board) = setup_board();
        let mut child = ReapOnDrop(
            std::process::Command::new("sleep")
                .arg("30")
                .spawn()
                .unwrap(),
        );
        let pid = child.0.id();
        let holder = SupervisorHolder {
            pid,
            starttime: crate::proc_group::proc_starttime(pid),
            ..SupervisorHolder::current()
        }
        .encode();
        board
            .conn()
            .execute(
                "INSERT INTO leases (resource, holder, expires_at, acquired_at)
                 VALUES (?1, ?2, '9999-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                rusqlite::params![SUPERVISOR_LEASE, holder],
            )
            .unwrap();
        let rt = SupervisorRuntime::new(&holder, "2.0.0", Some("2.0.1".into()));
        board.init_supervisor_runtime(&holder, &rt).unwrap();
        let (req, _) = board
            .request_restart(RestartMode::WhenIdle, "director", "upgrade")
            .unwrap()
            .unwrap();

        // A focused `@agent` whose transcript keeps growing.
        let turn = board
            .start_turn_run(None, "coder:x", None, "codex", None, None)
            .unwrap();
        let log = artifacts_dir(dir.path()).join(turn.transcript_path.as_deref().unwrap());
        fs::create_dir_all(log.parent().unwrap()).unwrap();
        fs::write(&log, "line one\n").unwrap();
        let target = FeedLoadTarget::Agent(turn.id.clone());

        let mut loader = TuiDataLoader::new(dir.path().to_path_buf());
        let first = loader.load_full(Some(&target)).unwrap();
        assert_eq!(first.supervisor_runtime, Some(rt));
        assert_eq!(first.restart_request, Some(req));
        assert!(matches!(
            loader.poll_updates(Some(&target)).unwrap(),
            TuiPollUpdate::Unchanged
        ));

        child.reap();
        fs::write(&log, "line one\nline two\n").unwrap();
        match loader.poll_updates(Some(&target)).unwrap() {
            TuiPollUpdate::Full(snap) => {
                assert_eq!(snap.supervisor_runtime, None);
                assert_eq!(snap.restart_request, None);
                assert_eq!(snap.loaded_agent_raw_lines, vec!["line one", "line two"]);
            }
            _ => panic!("expected a full reload after the supervisor died"),
        }
        // The raw rows are untouched; the next poll is quiet again.
        assert!(board.supervisor_runtime().unwrap().is_some());
        assert!(matches!(
            loader.poll_updates(Some(&target)).unwrap(),
            TuiPollUpdate::Unchanged
        ));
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

        let log_rel = "verify/vfy_t1.log";
        fs::write(
            artifacts_dir(dir.path()).join(log_rel),
            "==> $ cargo test\nok 10 passed\n<== exit_code=0 duration_ms=420\n",
        )
        .unwrap();
        board
            .record_verify_receipt(
                &b_with.id,
                "vfy_t1",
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
            .load_full(Some(&FeedLoadTarget::Channel(b_without.slug.clone())))
            .unwrap();
        assert_eq!(
            snap_no.loaded_channel_build.as_ref().unwrap().slug,
            b_without.slug
        );
        assert!(snap_no.loaded_channel_receipt.is_none());

        // Build with receipt -> build + receipt + log lines loaded
        let snap_yes = loader
            .load_full(Some(&FeedLoadTarget::Channel(b_with.slug.clone())))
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

        // An existing receipt still belongs to its change after a second is added.
        let board = Board::open_and_init(&board_db_path(dir.path())).unwrap();
        board.conn().execute(
            "INSERT INTO changes(id,build_id,name,repository_id,checkout_path,worktree_path,owns_worktree,branch,target_branch)
             VALUES ('second',?,'second','/other/.git','/other','/other',0,'topic','main')",
            [&b_with.id],
        ).unwrap();
        let multi = loader
            .load_full(Some(&FeedLoadTarget::Channel(b_with.slug)))
            .unwrap();
        assert!(multi.loaded_channel_build.unwrap().branch.is_none());
        assert!(multi.loaded_channel_receipt.is_none());
    }

    #[test]
    fn load_full_queues_builds_only_for_lead_wakes() {
        let (dir, mut board) = setup_board();
        let ext = board
            .create_build("claude", None, "main-v2", "ab/claude", "/tmp/c", None, 25)
            .unwrap();
        let lead = board
            .create_build("demo", None, "main-v2", "ab/demo", "/tmp/d", None, 25)
            .unwrap();
        board
            .enqueue_wake("external:claude", "mention", None, None)
            .unwrap();
        board
            .enqueue_wake("lead:demo", "mention", None, None)
            .unwrap();
        drop(board);

        let snap = TuiDataLoader::new(dir.path().to_path_buf())
            .load_full(None)
            .unwrap();
        assert!(snap.queued_build_ids.contains(&lead.id));
        assert!(
            !snap.queued_build_ids.contains(&ext.id),
            "an `external:<slug>` wake must not mark build `<slug>` queued"
        );
    }

    fn ch_turn(id: &str, actor: &str, claimed: &[&str]) -> crate::board::ChannelTurn {
        crate::board::ChannelTurn {
            turn: TurnRun {
                id: id.to_string(),
                actor: actor.to_string(),
                runner: "claude".to_string(),
                started_at: format!("2026-01-01T00:00:{:02}Z", id.len()),
                ..Default::default()
            },
            claimed_channels: claimed.iter().map(ToString::to_string).collect(),
        }
    }

    fn summary(id: &str, kind: &str, peer: Option<&str>) -> TuiChannelSummary {
        TuiChannelSummary {
            id: id.to_string(),
            kind: kind.to_string(),
            build_id: None,
            pinned_summary: None,
            peer: peer.map(str::to_string),
            archived_at: None,
        }
    }

    fn attribution_fixture() -> (
        Vec<TuiChannelSummary>,
        BTreeMap<String, crate::config::ChannelConfig>,
    ) {
        let channels = vec![
            summary("general", "repo", None),
            summary("intake", "repo", None),
            summary("user-feedback", "custom", None),
            summary("dm-director", "dm", Some("director")),
            summary("dm-claude-1", "dm", Some("claude-1")),
        ];
        let mut config = BTreeMap::new();
        config.insert(
            "user-feedback".to_string(),
            crate::config::ChannelConfig {
                responder: Some("feedback".to_string()),
                ..Default::default()
            },
        );
        config.insert(
            "director-room".to_string(),
            crate::config::ChannelConfig {
                responder: Some("director".to_string()),
                ..Default::default()
            },
        );
        (channels, config)
    }

    fn attributed_ids(map: &BTreeMap<String, Vec<TurnRun>>) -> BTreeMap<&str, Vec<&str>> {
        map.iter()
            .map(|(k, v)| (k.as_str(), v.iter().map(|t| t.id.as_str()).collect()))
            .collect()
    }

    #[test]
    fn attribute_channel_turns_falls_back_to_general_for_the_director() {
        let (channels, config) = attribution_fixture();
        let map = attribute_channel_turns(
            Some("director"),
            vec![ch_turn("d", "director", &[])],
            &channels,
            &config,
        );
        // Not the Director's chat, and not a custom channel it responds to.
        assert_eq!(
            attributed_ids(&map),
            BTreeMap::from([("general", vec!["d"])])
        );
    }

    #[test]
    fn attribute_channel_turns_falls_back_to_responder_channels_for_a_reactive_role() {
        let (channels, config) = attribution_fixture();
        let map = attribute_channel_turns(
            Some("director"),
            vec![ch_turn("f", "feedback", &[])],
            &channels,
            &config,
        );
        assert_eq!(
            attributed_ids(&map),
            BTreeMap::from([("user-feedback", vec!["f"])])
        );
    }

    #[test]
    fn attribute_channel_turns_falls_back_to_the_chat_for_a_chat_agent() {
        let (channels, config) = attribution_fixture();
        let map = attribute_channel_turns(
            Some("director"),
            vec![
                ch_turn("c", "claude-1", &[]),
                ch_turn("nobody", "ghost", &[]),
            ],
            &channels,
            &config,
        );
        assert_eq!(
            attributed_ids(&map),
            BTreeMap::from([("dm-claude-1", vec!["c"])]),
            "a turn with no home is dropped"
        );
    }

    #[test]
    fn attribute_channel_turns_claimed_channels_beat_the_fallback() {
        let (channels, config) = attribution_fixture();
        let map = attribute_channel_turns(
            Some("director"),
            vec![
                ch_turn("d", "director", &["intake"]),
                ch_turn("dm", "director", &["dm-director"]),
            ],
            &channels,
            &config,
        );
        assert_eq!(
            attributed_ids(&map),
            BTreeMap::from([("dm-director", vec!["dm"]), ("intake", vec!["d"])])
        );
    }

    #[test]
    fn attribute_channel_turns_multi_channel_turn_appears_on_each() {
        let (channels, config) = attribution_fixture();
        let map = attribute_channel_turns(
            Some("director"),
            vec![
                ch_turn("a", "director", &["general", "merges"]),
                ch_turn("bb", "director", &["general"]),
            ],
            &channels,
            &config,
        );
        assert_eq!(
            attributed_ids(&map),
            BTreeMap::from([("general", vec!["a", "bb"]), ("merges", vec!["a"])])
        );
    }

    #[test]
    fn load_full_populates_channel_turns_and_queued_channels() {
        let (dir, mut board) = setup_board();
        let build = board
            .create_build("demo", None, "main", "ab/demo", "/tmp/d", None, 25)
            .unwrap();
        board
            .start_turn_run(
                Some("trn_build"),
                "lead:demo",
                Some(&build.id),
                "claude",
                None,
                None,
            )
            .unwrap();
        board
            .start_turn_run(Some("trn_dir"), "director", None, "claude", None, None)
            .unwrap();
        let w = board
            .enqueue_wake("director", "user_message", Some("intake"), None)
            .unwrap();
        board
            .conn()
            .execute(
                "UPDATE wakes SET status = 'done', claimed_by_turn_id = 'trn_dir' WHERE id = ?1",
                rusqlite::params![w.id],
            )
            .unwrap();
        board
            .start_turn_run(
                Some("trn_unclaimed"),
                "director",
                None,
                "claude",
                None,
                None,
            )
            .unwrap();
        board
            .enqueue_wake("director", "user_message", Some("merges"), None)
            .unwrap();
        board
            .enqueue_wake("lead:demo", "user_message", Some("general"), None)
            .unwrap();
        drop(board);

        let snap = TuiDataLoader::new(dir.path().to_path_buf())
            .load_full(None)
            .unwrap();
        assert_eq!(
            attributed_ids(&snap.channel_turns),
            BTreeMap::from([
                ("general", vec!["trn_unclaimed"]),
                ("intake", vec!["trn_dir"])
            ])
        );
        assert_eq!(
            snap.queued_channels
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            ["merges"]
        );
    }

    #[test]
    fn receipt_log_handles_missing_traversal_directory_and_truncation() {
        let (dir, _board) = setup_board();
        let art = artifacts_dir(dir.path());

        // 1. Missing file
        let (lines, trunc, err) =
            read_receipt_log_excerpt(&crate::config::state_dir(dir.path()), "verify/missing.log");
        assert!(lines.is_empty());
        assert!(!trunc);
        assert!(err.as_deref().unwrap().contains("log unavailable"));

        // 2. Path traversal rejected
        let (lines, trunc, err) =
            read_receipt_log_excerpt(&crate::config::state_dir(dir.path()), "../outside.log");
        assert!(lines.is_empty());
        assert!(!trunc);
        assert!(err.as_deref().unwrap().contains("invalid log path"));

        // 3. Directory rejected before open
        fs::create_dir_all(art.join("verify/a_dir")).unwrap();
        let (lines, trunc, err) =
            read_receipt_log_excerpt(&crate::config::state_dir(dir.path()), "verify/a_dir");
        assert!(lines.is_empty());
        assert!(!trunc);
        assert!(err.as_deref().unwrap().contains("not a regular file"));

        // 4. Line-cap truncation (small file < 64 KiB, > 120 lines) sets log_truncated = true
        let many_lines: String = (0..180).map(|i| format!("line-{i:03}\n")).collect();
        fs::write(art.join("verify/many_lines.log"), &many_lines).unwrap();
        let (lines, trunc, err) = read_receipt_log_excerpt(
            &crate::config::state_dir(dir.path()),
            "verify/many_lines.log",
        );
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
        let (lines, trunc, err) = read_receipt_log_excerpt(
            &crate::config::state_dir(dir.path()),
            "verify/huge_utf8.log",
        );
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

        let (lines, trunc, err) =
            read_receipt_log_excerpt(&crate::config::state_dir(dir.path()), "verify/pipe.log");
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
    fn post_channel_message_persists_images_and_attaches_refs() {
        let (dir, board) = setup_board();
        drop(board);
        let loader = TuiDataLoader::new(dir.path().to_path_buf());
        let img = pending_png(3);
        let msg = loader
            .post_channel_message("general", "  look at this  ", std::slice::from_ref(&img))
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
        let only = loader
            .post_channel_message("general", "", &[pending_png(4)])
            .unwrap();
        assert_eq!(only.body, "");
        assert_eq!(only.attachments.len(), 1);
        assert!(loader.post_channel_message("general", "   ", &[]).is_err());

        let svc = Service::for_repo(dir.path().to_path_buf(), "user".to_string(), None).unwrap();
        let read = svc.msg_read("general", None, None, 50).unwrap();
        assert_eq!(read.len(), 2);
        assert_eq!(read[0].attachments.len(), 1);
        assert_eq!(attachment_files(dir.path()).len(), 2);
    }

    /// `#general` posts go through the one channel send path: authored by `user`, waking the
    /// Director like any other channel post (ADR 029).
    #[test]
    fn general_post_is_authored_by_user_and_wakes_the_director() {
        let (dir, board) = setup_board();
        drop(board);
        let loader = TuiDataLoader::new(dir.path().to_path_buf());
        let msg = loader.post_channel_message("general", "hi", &[]).unwrap();
        assert_eq!(msg.channel_id, "general");
        assert_eq!(msg.author, "user");
        let board = Board::open(&crate::config::board_db_path(dir.path())).unwrap();
        let wakes = board.list_pending_wakes(Some("director")).unwrap();
        assert!(
            wakes
                .iter()
                .any(|w| w.channel_id.as_deref() == Some("general") && w.message_id == Some(msg.id)),
            "{wakes:?}"
        );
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
                .post_channel_message("general", "hi", &[pending_png(1)])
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
                .post_channel_message("general", "hi", &[pending_png(1)])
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
            .post_channel_message("general", "hi", &[pending_png(1)])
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
        let mut app = App::new(None);
        app.handle_key(crate::tui::parse_key_sequence("i").unwrap()[0]);
        app.draft_for_mut("general").insert_str("hi");
        app.draft_for_mut("general")
            .add_attachment(pending_png(1))
            .unwrap();
        let AppAction::SendChannelMessage { channel_id, draft } =
            app.handle_key(crate::tui::parse_key_sequence("Enter").unwrap()[0])
        else {
            panic!("expected send");
        };
        assert_eq!(channel_id, "general");
        attachments::force_next_attachment_name(Some("img_evil.png"));
        let refresh = crate::tui::dispatch_channel_send(&mut app, &channel_id, &draft, |cid, d| {
            loader.post_channel_message(cid, &d.text, &d.attachments)
        });
        assert!(!refresh);
        assert_eq!(app.draft_for("general").text(), "hi");
        assert_eq!(app.draft_for("general").attachments().len(), 1);
        assert!(
            app.status_notice
                .as_deref()
                .unwrap()
                .contains("Send failed")
        );
        assert_eq!(fs::read_dir(outside.path()).unwrap().count(), 0);
    }

    fn mk_wake(
        id: i64,
        target: &str,
        channel: Option<&str>,
        msg_id: Option<i64>,
        status: &str,
        turn: Option<&str>,
    ) -> Wake {
        Wake {
            id,
            target: target.to_string(),
            reason: "user_message".to_string(),
            channel_id: channel.map(str::to_string),
            message_id: msg_id,
            status: status.to_string(),
            created_at: "2026-01-01T00:00:00Z".to_string(),
            processed_at: None,
            specialist_job_id: None,
            claimed_by_turn_id: turn.map(str::to_string),
        }
    }

    fn mk_active_turn(id: &str, actor: &str) -> TurnRun {
        TurnRun {
            id: id.to_string(),
            actor: actor.to_string(),
            runner: "codex".to_string(),
            started_at: "2026-01-01T00:00:00Z".to_string(),
            ..Default::default()
        }
    }

    #[test]
    fn repo_channels_require_an_intake_instance() {
        let reactive = ReplyResponder {
            actor: "triage".into(),
            label: "triage".into(),
        };
        for ch in REPO_CHANNELS {
            assert_eq!(
                reply_responder_for_channel(None, ch, None, None, &Default::default()),
                None
            );
            assert_eq!(
                reply_responder_for_channel(Some(&reactive), ch, None, None, &Default::default()),
                Some(reactive.clone())
            );
        }
    }

    #[test]
    fn reply_responder_maps_repo_channels_to_director_and_build_channels_to_lead() {
        for ch in ["general", "intake", "merges", "escalations"] {
            assert_eq!(
                reply_responder_for_channel(
                    Some(&ReplyResponder::legacy()),
                    ch,
                    None,
                    None,
                    &Default::default()
                ),
                Some(ReplyResponder {
                    actor: "director".to_string(),
                    label: "director".to_string(),
                }),
                "{ch}"
            );
        }
        // A build channel maps through its linked build's slug under any name (ADR 028).
        for ch in ["foo", "build-foo"] {
            assert_eq!(
                reply_responder_for_channel(
                    Some(&ReplyResponder::legacy()),
                    ch,
                    None,
                    Some("foo"),
                    &Default::default()
                ),
                Some(ReplyResponder {
                    actor: "lead:foo".to_string(),
                    label: "lead".to_string(),
                }),
                "{ch}"
            );
        }
        // A `build-` name with no linked build is not a build channel.
        assert_eq!(
            reply_responder_for_channel(
                Some(&ReplyResponder::legacy()),
                "build-foo",
                None,
                None,
                &Default::default()
            ),
            None
        );
        assert_eq!(
            reply_responder_for_channel(
                Some(&ReplyResponder::legacy()),
                "build-",
                None,
                Some(""),
                &Default::default()
            ),
            None
        );
        assert_eq!(
            reply_responder_for_channel(
                Some(&ReplyResponder::legacy()),
                "random",
                None,
                None,
                &Default::default()
            ),
            None
        );
    }

    #[test]
    fn reply_responder_follows_active_custom_role_responders() {
        let mut config = crate::config::Config::default();
        for (name, enabled) in [("feedback", true), ("off", false)] {
            config.roles.insert(
                name.into(),
                crate::config::RoleConfig {
                    kind: Some(crate::config::RoleKind::Reactive),
                    enabled: Some(enabled),
                    ..Default::default()
                },
            );
        }
        for (ch, responder) in [("user-feedback", "feedback"), ("quiet", "off")] {
            config.channels.insert(
                ch.into(),
                crate::config::ChannelConfig {
                    responder: Some(responder.into()),
                    ..Default::default()
                },
            );
        }
        let active = active_channel_config(&config);
        assert_eq!(
            reply_responder_for_channel(
                Some(&ReplyResponder::legacy()),
                "user-feedback",
                None,
                None,
                &active
            ),
            Some(ReplyResponder {
                actor: "feedback".into(),
                label: "feedback".into(),
            })
        );
        assert_eq!(
            reply_responder_for_channel(
                Some(&ReplyResponder::legacy()),
                "quiet",
                None,
                None,
                &active
            ),
            None
        );
        // A raw (unnormalized) map would wrongly attribute the disabled role.
        assert!(
            reply_responder_for_channel(
                Some(&ReplyResponder::legacy()),
                "quiet",
                None,
                None,
                &config.channels
            )
            .is_some()
        );
    }

    #[test]
    fn general_reply_state_tracks_general_message_wakes_and_ignores_background_turns() {
        let state = |wakes: &[Wake], turns: &[TurnRun], latest: Option<i64>| {
            compute_channel_reply_state("general", "director", wakes, turns, latest)
        };
        let active_turns = vec![mk_active_turn("trn_dir_1", "director")];

        // Unrelated background wakes (#merges, message-less health check) stay Idle.
        let bg_wakes = vec![
            mk_wake(
                1,
                "director",
                Some("merges"),
                Some(10),
                "running",
                Some("trn_dir_1"),
            ),
            mk_wake(2, "director", None, None, "running", Some("trn_dir_1")),
        ];
        assert_eq!(
            state(&bg_wakes, &active_turns, Some(5)),
            ChannelReplyState::Idle
        );

        // Pending `#general` message wake newer than latest director message -> Queued.
        let queued = vec![mk_wake(
            3,
            "director",
            Some("general"),
            Some(12),
            "pending",
            None,
        )];
        assert_eq!(
            state(&queued, &active_turns, Some(5)),
            ChannelReplyState::Queued
        );

        // Running `#general` wake claimed by active Director turn -> Replying.
        let replying = vec![mk_wake(
            3,
            "director",
            Some("general"),
            Some(12),
            "running",
            Some("trn_dir_1"),
        )];
        assert_eq!(
            state(&replying, &active_turns, Some(5)),
            ChannelReplyState::Replying
        );

        // Once Director replies in `#general` with id > wake.message_id -> Idle immediately.
        assert_eq!(
            state(&replying, &active_turns, Some(13)),
            ChannelReplyState::Idle
        );

        // A follow-up user message newer than the Director's reply re-enters Queued.
        let followup = vec![
            mk_wake(
                3,
                "director",
                Some("general"),
                Some(12),
                "running",
                Some("trn_dir_1"),
            ),
            mk_wake(4, "director", Some("general"), Some(14), "pending", None),
        ];
        assert_eq!(
            state(&followup, &active_turns, Some(13)),
            ChannelReplyState::Queued
        );
    }

    #[test]
    fn channel_reply_state_freshness_is_strict_and_unstamped_running_falls_back() {
        let state = |wakes: &[Wake], turns: &[TurnRun], latest: Option<i64>| {
            compute_channel_reply_state("a", "lead:a", wakes, turns, latest)
        };
        let lead_turn = vec![mk_active_turn("trn_lead_a", "lead:a")];

        // Equality: responder message id == wake.message_id makes the wake ineligible.
        let pending = vec![mk_wake(1, "lead:a", Some("a"), Some(9), "pending", None)];
        assert_eq!(state(&pending, &[], Some(9)), ChannelReplyState::Idle);
        assert_eq!(state(&pending, &[], Some(8)), ChannelReplyState::Queued);

        // Claimed but not yet stamped with a turn (claim -> launch gap).
        let unstamped = vec![mk_wake(1, "lead:a", Some("a"), Some(9), "running", None)];
        assert_eq!(state(&unstamped, &[], None), ChannelReplyState::Queued);
        assert_eq!(
            state(&unstamped, &lead_turn, None),
            ChannelReplyState::Replying
        );
        // An active turn of another actor does not count as the responder's turn.
        assert_eq!(
            state(&unstamped, &[mk_active_turn("trn_dir", "director")], None),
            ChannelReplyState::Queued
        );
    }

    #[test]
    fn build_channel_reply_state_tracks_lead_wakes_only_for_that_channel() {
        let state = |wakes: &[Wake], turns: &[TurnRun], latest: Option<i64>| {
            compute_channel_reply_state("a", "lead:a", wakes, turns, latest)
        };
        let lead_turn = vec![mk_active_turn("trn_lead_a", "lead:a")];

        let queued = vec![mk_wake(1, "lead:a", Some("a"), Some(9), "pending", None)];
        assert_eq!(
            state(&queued, &lead_turn, Some(3)),
            ChannelReplyState::Queued
        );

        let replying = vec![mk_wake(
            1,
            "lead:a",
            Some("a"),
            Some(9),
            "running",
            Some("trn_lead_a"),
        )];
        assert_eq!(
            state(&replying, &lead_turn, Some(3)),
            ChannelReplyState::Replying
        );
        assert_eq!(
            state(&replying, &lead_turn, Some(10)),
            ChannelReplyState::Idle
        );

        // A running lead:a wake scoped to build-b stays quiet for build-a.
        let other_channel = vec![mk_wake(
            2,
            "lead:a",
            Some("b"),
            Some(9),
            "running",
            Some("trn_lead_a"),
        )];
        assert_eq!(
            state(&other_channel, &lead_turn, None),
            ChannelReplyState::Idle
        );

        // Message-less lead wake (timer / specialist_done) stays quiet.
        let messageless = vec![mk_wake(
            3,
            "lead:a",
            Some("a"),
            None,
            "running",
            Some("trn_lead_a"),
        )];
        assert_eq!(
            state(&messageless, &lead_turn, None),
            ChannelReplyState::Idle
        );

        // A Director wake claimed by an active Director turn never lights up a lead channel.
        let director = vec![mk_wake(
            4,
            "director",
            Some("a"),
            Some(9),
            "running",
            Some("trn_dir"),
        )];
        let dir_turn = vec![mk_active_turn("trn_dir", "director")];
        assert_eq!(state(&director, &dir_turn, None), ChannelReplyState::Idle);

        // A running wake claimed by a turn that is no longer active stays quiet.
        let finished = vec![mk_wake(
            5,
            "lead:a",
            Some("a"),
            Some(9),
            "running",
            Some("trn_lead_old"),
        )];
        assert_eq!(state(&finished, &lead_turn, None), ChannelReplyState::Idle);
    }

    #[test]
    fn repo_channel_reply_state_tracks_director_wakes_only_for_that_channel() {
        let dir_turn = vec![mk_active_turn("trn_dir", "director")];
        let intake = |wakes: &[Wake], latest: Option<i64>| {
            compute_channel_reply_state("intake", "director", wakes, &dir_turn, latest)
        };

        let queued = vec![mk_wake(
            1,
            "director",
            Some("intake"),
            Some(20),
            "pending",
            None,
        )];
        assert_eq!(intake(&queued, Some(4)), ChannelReplyState::Queued);
        let replying = vec![mk_wake(
            1,
            "director",
            Some("intake"),
            Some(20),
            "running",
            Some("trn_dir"),
        )];
        assert_eq!(intake(&replying, Some(4)), ChannelReplyState::Replying);
        assert_eq!(intake(&replying, Some(21)), ChannelReplyState::Idle);

        // Director replying on #merges leaves #intake quiet.
        let merges = vec![mk_wake(
            2,
            "director",
            Some("merges"),
            Some(20),
            "running",
            Some("trn_dir"),
        )];
        assert_eq!(intake(&merges, None), ChannelReplyState::Idle);

        // Timer / health-check wakes carry no message.
        let timer = vec![
            mk_wake(3, "director", None, None, "running", Some("trn_dir")),
            mk_wake(4, "director", Some("intake"), None, "pending", None),
        ];
        assert_eq!(intake(&timer, None), ChannelReplyState::Idle);

        // A #general wake leaves #escalations quiet.
        let general = vec![mk_wake(
            5,
            "director",
            Some("general"),
            Some(20),
            "pending",
            None,
        )];
        assert_eq!(
            compute_channel_reply_state("escalations", "director", &general, &dir_turn, None),
            ChannelReplyState::Idle
        );
    }

    fn mark_wakes_running(board: &Board, target: &str, turn_id: &str) {
        board
            .conn()
            .execute(
                "UPDATE wakes SET status = 'running', claimed_by_turn_id = ?2
                 WHERE status = 'pending' AND target = ?1",
                rusqlite::params![target, turn_id],
            )
            .unwrap();
    }

    #[test]
    fn load_full_derives_reply_state_for_build_and_repo_channels() {
        let (dir, mut board) = setup_board();
        let build = board
            .create_build(
                "t-9-reply",
                None,
                "main-v2",
                "ab/t-9-reply",
                "/tmp/wt9",
                None,
                25,
            )
            .unwrap();
        let build_ch = board.build_channel(&build).unwrap();
        let lead = format!("lead:{}", build.slug);
        let mut loader = TuiDataLoader::new(dir.path().to_path_buf());
        let load = |loader: &mut TuiDataLoader, cid: &str| {
            loader
                .load_full(Some(&FeedLoadTarget::Channel(cid.to_string())))
                .unwrap()
        };

        assert_eq!(
            load(&mut loader, &build_ch).loaded_channel_reply_state,
            ChannelReplyState::Idle
        );

        // Build channel: user post wakes lead:<slug> -> Queued.
        board
            .post_message(&build_ch, None, "user", "lead, status?", &[])
            .unwrap();
        assert_eq!(
            load(&mut loader, &build_ch).loaded_channel_reply_state,
            ChannelReplyState::Queued
        );
        // Unrelated channels stay quiet.
        let snap = load(&mut loader, "intake");
        assert_eq!(snap.loaded_channel_reply_state, ChannelReplyState::Idle);
        assert_eq!(
            load(&mut loader, "general").loaded_channel_reply_state,
            ChannelReplyState::Idle
        );

        let turn = board
            .start_turn_run(None, &lead, Some(&build.id), "codex", None, None)
            .unwrap();
        mark_wakes_running(&board, &lead, &turn.id);
        assert_eq!(
            load(&mut loader, &build_ch).loaded_channel_reply_state,
            ChannelReplyState::Replying
        );

        board
            .post_message(&build_ch, None, &lead, "on it", &[])
            .unwrap();
        assert_eq!(
            load(&mut loader, &build_ch).loaded_channel_reply_state,
            ChannelReplyState::Idle
        );

        // Repo channel: #intake tracks the Director.
        board
            .post_message("intake", None, "user", "new idea", &[])
            .unwrap();
        assert_eq!(
            load(&mut loader, "intake").loaded_channel_reply_state,
            ChannelReplyState::Queued
        );
        let dir_turn = board
            .start_turn_run(None, "director", None, "codex", None, None)
            .unwrap();
        mark_wakes_running(&board, "director", &dir_turn.id);
        let snap = load(&mut loader, "intake");
        assert_eq!(snap.loaded_channel_reply_state, ChannelReplyState::Replying);
        assert_eq!(
            load(&mut loader, "general").loaded_channel_reply_state,
            ChannelReplyState::Idle
        );
        assert_eq!(
            load(&mut loader, &build_ch).loaded_channel_reply_state,
            ChannelReplyState::Idle
        );
        board
            .post_message("intake", None, "director", "groomed", &[])
            .unwrap();
        assert_eq!(
            load(&mut loader, "intake").loaded_channel_reply_state,
            ChannelReplyState::Idle
        );
    }

    #[test]
    fn load_full_reply_state_uses_latest_responder_message_beyond_display_window() {
        let (dir, mut board) = setup_board();
        let mut loader = TuiDataLoader::new(dir.path().to_path_buf());
        let window = usize::try_from(MAX_CHANNEL_MESSAGES).unwrap();
        for ch in ["intake", "general"] {
            let load_ch = |loader: &mut TuiDataLoader| {
                loader
                    .load_full(Some(&FeedLoadTarget::Channel(ch.to_string())))
                    .unwrap()
            };
            // Director posts wake no one; push the channel past the display window.
            for i in 0..(MAX_CHANNEL_MESSAGES + 5) {
                board
                    .post_message(ch, None, "director", &format!("filler {i}"), &[])
                    .unwrap();
            }
            let question = board
                .post_message(ch, None, "user", "question", &[])
                .unwrap();
            assert_eq!(
                load_ch(&mut loader).loaded_channel_reply_state,
                ChannelReplyState::Queued,
                "{ch}"
            );
            let answer = board
                .post_message(ch, None, "director", "answer", &[])
                .unwrap();

            // (1) The display window holds the newest rows, ascending; the oldest drop off.
            let snap = load_ch(&mut loader);
            let msgs = &snap.loaded_channel_messages;
            assert_eq!(msgs.len(), window, "{ch}");
            assert!(msgs.windows(2).all(|w| w[0].id < w[1].id), "{ch}");
            assert_eq!(msgs[window - 2].id, question.id, "{ch}");
            assert_eq!(msgs[window - 1].id, answer.id, "{ch}");
            // 125 fillers + question + answer = 127 rows; the oldest 7 are trimmed.
            for i in 0..=6 {
                let body = format!("filler {i}");
                assert!(!msgs.iter().any(|m| m.body == body), "{ch}: {body}");
            }
            assert_eq!(msgs[0].body, "filler 7", "{ch}");
            assert_eq!(
                snap.loaded_channel_reply_state,
                ChannelReplyState::Idle,
                "{ch}"
            );

            // (2) Non-responder chatter pushes the answer out of the window. Every non-Director
            // post here wakes the Director; complete those wakes (the Director handled them) but
            // leave the question's wake pending, so only the board-backed latest-reply lookup
            // (not the window) can tell that the question was answered.
            for i in 0..(MAX_CHANNEL_MESSAGES + 5) {
                board
                    .post_message(ch, None, "user", &format!("chatter {i}"), &[])
                    .unwrap();
            }
            board
                .conn()
                .execute(
                    "UPDATE wakes SET status = 'done'
                     WHERE target = 'director' AND channel_id = ?1 AND message_id > ?2",
                    rusqlite::params![ch, answer.id],
                )
                .unwrap();
            let pending_question_wake: i64 = board
                .conn()
                .query_row(
                    "SELECT COUNT(*) FROM wakes
                     WHERE target = 'director' AND message_id = ?1 AND status = 'pending'",
                    rusqlite::params![question.id],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(pending_question_wake, 1, "{ch}");

            let snap = load_ch(&mut loader);
            assert_eq!(snap.loaded_channel_messages.len(), window, "{ch}");
            assert!(
                !snap
                    .loaded_channel_messages
                    .iter()
                    .any(|m| m.id == answer.id || m.id == question.id),
                "{ch}: answer is outside the newest-120 window"
            );
            assert_eq!(
                snap.loaded_channel_messages.last().unwrap().body,
                format!("chatter {}", MAX_CHANNEL_MESSAGES + 4)
            );
            assert_eq!(
                snap.loaded_channel_reply_state,
                ChannelReplyState::Idle,
                "{ch}"
            );
            if ch == "general" {
                // Last-seen time is board-backed too, not derived from the display window.
                assert!(
                    !snap
                        .loaded_channel_messages
                        .iter()
                        .any(|m| m.author == "director")
                );
                assert_eq!(
                    snap.director_last_seen_at.as_deref(),
                    Some(answer.created_at.as_str())
                );
            }
        }
    }
}
