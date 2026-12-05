use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};

use crate::board::lifecycle::{HoldScope, RetryMode};
use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};

use crate::board::forge::PrLinkUpdate;
use crate::board::overrides::{
    ClearOverrideOutcome, ClearOverrides, NewRunnerOverride, SetOverrideOutcome,
};
use crate::board::{
    Attachment, Board, Build, Channel, CreateTicketOptions, Message, PostOptions, REPO_CHANNELS,
    RunnerOverride, SpecialistJob, Ticket, Timer, TurnRun, UpdateTicketOptions, VerifyReceipt,
    Wake, build_channel_id, merge_labels_case_insensitive, normalize_channel_id,
    validate_ticket_kind, validate_ticket_priority, validate_ticket_status,
};
use crate::config::{
    CONFIG_FILE, Config, artifacts_dir, board_db_path, config_warnings, validate_runner_spec,
    worktrees_dir,
};
use crate::forge::parse_pr_number;
use crate::git;
use crate::runner_overrides::{DirectorFallbackHold, validate_override_scope};
use crate::skills;
use crate::tickets::adapter::{AdapterRpcError, TicketAdapterClient};
use crate::tickets::intake::{
    is_ticket_ready_eligible as eval_ticket_ready_eligible, is_ticket_ready_eligible_fields,
};
use crate::tickets::protocol::{ERR_NOT_FOUND, TicketCreateParams, TicketUpdateParams};
use crate::tickets::wire_ticket_to_board;
use crate::verify;

/// Number of recent turns `ab build show` lists.
const BUILD_SHOW_RECENT_TURNS: i64 = 20;

/// Structured, transport-neutral service layer.
/// Both the `ab` CLI and any future MCP server facade delegate to `Service`.
pub struct Service {
    pub repo_root: PathBuf,
    pub config: Config,
    pub actor: String,
    pub build_context: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TicketValidateResponse {
    pub source: String,
    pub adapter_name: String,
    pub adapter_version: Option<String>,
    pub ok: bool,
    pub errors: Vec<String>,
    pub warnings: Vec<String>,
}

/// Result of `forge.validate` for `ab init --validate` (absent when `[forge].provider = "local"`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ForgeValidateResponse {
    pub provider: String,
    pub adapter_name: String,
    pub adapter_version: Option<String>,
    pub ok: bool,
    pub errors: Vec<String>,
    pub warnings: Vec<String>,
}

/// Pattern `ab init` adds to the repository's local Git exclude file for reserved local state.
pub const AUTOBUILD_STATE_EXCLUDE: &str = "/.autobuild/";

#[derive(Debug, Clone, Serialize)]
pub struct InitResponse {
    pub repo_root: String,
    pub db_path: String,
    pub config_created: bool,
    pub skills_installed: Vec<String>,
    pub claude_skills_synced: Vec<String>,
    pub legacy_skills_detected: Vec<String>,
    /// Patterns appended to the repository's local Git exclude file (`info/exclude`).
    pub git_excludes_added: Vec<String>,
    pub warnings: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ticket_validation: Option<TicketValidateResponse>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub forge_validation: Option<ForgeValidateResponse>,
}

#[derive(Debug, Clone, Serialize)]
pub struct StatusResponse {
    pub repo_root: String,
    pub base_branch: String,
    pub director_mode: String,
    pub builds: Vec<Build>,
    pub running_turns: Vec<TurnRun>,
    /// Open turns that reconciliation could not prove dead (`reconcile_hold` set).
    /// A held `director` turn is a repo-wide Director hold.
    pub held_turns: Vec<TurnRun>,
    pub pending_wakes: Vec<Wake>,
    pub open_tickets: Vec<Ticket>,
    /// Active runner overrides (ADR 009), including a pending Director failover row.
    pub runner_overrides: Vec<RunnerOverride>,
    /// Active Director fallback hold after a give-up, if any.
    pub director_fallback_hold: Option<DirectorFallbackHold>,
}

#[derive(Debug, Clone, Serialize)]
pub struct InboxChannel {
    pub channel_id: String,
    pub messages: Vec<Message>,
}

#[derive(Debug, Clone, Serialize)]
pub struct InboxResponse {
    pub actor: String,
    pub unread: Vec<InboxChannel>,
    pub pending_wakes: Vec<Wake>,
}

#[derive(Debug, Clone, Serialize)]
pub struct WaitResponse {
    pub actor: String,
    pub timed_out: bool,
    pub wakes: Vec<Wake>,
    pub unread: Vec<InboxChannel>,
}

/// Options for [`Service::build_start_with_options`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BuildStartOptions {
    /// Start even when the ticket has unresolved blockers (`ab build start --ignore-blockers`).
    pub ignore_blockers: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct BuildDetailResponse {
    pub build: Build,
    pub channel: Option<Channel>,
    pub latest_receipt: Option<VerifyReceipt>,
    pub specialist_jobs: Vec<SpecialistJob>,
    /// The build's most recent turns (newest first, at most 20).
    pub recent_turns: Vec<TurnRun>,
    /// The build's held turns (see [`StatusResponse::held_turns`]).
    pub held_turns: Vec<TurnRun>,
}

/// One held turn as printed by the `ab build reconcile` preflight.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ReconcileTurnView {
    pub turn_id: String,
    pub actor: String,
    pub host: Option<String>,
    pub pgid: Option<i64>,
    pub starttime: Option<i64>,
    pub boot_id: Option<String>,
    pub hold_reason: String,
    pub classification: String,
    /// Verified live `(pid, starttime)` pairs.
    pub live_members: Vec<(u32, i64)>,
}

/// Result of `ab build reconcile --assume-dead`.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ReconcileStatus {
    /// No held turn for the target: nothing written or posted (exit 0).
    NothingToDo,
    /// The preflight found a verified live member: no request written (exit 3).
    RefusedLive,
    /// No live supervisor: the requests apply when `ab up` starts (exit 0).
    Queued,
    Applied,
    /// The supervisor refused the batch (exit 3).
    Refused,
    /// Normal reconciliation resolved the turn(s) first (exit 0).
    Superseded,
    /// Still pending after the poll window.
    Pending,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ReconcileResponse {
    pub target: String,
    pub turns: Vec<ReconcileTurnView>,
    pub status: ReconcileStatus,
    pub batch_id: Option<String>,
    pub result: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct BuildAbortResponse {
    pub build: Build,
    pub reason: Option<String>,
    pub cancelled_jobs: usize,
    pub cancelled_wakes: usize,
    pub cancelled_timers: usize,
    pub lease_released: bool,
    pub ticket_reset: bool,
    pub worktree_removed: bool,
    pub branch_deleted: bool,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct MergeApproveResponse {
    pub build: Build,
    pub merged_sha: String,
    pub target_branch: String,
    pub receipt_id: Option<String>,
    pub waived_reason: Option<String>,
    pub parent_build_slug: Option<String>,
    pub parent_verify_invalidated: bool,
    pub parent_update_error: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct BriefingResponse {
    pub channel: String,
    pub briefing: Option<String>,
}

/// Reads an environment variable, treating unset, empty, and non-UTF-8 values as absent.
fn env_nonempty(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

/// Resolves the acting identity for an environment-derived [`Service`].
///
/// Empty values count as unset. Without `AB_ACTOR` the actor is `user`, but a process carrying an
/// Autobuild turn identity (`AB_TURN_ID` or `AB_ROLE`) may never act as `user`, whether by default
/// or via an explicit `AB_ACTOR=user`.
pub(crate) fn resolve_actor(
    ab_actor: Option<&str>,
    ab_turn_id: Option<&str>,
    ab_role: Option<&str>,
) -> Result<String> {
    let non_empty = |v: Option<&str>| v.filter(|s| !s.is_empty()).map(str::to_string);
    let actor = non_empty(ab_actor).unwrap_or_else(|| "user".to_string());
    if actor == "user" && (non_empty(ab_turn_id).is_some() || non_empty(ab_role).is_some()) {
        bail!(
            "refusing to act as `user`: this process carries an Autobuild turn identity \
             (AB_TURN_ID/AB_ROLE). Agent turns may not post as the human."
        );
    }
    Ok(actor)
}

/// PR linkage requested by `ab build update`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PrLinkArg {
    Set {
        url: Option<String>,
        number: Option<i64>,
    },
    Clear,
}

impl Service {
    pub fn from_env(cwd: &Path) -> Result<Self> {
        let repo_root = git::resolve_main_repo_root(cwd)?;
        let actor = resolve_actor(
            env_nonempty("AB_ACTOR").as_deref(),
            env_nonempty("AB_TURN_ID").as_deref(),
            env_nonempty("AB_ROLE").as_deref(),
        )?;
        let build_context = env_nonempty("AB_BUILD");
        let config = Config::load(&repo_root)?;
        Ok(Self {
            repo_root,
            config,
            actor,
            build_context,
        })
    }

    pub fn for_repo(
        repo_root: PathBuf,
        actor: String,
        build_context: Option<String>,
    ) -> Result<Self> {
        let config = Config::load(&repo_root)?;
        Ok(Self {
            repo_root,
            config,
            actor,
            build_context,
        })
    }

    pub fn open_board(&self) -> Result<Board> {
        Board::open_and_init(&board_db_path(&self.repo_root))
    }

    fn require_director_or_user(&self, action: &str) -> Result<()> {
        if self.actor == "director" || self.actor == "user" {
            Ok(())
        } else {
            bail!(
                "permission denied: `{}` is not authorized to {action} (requires `director` or `user`)",
                self.actor
            );
        }
    }

    fn require_lead_or_director_or_user(&self, action: &str) -> Result<()> {
        if self.actor == "director" || self.actor == "user" || self.actor.starts_with("lead:") {
            Ok(())
        } else {
            bail!(
                "permission denied: `{}` is not authorized to {action}",
                self.actor
            );
        }
    }

    fn resolve_build_slug(&self, explicit: Option<&str>) -> Result<String> {
        if let Some(s) = explicit {
            return Ok(s.to_string());
        }
        if let Some(ctx) = &self.build_context {
            return Ok(ctx.clone());
        }
        if let Some(slug) = self.actor.strip_prefix("lead:") {
            return Ok(slug.to_string());
        }
        if let Some((_, slug)) = self.actor.split_once(':') {
            return Ok(slug.to_string());
        }
        bail!("build slug is required (pass explicitly or set AB_BUILD)");
    }

    // --- Init ---

    pub fn init(&self, overwrite_skills: bool) -> Result<InitResponse> {
        self.init_with_options(overwrite_skills, false)
    }

    pub fn init_with_options(
        &self,
        overwrite_skills: bool,
        validate: bool,
    ) -> Result<InitResponse> {
        let db_path = board_db_path(&self.repo_root);
        fs::create_dir_all(artifacts_dir(&self.repo_root))?;
        fs::create_dir_all(worktrees_dir(&self.repo_root))?;
        let _board = Board::open_and_init(&db_path)?;

        let cfg_path = self.repo_root.join(CONFIG_FILE);
        let config_created = if !cfg_path.exists() {
            let branch =
                git::current_branch(&self.repo_root).unwrap_or_else(|_| "main".to_string());
            let verify_cmds: Vec<&str> = if self.repo_root.join("Cargo.toml").exists() {
                vec![
                    "cargo fmt --check",
                    "cargo clippy --all-targets -- -D warnings",
                    "cargo test",
                ]
            } else {
                vec![]
            };
            fs::write(&cfg_path, Config::default_toml(&branch, &verify_cmds))?;
            true
        } else {
            false
        };

        let effective_config = Config::load(&self.repo_root)?;
        let skills_installed = skills::install_default_skills(&self.repo_root, overwrite_skills)?;

        let mut claude_skills_synced = Vec::new();
        let mut warnings = Vec::new();
        if skills::should_sync_claude_skills(&self.repo_root, &effective_config) {
            let sync = skills::sync_claude_skills(&self.repo_root, overwrite_skills)?;
            claude_skills_synced = sync.synced;
            warnings.extend(sync.warnings);
        }

        // Keep reserved local state (`.autobuild/`) out of `git add -A` and `git status`. Skill
        // artifacts are deliberately *not* excluded: ignored files are silently overwritten by
        // merges, so the merge guard matches them by exact content instead (ADR 014).
        let mut git_excludes_added = Vec::new();
        if git::is_inside_work_tree(&self.repo_root) {
            match git::ensure_info_exclude(&self.repo_root, AUTOBUILD_STATE_EXCLUDE) {
                Ok(true) => git_excludes_added.push(AUTOBUILD_STATE_EXCLUDE.to_string()),
                Ok(false) => {}
                Err(err) => warnings.push(format!(
                    "could not add `{AUTOBUILD_STATE_EXCLUDE}` to the local git exclude file: {err:#}"
                )),
            }
        }

        let legacy_skills_detected = skills::detect_legacy_1x_skills(&self.repo_root)?;
        if let Some(warning) = skills::format_legacy_1x_skills_warning(&legacy_skills_detected) {
            warnings.push(warning);
        }

        let ticket_validation = if validate {
            Some(self.validate_tickets_for_config(&effective_config)?)
        } else {
            None
        };
        let forge_validation = if validate {
            Self::validate_forge_for_config(&self.repo_root, &effective_config)
        } else {
            None
        };

        Ok(InitResponse {
            repo_root: self.repo_root.display().to_string(),
            db_path: db_path.display().to_string(),
            config_created,
            skills_installed,
            claude_skills_synced,
            legacy_skills_detected,
            git_excludes_added,
            warnings,
            ticket_validation,
            forge_validation,
        })
    }

    // --- Status / Inbox / Wait ---

    pub fn status(&self, include_finished: bool) -> Result<StatusResponse> {
        let board = self.open_board()?;
        let builds = board.list_builds(include_finished)?;
        let running_turns = board.list_running_turns()?;
        let held_turns = board.held_turns(HoldScope::All)?;
        let pending_wakes = board.list_pending_wakes(None)?;
        let open_tickets = board
            .list_tickets(None)?
            .into_iter()
            .filter(|t| !matches!(t.status.as_str(), "done" | "closed" | "icebox"))
            .collect();
        let director_mode = match self.config.director.mode {
            crate::config::DirectorMode::Interactive => "interactive",
            crate::config::DirectorMode::Reactive => "reactive",
        }
        .to_string();

        let runner_overrides = board.list_runner_overrides(false)?;
        let director_fallback_hold = board
            .director_fallback_hold()?
            .as_ref()
            .map(DirectorFallbackHold::from_lease);

        Ok(StatusResponse {
            repo_root: self.repo_root.display().to_string(),
            base_branch: self.config.base_branch.clone(),
            director_mode,
            builds,
            running_turns,
            held_turns,
            pending_wakes,
            open_tickets,
            runner_overrides,
            director_fallback_hold,
        })
    }

    pub fn inbox(&self, actor: Option<&str>, ack: bool) -> Result<InboxResponse> {
        let target = actor.unwrap_or(&self.actor);
        let mut board = self.open_board()?;
        let mut unread = Vec::new();
        for &ch in REPO_CHANNELS {
            let cursor = board.get_cursor(target, ch)?;
            let raw_msgs = board.read_messages(Some(ch), None, Some(cursor), 100)?;
            if ack && let Some(last) = raw_msgs.last() {
                board.set_cursor(target, ch, last.id)?;
            }
            let msgs: Vec<Message> = raw_msgs
                .into_iter()
                .filter(|m| m.author != target)
                .collect();
            if !msgs.is_empty() {
                unread.push(InboxChannel {
                    channel_id: ch.to_string(),
                    messages: msgs,
                });
            }
        }
        let pending_wakes = board.list_pending_wakes(Some(target))?;
        let extra_wake_msgs =
            board.cross_channel_wake_messages(&pending_wakes, target, REPO_CHANNELS)?;
        let mut extra_channels: Vec<InboxChannel> = Vec::new();
        for msg in extra_wake_msgs {
            if let Some(group) = extra_channels
                .iter_mut()
                .find(|c| c.channel_id == msg.channel_id)
            {
                group.messages.push(msg);
            } else {
                extra_channels.push(InboxChannel {
                    channel_id: msg.channel_id.clone(),
                    messages: vec![msg],
                });
            }
        }
        unread.extend(extra_channels);
        if ack && !pending_wakes.is_empty() {
            let ids: Vec<i64> = pending_wakes.iter().map(|w| w.id).collect();
            board.complete_wakes(&ids)?;
        }
        Ok(InboxResponse {
            actor: target.to_string(),
            unread,
            pending_wakes,
        })
    }

    pub fn wait_for(&self, target: &str, timeout_secs: u64) -> Result<WaitResponse> {
        let deadline = Instant::now() + Duration::from_secs(timeout_secs);
        loop {
            let inbox = self.inbox(Some(target), false)?;
            if !inbox.pending_wakes.is_empty() || !inbox.unread.is_empty() {
                return Ok(WaitResponse {
                    actor: target.to_string(),
                    timed_out: false,
                    wakes: inbox.pending_wakes,
                    unread: inbox.unread,
                });
            }
            if Instant::now() >= deadline {
                return Ok(WaitResponse {
                    actor: target.to_string(),
                    timed_out: true,
                    wakes: Vec::new(),
                    unread: Vec::new(),
                });
            }
            thread::sleep(Duration::from_millis(300));
        }
    }

    // --- Tickets ---

    fn uses_external_ticket_source(&self) -> bool {
        self.config.tickets.source != "local"
    }

    fn ticket_adapter_client(&self) -> Result<TicketAdapterClient> {
        TicketAdapterClient::for_config(&self.repo_root, &self.config)
    }

    pub fn is_ticket_ready_eligible(&self, board: &Board, ticket: &Ticket) -> Result<bool> {
        eval_ticket_ready_eligible(board, ticket, &self.config.tickets)
    }

    fn sync_intake_announcement(
        &self,
        board: &mut Board,
        ticket: &Ticket,
        was_eligible_fields: Option<bool>,
        author: &str,
    ) {
        let eligible_fields = is_ticket_ready_eligible_fields(ticket, &self.config.tickets);
        if let Err(err) = board.sync_intake_announcement(
            ticket,
            eligible_fields,
            was_eligible_fields,
            author,
            self.config.tickets.intake_wake,
        ) {
            eprintln!(
                "warning: failed to sync #intake announcement for {}: {err:#}",
                ticket.id
            );
        }
    }

    pub fn ticket_validate(&self) -> Result<TicketValidateResponse> {
        self.validate_tickets_for_config(&self.config)
    }

    fn validate_tickets_for_config(&self, config: &Config) -> Result<TicketValidateResponse> {
        let mut warnings = config_warnings(&self.repo_root);
        if config.tickets.source == "local" {
            let mut errors = Vec::new();
            if let Err(err) = config.validate() {
                errors.push(format!("{err:#}"));
            }
            if let Err(err) = Board::open_and_init(&board_db_path(&self.repo_root)) {
                errors.push(format!("failed to open/initialize Board DB: {err:#}"));
            }
            return Ok(TicketValidateResponse {
                source: "local".to_string(),
                adapter_name: "local".to_string(),
                adapter_version: None,
                ok: errors.is_empty(),
                errors,
                warnings,
            });
        }

        let client = match TicketAdapterClient::for_config(&self.repo_root, config) {
            Ok(c) => c,
            Err(err) => {
                return Ok(TicketValidateResponse {
                    source: config.tickets.source.clone(),
                    adapter_name: config.tickets.source.clone(),
                    adapter_version: None,
                    ok: false,
                    errors: vec![format!("{err:#}")],
                    warnings,
                });
            }
        };

        match client.validate() {
            Ok((init, val)) => {
                warnings.extend(init.warnings);
                warnings.extend(val.warnings);
                let ok = val.ok && val.errors.is_empty();
                Ok(TicketValidateResponse {
                    source: config.tickets.source.clone(),
                    adapter_name: init.name,
                    adapter_version: Some(init.version),
                    ok,
                    errors: val.errors,
                    warnings,
                })
            }
            Err(err) => Ok(TicketValidateResponse {
                source: config.tickets.source.clone(),
                adapter_name: config.tickets.source.clone(),
                adapter_version: None,
                ok: false,
                errors: vec![format!("{err:#}")],
                warnings,
            }),
        }
    }

    /// Runs `forge.validate` against `[forge]`; `None` for `provider = "local"`.
    pub fn forge_validate(&self) -> Option<ForgeValidateResponse> {
        Self::validate_forge_for_config(&self.repo_root, &self.config)
    }

    fn validate_forge_for_config(
        repo_root: &std::path::Path,
        config: &Config,
    ) -> Option<ForgeValidateResponse> {
        if !config.forge.is_enabled() {
            return None;
        }
        let provider = config.forge.provider.clone();
        let failed = |err: anyhow::Error| ForgeValidateResponse {
            provider: provider.clone(),
            adapter_name: provider.clone(),
            adapter_version: None,
            ok: false,
            errors: vec![format!("{err:#}")],
            warnings: Vec::new(),
        };
        let client = match crate::forge::client::ForgeAdapterClient::for_config(repo_root, config) {
            Ok(c) => c,
            Err(err) => return Some(failed(err)),
        };
        Some(match client.validate() {
            Ok((init, val)) => {
                let mut warnings = init.warnings;
                warnings.extend(val.warnings);
                ForgeValidateResponse {
                    provider: provider.clone(),
                    adapter_name: init.name,
                    adapter_version: Some(init.version),
                    ok: val.ok && val.errors.is_empty(),
                    errors: val.errors,
                    warnings,
                }
            }
            Err(err) => failed(err),
        })
    }

    pub fn ticket_create(
        &self,
        title: &str,
        body: &str,
        status: &str,
        target_branch: Option<&str>,
    ) -> Result<Ticket> {
        self.ticket_create_with_options(
            title,
            body,
            status,
            target_branch,
            CreateTicketOptions::default(),
        )
    }

    pub fn ticket_create_with_options(
        &self,
        title: &str,
        body: &str,
        status: &str,
        target_branch: Option<&str>,
        mut opts: CreateTicketOptions,
    ) -> Result<Ticket> {
        validate_ticket_status(status)?;
        if let Some(p) = &opts.priority {
            validate_ticket_priority(p)?;
        }
        if let Some(k) = &opts.kind {
            validate_ticket_kind(k)?;
        }
        opts.labels =
            merge_labels_case_insensitive(&opts.labels, &self.config.tickets.create_labels)?;
        if opts.assignees.is_empty()
            && let Some(default_assignee) = &self.config.tickets.create_assignee
        {
            opts.assignees = vec![default_assignee.clone()];
        }
        let mut board = self.open_board()?;
        if !self.uses_external_ticket_source() {
            let target = target_branch.unwrap_or(&self.config.base_branch);
            let ticket = board.create_ticket_with_options(title, body, status, target, &opts)?;
            self.sync_intake_announcement(&mut board, &ticket, None, &self.actor);
            return Ok(ticket);
        }

        let client = self.ticket_adapter_client()?;
        let params = TicketCreateParams {
            title: title.to_string(),
            body: body.to_string(),
            status: status.to_string(),
            target_branch: target_branch.map(ToString::to_string),
            labels: opts.labels,
            priority: opts.priority,
            assignees: opts.assignees,
            blocked_by: opts.blocked_by,
            kind: opts.kind,
            parent_id: opts.parent_id,
        };
        let res = client.create(&params)?;
        let ticket = wire_ticket_to_board(
            res.ticket,
            &self.config.tickets.source,
            &self.config.base_branch,
        )?;
        let _ = board.apply_mirrored_ticket_upsert(&ticket, &self.config.tickets, &self.actor)?;
        Ok(ticket)
    }

    pub fn ticket_list(&self, status: Option<&str>, include_closed: bool) -> Result<Vec<Ticket>> {
        if let Some(s) = status {
            validate_ticket_status(s)?;
        }
        let mut board = self.open_board()?;
        if !self.uses_external_ticket_source() {
            if let Some(s) = status {
                return board.list_tickets(Some(s));
            }
            let mut tickets = board.list_tickets(None)?;
            if !include_closed {
                tickets.retain(|t| !matches!(t.status.as_str(), "done" | "closed"));
            }
            return Ok(tickets);
        }

        let client = self.ticket_adapter_client()?;
        let res = client.list(status, include_closed)?;
        let mut tickets = Vec::with_capacity(res.tickets.len());
        for wire in res.tickets {
            let t =
                wire_ticket_to_board(wire, &self.config.tickets.source, &self.config.base_branch)?;
            // Mirror write-through skips individual local-ID collisions with a warning rather
            // than failing the whole listing (NB9).
            if let Err(err) = board.upsert_mirrored_ticket_if_fresh(&t, &self.config.tickets) {
                eprintln!(
                    "warning: skipped mirroring external ticket `{}` during ticket list: {err:#}",
                    t.id
                );
            }
            tickets.push(t);
        }
        // Defense-in-depth status / closed filtering in case an adapter ignores filter params.
        if let Some(s) = status {
            tickets.retain(|t| t.status == s);
        } else if !include_closed {
            tickets.retain(|t| !matches!(t.status.as_str(), "done" | "closed"));
        }
        Ok(tickets)
    }

    pub fn ticket_show(&self, id: &str) -> Result<Ticket> {
        let mut board = self.open_board()?;
        if !self.uses_external_ticket_source() {
            return board
                .get_ticket(id)?
                .with_context(|| format!("ticket not found: {id}"));
        }
        let client = self.ticket_adapter_client()?;
        match client.get(id) {
            Ok(res) => {
                let Some(wire) = res.ticket else {
                    bail!("ticket not found: {id}");
                };
                let t = wire_ticket_to_board(
                    wire,
                    &self.config.tickets.source,
                    &self.config.base_branch,
                )?;
                if let Err(err) = board.upsert_mirrored_ticket_if_fresh(&t, &self.config.tickets) {
                    eprintln!(
                        "warning: skipped mirroring external ticket `{}` during ticket show: {err:#}",
                        t.id
                    );
                }
                Ok(t)
            }
            Err(err)
                if err
                    .downcast_ref::<AdapterRpcError>()
                    .is_some_and(|e| e.code == ERR_NOT_FOUND) =>
            {
                bail!("ticket not found: {id}")
            }
            Err(err) => Err(err),
        }
    }

    pub fn ticket_update(
        &self,
        id: &str,
        title: Option<&str>,
        body: Option<&str>,
        status: Option<&str>,
        target_branch: Option<&str>,
    ) -> Result<Ticket> {
        self.ticket_update_with_options(
            id,
            UpdateTicketOptions {
                title: title.map(ToString::to_string),
                body: body.map(ToString::to_string),
                status: status.map(ToString::to_string),
                target_branch: target_branch.map(ToString::to_string),
                ..UpdateTicketOptions::default()
            },
        )
    }

    pub fn ticket_update_with_options(
        &self,
        id: &str,
        opts: UpdateTicketOptions,
    ) -> Result<Ticket> {
        if let Some(s) = &opts.status {
            validate_ticket_status(s)?;
        }
        if let Some(p) = &opts.priority {
            validate_ticket_priority(p)?;
        }
        if let Some(k) = &opts.kind {
            validate_ticket_kind(k)?;
        }
        let mut board = self.open_board()?;
        if !self.uses_external_ticket_source() {
            let outcome = board.update_ticket_with_options(id, &opts)?;
            let was_eligible =
                is_ticket_ready_eligible_fields(&outcome.previous, &self.config.tickets);
            self.sync_intake_announcement(
                &mut board,
                &outcome.ticket,
                Some(was_eligible),
                &self.actor,
            );
            for dep in &outcome.newly_unblocked {
                self.sync_intake_announcement(&mut board, dep, Some(false), "system");
            }
            return Ok(outcome.ticket);
        }

        let client = self.ticket_adapter_client()?;
        let params = TicketUpdateParams {
            id: id.to_string(),
            title: opts.title,
            body: opts.body,
            status: opts.status,
            target_branch: opts.target_branch,
            labels: opts.labels,
            priority: opts.priority,
            assignees: opts.assignees,
            kind: opts.kind,
            parent_id: opts.parent_id,
        };
        let res = client.update(&params)?;
        let ticket = wire_ticket_to_board(
            res.ticket,
            &self.config.tickets.source,
            &self.config.base_branch,
        )?;
        let _ = board.apply_mirrored_ticket_upsert(&ticket, &self.config.tickets, &self.actor)?;
        Ok(ticket)
    }

    pub fn ticket_block(&self, id: &str, blocker_id: &str) -> Result<Ticket> {
        let mut board = self.open_board()?;
        if !self.uses_external_ticket_source() {
            let updated = board.add_ticket_blocker(id, blocker_id)?;
            self.sync_intake_announcement(&mut board, &updated, None, &self.actor);
            return Ok(updated);
        }
        let client = self.ticket_adapter_client()?;
        let res = client.add_blocker(id, blocker_id)?;
        let ticket = wire_ticket_to_board(
            res.ticket,
            &self.config.tickets.source,
            &self.config.base_branch,
        )?;
        let _ = board.apply_mirrored_ticket_upsert(&ticket, &self.config.tickets, &self.actor)?;
        Ok(ticket)
    }

    pub fn ticket_unblock(&self, id: &str, blocker_id: &str) -> Result<Ticket> {
        let mut board = self.open_board()?;
        if !self.uses_external_ticket_source() {
            let (updated, previous) =
                board.remove_ticket_blocker_returning_previous(id, blocker_id)?;
            let was_eligible = is_ticket_ready_eligible_fields(&previous, &self.config.tickets);
            self.sync_intake_announcement(&mut board, &updated, Some(was_eligible), &self.actor);
            return Ok(updated);
        }
        let client = self.ticket_adapter_client()?;
        let res = client.remove_blocker(id, blocker_id)?;
        let ticket = wire_ticket_to_board(
            res.ticket,
            &self.config.tickets.source,
            &self.config.base_branch,
        )?;
        let _ = board.apply_mirrored_ticket_upsert(&ticket, &self.config.tickets, &self.actor)?;
        Ok(ticket)
    }

    // --- Builds ---

    /// [`Service::build_start_with_options`] with default options (blocker guard enforced).
    pub fn build_start(
        &self,
        ticket_id: &str,
        slug: Option<&str>,
        target_branch: Option<&str>,
    ) -> Result<Build> {
        self.build_start_with_options(
            ticket_id,
            slug,
            target_branch,
            &BuildStartOptions::default(),
        )
    }

    /// Starts a build for `ticket_id`. Refuses a ticket whose freshly fetched projection has
    /// unresolved blockers unless `opts.ignore_blockers` is set (ADR 016 §3); the override is
    /// recorded in the build's start post.
    pub fn build_start_with_options(
        &self,
        ticket_id: &str,
        slug: Option<&str>,
        target_branch: Option<&str>,
        opts: &BuildStartOptions,
    ) -> Result<Build> {
        self.require_director_or_user("start a build")?;
        let mut board = self.open_board()?;
        let external_client = if self.uses_external_ticket_source() {
            Some(self.ticket_adapter_client()?)
        } else {
            None
        };

        let ticket = if let Some(client) = &external_client {
            let fetched = match client.get(ticket_id) {
                Ok(res) => res.ticket,
                Err(err)
                    if err
                        .downcast_ref::<AdapterRpcError>()
                        .is_some_and(|e| e.code == ERR_NOT_FOUND) =>
                {
                    None
                }
                Err(err) => return Err(err),
            };
            let Some(wire) = fetched else {
                if let Some(local) = board.get_ticket(ticket_id)?
                    && local.source == "local"
                {
                    bail!(
                        "ticket `{ticket_id}` is a local Board ticket (source = \"local\"), but [tickets].source is configured as `{}`; switch [tickets].source to \"local\" to build local tickets or pass an external ticket ID",
                        self.config.tickets.source
                    );
                }
                bail!("ticket not found: {ticket_id}");
            };
            let mirrored =
                wire_ticket_to_board(wire, &self.config.tickets.source, &self.config.base_branch)?;
            board.upsert_mirrored_ticket(&mirrored)?
        } else {
            board
                .get_ticket(ticket_id)?
                .with_context(|| format!("ticket not found: {ticket_id}"))?
        };
        // Blocker guard on the fresh projection, before any lease, worktree or build row.
        let unresolved_blockers = if ticket.blockers_resolved {
            Vec::new()
        } else if ticket.unresolved_blockers.is_empty() {
            ticket.blocked_by.clone()
        } else {
            ticket.unresolved_blockers.clone()
        };
        if !ticket.blockers_resolved && !opts.ignore_blockers {
            bail!(
                "ticket `{}` has unresolved blocker(s): {}; resolve them first, or pass --ignore-blockers and log your rationale",
                ticket.id,
                unresolved_blockers.join(", ")
            );
        }
        let pre_start_status = ticket.status.clone();

        let derived_slug = if let Some(explicit) = slug {
            let s = sanitize_slug(explicit);
            if s.is_empty() {
                bail!("could not derive a valid build slug");
            }
            if board.get_build_by_slug(&s)?.is_some() {
                bail!("a build with slug `{s}` already exists");
            }
            s
        } else {
            let base = sanitize_slug(&format!("{}-{}", ticket.id, ticket.title));
            if base.is_empty() {
                bail!("could not derive a valid build slug");
            }
            resolve_unique_implicit_slug(&board, &base)?
        };

        let lease_key = format!("ticket:{}", ticket.id);
        let acquired = board.acquire_lease(
            &lease_key,
            &format!("build:{derived_slug}"),
            self.config.runtime.lease_ttl_seconds.max(86400),
        )?;
        if !acquired {
            bail!(
                "ticket `{}` is already claimed by another active build",
                ticket.id
            );
        }

        let target = target_branch.unwrap_or(&ticket.target_branch);
        let branch = format!("ab/{derived_slug}");
        let wt_path = worktrees_dir(&self.repo_root).join(&derived_slug);

        let head_sha = match git::create_worktree(&self.repo_root, target, &branch, &wt_path) {
            Ok(sha) => sha,
            Err(err) => {
                let _ = board.release_lease(&lease_key, None);
                return Err(err);
            }
        };

        if let Some(setup_cmd) = &self.config.commands.setup {
            let trimmed = setup_cmd.trim();
            if !trimmed.is_empty() {
                let out = Command::new("sh")
                    .arg("-lc")
                    .arg(trimmed)
                    .current_dir(&wt_path)
                    .output()
                    .with_context(|| format!("failed to run setup command `{trimmed}`"))?;
                if !out.status.success() {
                    let _ = git::remove_worktree(&self.repo_root, &wt_path);
                    let _ = git::delete_branch(&self.repo_root, &branch);
                    let _ = board.release_lease(&lease_key, None);
                    bail!(
                        "setup command `{trimmed}` failed: {}",
                        String::from_utf8_lossy(&out.stderr).trim()
                    );
                }
            }
        }

        if let Some(client) = &external_client {
            let update_params = TicketUpdateParams {
                id: ticket.id.clone(),
                status: Some("in_progress".to_string()),
                ..TicketUpdateParams::default()
            };
            match client.update(&update_params) {
                Ok(res) => {
                    if let Ok(in_prog) = wire_ticket_to_board(
                        res.ticket,
                        &self.config.tickets.source,
                        &self.config.base_branch,
                    ) {
                        let _ = board.upsert_mirrored_ticket(&in_prog);
                    }
                }
                Err(err) => {
                    let is_definitive_rpc = err.downcast_ref::<AdapterRpcError>().is_some();
                    let revert_note = if is_definitive_rpc {
                        None
                    } else {
                        // Ambiguous timeout/transport failure (NB2): attempt best-effort revert
                        // to `pre_start_status` with a short timeout in case the write landed.
                        let revert_params = TicketUpdateParams {
                            id: ticket.id.clone(),
                            status: Some(pre_start_status.clone()),
                            ..TicketUpdateParams::default()
                        };
                        match self.ticket_adapter_client().and_then(|c| {
                            c.with_timeout(Duration::from_secs(5))
                                .update(&revert_params)
                        }) {
                            Ok(rev) => {
                                if let Ok(rev_t) = wire_ticket_to_board(
                                    rev.ticket,
                                    &self.config.tickets.source,
                                    &self.config.base_branch,
                                ) {
                                    let _ = board.upsert_mirrored_ticket(&rev_t);
                                }
                                Some(format!(
                                    "reverted upstream ticket `{}` back to `{pre_start_status}`",
                                    ticket.id
                                ))
                            }
                            Err(rev_err) => Some(format!(
                                "warning: best-effort revert of `{}` to `{pre_start_status}` also failed ({rev_err:#}); check upstream ticket status manually",
                                ticket.id
                            )),
                        }
                    };
                    let _ = git::remove_worktree(&self.repo_root, &wt_path);
                    let _ = git::delete_branch(&self.repo_root, &branch);
                    let _ = board.release_lease(&lease_key, None);
                    if let Some(note) = revert_note {
                        return Err(anyhow!(
                            "failed to transition external ticket `{}` to `in_progress`: {err:#} ({note})",
                            ticket.id
                        ));
                    }
                    return Err(err).with_context(|| {
                        format!(
                            "failed to transition external ticket `{}` to `in_progress`",
                            ticket.id
                        )
                    });
                }
            }
        }

        let build = match board.create_build(
            &derived_slug,
            Some(&ticket.id),
            target,
            &branch,
            &wt_path.display().to_string(),
            Some(&head_sha),
            self.config.runtime.default_turns_budget,
        ) {
            Ok(b) => b,
            Err(err) => {
                if external_client.is_some() {
                    let revert_params = TicketUpdateParams {
                        id: ticket.id.clone(),
                        status: Some(pre_start_status.clone()),
                        ..TicketUpdateParams::default()
                    };
                    match self.ticket_adapter_client().and_then(|c| {
                        c.with_timeout(Duration::from_secs(5))
                            .update(&revert_params)
                    }) {
                        Ok(rev) => {
                            if let Ok(rev_t) = wire_ticket_to_board(
                                rev.ticket,
                                &self.config.tickets.source,
                                &self.config.base_branch,
                            ) {
                                let _ = board.upsert_mirrored_ticket(&rev_t);
                            }
                        }
                        Err(rev_err) => {
                            eprintln!(
                                "warning: failed to revert external ticket `{}` back to `{pre_start_status}` after build creation error: {rev_err:#}",
                                ticket.id
                            );
                        }
                    }
                }
                let _ = git::remove_worktree(&self.repo_root, &wt_path);
                let _ = git::delete_branch(&self.repo_root, &branch);
                let _ = board.release_lease(&lease_key, None);
                return Err(err);
            }
        };

        let ch = build_channel_id(&build.slug);
        let mut warning_notes = Vec::new();
        if pre_start_status == "icebox" {
            warning_notes.push(format!(
                "ticket `{}` was started while parked in `icebox` status",
                ticket.id
            ));
        }
        if !ticket.blockers_resolved {
            warning_notes.push(format!(
                "ticket `{}` was started with `--ignore-blockers` despite unresolved blocker(s): {}",
                ticket.id,
                unresolved_blockers.join(", ")
            ));
        }
        let warning_block = if warning_notes.is_empty() {
            String::new()
        } else {
            format!("\n\n> **Warning:** {}", warning_notes.join("; "))
        };
        let kickoff = format!(
            "@lead Build started for ticket **{} — {}**.\n\nTarget branch: `{}`\nBuild branch: `{}`{warning_block}\n\n### Ticket Spec\n{}",
            ticket.id, ticket.title, target, branch, ticket.body
        );
        board.post_message(
            &ch,
            None,
            &self.actor,
            &kickoff,
            &[Attachment {
                kind: "ticket".to_string(),
                reference: ticket.id.clone(),
            }],
        )?;

        Ok(build)
    }

    pub fn build_list(&self, include_finished: bool) -> Result<Vec<Build>> {
        let board = self.open_board()?;
        board.list_builds(include_finished)
    }

    pub fn build_show(&self, slug: Option<&str>) -> Result<BuildDetailResponse> {
        let resolved = self.resolve_build_slug(slug)?;
        let board = self.open_board()?;
        let build = board
            .get_build_by_slug(&resolved)?
            .with_context(|| format!("build not found: {resolved}"))?;
        let channel = board.get_channel(&build_channel_id(&build.slug))?;
        let latest_receipt = match &build.verify_receipt_id {
            Some(id) => board.get_receipt(id)?,
            None => None,
        };
        let specialist_jobs = board.list_specialist_jobs(Some(&build.id), None)?;
        let recent_turns = board.list_turn_runs(Some(&build.id), BUILD_SHOW_RECENT_TURNS)?;
        let held_turns = board.held_turns(HoldScope::Build(&build.id))?;
        Ok(BuildDetailResponse {
            build,
            channel,
            latest_receipt,
            specialist_jobs,
            recent_turns,
            held_turns,
        })
    }

    pub fn build_update(
        &self,
        slug: Option<&str>,
        status: Option<&str>,
        stage: Option<&str>,
        summary: Option<&str>,
        blocked_reason: Option<Option<&str>>,
    ) -> Result<Build> {
        self.build_update_detailed(slug, status, stage, summary, blocked_reason, None)
    }

    /// `ab build update` including PR linkage (`--pr`, `--pr-number`, `--clear-pr`).
    ///
    /// Status/stage/summary/blocker changes stay Lead/Director/User-only. PR-only updates are also
    /// allowed for `coder:<slug>` / `reconciler:<slug>` on their **own** build (A1).
    pub fn build_update_detailed(
        &self,
        slug: Option<&str>,
        status: Option<&str>,
        stage: Option<&str>,
        summary: Option<&str>,
        blocked_reason: Option<Option<&str>>,
        pr: Option<PrLinkArg>,
    ) -> Result<Build> {
        let protected =
            status.is_some() || stage.is_some() || summary.is_some() || blocked_reason.is_some();
        let write_specialist = self
            .actor
            .split_once(':')
            .filter(|(role, _)| matches!(*role, "coder" | "reconciler"))
            .map(|(_, s)| s.to_string());
        let resolved = self.resolve_build_slug(slug)?;
        match &write_specialist {
            Some(own) if pr.is_some() => {
                if protected {
                    bail!(
                        "permission denied: `{}` may only update PR linkage (`--pr`, `--pr-number`, `--clear-pr`)",
                        self.actor
                    );
                }
                if &resolved != own {
                    bail!(
                        "permission denied: `{}` may only update the PR linkage of its own build `{own}`",
                        self.actor
                    );
                }
            }
            _ => self.require_lead_or_director_or_user("update build status")?,
        }
        let mut board = self.open_board()?;
        let existing = board
            .get_build_by_slug(&resolved)?
            .with_context(|| format!("build not found: {resolved}"))?;
        let pr_only = pr.is_some() && !protected;
        let mut current = existing.clone();
        if let Some(pr) = pr {
            let update = match pr {
                PrLinkArg::Clear => PrLinkUpdate::Clear,
                PrLinkArg::Set { url, number } => {
                    if let Some(u) = &url {
                        let lower = u.to_ascii_lowercase();
                        if !(lower.starts_with("https://") || lower.starts_with("http://"))
                            || u.chars().any(char::is_whitespace)
                        {
                            bail!("--pr must be an http(s):// URL (got `{u}`)");
                        }
                    }
                    if let Some(n) = number
                        && n <= 0
                    {
                        bail!("--pr-number must be a positive integer (got {n})");
                    }
                    let number = number.or_else(|| url.as_deref().and_then(parse_pr_number));
                    PrLinkUpdate::Set { url, number }
                }
            };
            current = board.set_build_pr(&existing.slug, update)?;
        }
        if !pr_only {
            let head = git::head_sha(Path::new(&existing.worktree_path)).ok();
            current = board.update_build_fields(
                &existing.slug,
                status,
                stage,
                summary,
                blocked_reason,
                head.as_deref(),
            )?;
        }
        Ok(current)
    }

    pub fn build_budget(&self, slug: &str, add_turns: i64) -> Result<Build> {
        self.require_director_or_user("increase build budget")?;
        let mut board = self.open_board()?;
        let updated = board.add_build_budget(slug, add_turns)?;
        let ch = build_channel_id(&updated.slug);
        board.post_message(
            &ch,
            None,
            &self.actor,
            &format!(
                "@lead Budget increased by +{add_turns} turns (now {}/{}).",
                updated.turns_used, updated.turns_budget
            ),
            &[],
        )?;
        Ok(updated)
    }

    /// `ab build reconcile <slug> | --director --assume-dead --reason ...` (runtime.md §1): an
    /// advisory read-only preflight, then one pending request per held turn for the supervisor's
    /// authoritative R1. Polls up to `poll` for the result. Never writes reconciliation state.
    pub fn build_reconcile_assume_dead(
        &self,
        slug: Option<&str>,
        director: bool,
        reason: &str,
        poll: std::time::Duration,
    ) -> Result<ReconcileResponse> {
        use crate::supervisor::orphan::{ProcClassifier, RealProcFs, TurnClass, TurnIdentity};
        self.require_director_or_user("reconcile held turns")?;
        let reason = reason.trim();
        if reason.is_empty() {
            bail!("--reason must not be empty");
        }
        let mut board = self.open_board()?;
        let (target, held) = match (slug, director) {
            (Some(_), true) | (None, false) => {
                bail!("pass exactly one of <slug> or --director")
            }
            (Some(slug), false) => {
                let build = board
                    .get_build_by_slug(slug)?
                    .with_context(|| format!("build `{slug}` not found"))?;
                let held = board.held_turns(HoldScope::Build(&build.id))?;
                (build.slug, held)
            }
            (None, true) => (
                "director".to_string(),
                board.held_turns(HoldScope::Director)?,
            ),
        };
        let mut response = ReconcileResponse {
            target,
            turns: Vec::new(),
            status: ReconcileStatus::NothingToDo,
            batch_id: None,
            result: None,
        };
        if held.is_empty() {
            return Ok(response);
        }
        let procfs = RealProcFs;
        let classifier = ProcClassifier::new(&procfs);
        let mut any_live = false;
        for turn in &held {
            let id = TurnIdentity::from_turn(turn);
            let class = classifier.classify_turn(&id);
            let (classification, live) = match &class {
                TurnClass::AnyVerifiedAlive { members, .. } => {
                    any_live = true;
                    (
                        "alive".to_string(),
                        members.iter().map(|m| (m.pid, m.starttime)).collect(),
                    )
                }
                TurnClass::Unverifiable(r) => {
                    (format!("unverifiable: {}", r.join("; ")), Vec::new())
                }
                TurnClass::ProvenDead => ("proven dead".to_string(), Vec::new()),
            };
            response.turns.push(ReconcileTurnView {
                turn_id: turn.id.clone(),
                actor: turn.actor.clone(),
                host: id.host.clone(),
                pgid: turn.proc_pgid,
                starttime: turn.proc_starttime,
                boot_id: turn.proc_boot_id.clone(),
                hold_reason: turn.reconcile_hold.clone().unwrap_or_default(),
                classification,
                live_members: live,
            });
        }
        if any_live {
            response.status = ReconcileStatus::RefusedLive;
            return Ok(response);
        }
        let ids: Vec<String> = held.iter().map(|t| t.id.clone()).collect();
        let (batch, reqs) = board.insert_reconcile_requests(&ids, &self.actor, reason)?;
        response.batch_id = Some(batch.clone());
        let supervisor_live = board
            .observe_supervisor_lease()?
            .and_then(|l| crate::supervisor::lifecycle::SupervisorHolder::parse(&l.holder))
            .is_some_and(|h| {
                h.hostname == crate::supervisor::lifecycle::hostname()
                    && crate::supervisor::lifecycle::probe_same_host(&h)
                        == crate::supervisor::lifecycle::HolderLiveness::Alive
            });
        if !supervisor_live {
            response.status = ReconcileStatus::Queued;
            return Ok(response);
        }
        let started = std::time::Instant::now();
        loop {
            let rows = board.list_reconcile_requests(Some(&batch))?;
            if rows.iter().all(|r| r.status != "pending") {
                let pick = |st: &str| rows.iter().find(|r| r.status == st);
                if let Some(r) = pick("refused") {
                    response.status = ReconcileStatus::Refused;
                    response.result = r.result.clone();
                } else if pick("applied").is_some() {
                    response.status = ReconcileStatus::Applied;
                } else {
                    response.status = ReconcileStatus::Superseded;
                    response.result = rows.first().and_then(|r| r.result.clone());
                }
                return Ok(response);
            }
            if started.elapsed() >= poll {
                response.status = ReconcileStatus::Pending;
                let _ = reqs;
                return Ok(response);
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
    }

    pub fn build_abort(&self, slug: &str, reason: Option<&str>) -> Result<BuildAbortResponse> {
        self.require_director_or_user("abort a build")?;
        let mut board = self.open_board()?;
        let clean_reason = reason.map(str::trim).filter(|s| !s.is_empty());
        let stats = board.abort_build(slug, &self.actor, clean_reason)?;

        // DB teardown is committed; keep all post-commit Git cleanup and audit-post failures in
        // `warnings` with explicit context rather than returning an ambiguous generic error.
        let mut warnings = Vec::new();
        let wt_path = PathBuf::from(&stats.build.worktree_path);
        let wt_existed = wt_path.exists();
        let worktree_removed = match git::remove_worktree(&self.repo_root, &wt_path) {
            Ok(()) => wt_existed,
            Err(err) => {
                warnings.push(format!("worktree cleanup warning: {err}"));
                false
            }
        };

        let branch_deleted = match git::branch_exists(&self.repo_root, &stats.build.branch) {
            Ok(true) => match git::delete_branch(&self.repo_root, &stats.build.branch) {
                Ok(()) => true,
                Err(err) => {
                    warnings.push(format!("branch cleanup warning: {err}"));
                    false
                }
            },
            Ok(false) => false,
            Err(err) => {
                warnings.push(format!(
                    "branch existence check warning for `{}`: {err}",
                    stats.build.branch
                ));
                false
            }
        };

        let audit_body = match clean_reason {
            Some(r) => format!(
                "Build `{}` aborted by `{}`: {r}",
                stats.build.slug, self.actor
            ),
            None => format!("Build `{}` aborted by `{}`.", stats.build.slug, self.actor),
        };
        let attachments: Vec<Attachment> = stats
            .build
            .ticket_id
            .as_ref()
            .map(|tid| {
                vec![Attachment {
                    kind: "ticket".to_string(),
                    reference: tid.clone(),
                }]
            })
            .unwrap_or_default();

        let build_ch = build_channel_id(&stats.build.slug);
        match board.get_channel(&build_ch) {
            Ok(Some(_)) => {
                if let Err(err) =
                    board.post_message(&build_ch, None, &self.actor, &audit_body, &attachments)
                {
                    warnings.push(format!(
                        "audit message post to #{build_ch} failed after build teardown committed: {err}"
                    ));
                }
            }
            Ok(None) => {}
            Err(err) => {
                warnings.push(format!(
                    "channel lookup for #{build_ch} failed after build teardown committed: {err}"
                ));
            }
        }
        if let Err(err) =
            board.post_message("general", None, &self.actor, &audit_body, &attachments)
        {
            warnings.push(format!(
                "audit message post to #general failed after build teardown committed: {err}"
            ));
        }

        if self.uses_external_ticket_source()
            && stats.ticket_reset
            && let Some(tid) = stats.build.ticket_id.as_deref()
        {
            let update_params = TicketUpdateParams {
                id: tid.to_string(),
                status: Some("ready".to_string()),
                ..TicketUpdateParams::default()
            };
            match self
                .ticket_adapter_client()
                .and_then(|client| client.update(&update_params))
            {
                Ok(res) => {
                    if let Ok(reset_ticket) = wire_ticket_to_board(
                        res.ticket,
                        &self.config.tickets.source,
                        &self.config.base_branch,
                    ) {
                        // Record fresh adapter `updated_at` while preserving the
                        // `ticket_intake_announcements` abort suppression row (ON CONFLICT DO UPDATE).
                        let _ = board.upsert_mirrored_ticket(&reset_ticket);
                    }
                }
                Err(err) => {
                    warnings.push(format!(
                        "external ticket `{tid}` reset to `ready` failed after build abort committed: {err:#}"
                    ));
                }
            }
        }

        Ok(BuildAbortResponse {
            build: stats.build,
            reason: clean_reason.map(ToString::to_string),
            cancelled_jobs: stats.cancelled_jobs,
            cancelled_wakes: stats.cancelled_wakes,
            cancelled_timers: stats.cancelled_timers,
            lease_released: stats.lease_released,
            ticket_reset: stats.ticket_reset,
            worktree_removed,
            branch_deleted,
            warnings,
        })
    }

    // --- Messages ---

    pub fn msg_post(
        &self,
        channel: &str,
        body: &str,
        thread_id: Option<i64>,
        attachments: &[Attachment],
    ) -> Result<Message> {
        let mut board = self.open_board()?;
        board.post_message(channel, thread_id, &self.actor, body, attachments)
    }

    pub fn msg_read(
        &self,
        channel: &str,
        thread_id: Option<i64>,
        since_id: Option<i64>,
        limit: i64,
    ) -> Result<Vec<Message>> {
        let board = self.open_board()?;
        board.read_messages(Some(channel), thread_id, since_id, limit)
    }

    pub fn msg_pin_summary(&self, channel: &str, summary: &str) -> Result<()> {
        self.require_lead_or_director_or_user("pin a channel summary")?;
        let mut board = self.open_board()?;
        board.set_pinned_summary(channel, summary)
    }

    // --- Director Briefing (`#general` pinned summary) ---

    pub fn briefing_show(&self) -> Result<BriefingResponse> {
        let board = self.open_board()?;
        let briefing = board
            .get_channel("general")?
            .and_then(|c| c.pinned_summary)
            .filter(|s| !s.trim().is_empty());
        Ok(BriefingResponse {
            channel: "general".to_string(),
            briefing,
        })
    }

    pub fn briefing_set(&self, text: Option<&str>) -> Result<BriefingResponse> {
        self.require_director_or_user("update the Director briefing")?;
        let mut board = self.open_board()?;
        let normalized = text
            .map(|s| s.trim_end_matches(['\r', '\n']))
            .filter(|s| !s.trim().is_empty());
        match normalized {
            Some(body) => {
                board.set_pinned_summary("general", body)?;
                Ok(BriefingResponse {
                    channel: "general".to_string(),
                    briefing: Some(body.to_string()),
                })
            }
            None => {
                board.clear_pinned_summary("general")?;
                Ok(BriefingResponse {
                    channel: "general".to_string(),
                    briefing: None,
                })
            }
        }
    }

    pub fn briefing_set_from_file(&self, path: &Path) -> Result<BriefingResponse> {
        self.require_director_or_user("update the Director briefing")?;
        let contents = fs::read_to_string(path)
            .with_context(|| format!("failed to read briefing file {}", path.display()))?;
        self.briefing_set(Some(&contents))
    }

    pub fn briefing_set_from_reader<R: std::io::Read>(
        &self,
        mut reader: R,
    ) -> Result<BriefingResponse> {
        self.require_director_or_user("update the Director briefing")?;
        let mut contents = String::new();
        reader
            .read_to_string(&mut contents)
            .context("failed to read briefing text from stdin")?;
        self.briefing_set(Some(&contents))
    }

    // --- Specialists & Timers ---

    pub fn spawn_specialist(
        &self,
        role: &str,
        prompt: &str,
        thread_id: Option<i64>,
        slug: Option<&str>,
        force: bool,
    ) -> Result<SpecialistJob> {
        self.spawn_specialist_with(role, Some(prompt), thread_id, slug, force, false)
    }

    /// `ab spawn <role> [--prompt] [--thread] [--force] [--fresh]` (runtime.md §2, D2).
    ///
    /// Only the latest job `L` of `(build, role)` is a continuation candidate. When `L` is
    /// `interrupted`, the new job continues it: `resume` when the pre-check passes (unless
    /// `--fresh`), otherwise `fresh_continuation`. It reuses `L`'s assignment and thread unless
    /// `--prompt`/`--thread` replace them. In every other case `--prompt` is required.
    pub fn spawn_specialist_with(
        &self,
        role: &str,
        prompt: Option<&str>,
        thread_id: Option<i64>,
        slug: Option<&str>,
        force: bool,
        fresh: bool,
    ) -> Result<SpecialistJob> {
        self.require_lead_or_director_or_user("spawn a specialist")?;
        if !skills::is_valid_specialist(role) {
            bail!(
                "invalid specialist role `{role}`; expected one of: {}",
                skills::SPECIALIST_ROLES.join(", ")
            );
        }
        let resolved = self.resolve_build_slug(slug)?;
        let mut board = self.open_board()?;
        let build = board
            .get_build_by_slug(&resolved)?
            .with_context(|| format!("build not found: {resolved}"))?;
        let write_access = skills::specialist_requires_write_access(role);
        let latest = board.latest_job_for_role(&build.id, role)?;
        let (job, note) = match latest.filter(|l| l.status == "interrupted") {
            Some(prev) => {
                let assignment = prompt.unwrap_or(prev.prompt.as_str()).to_string();
                let thread = thread_id.or(prev.thread_id);
                let (mode, note) = if fresh {
                    (RetryMode::FreshContinuation, String::new())
                } else {
                    match self.specialist_resume_precheck(&board, &build, role, &prev)? {
                        Ok(()) => (RetryMode::Resume, String::new()),
                        Err(reason) => (
                            RetryMode::FreshContinuation,
                            format!(" (not resumable: {reason})"),
                        ),
                    }
                };
                let job = board.enqueue_specialist_job_with_lineage(
                    &build.id,
                    role,
                    thread,
                    &assignment,
                    write_access,
                    force,
                    Some((&prev.id, mode)),
                    prompt.is_some(),
                )?;
                let verb = match mode {
                    RetryMode::Resume => "resumes",
                    _ => "continues",
                };
                (job, format!(" {verb} `{}`{note}", prev.id))
            }
            None => {
                let Some(prompt) = prompt else {
                    bail!(
                        "--prompt is required: the latest `{role}` job is not interrupted, so there is nothing to continue"
                    );
                };
                let job = board.enqueue_specialist_job(
                    &build.id,
                    role,
                    thread_id,
                    prompt,
                    write_access,
                    force,
                )?;
                (job, String::new())
            }
        };
        let ch = build_channel_id(&build.slug);
        let _ = board.post_message_with_options(
            &ch,
            job.thread_id,
            &self.actor,
            &format!("Queued specialist `{role}` ({}){note}.", job.id),
            &[],
            PostOptions {
                suppress_lead_wake: true,
                ..PostOptions::default()
            },
        );
        Ok(job)
    }

    /// Resume pre-check for continuing `prev` (linked turn, eligibility against the current
    /// effective runner/model, worktree, chain depth and config).
    fn specialist_resume_precheck(
        &self,
        board: &crate::board::Board,
        build: &crate::board::Build,
        role: &str,
        prev: &SpecialistJob,
    ) -> Result<std::result::Result<(), String>> {
        let Some(turn_id) = prev.turn_id.as_deref() else {
            return Ok(Err("no linked turn".into()));
        };
        let Some(turn) = board.get_turn_run(turn_id)? else {
            return Ok(Err("linked turn is missing".into()));
        };
        // ADR 009: the effective runner/model (Board overrides included), as dispatch rechecks.
        let runner = board
            .preview_effective_runner(role, &self.config.resolve_role(role))?
            .runner;
        let ctx = crate::board::lifecycle::ResumeContext {
            runner: runner.runner.clone(),
            model: runner.model.clone(),
            adapter_supports_resume: crate::runner::adapter_supports_resume(&runner),
            workdir_exists: std::path::Path::new(&build.worktree_path).is_dir(),
            resume_interrupted: self.config.runtime.resume_interrupted,
            max_resume_chain: self.config.runtime.max_resume_chain,
        };
        Ok(crate::resume::turn_resume_plan(board, turn, &ctx, false)?
            .map(|_| ())
            .map_err(|r| r.to_string()))
    }

    pub fn timer_set(
        &self,
        delay_seconds: i64,
        note: &str,
        channel: Option<&str>,
        target: Option<&str>,
    ) -> Result<Timer> {
        if delay_seconds <= 0 {
            bail!("timer duration must be positive");
        }
        let target_actor = target.unwrap_or(&self.actor).to_string();
        let ch = match channel {
            Some(c) => normalize_channel_id(c),
            None => {
                if let Some(slug) = target_actor.strip_prefix("lead:") {
                    build_channel_id(slug)
                } else if let Some(ctx) = &self.build_context {
                    build_channel_id(ctx)
                } else {
                    "general".to_string()
                }
            }
        };
        let mut board = self.open_board()?;
        board.set_timer(&target_actor, &ch, note, delay_seconds)
    }

    pub fn timer_cancel(&self, id: &str) -> Result<bool> {
        let mut board = self.open_board()?;
        board.cancel_timer(id)
    }

    // --- Runner overrides (ADR 009) ---

    #[allow(clippy::too_many_arguments)]
    pub fn runner_override(
        &self,
        scope: &str,
        runner: &str,
        model: Option<&str>,
        args: &[String],
        ttl: Option<&str>,
        reason: Option<&str>,
    ) -> Result<SetOverrideOutcome> {
        self.require_director_or_user("set runner overrides")?;
        validate_override_scope(scope)?;
        validate_runner_spec(runner)?;
        if let Some(m) = model
            && m.trim().is_empty()
        {
            bail!("--model must not be empty");
        }
        let ttl_seconds = match ttl {
            Some(raw) => {
                let secs = parse_duration_seconds(raw)?;
                if secs <= 0 {
                    bail!("--ttl must be greater than zero (got `{raw}`)");
                }
                Some(secs)
            }
            None => None,
        };
        let mut board = self.open_board()?;
        board.set_runner_override(
            &NewRunnerOverride {
                scope: scope.to_string(),
                runner: runner.to_string(),
                model: model.map(str::to_string),
                args: args.to_vec(),
                ttl_seconds,
                reason: reason.unwrap_or("").trim().to_string(),
            },
            &self.actor,
        )
    }

    pub fn runner_clear(&self, scope: Option<&str>, all: bool) -> Result<ClearOverrideOutcome> {
        self.require_director_or_user("clear runner overrides")?;
        let target = match (scope, all) {
            (_, true) => ClearOverrides::All,
            (Some(sc), false) => {
                validate_override_scope(sc)?;
                ClearOverrides::Scopes(vec![sc.to_string()])
            }
            (None, false) => bail!("pass a scope or --all"),
        };
        let mut board = self.open_board()?;
        board.clear_runner_overrides(&target, &self.actor)
    }

    pub fn runner_list(&self) -> Result<Vec<RunnerOverride>> {
        self.require_director_or_user("list runner overrides")?;
        let board = self.open_board()?;
        board.list_runner_overrides(false)
    }

    // --- Verify ---

    pub fn verify_build(&self, slug: Option<&str>) -> Result<VerifyReceipt> {
        let resolved = self.resolve_build_slug(slug)?;
        let mut board = self.open_board()?;
        let build = board
            .get_build_by_slug(&resolved)?
            .with_context(|| format!("build not found: {resolved}"))?;
        let wt = PathBuf::from(&build.worktree_path);
        if !wt.exists() {
            bail!("build worktree does not exist: {}", wt.display());
        }
        let receipt = verify::run_verify(&self.repo_root, &self.config, &mut board, &build, &wt)?;
        let ch = build_channel_id(&build.slug);
        let status_label = if !receipt.clean {
            "DIRTY"
        } else if receipt.passed {
            "PASSED"
        } else {
            "FAILED"
        };
        let has_running_specialist = board.has_running_specialist_job(&build.id, None)?;
        let lead_actor = format!("lead:{}", build.slug);
        let suppress_lead_wake = has_running_specialist || self.actor == lead_actor;
        let _ = board.post_message_with_options(
            &ch,
            None,
            "system",
            &format!(
                "`ab verify` {status_label} on `{}` (receipt `{}`). Log: `.autobuild/artifacts/{}`",
                &receipt.commit_sha[..receipt.commit_sha.len().min(10)],
                receipt.id,
                receipt.log_path
            ),
            &[Attachment {
                kind: "receipt".to_string(),
                reference: receipt.id.clone(),
            }],
            PostOptions {
                suppress_lead_wake,
                ..PostOptions::default()
            },
        );
        Ok(receipt)
    }

    // --- Merge ---

    pub fn merge_approve(
        &self,
        slug: &str,
        waive_verify: Option<&str>,
        allow_active_children: bool,
    ) -> Result<MergeApproveResponse> {
        self.require_director_or_user("approve and execute a merge")?;
        let mut board = self.open_board()?;
        let build = board
            .get_build_by_slug(slug)?
            .with_context(|| format!("build not found: {slug}"))?;
        if build.status == "merged" {
            bail!("build `{}` is already merged", build.slug);
        }
        if build.status == "aborted" {
            bail!("cannot merge `{}`: build is aborted", build.slug);
        }

        // Preflight active-children guard runs before worktree/receipt checks so parents
        // with stale verify receipts still report the actionable active-children error first.
        let active_children = board.list_active_children_for_branch(&build.branch, &build.id)?;
        if !active_children.is_empty() && !allow_active_children {
            let listing = active_children
                .iter()
                .map(|c| format!("{} ({}/{})", c.slug, c.status, c.stage))
                .collect::<Vec<_>>()
                .join(", ");
            bail!(
                "refusing to merge `{}`: {} active child build(s) still target `{}`: {}. Wait for them to merge or abort, or pass `--allow-active-children` to override.",
                build.slug,
                active_children.len(),
                build.branch,
                listing
            );
        }

        let wt = PathBuf::from(&build.worktree_path);
        if !wt.exists() {
            bail!("build worktree is missing: {}", wt.display());
        }
        if !git::is_clean(&wt)? {
            bail!(
                "refusing to merge `{}`: build worktree has uncommitted changes",
                build.slug
            );
        }
        let head_sha = git::head_sha(&wt)?;
        let tree_sha = git::head_tree_sha(&wt)?;

        let receipt = board.latest_clean_passing_receipt(&build.id, &head_sha, &tree_sha)?;
        if receipt.is_none() && waive_verify.is_none() {
            bail!(
                "refusing to merge `{}`: no clean passing Verify Receipt matches HEAD {} (tree {}). Run `ab verify` on a clean worktree or pass `--waive-verify \"<reason>\"`.",
                build.slug,
                head_sha,
                tree_sha
            );
        }

        let lease_holder = format!("merge:{}", build.slug);
        let merge_lease = format!("merge:{}", build.target_branch);
        if !board.acquire_lease(&merge_lease, &lease_holder, 300)? {
            bail!("merge lock `{merge_lease}` is currently held by another merge in progress");
        }

        let parent_build =
            match board.get_active_build_by_branch(&build.target_branch, Some(&build.id)) {
                Ok(parent) => parent,
                Err(err) => {
                    let _ = board.release_lease(&merge_lease, Some(&lease_holder));
                    return Err(err);
                }
            };

        let parent_write_lease = if let Some(parent) = &parent_build {
            let pw_lease = format!("worktree-write:{}", parent.slug);
            match board.acquire_lease(&pw_lease, &lease_holder, 300) {
                Ok(true) => Some(pw_lease),
                Ok(false) => {
                    let _ = board.release_lease(&merge_lease, Some(&lease_holder));
                    bail!(
                        "cannot merge `{}` into `{}`: parent build `{}` worktree write lease (`{pw_lease}`) is currently held by another specialist or merge",
                        build.slug,
                        build.target_branch,
                        parent.slug
                    );
                }
                Err(err) => {
                    let _ = board.release_lease(&merge_lease, Some(&lease_holder));
                    return Err(err);
                }
            }
        } else {
            None
        };

        let commit_msg = format!(
            "Merge build {} ({})",
            build.slug,
            build.ticket_id.as_deref().unwrap_or("untracked")
        );

        let merge_result = git::merge_branch_locally(
            &self.repo_root,
            &build.target_branch,
            &build.branch,
            &commit_msg,
        );

        if let Some(pw_lease) = &parent_write_lease {
            let _ = board.release_lease(pw_lease, Some(&lease_holder));
        }

        let merged_sha = match merge_result {
            Ok(sha) => sha,
            Err(err) => {
                let _ = board.release_lease(&merge_lease, Some(&lease_holder));
                if err
                    .downcast_ref::<git::DirtyTargetWorktreeError>()
                    .is_none()
                {
                    let _ = board.post_message(
                        "merges",
                        None,
                        "system",
                        &format!(
                            "Merge of `{}` into `{}` failed: {}. @lead:{} please rebase and re-verify.",
                            build.slug, build.target_branch, err, build.slug
                        ),
                        &[],
                    );
                }
                return Err(err);
            }
        };

        let merge_outcome =
            match board.mark_build_merged_with_unblocked(&build.id, &self.actor, &merged_sha) {
                Ok(outcome) => outcome,
                Err(err) => {
                    let _ = board.release_lease(&merge_lease, Some(&lease_holder));
                    return Err(err);
                }
            };
        let updated = merge_outcome.build;
        let _ = git::remove_worktree(&self.repo_root, &wt);
        let _ = git::delete_branch(&self.repo_root, &build.branch);
        let _ = board.release_lease(&merge_lease, Some(&lease_holder));

        let mut notes = String::new();
        if let Some(w) = waive_verify {
            notes.push_str(&format!(" (verify waived by `{}`: {w})", self.actor));
        }
        if allow_active_children && !active_children.is_empty() {
            let remaining = active_children
                .iter()
                .map(|c| c.slug.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            notes.push_str(&format!(
                " (merged with `--allow-active-children` by `{}`; remaining active children: {remaining})",
                self.actor
            ));
        }

        let receipt_id = receipt.as_ref().map(|r| r.id.clone());
        let notice = format!(
            "Merged `{}` into `{}` at `{}`.{notes}",
            updated.slug,
            updated.target_branch,
            &merged_sha[..merged_sha.len().min(10)]
        );
        let _ = board.post_message("merges", None, &self.actor, &notice, &[]);
        let _ = board.post_message(
            &build_channel_id(&updated.slug),
            None,
            &self.actor,
            &notice,
            &[],
        );

        let mut parent_build_slug = None;
        let mut parent_verify_invalidated = false;
        let mut parent_update_error = None;

        if let Some(parent) = parent_build {
            parent_build_slug = Some(parent.slug.clone());
            match self.notify_parent_integration_landing(
                &mut board,
                &parent,
                &updated.slug,
                &merged_sha,
            ) {
                Ok(invalidated) => {
                    parent_verify_invalidated = invalidated;
                }
                Err(err) => {
                    let warning = format!(
                        "Warning: child `{}` merged into `{}` at `{}`, but updating/notifying parent integration build `{}` failed: {}",
                        updated.slug,
                        updated.target_branch,
                        &merged_sha[..merged_sha.len().min(10)],
                        parent.slug,
                        err
                    );
                    let _ = board.post_message("merges", None, "system", &warning, &[]);
                    parent_update_error = Some(err.to_string());
                }
            }
        }

        // Best-effort #intake notifications for any downstream local tickets unblocked by this
        // merge run strictly after cleanup, #merges/#build-<slug> notices, and parent integration
        // updates so an intake failure can never disrupt a landed merge.
        for dep in &merge_outcome.newly_unblocked {
            self.sync_intake_announcement(&mut board, dep, Some(false), "system");
        }

        let mut warnings = Vec::new();
        if self.uses_external_ticket_source()
            && let Some(tid) = updated.ticket_id.as_deref()
        {
            let update_params = TicketUpdateParams {
                id: tid.to_string(),
                status: Some("done".to_string()),
                ..TicketUpdateParams::default()
            };
            match self
                .ticket_adapter_client()
                .and_then(|client| client.update(&update_params))
            {
                Ok(res) => {
                    if let Ok(done_ticket) = wire_ticket_to_board(
                        res.ticket,
                        &self.config.tickets.source,
                        &self.config.base_branch,
                    ) {
                        let _ = board.upsert_mirrored_ticket(&done_ticket);
                    }
                }
                Err(err) => {
                    let warning = format!(
                        "build `{}` merged into `{}` at `{}`, but transitioning external ticket `{tid}` to `done` failed: {err:#}",
                        updated.slug,
                        updated.target_branch,
                        &merged_sha[..merged_sha.len().min(10)]
                    );
                    let _ = board.post_message(
                        "merges",
                        None,
                        "system",
                        &format!("Warning: {warning}"),
                        &[],
                    );
                    warnings.push(warning);
                }
            }
        }

        Ok(MergeApproveResponse {
            build: updated,
            merged_sha,
            target_branch: build.target_branch,
            receipt_id,
            waived_reason: waive_verify.map(ToString::to_string),
            parent_build_slug,
            parent_verify_invalidated,
            parent_update_error,
            warnings,
        })
    }

    fn notify_parent_integration_landing(
        &self,
        board: &mut Board,
        parent: &Build,
        child_slug: &str,
        merged_sha: &str,
    ) -> Result<bool> {
        let landing = board.record_integration_child_merged(&parent.id, merged_sha)?;
        let short_sha = &merged_sha[..merged_sha.len().min(10)];
        let mut parts = vec![format!(
            "@lead:{} Child build `{child_slug}` merged into `{}` at `{short_sha}` ({}/{} child builds landed).",
            parent.slug, parent.branch, landing.landed_children, landing.total_children
        )];
        if landing.verify_invalidated {
            parts.push(format!(
                "Previous verification (`{}`) is now stale and has been reset (`verify_status` -> `none`).",
                landing.previous_verify_status
            ));
        }
        parts.push(
            "Any in-flight review, verification, or acceptance run in the parent worktree is now stale and must be re-run against the new integrated HEAD."
                .to_string(),
        );
        if !landing.active_children.is_empty() {
            parts.push(format!(
                "Remaining active child build(s): {}.",
                landing.active_children.join(", ")
            ));
        } else {
            parts.push(
                "All child builds have settled. Run `ab verify` plus integration code review and acceptance testing on the integrated HEAD before requesting final merge in `#merges`."
                    .to_string(),
            );
        }

        let parent_ch = build_channel_id(&parent.slug);
        if board.get_channel(&parent_ch)?.is_none() {
            bail!("parent build channel `#{parent_ch}` does not exist");
        }
        board.post_message(
            &parent_ch,
            None,
            &self.actor,
            &parts.join(" "),
            &[Attachment {
                kind: "commit".to_string(),
                reference: merged_sha.to_string(),
            }],
        )?;
        Ok(landing.verify_invalidated)
    }
}

pub fn sanitize_slug(raw: &str) -> String {
    let mut out = String::new();
    let mut prev_dash = false;
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash && !out.is_empty() {
            out.push('-');
            prev_dash = true;
        }
        if out.len() >= 40 {
            break;
        }
    }
    out.trim_matches('-').to_string()
}

fn resolve_unique_implicit_slug(board: &Board, base_slug: &str) -> Result<String> {
    if board.get_build_by_slug(base_slug)?.is_none() {
        return Ok(base_slug.to_string());
    }
    for n in 2usize..=10_000 {
        let suffix = format!("-{n}");
        let max_prefix = 40usize.saturating_sub(suffix.len());
        let prefix = &base_slug[..base_slug.len().min(max_prefix)];
        let prefix = prefix.trim_end_matches('-');
        let candidate = if prefix.is_empty() {
            format!("build{suffix}")
        } else {
            format!("{prefix}{suffix}")
        };
        if board.get_build_by_slug(&candidate)?.is_none() {
            return Ok(candidate);
        }
    }
    bail!("could not allocate a unique build slug derived from `{base_slug}`");
}

pub fn parse_duration_seconds(input: &str) -> Result<i64> {
    let s = input.trim().to_ascii_lowercase();
    if let Some(v) = s.strip_suffix('s') {
        return Ok(v.parse::<i64>()?);
    }
    if let Some(v) = s.strip_suffix('m') {
        return Ok(v.parse::<i64>()? * 60);
    }
    if let Some(v) = s.strip_suffix('h') {
        return Ok(v.parse::<i64>()? * 3600);
    }
    s.parse::<i64>()
        .with_context(|| format!("invalid duration `{input}` (use e.g. `30s`, `5m`, `1h`)"))
}

#[cfg(test)]
mod tests {
    use super::resolve_actor;

    #[test]
    fn resolve_actor_defaults_to_user_without_turn_markers() {
        assert_eq!(resolve_actor(None, None, None).unwrap(), "user");
        assert_eq!(resolve_actor(Some(""), Some(""), Some("")).unwrap(), "user");
    }

    #[test]
    fn resolve_actor_uses_explicit_actor() {
        assert_eq!(
            resolve_actor(Some("coder:x"), Some("trn_1"), Some("coder")).unwrap(),
            "coder:x"
        );
        assert_eq!(
            resolve_actor(Some("director"), None, Some("director")).unwrap(),
            "director"
        );
    }

    #[test]
    fn resolve_actor_refuses_default_user_inside_turn() {
        let err = resolve_actor(None, Some("trn_1"), None).unwrap_err();
        assert!(
            err.to_string().contains("refusing to act as `user`"),
            "{err}"
        );
        assert!(resolve_actor(None, None, Some("coder")).is_err());
    }

    #[test]
    fn resolve_actor_treats_empty_actor_as_unset() {
        assert!(resolve_actor(Some(""), Some("trn_1"), None).is_err());
    }

    #[test]
    fn resolve_actor_refuses_explicit_user_inside_turn() {
        assert!(resolve_actor(Some("user"), None, Some("coder")).is_err());
        assert!(resolve_actor(Some("user"), Some("trn_1"), None).is_err());
    }
}
