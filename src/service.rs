pub mod inspection;
mod landing;
mod start;
pub mod verification;
pub mod worktree;
use crate::board::changes::LandingLease;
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
    ClearOverrideOutcome, ClearOverrides, NewBuildRunnerOverride, NewRunnerOverride,
    SetBuildOverrideOutcome, SetOverrideOutcome,
};
use crate::board::{
    Attachment, Board, Build, BuildRunnerOverride, Channel, CreateTicketOptions, Message,
    PostOptions, REPO_CHANNELS, RunnerOverride, SpecialistJob, Ticket, Timer, TimerCancel,
    TimerEntry, TurnRun, UpdateTicketOptions, VerifyReceipt, Wake, merge_labels_case_insensitive,
    normalize_channel_id, validate_ticket_kind, validate_ticket_priority, validate_ticket_status,
};
use crate::config::{self, Config, Layout, board_db_path, resolve_layout, validate_runner_spec};
use crate::forge::parse_pr_number;
use crate::git;
use crate::runner_overrides::{
    DirectorFallbackHold, EffectiveFacts, JobRunnerOverride, PartialRunnerOverride,
    RunnerListEntry, RunnerTarget, validate_build_override_scope, validate_override_scope,
};
use crate::skills;
use crate::tickets::adapter::{AdapterRpcError, Resolved, TicketAdapterClient};
use crate::tickets::intake::is_ticket_ready_eligible_fields;
use crate::tickets::protocol::{
    DEFAULT_SEARCH_LIMIT, ERR_NOT_FOUND, MAX_SEARCH_LIMIT, TicketCreateParams, TicketUpdateParams,
};
use crate::tickets::wire_ticket_to_board;
use crate::verify;

/// Number of recent turns `ab build show` lists.
const BUILD_SHOW_RECENT_TURNS: i64 = 20;

/// Structured, transport-neutral service layer.
/// Both the `ab` CLI and any future MCP server facade delegate to `Service`.
pub struct Service {
    terminal_profile: Option<crate::finalize::terminal::Profile>,
    selected: Option<crate::board::Change>,
    briefing_channel: String,
    turn_id: Option<String>,
    // Environment-derived entry points hold shared transfer gates through effects.
    _ownership: Option<crate::supervisor::ownership::Gates>,
    checkouts: Vec<crate::context::CheckoutBinding>,
    identity: Option<crate::context::Identity>,
    managed_role: Option<String>,
    hook: bool,
    managed_context: bool,
    interactive_holder: Option<String>,
    pub repo_root: PathBuf,
    pub config: Config,
    /// The personal or shared layout `config` was loaded from (docs/design/setup.md §1).
    pub layout: Layout,
    pub actor: String,
    pub build_context: Option<String>,
    /// Test-only override of the forge merge client's `(session, pr.merge)` timeouts; see
    /// [`Service::with_forge_rpc_timeouts`]. Never set from the CLI or the environment.
    forge_rpc_timeouts: Option<(Duration, Duration)>,
    /// Test-only override of the user state home under which new build worktrees are placed;
    /// see [`Service::with_state_home`]. Never set from the CLI or the environment.
    state_home: Option<PathBuf>,
}

/// TTL of the forge path's `merge:<target>` lease: the `pr.merge` RPC bound plus 300s for the
/// handshake and teardown. Each submission has a unique holder token.
const FORGE_MERGE_LEASE_TTL_SECS: i64 =
    crate::forge::client::PR_MERGE_RPC_TIMEOUT.as_secs() as i64 + 300;
const _: () = assert!(
    FORGE_MERGE_LEASE_TTL_SECS > crate::forge::client::PR_MERGE_RPC_TIMEOUT.as_secs() as i64
);

/// Whether a DM peer can be DM'd right now (ADR 025 §2, §4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DmPeerState {
    Active,
    /// No longer DM-able; the DM keeps its history and refuses posts.
    ReadOnly(&'static str),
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

/// Result of `forge.validate` for `ab doctor` / `ab init --validate` (absent when `[forge].provider = "local"`).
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
    /// The layout after init wrote it (docs/design/setup.md §1): the same shape as
    /// `ab doctor --json`'s `layout`, so `primary`, `skills_dir` and `guide` name the active setup.
    pub layout: crate::config::LayoutResolution,
    /// Init found an existing setup (a primary, or shared-repair indicators) rather than a fresh
    /// checkout.
    pub repair: bool,
    pub config_created: bool,
    pub skills_installed: Vec<String>,
    pub claude_skills_synced: Vec<String>,
    pub legacy_skills_detected: Vec<String>,
    /// Patterns appended to the repository's local Git exclude file (`info/exclude`).
    pub git_excludes_added: Vec<String>,
    pub warnings: Vec<String>,
    /// Why the effective config did not load. `ab init` never fails on it (ADR 022 §1): the
    /// skills are installed first and the doctor report explains the problem.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub config_error: Option<String>,
    /// Repo-relative guide paths for the next step (`ab-guide`'s `SKILL.md`, plus the 1.x
    /// migration checklist when the repository is `legacy_1x`). Set when the doctor ran.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub guide: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ticket_validation: Option<TicketValidateResponse>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub forge_validation: Option<ForgeValidateResponse>,
    /// The `ab doctor` report (the CLI's `ab init` always runs it; the library [`Service::init`]
    /// does not).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub doctor: Option<crate::doctor::DoctorReport>,
    /// Set when `ab init --shared` promoted a personal setup (docs/design/setup.md §4).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub promotion: Option<PromotionResult>,
}

/// The preview a promotion ran and what it did.
#[derive(Debug, Clone, Serialize)]
pub struct PromotionResult {
    pub preview: crate::init::promote::PromotionPlan,
    pub report: crate::init::promote::PromotionReport,
}

#[derive(Debug, Clone, Serialize)]
pub struct ProjectLeadStatus {
    pub address: String,
    pub id: String,
    pub mode: config::DirectorMode,
    pub home: String,
    pub home_available: bool,
    pub interactive: bool,
    pub fallback_hold: Option<DirectorFallbackHold>,
    pub recovery: String,
}
impl std::fmt::Display for ProjectLeadStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "@{} · {:?}", self.address, self.mode)?;
        if self.interactive {
            write!(f, " · in session")?
        }
        if !self.home_available {
            write!(f, " · missing home {}", self.home)?
        }
        if let Some(hold) = &self.fallback_hold {
            write!(f, " · held until {} · {}", hold.until, self.recovery)?
        }
        Ok(())
    }
}
pub(crate) fn project_lead_status(
    board: &Board,
    config: &config::Config,
) -> Result<Vec<ProjectLeadStatus>> {
    let mut leads = Vec::new();
    if let Some(rs) = &config.roster {
        for (name, r) in rs.iter() {
            if let Some(settings) = &r.project_lead
                && let Some(i) = board.instance(name)?
            {
                leads.push(ProjectLeadStatus {
                    mode: settings.mode.clone(),
                    home_available: Path::new(&i.home).is_dir(),
                    interactive: board
                        .get_active_lease(&format!("{}:interactive", i.id))?
                        .is_some(),
                    fallback_hold: board
                        .get_active_lease(&format!("{}:fallback-hold", i.id))?
                        .as_ref()
                        .map(DirectorFallbackHold::from_lease),
                    recovery: format!("ab runner clear {}", i.address),
                    address: i.address,
                    id: i.id,
                    home: i.home,
                });
            }
        }
    }
    Ok(leads)
}

#[derive(Debug, Clone, Serialize)]
pub struct StatusResponse {
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub mechanical_upgrade_prs: Vec<crate::board::mechanical_upgrade::MechanicalUpgradePr>,
    pub project_leads: Vec<ProjectLeadStatus>,
    pub custom_roles: Vec<serde_json::Value>,
    pub schedules: Vec<serde_json::Value>,
    #[serde(skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub custom_channels: std::collections::BTreeMap<String, crate::config::ChannelConfig>,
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
    /// Active per-build runner overrides (ADR 009 amendment) across active builds.
    pub build_runner_overrides: Vec<BuildRunnerOverride>,
    /// Active (queued / running) specialist jobs with a per-spawn request.
    pub spawn_runner_overrides: Vec<JobRunnerOverride>,
    /// Active Director fallback hold after a give-up, if any.
    pub director_fallback_hold: Option<DirectorFallbackHold>,
    /// Every configured `[hooks.<name>]`, enabled or disabled (runtime.md §1 "Command hooks").
    pub hooks: Vec<crate::hooks::status::HookStatus>,
    /// The running `ab up` version and any newer on-disk version (ADR 021 §4).
    pub supervisor_runtime: Option<crate::board::restart::SupervisorRuntime>,
    /// A pending `ab restart` request (ADR 021 §4).
    pub restart_request: Option<crate::board::restart::RestartRequest>,
}

/// `ab restart [--json]` output.
#[derive(Debug, Clone, Serialize)]
pub struct RestartResponse {
    /// `requested`, `cancelled` or `none_pending`.
    pub action: String,
    /// The request written (`requested`) or removed (`cancelled`).
    pub request: Option<crate::board::restart::RestartRequest>,
    /// The request a new one replaced.
    pub previous: Option<crate::board::restart::RestartRequest>,
    pub supervisor_runtime: Option<crate::board::restart::SupervisorRuntime>,
}

/// Default `ab restart --reason`.
pub const DEFAULT_RESTART_REASON: &str = "manual restart";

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
    /// Wakes `ab wait --ack` acknowledges (ADR 019 §3), filled from the snapshot before output is
    /// written and committed after it; omitted when nothing is acknowledged.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub acked_wake_ids: Vec<i64>,
}

/// What an `ab inbox --ack` / `ab wait --ack` commits once its output is written: the wakes to
/// complete and the `(repo channel, last_read_id)` cursor moves for the target.
#[derive(Debug, Default)]
struct AckPlan {
    wake_ids: Vec<i64>,
    cursors: Vec<(String, i64)>,
}

/// Groups messages by channel in first-appearance order.
fn group_by_channel(msgs: Vec<Message>) -> Vec<InboxChannel> {
    let mut out: Vec<InboxChannel> = Vec::new();
    for msg in msgs {
        if let Some(group) = out.iter_mut().find(|c| c.channel_id == msg.channel_id) {
            group.messages.push(msg);
        } else {
            out.push(InboxChannel {
                channel_id: msg.channel_id.clone(),
                messages: vec![msg],
            });
        }
    }
    out
}

/// Options for [`Service::build_start_with_options`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BuildStartOptions {
    pub plan_first: bool,
    pub lead_dir: Option<PathBuf>,
    pub project_lead: Option<String>,
    /// Start even when the ticket has unresolved blockers (`ab build start --ignore-blockers`).
    pub ignore_blockers: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct BuildDetailResponse {
    #[serde(skip)]
    pub inspection: serde_json::Value,
    pub lead_home: String,
    pub build: Build,
    pub channel: Option<Channel>,
    pub evidence: Vec<serde_json::Value>,
    pub latest_receipt: Option<VerifyReceipt>,
    pub specialist_jobs: Vec<SpecialistJob>,
    /// The build's most recent turns (newest first, at most 20).
    pub recent_turns: Vec<TurnRun>,
    /// The build's held turns (see [`StatusResponse::held_turns`]).
    pub held_turns: Vec<TurnRun>,
    /// Finalization journal `source` (`local_merge`, `forge_merge`, …) for a merged build.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub landing_source: Option<String>,
    /// This build's active per-build rows and per-spawn jobs (ADR 009 amendment).
    pub runner_overrides: BuildRunnerOverridesView,
}

/// Active per-build and per-spawn overrides of one build (`ab build show`).
#[derive(Debug, Clone, Default, Serialize)]
pub struct BuildRunnerOverridesView {
    pub build: Vec<BuildRunnerOverride>,
    pub jobs: Vec<JobRunnerOverride>,
}

/// Options for [`Service::spawn_specialist_opts`] (`ab spawn`).
#[derive(Debug, Clone, Default)]
pub struct SpawnOptions<'a> {
    pub change: Option<&'a str>,
    pub dir: Option<&'a Path>,
    pub prompt: Option<&'a str>,
    pub thread_id: Option<i64>,
    pub build: Option<&'a str>,
    pub force: bool,
    pub fresh: bool,
    /// `--runner/--model/--arg` (ADR 009 amendment); `None` when no flag was passed.
    pub runner_override: Option<PartialRunnerOverride>,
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
pub struct BuildCompleteResponse {
    pub build: Build,
    pub landed: Vec<crate::finalize::terminal::Landing>,
    pub effects_pending: bool,
    pub warnings: Vec<String>,
}
#[derive(Debug, Clone, Serialize)]
pub struct BuildAbortResponse {
    pub landed: Vec<crate::finalize::terminal::Landing>,
    pub effects_pending: bool,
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

#[derive(Debug, Clone, Default)]
pub struct MergeApproveOptions {
    pub waive_verify: Option<String>,
    pub allow_active_children: bool,
    /// Force the local merge path even when a forge PR is linked.
    pub local: bool,
    /// `merge|squash|rebase` (overrides `[forge.github].merge_method`).
    pub method: Option<String>,
    /// Request auto-merge / merge queue.
    pub auto: bool,
}

/// Rejects an empty status filter (`--status ""`) and validates every entry.
fn validated_status_filter(statuses: Option<Vec<String>>) -> Result<Option<Vec<String>>> {
    let Some(list) = statuses else {
        return Ok(None);
    };
    if list.is_empty() {
        bail!("--status must name at least one status");
    }
    for s in &list {
        validate_ticket_status(s)?;
    }
    Ok(Some(list))
}

/// Import writes go through the ordinary ticket API, so every source behaves the same (and
/// `create_labels`, `create_assignee` and `scope_label` still apply).
struct ServiceTicketSink<'a> {
    svc: &'a Service,
}

impl crate::tickets::portable::TicketSink for ServiceTicketSink<'_> {
    fn create(&mut self, req: &crate::tickets::portable::ImportCreate) -> Result<String> {
        let ticket = self.svc.ticket_create_with_options(
            &req.title,
            &req.body,
            &req.status,
            req.target_branch.as_deref(),
            CreateTicketOptions {
                labels: req.labels.clone(),
                priority: req.priority.clone(),
                assignees: req.assignees.clone(),
                blocked_by: req.blocked_by.clone(),
                kind: req.kind.clone(),
                parent_id: req.parent_id.clone(),
                external_url: None,
            },
        )?;
        Ok(ticket.id)
    }

    fn block(&mut self, id: &str, blocker_id: &str) -> Result<()> {
        self.svc.ticket_block(id, blocker_id).map(|_| ())
    }
}

/// Timeout for the remote target fetch at `ab build start` and in the finalizer refresh step.
pub const TARGET_SYNC_TIMEOUT: Duration = Duration::from_secs(20);

/// [`Service::ticket_list_report`] result: the listing plus the ticket adapter's non-fatal
/// diagnostics. Serialized as the `ab ticket list --json` envelope (tickets.md §7).
#[derive(Debug, Clone, Serialize)]
pub struct TicketListReport {
    pub tickets: Vec<Ticket>,
    pub diagnostics: Vec<String>,
}

impl TicketListReport {
    fn local(tickets: Vec<Ticket>) -> Self {
        Self {
            tickets,
            diagnostics: Vec::new(),
        }
    }
}

/// `ab ticket export` result (tickets.md §7.1).
#[derive(Debug, Clone, Serialize)]
pub struct TicketExportReport {
    pub dir: PathBuf,
    /// The exporting `[tickets].source`.
    pub source: String,
    pub adapter: Option<String>,
    pub count: usize,
    pub by_status: std::collections::BTreeMap<String, usize>,
    /// The ticket adapter's non-fatal `ticket.list` diagnostics.
    pub diagnostics: Vec<String>,
}

/// `ab ticket import` options (tickets.md §7.1).
#[derive(Debug, Clone, Default)]
pub struct TicketImportOptions {
    /// Only import tickets whose mapped 2.0 status is listed (`None` = every status).
    pub statuses: Option<Vec<String>>,
    pub dry_run: bool,
    /// Where `id-map.json` lives (default `<dir>/id-map.json`).
    pub map_file: Option<PathBuf>,
}

/// One planned or executed ticket of an import.
#[derive(Debug, Clone, Serialize)]
pub struct TicketImportStep {
    pub old_id: String,
    /// The target's id: assigned by this run, or from the id-map for a skip. `None` in dry-run.
    pub new_id: Option<String>,
    /// `create` or `skip`.
    pub action: String,
    pub status: String,
    pub kind: String,
    /// In-plan parent (old id) or id-map-resolved parent (new id).
    pub parent: Option<String>,
    /// In-plan blockers (old ids) and id-map-resolved blockers (new ids), deferred ones excluded.
    pub blocked_by: Vec<String>,
    pub title: String,
    /// How a 1.x status was derived.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
}

/// A blocker edge attached after both tickets exist (mixed parent/blocker cycle).
#[derive(Debug, Clone, Serialize)]
pub struct TicketImportDeferredBlock {
    pub id_old: String,
    pub by_old: String,
    pub applied: bool,
}

/// `ab ticket import` result (tickets.md §7.1). A non-empty `errors` means nothing was written.
#[derive(Debug, Clone, Serialize)]
pub struct TicketImportReport {
    pub layout: crate::tickets::portable::Layout,
    pub origin: String,
    /// The target `[tickets].source`.
    pub source: String,
    pub dry_run: bool,
    pub map_file: PathBuf,
    pub steps: Vec<TicketImportStep>,
    pub would_create: usize,
    pub created: usize,
    pub skipped: usize,
    pub deferred_blocks: Vec<TicketImportDeferredBlock>,
    pub warnings: Vec<String>,
    pub errors: Vec<String>,
}

/// [`Service::ticket_show_report`] result. `ticket` is `None` when the ticket does not
/// exist; serialized as the `ab ticket show --json` envelope (tickets.md §7).
#[derive(Debug, Clone, Serialize)]
pub struct TicketShowReport {
    pub ticket: Option<Ticket>,
    pub diagnostics: Vec<String>,
    /// Id to name in a not-found message: the adapter's `resolved_id`, else the input.
    #[serde(skip)]
    pub lookup_id: String,
}

/// [`Service::build_start_detailed`] result.
#[derive(Debug, Clone, Serialize)]
pub struct BuildStartOutcome {
    pub lead_home: String,
    #[serde(flatten)]
    pub build: Build,
    /// Actual ticket channel, including retries.
    pub channel_id: String,
    /// Non-fatal warnings (printed to stderr by the CLI; JSON stdout is unchanged).
    #[serde(skip)]
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct MergeCompleteResponse {
    pub parent_build_slug: Option<String>,
    pub parent_verify_invalidated: bool,
    pub already_finalized: bool,
    pub resumed: bool,
    pub finalization_complete: bool,
    pub build: Build,
    pub merged_sha: Option<String>,
    pub merged_sha_kind: Option<String>,
    pub cleanup_deferred: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct MergeApproveResponse {
    pub build: Build,
    /// `None` for `queued`, and for a forge landing with no known SHA.
    pub merged_sha: Option<String>,
    pub target_branch: String,
    pub receipt_id: Option<String>,
    pub waived_reason: Option<String>,
    pub parent_build_slug: Option<String>,
    pub parent_verify_invalidated: bool,
    pub parent_update_error: Option<String>,
    /// Cleanup was deferred because a turn for the build is still open (forge.md §5.1.4).
    #[serde(default)]
    pub cleanup_deferred: bool,
    /// This call resumed an incomplete finalization journal.
    #[serde(default)]
    pub resumed: bool,
    /// `local` or `forge`.
    pub path: String,
    /// `merged`, `queued` or `already_merged`.
    pub outcome: String,
    pub pr_number: Option<i64>,
    /// `build_finalizations.sha_kind` (A5).
    pub merged_sha_kind: Option<String>,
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
/// Autobuild turn identity (`AB_TURN_ID` or `AB_ROLE`) may never act as `user` (ADR 012), whether
/// by default or via an explicit `AB_ACTOR=user`, nor as an external agent actor (`external` /
/// `external:<name>`, ADR 018 §2.1): agent turns may impersonate neither the human nor an agent
/// outside Autobuild. Explicit services such as the TUI composer's
/// `Service::for_repo(.., "user", ..)` are outside this guard.
pub(crate) fn resolve_actor(
    ab_actor: Option<&str>,
    ab_turn_id: Option<&str>,
    ab_role: Option<&str>,
) -> Result<String> {
    let non_empty = |v: Option<&str>| v.filter(|s| !s.is_empty()).map(str::to_string);
    let actor = non_empty(ab_actor).unwrap_or_else(|| "user".to_string());
    let in_turn = non_empty(ab_turn_id).is_some() || non_empty(ab_role).is_some();
    if in_turn && actor == "user" {
        bail!(
            "refusing to act as `user`: this process carries an Autobuild turn identity \
             (AB_TURN_ID/AB_ROLE). Agent turns may not post as the human."
        );
    }
    if in_turn && crate::board::is_external_agent_actor(&actor) {
        bail!(
            "refusing to act as `{actor}`: this process carries an Autobuild turn identity \
             (AB_TURN_ID/AB_ROLE). Agent turns may not post as an external agent."
        );
    }
    Ok(actor)
}

/// Agent-harness environment variables that `ab msg post` consults (in order) to attribute a post
/// to an external AI agent when neither `--as` nor `AB_ACTOR` is set (ADR 018 §2). Each entry maps
/// a variable (which must be non-empty) to the external agent name. Generic terminal/IDE variables
/// such as `TERM_PROGRAM` are deliberately never inspected.
pub const EXTERNAL_AGENT_ENV_DETECTORS: &[(&str, &str)] = &[
    ("ANTIGRAVITY_AGENT", "antigravity"),
    ("CLAUDECODE", "claude"),
    ("CLAUDE_CODE_ENTRYPOINT", "claude"),
    ("CODEX_CI", "codex"),
    ("CODEX_THREAD_ID", "codex"),
    ("CODEX_SANDBOX", "codex"),
    ("OPENCODE", "opencode"),
    ("CURSOR_AGENT", "cursor"),
    ("PI_CODING_AGENT", "pi"),
    ("PI_AGENT", "pi"),
    ("GEMINI_CLI", "gemini"),
];

/// Environment lookup that treats empty values as unset.
pub(crate) type EnvLookup<'a> = &'a dyn Fn(&str) -> Option<String>;

/// A canonical messaging actor and the static detector label used by setup mode.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct ExternalAgentDetection {
    pub actor: String,
    pub harness: &'static str,
}

/// Detect explicit harnesses first, then the generic trimmed `AI_AGENT` fallback.
/// This is shared by messaging identity and setup mode, never global Service identity.
pub(crate) fn detect_external_agent(env: EnvLookup<'_>) -> Option<ExternalAgentDetection> {
    if let Some((_, name)) = EXTERNAL_AGENT_ENV_DETECTORS
        .iter()
        .find(|(var, _)| env(var).is_some_and(|v| !v.is_empty()))
    {
        return Some(ExternalAgentDetection {
            actor: format!("external:{name}"),
            harness: name,
        });
    }
    let raw = env("AI_AGENT")?;
    let raw = raw.trim();
    if raw.is_empty() || raw == "0" || raw.eq_ignore_ascii_case("false") {
        return None;
    }
    let lower = raw.to_ascii_lowercase();
    let reserved = ["1", "true", "yes", "on", "system", "user", "external"]
        .contains(&lower.as_str())
        || crate::skills::ALL_ROLES.contains(&lower.as_str());
    let name = (!reserved)
        .then(|| crate::board::validate_external_agent_name(raw).ok())
        .flatten();
    Some(ExternalAgentDetection {
        actor: name.map_or_else(|| "external".to_string(), |name| format!("external:{name}")),
        harness: "AI_AGENT",
    })
}

/// Normalizes an `ab msg post --as <value>` to a Board actor (ADR 018 §2 step 2).
///
/// Input is checked to be ASCII BEFORE any case folding (and folding is ASCII-only), so non-ASCII
/// look-alikes such as U+212A KELVIN SIGN can never normalize into an accepted name. Internal
/// Autobuild actors (every role, `system`, and any other value containing `:`) are refused.
pub(crate) fn normalize_as_actor(raw: &str) -> Result<String> {
    let invalid = || {
        anyhow!(
            "`--as {}` is not allowed: invalid external agent name (expected `user`, `external`, \
             `external:<name>` or `<name>` with ASCII <name> [a-zA-Z0-9][a-zA-Z0-9._-]{{0,47}})",
            raw.escape_debug()
        )
    };
    if raw.is_empty() || !raw.is_ascii() {
        return Err(invalid());
    }
    let lower = raw.to_ascii_lowercase();
    if lower == "user" {
        return Ok("user".to_string());
    }
    if lower == crate::board::EXTERNAL_AGENT_ACTOR {
        return Ok(crate::board::EXTERNAL_AGENT_ACTOR.to_string());
    }
    if lower.starts_with("external:") {
        let name = crate::board::validate_external_agent_name(&raw["external:".len()..])
            .map_err(|_| invalid())?;
        return Ok(format!("external:{name}"));
    }
    if lower.contains(':')
        || lower == "system"
        || crate::skills::ALL_ROLES.contains(&lower.as_str())
    {
        bail!(
            "`--as {raw}` is not allowed: reserved Autobuild actor (use `user`, `external`, \
             `external:<name>` or an external agent `<name>`)"
        );
    }
    let name = crate::board::validate_external_agent_name(raw).map_err(|_| invalid())?;
    Ok(format!("external:{name}"))
}

/// Resolves the author for `ab msg post` (ADR 018 §2), in precedence order:
///
/// 1. Inside an Autobuild-managed turn (`AB_TURN_ID` / `AB_ROLE`): `--as` is refused and the
///    regular [`resolve_actor`] applies; harness auto-detection is never consulted.
/// 2. `--as <value>` via [`normalize_as_actor`].
/// 3. A non-empty `AB_ACTOR`, verbatim.
/// 4. Explicit harness detection, then `AI_AGENT` → named or bare `external`.
/// 5. `user`.
pub(crate) fn resolve_msg_post_actor(as_flag: Option<&str>, env: EnvLookup<'_>) -> Result<String> {
    let get = |name: &str| env(name).filter(|v| !v.is_empty());
    let ab_actor = get("AB_ACTOR");
    let ab_turn_id = get("AB_TURN_ID");
    let ab_role = get("AB_ROLE");
    if ab_turn_id.is_some() || ab_role.is_some() {
        if as_flag.is_some() {
            bail!(
                "`--as` is not allowed inside an Autobuild turn (AB_TURN_ID/AB_ROLE set); \
                 messages post as the turn's AB_ACTOR"
            );
        }
        return resolve_actor(
            ab_actor.as_deref(),
            ab_turn_id.as_deref(),
            ab_role.as_deref(),
        );
    }
    if let Some(raw) = as_flag {
        return normalize_as_actor(raw);
    }
    if let Some(actor) = ab_actor {
        return Ok(actor);
    }
    if let Some(detection) = detect_external_agent(&get) {
        return Ok(detection.actor);
    }
    Ok("user".to_string())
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

pub fn message_caller(as_flag: Option<&str>) -> Result<String> {
    resolve_msg_post_actor(as_flag, &env_nonempty)
}
pub fn caller() -> Result<String> {
    resolve_actor(
        env_nonempty("AB_ACTOR").as_deref(),
        env_nonempty("AB_TURN_ID").as_deref(),
        env_nonempty("AB_ROLE").as_deref(),
    )
}
impl Service {
    pub fn from_env(cwd: &Path) -> Result<Self> {
        Self::from_env_with_actor(cwd, caller)
    }

    /// Like [`Self::from_env`], but resolves the author with `ab msg post`'s `--as` flag and
    /// external agent harness auto-detection ([`resolve_msg_post_actor`], ADR 018 §2).
    pub fn from_env_for_msg_post(cwd: &Path, as_flag: Option<&str>) -> Result<Self> {
        Self::from_env_with_actor(cwd, || message_caller(as_flag))
    }

    fn from_env_with_actor(cwd: &Path, resolve: impl FnOnce() -> Result<String>) -> Result<Self> {
        let managed_context = crate::context::managed();
        let (repo_root, context) = if managed_context {
            crate::context::RuntimeContext::managed_checkout(cwd, None)?
        } else {
            let root = git::resolve_main_repo_root(cwd)?;
            let ctx = crate::context::RuntimeContext::legacy(&root)?;
            (root, ctx)
        };
        let actor = resolve()?;
        if std::env::var_os("AB_INTERACTIVE_TOKEN").is_some()
            && (env_nonempty("AB_ROLE").is_none()
                || env_nonempty("AB_TURN_ID").is_some()
                || env_nonempty("AB_INTERACTIVE_TOKEN").is_none())
        {
            bail!("permission denied: mixed or partial interactive identity")
        }
        let build_context = env_nonempty("AB_BUILD");
        let layout = resolve_layout(&repo_root).layout()?;
        let guard = context.writer()?;
        let config = crate::board::director_migration::load(&repo_root)?;
        Ok(Self {
            terminal_profile: None,
            _ownership: Some(guard),
            checkouts: context.identity.checkouts.values().cloned().collect(),
            identity: (!context.identity.id.is_empty()).then_some(context.identity),
            repo_root,
            config,
            layout,
            actor,
            build_context,
            turn_id: env_nonempty("AB_TURN_ID"),
            managed_context,
            hook: std::env::var_os("AB_HOOK").is_some(),
            managed_role: env_nonempty("AB_ROLE"),
            briefing_channel: "general".into(),
            interactive_holder: env_nonempty("AB_INTERACTIVE_TOKEN")
                .map(|s| crate::runner::interactive_holder(&s)),
            forge_rpc_timeouts: None,
            selected: None,
            state_home: None,
        })
    }

    pub fn for_tracker(
        ctx: &crate::context::RuntimeContext,
        name: &str,
        actor: String,
    ) -> Result<Self> {
        let (repo_root, config) = ctx.current().tracker_config(name)?;
        Ok(Self::profile_service(ctx, actor, repo_root, config))
    }
    pub fn for_profile_spawn(ctx: &crate::context::RuntimeContext, actor: String) -> Self {
        let p = ctx.current();
        let mut service = Self::profile_service(
            ctx,
            actor,
            p.state_dir.clone(),
            config::Config {
                runtime: p.runtime.clone(),
                roster: Some(p.roster.clone()),
                channels: p.channels.clone(),
                ..Default::default()
            },
        );
        service.build_context = env_nonempty("AB_BUILD");
        service
    }
    fn profile_service(
        ctx: &crate::context::RuntimeContext,
        actor: String,
        repo_root: PathBuf,
        config: config::Config,
    ) -> Self {
        Self {
            terminal_profile: Some(crate::finalize::terminal::Profile::capture(ctx)),
            _ownership: None,
            checkouts: ctx.identity.checkouts.values().cloned().collect(),
            identity: Some(ctx.identity.clone()),
            layout: Layout::new(repo_root.clone(), config::LayoutKind::Shared),
            repo_root,
            config,
            actor,
            build_context: None,
            turn_id: env_nonempty("AB_TURN_ID"),
            managed_context: crate::context::managed(),
            hook: std::env::var_os("AB_HOOK").is_some(),
            managed_role: env_nonempty("AB_ROLE"),
            interactive_holder: None,
            briefing_channel: "general".into(),
            forge_rpc_timeouts: None,
            selected: None,
            state_home: None,
        }
    }
    pub fn profile_tracker(&self) -> bool {
        self.identity.as_ref().is_some_and(|i| i.profile.is_some())
    }
    pub fn for_repo(
        repo_root: PathBuf,
        actor: String,
        build_context: Option<String>,
    ) -> Result<Self> {
        let layout = resolve_layout(&repo_root).layout()?;
        let guard = crate::context::RuntimeContext::legacy(&repo_root)?.writer()?;
        let config = crate::board::director_migration::load(&repo_root)?;
        // A library client opening an independent checkout does not inherit
        // the host checkout's managed turn.
        let local =
            std::env::var_os("AB_REPO_ROOT").is_none_or(|root| Path::new(&root) == repo_root);
        Ok(Self {
            terminal_profile: None,
            _ownership: Some(guard),
            checkouts: crate::context::CheckoutBinding::new(&repo_root)
                .into_iter()
                .collect(),
            identity: None,
            repo_root,
            config,
            layout,
            actor,
            build_context,
            turn_id: env_nonempty("AB_TURN_ID").filter(|_| local),
            managed_context: local && crate::context::managed(),
            hook: local && std::env::var_os("AB_HOOK").is_some(),
            managed_role: env_nonempty("AB_ROLE").filter(|_| local),
            briefing_channel: "general".into(),
            interactive_holder: env_nonempty("AB_INTERACTIVE_TOKEN")
                .filter(|_| local)
                .map(|s| crate::runner::interactive_holder(&s)),
            forge_rpc_timeouts: None,
            selected: None,
            state_home: None,
        })
    }

    /// Test seam: overrides the forge merge client's session (`initialize`) and `pr.merge`
    /// timeouts so tests can exercise the merge bound in seconds. Production never calls it.
    #[doc(hidden)]
    pub fn with_forge_rpc_timeouts(mut self, session: Duration, merge: Duration) -> Self {
        self.forge_rpc_timeouts = Some((session, merge));
        self
    }

    /// Test seam: pins the user state home new build worktrees (and temporary local-merge
    /// worktrees) are placed under, instead of `$XDG_STATE_HOME` / `$HOME/.local/state`, so tests
    /// never write the real home. Production never calls it.
    #[doc(hidden)]
    pub fn with_state_home(mut self, state_home: PathBuf) -> Self {
        self.state_home = Some(state_home);
        self
    }

    /// The per-checkout directory new build worktrees live in (runtime.md §3):
    /// `<state_home>/autobuild/worktrees/<name>-<hash12>`. Builds keep the absolute path
    /// recorded at start, so this is consulted only when placing a new worktree.
    pub fn build_worktrees_root(&self) -> Result<PathBuf> {
        let state_home = match &self.state_home {
            Some(path) => path.clone(),
            None => {
                #[cfg(test)]
                panic!(
                    "lib unit tests must call Service::with_state_home before placing worktrees"
                );
                #[cfg(not(test))]
                config::state_home()?
            }
        };
        Ok(config::isolated_worktrees_root(
            &self.repo_root,
            &state_home,
        ))
    }

    /// The forge client `ab merge approve` uses for `pr.merge`: production defaults unless
    /// [`Self::with_forge_rpc_timeouts`] overrode them.
    #[doc(hidden)]
    pub fn forge_merge_client(&self) -> Result<crate::forge::client::ForgeAdapterClient> {
        let client =
            crate::forge::client::ForgeAdapterClient::for_config(&self.repo_root, &self.config)?;
        Ok(match self.forge_rpc_timeouts {
            Some((session, merge)) => client.with_timeout(session).with_merge_timeout(merge),
            None => client,
        })
    }

    pub fn role_resume(
        &self,
        name: &str,
    ) -> Result<crate::board::role_circuit_breakers::RoleCircuitBreaker> {
        self.require_director_or_user("resume a reactive role")?;
        let mut board = self.open_board()?;
        if !self
            .config
            .roles
            .get(name)
            .is_some_and(|r| r.kind == Some(config::RoleKind::Reactive))
            && board.chat_agent(name)?.is_none()
        {
            bail!("unknown reactive role or chat agent `{name}`");
        }
        board.resume_role(name, &self.actor)
    }

    pub fn role_list(&self) -> Result<Vec<serde_json::Value>> {
        let board = self.open_board()?;
        self.config.roles.iter().filter(|(_, r)| r.kind.is_some()).map(|(name, r)| {
            let resolved = self.config.resolve_role(name);
            let breaker = board.role_circuit_breaker(name)?;
            Ok(serde_json::json!({
                "name": name, "kind": r.kind, "enabled": r.enabled.unwrap_or(true),
                "responder_for": self.config.channels.iter().filter(|(_, ch)| ch.enabled && ch.responder.as_deref() == Some(name.as_str())).map(|(name, _)| name).collect::<Vec<_>>(),
                "paused": breaker.as_ref().is_some_and(|s| s.paused),
                "circuit_breaker": breaker,
                "runner": resolved.runner, "model": resolved.model,
                "skill": skills::custom_skill_path(&self.layout, name, r)?,
                "prompt": r.prompt.as_ref().is_some_and(|p| !p.trim().is_empty()),
                "write_access": r.write_access.unwrap_or(false), "allow": r.allow.clone().unwrap_or_default()
            }))
        }).collect()
    }

    pub fn open_board(&self) -> Result<Board> {
        let mut board = match &self.identity {
            Some(identity) => {
                let mut board = Board::open_bound(identity)?;
                board.migrate_context(
                    self.config.explicit_seed(),
                    &self.checkouts,
                    identity.profile.is_some(),
                )?;
                board.seed_default_channels()?;
                board
            }
            None => Board::open_with_checkouts(
                &board_db_path(&self.repo_root),
                self.config.explicit_seed(),
                &self.checkouts,
            )?,
        };
        board.bind_tracker(
            &self.config.tickets,
            self.identity.as_ref().is_some_and(|i| i.profile.is_some()),
        )?;
        if !self.profile_tracker() {
            board.sync_instances(&self.config, &self.repo_root)?;
        }
        board.ensure_custom_channels(&self.config.channels)?;
        Ok(board)
    }

    fn managed(&self) -> bool {
        self.turn_id.is_some() || self.managed_role.is_some() || self.interactive_holder.is_some()
    }
    fn human(&self) -> bool {
        self.actor == "user" && !self.managed()
    }

    fn check_message_identity(&self) -> Result<()> {
        if self.managed()
            || (self.config.roster.is_some()
                && !self.human()
                && !crate::board::is_external_agent_actor(&self.actor))
        {
            self.verified_role()?;
        }
        Ok(())
    }

    fn verified_role(&self) -> Result<String> {
        Ok(self.config.declared_role(&self.verified_instance()?).into())
    }

    fn verified_instance(&self) -> Result<crate::board::instances::Instance> {
        self.verified_instance_on(&self.open_board()?)
    }

    fn verified_instance_on(&self, b: &Board) -> Result<crate::board::instances::Instance> {
        let job =
            crate::board::instances::running_job(b.conn(), &self.actor, self.turn_id.as_deref())?;
        let i = b
            .instance(job.as_ref().map_or(&self.actor, |j| &j.instance))?
            .context("permission denied: unknown actor")?;
        anyhow::ensure!(
            i.lifecycle == "active"
                && (job.is_some()
                    || if self.config.is_migrated_director(&i) {
                        i.id == self.actor
                    } else {
                        i.address == self.actor
                    }),
            "permission denied: inactive or noncanonical actor"
        );
        if self.managed() {
            anyhow::ensure!(
                self.managed_role.as_ref() == Some(&i.role)
                    || (self.config.roster.is_none()
                        && self.managed_role.is_none()
                        && self.turn_id.is_some()
                        && job.is_some()),
                "permission denied: role mismatch"
            );
            match (&self.turn_id, &self.interactive_holder) {
                (Some(turn), None) => {
                    let valid:bool=b.conn().query_row("SELECT EXISTS(SELECT 1 FROM turn_runs WHERE id=?1 AND actor=?2 AND instance_id=?3 AND ended_at IS NULL AND build_id IS ?4)",rusqlite::params![turn,self.actor,i.id,i.build_id],|r|r.get(0))?;
                    anyhow::ensure!(
                        valid && (i.kind != "specialist" || job.is_some()),
                        "permission denied: mismatched turn"
                    );
                }
                (None, Some(holder)) if i.kind == "director" => {
                    anyhow::ensure!(
                        b.get_active_lease(&format!("{}:interactive", i.id))?
                            .is_some_and(|l| l.holder == *holder),
                        "permission denied: invalid interactive session"
                    );
                }
                _ => bail!("permission denied: incomplete managed identity"),
            }
        } else if self.config.roster.is_some() {
            bail!("permission denied: managed session required")
        }
        Ok(i)
    }

    // Unversioned custom specialists may have explicit status and spawn
    // grants. Those grants never confer merge or budget authority.
    fn legacy_specialist_grant(&self, capability: &str) -> bool {
        self.config.roster.is_none()
            && !self.managed()
            && self
                .actor
                .split_once(':')
                .is_some_and(|(name, _)| self.config.custom_specialist(name).is_some())
            && self.config.actor_has_capability(&self.actor, capability)
    }
    fn require_owner(&self, slug: &str, lead_allowed: bool) -> Result<()> {
        if self.human() {
            return Ok(());
        }
        let b = self.open_board()?;
        let build = b
            .get_build_by_slug(slug)?
            .with_context(|| format!("build not found: {slug}"))?;
        self.verified_role()?;
        let i = b
            .instance(&self.actor)?
            .context("permission denied: assignment required")?;
        let assigned = lead_allowed
            && i.kind == "lead"
            && b.conn().query_row(
                "SELECT lead_instance_id=? FROM builds WHERE id=?",
                rusqlite::params![i.id, build.id],
                |r| r.get::<_, bool>(0),
            )?;
        anyhow::ensure!(
            assigned || (i.kind == "director" && i.id == build.project_lead_instance_id),
            "permission denied: requires the assigned Project Lead"
        );
        Ok(())
    }
    fn recovery_scope(&self, board: &Board, scope: &str) -> Result<String> {
        // A named recovery command must still reach its owner after disablement.
        // Only an unbound "director" is a legacy Project Lead selector.
        if let Some(instance) = board.instance(scope)?
            && instance.kind == "director"
        {
            return Ok(instance.id);
        }
        if scope != "director" || board.instance(scope)?.is_some() {
            return Ok(scope.into());
        }
        if let Some(rs) = &self.config.roster {
            let choices = rs
                .iter()
                .filter(|(_, r)| r.has_bare_instance() && r.project_lead.is_some())
                .map(|(n, _)| n)
                .collect::<Vec<_>>();
            anyhow::ensure!(
                choices.len() == 1,
                "select a Project Lead from {}",
                choices.join(", ")
            );
            return Ok(choices[0].into());
        }
        Ok(scope.into())
    }
    fn check_peer(&self, scope: &str) -> Result<()> {
        if self.human() {
            return Ok(());
        }
        if self.config.roster.is_some() {
            let caller = self.verified_instance()?;
            anyhow::ensure!(
                matches!(caller.kind.as_str(), "director" | "reactive")
                    && self
                        .open_board()?
                        .instance(scope)?
                        .is_some_and(|i| i.id == caller.id),
                "permission denied: only your own instance scope is allowed"
            );
        } else if let Some(i) = self.open_board()?.instance(scope)?
            && i.kind == "director"
            && i.address != self.actor
        {
            bail!("permission denied: peer Project Lead")
        }
        Ok(())
    }
    pub(crate) fn has_capability(&self, capability: &str) -> bool {
        if self.managed() || self.config.roster.is_some() {
            if self.human() {
                return true;
            }
            let Ok(role) = self.verified_role() else {
                return false;
            };
            if let Some(rs) = &self.config.roster {
                return rs
                    .get(&role)
                    .is_some_and(|r| r.allow.iter().any(|c| c == capability || c == "*"));
            }
        }
        if let Some((role, _)) = self.actor.split_once(':')
            && self.config.custom_reactive(role).is_some()
        {
            let path = board_db_path(&self.repo_root);
            return self.config.actor_has_capability(role, capability)
                && path.exists()
                && self
                    .open_board()
                    .and_then(|b| b.instance(&self.actor))
                    .is_ok_and(|v| {
                        v.is_some_and(|i| {
                            i.role == role && i.kind == "reactive" && i.lifecycle == "active"
                        })
                    });
        }
        self.config.actor_has_capability(&self.actor, capability)
    }
    fn require_capability(&self, capability: &str, action: &str, lead: bool) -> Result<()> {
        if self.has_capability(capability) {
            return Ok(());
        }
        if self.config.roster.is_some() || (self.managed() && self.verified_role().is_err()) {
            bail!("permission denied: required capability: {capability}")
        }
        let result = if lead {
            self.require_lead_or_director_or_user(action)
        } else {
            self.require_director_or_user(action)
        };
        result.map_err(|err| anyhow::anyhow!("{err}; required capability: {capability}"))
    }

    fn legacy_director(&self) -> bool {
        if self.actor != "director" {
            return false;
        }
        self.verified_role()
            .is_ok_and(|role| match &self.config.roster {
                None => role == "director",
                Some(roster) => {
                    self.config.migrated_name() == Some(role.as_str())
                        && roster
                            .get(&role)
                            .is_some_and(|r| r.allow.iter().any(|grant| grant == "*"))
                }
            })
    }

    fn require_director_or_user(&self, action: &str) -> Result<()> {
        if self.human() || self.legacy_director() {
            Ok(())
        } else {
            bail!(
                "permission denied: `{}` is not authorized to {action} (requires `director` or `user`)",
                self.actor
            );
        }
    }

    fn require_lead_or_director_or_user(&self, action: &str) -> Result<()> {
        if self.actor == "director"
            || self.human()
            || (self.actor.starts_with("lead:")
                && self
                    .open_board()?
                    .instance(&self.actor)?
                    .is_some_and(|i| i.kind == "lead" && i.lifecycle == "active"))
        {
            Ok(())
        } else {
            bail!(
                "permission denied: `{}` is not authorized to {action}",
                self.actor
            );
        }
    }

    fn resolve_build_slug(&self, explicit: Option<&str>) -> Result<String> {
        self.resolve_build_slug_opt(explicit)
            .context("build slug is required (pass explicitly or set AB_BUILD)")
    }

    /// The build slug from, in order: `explicit`, `AB_BUILD`, then the actor's `<role>:<slug>`.
    fn resolve_build_slug_opt(&self, explicit: Option<&str>) -> Option<String> {
        if let Some(s) = explicit {
            return Some(s.to_string());
        }
        if let Some(ctx) = &self.build_context {
            return Some(ctx.clone());
        }
        if let Some(slug) = self.actor.strip_prefix("lead:") {
            return Some(slug.to_string());
        }
        if let Some((role, slug)) = self.actor.split_once(':')
            && self.config.custom_reactive(role).is_none()
        {
            return Some(slug.to_string());
        }
        None
    }

    // --- Init ---

    /// The mechanical phase of `ab init` only (no doctor, no network).
    /// Personal by default on a fresh checkout, like the CLI (ADR 023); see [`Self::init_with`].
    pub fn init(&self, overwrite_skills: bool) -> Result<InitResponse> {
        self.init_with_options(overwrite_skills, false)
    }

    /// The mechanical phase with explicit options (e.g. `shared: true` for `ab init --shared`).
    pub fn init_with(&self, opts: &crate::init::InitOptions) -> Result<InitResponse> {
        crate::init::run_mechanical(&self.repo_root, opts)
    }

    /// [`Self::init`]; with `validate` (the deprecated `ab init --validate`), also runs
    /// `ab doctor` and fills the legacy `ticket_validation` / `forge_validation` fields.
    pub fn init_with_options(
        &self,
        overwrite_skills: bool,
        validate: bool,
    ) -> Result<InitResponse> {
        let opts = crate::init::InitOptions {
            overwrite_skills,
            validate,
            shared: false,
        };
        if validate {
            crate::init::run_with_doctor(
                &self.repo_root,
                &opts,
                &crate::doctor::DoctorEnv::from_process(),
            )
        } else {
            crate::init::run_mechanical(&self.repo_root, &opts)
        }
    }

    // --- Skills ---

    /// The tree `ab skills upgrade` operates on: the Git toplevel of `cwd` (a linked worktree or
    /// the main checkout), falling back to the repository root outside Git.
    fn skills_tree_root(&self, cwd: &Path) -> PathBuf {
        git::worktree_toplevel(cwd).unwrap_or_else(|_| self.repo_root.clone())
    }

    /// The tree `ab skills upgrade` and `--check` target (docs/design/setup.md §3): personal
    /// skills are always the main checkout's `.autobuild/skills`, whatever `cwd` is (a build
    /// worktree included); shared skills are the `.agents/skills` of `cwd`'s Git toplevel.
    fn skills_upgrade_tree(&self, cwd: &Path) -> skills::SkillTree {
        match self.layout.kind() {
            crate::config::LayoutKind::Personal => self.layout.skill_tree(),
            crate::config::LayoutKind::Shared => {
                skills::SkillTree::shared(&self.skills_tree_root(cwd))
            }
        }
    }

    /// `ab skills upgrade` (ADR 017 §2): merges the embedded defaults into the layout's tree
    /// (see [`Service::skills_upgrade_tree`]). Artifacts and retained merge evidence live in the
    /// tree kind's store under the main checkout's `.autobuild/`.
    pub fn skills_upgrade(&self, cwd: &Path) -> Result<crate::skill_upgrade::UpgradeReport> {
        let tree = self.skills_upgrade_tree(cwd);
        let mut report = crate::skill_upgrade::upgrade(
            &tree,
            &skills::SkillDistribution::embedded(),
            &self.repo_root,
        )?;
        if tree.claude_links()
            && report.wrote_live()
            && skills::should_sync_claude_skills(tree.root(), Some(&self.config))
        {
            match skills::sync_claude_skills(tree.root(), false) {
                Ok(sync) => report.warnings.extend(sync.warnings),
                Err(err) => report
                    .warnings
                    .push(format!("could not sync .claude/skills: {err:#}")),
            }
        }
        Ok(report)
    }

    /// `ab skills upgrade --check` (ADR 017 §4.5): read-only validation of the layout's tree.
    pub fn skills_check(&self, cwd: &Path) -> Result<crate::skill_upgrade::CheckReport> {
        crate::skill_upgrade::check(
            &self.skills_upgrade_tree(cwd),
            &skills::SkillDistribution::embedded(),
            Some(&self.repo_root),
        )
    }

    /// `ab skills upgrade --plan` (ADR 030 §2): read-only tier classification of the pending
    /// upgrade of the layout's tree. Writes no file (no artifacts, evidence, tree or
    /// `.claude/skills` change) and never opens the Board.
    pub fn skills_plan(&self, cwd: &Path) -> Result<crate::skill_upgrade::PlanReport> {
        crate::skill_upgrade::plan(
            &self.skills_upgrade_tree(cwd),
            &skills::SkillDistribution::embedded(),
            &self.repo_root,
        )
    }

    /// `ab skills upgrade --ticket-body` (ADR 017 §4.2): the version-matched upgrade ticket body
    /// for the shared tree at `cwd`. Read-only: writes no file and never opens the Board.
    ///
    /// Personal skills never get an upgrade ticket: after the same fail-closed detection (a path
    /// fault is the error), it fails with the local procedure, so stdout stays empty and the
    /// command exits 1.
    pub fn skills_ticket_body(
        &self,
        cwd: &Path,
    ) -> Result<crate::skill_upgrade::procedure::UpgradeTicketBody> {
        let dist = skills::SkillDistribution::embedded();
        let version = env!("CARGO_PKG_VERSION");
        if self.layout.kind() == crate::config::LayoutKind::Personal {
            let tree = self.layout.skill_tree();
            let drift = crate::skill_upgrade::pending_upgrade(&tree, &dist)?;
            bail!(
                "{}",
                crate::skill_upgrade::procedure::personal_ticket_body_refusal(
                    version,
                    &dist.fingerprint(),
                    &drift,
                    &tree.live_dir(),
                )
            );
        }
        crate::skill_upgrade::procedure::upgrade_ticket_body(
            &skills::SkillTree::shared(&self.skills_tree_root(cwd)),
            &dist,
            version,
        )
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
        let build_runner_overrides = board
            .list_build_runner_overrides(None, false)?
            .into_iter()
            .filter(|o| builds.iter().any(|b| b.id == o.build_id))
            .collect();
        let spawn_runner_overrides = self.job_runner_overrides(&board, None)?;
        let director_fallback_hold = board
            .director_fallback_hold()?
            .as_ref()
            .map(DirectorFallbackHold::from_lease);
        let hooks = crate::hooks::status::hook_statuses(
            &self.config,
            &board.list_hook_cursors()?,
            board.latest_event_id()?,
            &self.repo_root,
        );
        // Out-of-process view (#1613): rows of a dead or replaced supervisor read as absent.
        let crate::board::restart::LiveRestartRows {
            supervisor_runtime,
            restart_request,
        } = board.live_restart_rows()?;

        let project_leads = project_lead_status(&board, &self.config)?;
        Ok(StatusResponse {
            mechanical_upgrade_prs: board.list_open_mechanical_upgrade_prs()?,
            project_leads,
            custom_roles: self.role_list()?,
            schedules: self.schedule_list()?,
            custom_channels: self.config.channels.clone(),
            repo_root: self.repo_root.display().to_string(),
            base_branch: self.config.base_branch.clone(),
            director_mode,
            builds,
            running_turns,
            held_turns,
            pending_wakes,
            open_tickets,
            runner_overrides,
            build_runner_overrides,
            spawn_runner_overrides,
            director_fallback_hold,
            hooks,
            supervisor_runtime,
            restart_request,
        })
    }

    /// `ab restart [--now] [--cancel] [--reason]` (ADR 021 §4): Director / User only. Writes a
    /// `restart_request` stamped with the running supervisor's lease holder; refuses when no
    /// `ab up` supervisor is running, except for `--cancel`.
    pub fn restart(
        &self,
        now: bool,
        cancel: bool,
        reason: Option<&str>,
    ) -> Result<RestartResponse> {
        self.require_capability("restart", "restart the supervisor", false)?;
        Self::restart_board(&mut self.open_board()?, &self.actor, now, cancel, reason)
    }
    pub fn restart_board(
        board: &mut Board,
        actor: &str,
        now: bool,
        cancel: bool,
        reason: Option<&str>,
    ) -> Result<RestartResponse> {
        use crate::board::restart::RestartMode;
        let supervisor_runtime = board.live_restart_rows()?.supervisor_runtime;
        if cancel {
            let removed = board.cancel_restart_request()?;
            return Ok(RestartResponse {
                action: if removed.is_some() {
                    "cancelled"
                } else {
                    "none_pending"
                }
                .to_string(),
                request: removed,
                previous: None,
                supervisor_runtime,
            });
        }
        let mode = if now {
            RestartMode::Now
        } else {
            RestartMode::WhenIdle
        };
        let reason = reason
            .map(str::trim)
            .filter(|r| !r.is_empty())
            .unwrap_or(DEFAULT_RESTART_REASON);
        let Some((request, previous)) = board.request_restart(mode, actor, reason)? else {
            bail!("no `ab up` supervisor is running (nothing to restart)");
        };
        Ok(RestartResponse {
            action: "requested".to_string(),
            request: Some(request),
            previous,
            supervisor_runtime,
        })
    }

    /// Resolves and authorizes the target actor of `ab inbox` / `ab wait` (ADR 019 §3).
    ///
    /// The target is `explicit` (external-shaped values validated and normalized, others
    /// verbatim) or else the caller itself ([`Self::actor`], resolved like `ab msg post`). A
    /// targetless `ab wait` that resolves to `user` is refused so it never silently waits as the
    /// human. A caller that is an external agent may only target itself, and acknowledging an
    /// external agent's wakes requires that same identity or `user`.
    fn resolve_board_target(
        &self,
        explicit: Option<&str>,
        for_wait: bool,
        ack: bool,
    ) -> Result<String> {
        let target = Self::board_target(&self.actor, explicit, for_wait, ack)?;
        if ack {
            self.check_ack_target(&target)?;
        }
        if target != "user" && !crate::board::is_external_agent_actor(&target) {
            let board = self.open_board()?;
            let target = crate::board::instances::recipient(board.conn(), &target)?;
            if let Some(i) = board.instance(&target)? {
                anyhow::ensure!(
                    !for_wait && !ack || i.lifecycle != "retired",
                    "retired instance {target}"
                );
                return Ok(i.id);
            }
            anyhow::ensure!(
                !target.contains(':') && self.config.custom_role(&target).is_some(),
                "unknown instance {target}"
            );
        }
        Ok(target)
    }
    fn board_target(
        actor: &str,
        explicit: Option<&str>,
        for_wait: bool,
        ack: bool,
    ) -> Result<String> {
        let normalize = |raw: &str| -> Result<String> {
            Ok(crate::board::normalize_external_actor(raw)?.unwrap_or_else(|| raw.to_string()))
        };
        let caller = normalize(actor)?;
        let target = match explicit {
            Some(raw) => normalize(raw)?,
            None => caller.clone(),
        };
        if for_wait && explicit.is_none() && target == "user" {
            bail!(
                "`ab wait` needs `--for <actor>`; no agent identity was resolved (you are \
                 `user`). External agents: pass `--as <name>`."
            );
        }
        if crate::board::is_external_agent_actor(&caller) && target != caller {
            bail!(
                "permission denied: `{caller}` may only inbox or wait on `{caller}` (requested \
                 `{target}`)"
            );
        }
        if ack
            && crate::board::is_external_agent_actor(&target)
            && caller != target
            && caller != "user"
        {
            bail!(
                "permission denied: only `{target}` or `user` may acknowledge `{target}`'s wakes \
                 (you are `{caller}`)"
            );
        }
        Ok(target)
    }

    /// `ab inbox`: unread repo-channel messages plus pending wakes (and the messages they
    /// reference) for `actor` (default: the caller). External agent targets are wake-only
    /// (ADR 019 §2); `ack` completes the returned wakes and, for cursor-based targets, advances
    /// the repo-channel read cursors. Equivalent to [`Self::inbox_then_ack`] with no output.
    pub fn inbox(&self, actor: Option<&str>, ack: bool) -> Result<InboxResponse> {
        self.inbox_then_ack(actor, ack, &mut |_| Ok(()))
    }

    /// [`Self::inbox`] that hands the read-only snapshot to `emit` (the CLI writes and flushes
    /// its output there) and commits the `ack` only after `emit` succeeds. When `emit` fails,
    /// its error is returned and nothing is acknowledged: wakes stay pending and cursors stay put.
    pub fn inbox_then_ack(
        &self,
        actor: Option<&str>,
        ack: bool,
        emit: &mut dyn FnMut(&InboxResponse) -> Result<()>,
    ) -> Result<InboxResponse> {
        let target = self.resolve_board_target(actor, false, ack)?;
        let mut board = self.open_board()?;
        let (inbox, plan) = self.inbox_for_target(&board, &target)?;
        emit(&inbox)?;
        if ack {
            self.commit_ack(&mut board, &target, &plan)?;
        }
        Ok(inbox)
    }

    /// Read-only inbox snapshot for `target`, plus the [`AckPlan`] an `ab inbox --ack` commits:
    /// every returned wake, and each repo channel's cursor moved to its newest raw message
    /// (including the target's own, which the snapshot filters out).
    /// A reactive custom role's channels are its responder channels (ADR 024), matching what its
    /// turn prompt delivers; everyone else reads the repo channels.
    fn inbox_for_target(&self, board: &Board, target: &str) -> Result<(InboxResponse, AckPlan)> {
        if crate::board::is_external_agent_actor(target) {
            return Self::external_inbox(board, target);
        }
        // Configured (not just active) responder channels, so inspecting a disabled reactive
        // role still shows its own channels rather than the repo backlog.
        let binding = board.instance(target)?;
        let is_reactive = binding.as_ref().is_some_and(|i| i.kind == "reactive")
            || self
                .config
                .custom_role(target)
                .is_some_and(|r| r.kind == Some(config::RoleKind::Reactive));
        let responder_channels: Vec<&str> =
            if binding.as_ref().is_some_and(|i| i.kind == "director") {
                let mut channels = REPO_CHANNELS.to_vec();
                for ch in board.responder_channels(&self.config, target)? {
                    if !channels.contains(&ch) {
                        channels.push(ch)
                    }
                }
                channels
            } else if is_reactive {
                board.responder_channels(&self.config, target)?
            } else {
                REPO_CHANNELS.to_vec()
            };
        Self::channel_inbox(
            board,
            target,
            &responder_channels,
            self.config.roster.is_some(),
        )
    }
    pub fn profile_inbox(
        board: &mut Board,
        caller: &str,
        actor: Option<&str>,
        ack: bool,
        profile: &crate::config::profile::ResolvedProfile,
        emit: &mut dyn FnMut(&InboxResponse) -> Result<()>,
    ) -> Result<()> {
        let mut target = Self::board_target(caller, actor, false, ack)?;
        if caller != "user" && target != caller {
            bail!("only own inbox available")
        }
        let mut channels = vec![];
        let dm;
        if target == "user" {
            channels.extend(crate::board::REPO_CHANNELS.iter().copied());
            channels.extend(
                profile
                    .channels
                    .iter()
                    .filter(|(_, c)| c.enabled)
                    .map(|(name, _)| name.as_str()),
            );
        } else if !crate::board::is_external_agent_actor(&target) {
            if let Some(i) = board.instance(&target)?
                && i.kind == "director"
                && profile.roster.get(&i.role).is_some_and(|r| {
                    r.kind == crate::config::roster::Kind::ProjectLead && r.has_bare_instance()
                })
            {
                target = crate::board::instances::delivery(board.conn(), &target)?;
                channels.push("intake");
            } else {
                target = board.profile_target(profile, &target)?;
            }
            for (name, c) in &profile.channels {
                if c.enabled
                    && let Some(r) = &c.responder
                    && crate::board::instances::canonical(board.conn(), r)? == target
                {
                    channels.push(name.as_str());
                }
            }
            dm = board.dm_channel_for_peer(&target)?;
            if let Some(ch) = &dm
                && ch.archived_at.is_none()
            {
                channels.push(&ch.id);
            }
        }
        let (inbox, plan) = if crate::board::is_external_agent_actor(&target) {
            Self::external_inbox(board, &target)?
        } else {
            Self::channel_inbox(board, &target, &channels, false)?
        };
        emit(&inbox)?;
        if ack {
            board.ack_wakes_and_cursors(&target, &plan.wake_ids, &plan.cursors)?
        }
        Ok(())
    }
    fn channel_inbox(
        board: &Board,
        target: &str,
        covered: &[&str],
        explicit_roster: bool,
    ) -> Result<(InboxResponse, AckPlan)> {
        let mut unread = Vec::new();
        let mut cursors = Vec::new();
        for &ch in covered {
            let cursor = board.get_cursor(target, ch)?;
            let (raw_msgs, _) = board.delivery_page(target, ch, cursor, 100)?;
            if let Some(last) = raw_msgs.last() {
                cursors.push((ch.to_string(), last.id));
            }
            let msgs: Vec<Message> = raw_msgs
                .into_iter()
                .filter(|m| !m.authored_by(target))
                .collect();
            if !msgs.is_empty() {
                unread.push(InboxChannel {
                    channel_id: ch.to_string(),
                    messages: msgs,
                });
            }
        }
        let pending_wakes = board.list_pending_wakes(Some(target))?;
        let mut extra_wake_msgs = board.cross_channel_wake_messages(
            &pending_wakes,
            target,
            if explicit_roster { &[] } else { covered },
        )?;
        extra_wake_msgs.retain(|m| {
            !unread
                .iter()
                .any(|c| c.messages.iter().any(|d| d.id == m.id))
        });
        unread.extend(group_by_channel(extra_wake_msgs));
        let plan = AckPlan {
            wake_ids: pending_wakes.iter().map(|w| w.id).collect(),
            cursors,
        };
        Ok((
            InboxResponse {
                actor: target.to_string(),
                unread,
                pending_wakes,
            },
            plan,
        ))
    }

    /// Wake-only inbox for an `external` / `external:<name>` target (ADR 019 §2): its pending
    /// wakes and the messages they reference in any channel (repo channels included). Repo-channel
    /// backlog is ignored and read cursors are never read or moved.
    fn external_inbox(board: &Board, target: &str) -> Result<(InboxResponse, AckPlan)> {
        let pending_wakes = board.list_pending_wakes(Some(target))?;
        let msgs = board.cross_channel_wake_messages(&pending_wakes, target, &[])?;
        let plan = AckPlan {
            wake_ids: pending_wakes.iter().map(|w| w.id).collect(),
            cursors: Vec::new(),
        };
        Ok((
            InboxResponse {
                actor: target.to_string(),
                unread: group_by_channel(msgs),
                pending_wakes,
            },
            plan,
        ))
    }

    fn check_ack_target(&self, target: &str) -> Result<()> {
        if self.human() || (!self.managed() && crate::board::is_external_agent_actor(&self.actor)) {
            return Ok(());
        }
        if self.config.roster.is_some() {
            let caller = self.verified_instance()?;
            anyhow::ensure!(
                self.open_board()?
                    .instance(target)?
                    .is_some_and(|i| i.id == caller.id),
                "permission denied: cannot acknowledge another instance's wakes"
            );
        } else if self.managed() {
            self.verified_role()?;
        }
        Ok(())
    }

    /// Commits an [`AckPlan`] in one transaction (see [`Board::ack_wakes_and_cursors`]).
    fn commit_ack(&self, board: &mut Board, target: &str, plan: &AckPlan) -> Result<()> {
        self.check_ack_target(target)?;
        board.ack_wakes_and_cursors(target, &plan.wake_ids, &plan.cursors)
    }

    /// `ab wait`: blocks until `target` (default: the caller, see
    /// [`Self::resolve_board_target`]) has a pending wake or, for cursor-based targets, unread
    /// repo-channel messages. `timeout: None` waits with no deadline. Equivalent to
    /// [`Self::wait_then_ack`] with no output.
    pub fn wait_for(
        &self,
        target: Option<&str>,
        timeout: Option<Duration>,
        ack: bool,
    ) -> Result<WaitResponse> {
        self.wait_then_ack(target, timeout, ack, &mut |_| Ok(()))
    }

    /// [`Self::wait_for`] that hands the response to `emit` exactly once (timeouts included) and
    /// commits the `ack` only after `emit` succeeds, so a wake is never acknowledged unless its
    /// output was written. When `emit` fails, its error is returned and nothing is acknowledged.
    ///
    /// With `ack`, exactly the returned wakes are completed by ID (wakes enqueued after the
    /// snapshot stay pending) and cursor-based targets advance their repo-channel cursors to the
    /// newest returned message, so the next wait blocks again. Wake and cursor updates commit in
    /// one transaction. `acked_wake_ids` is filled from the snapshot before `emit`: the wakes this
    /// call acknowledges once its output is written; `Ok` means the ack committed.
    pub fn wait_then_ack(
        &self,
        target: Option<&str>,
        timeout: Option<Duration>,
        ack: bool,
        emit: &mut dyn FnMut(&WaitResponse) -> Result<()>,
    ) -> Result<WaitResponse> {
        self.wait_for_inner(target, timeout, ack, emit, &mut |_| Ok(()))
    }

    /// [`Self::wait_then_ack`] with a test seam that runs after `emit` and before the ack.
    fn wait_for_inner(
        &self,
        target: Option<&str>,
        timeout: Option<Duration>,
        ack: bool,
        emit: &mut dyn FnMut(&WaitResponse) -> Result<()>,
        before_ack: &mut dyn FnMut(&mut Board) -> Result<()>,
    ) -> Result<WaitResponse> {
        let target = self.resolve_board_target(target, true, ack)?;
        let wake_only = crate::board::is_external_agent_actor(&target);
        let deadline = timeout.map(|t| Instant::now() + t);
        loop {
            let mut board = self.open_board()?;
            let (inbox, snapshot) = self.inbox_for_target(&board, &target)?;
            let fired = if wake_only {
                !inbox.pending_wakes.is_empty()
            } else {
                !inbox.pending_wakes.is_empty() || !inbox.unread.is_empty()
            };
            if fired {
                let plan = if ack { snapshot } else { AckPlan::default() };
                let res = WaitResponse {
                    actor: target.clone(),
                    timed_out: false,
                    wakes: inbox.pending_wakes,
                    unread: inbox.unread,
                    acked_wake_ids: plan.wake_ids.clone(),
                };
                emit(&res)?;
                if ack {
                    before_ack(&mut board)?;
                    self.commit_ack(&mut board, &target, &plan)?;
                }
                return Ok(res);
            }
            drop(board);
            if deadline.is_some_and(|d| Instant::now() >= d) {
                let res = WaitResponse {
                    actor: target,
                    timed_out: true,
                    wakes: Vec::new(),
                    unread: Vec::new(),
                    acked_wake_ids: Vec::new(),
                };
                emit(&res)?;
                return Ok(res);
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

    /// Local-source only (callers sit behind `!uses_external_ticket_source()`): evaluates the raw
    /// `[tickets]` config, where `ready_assignee` (including `me`) is a literal local handle.
    /// External sources must evaluate a session's effective config (`Resolved.tickets`).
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
        let profile = self.profile_tracker();
        let mut warnings = if profile {
            config.validate_profile_tracker()?;
            Vec::new()
        } else {
            self.layout.warnings()
        };
        if config.tickets.source == "local" {
            let mut errors = Vec::new();
            let board = if profile {
                self.open_board()
            } else {
                if let Err(err) = config.validate_as(self.layout.primary_label()) {
                    errors.push(format!("{err:#}"));
                }
                Board::open_with_checkouts(
                    &board_db_path(&self.repo_root),
                    self.config.explicit_seed(),
                    &self.checkouts,
                )
            };
            if let Err(err) = board {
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

        let mut res = ticket_adapter_validation(&self.repo_root, config);
        warnings.append(&mut res.warnings);
        res.warnings = warnings;
        Ok(res)
    }

    /// Runs `forge.validate` against `[forge]`; `None` for `provider = "local"`.
    pub fn forge_validate(&self) -> Option<ForgeValidateResponse> {
        Self::validate_forge_for_config(&self.repo_root, &self.config)
    }

    pub(crate) fn validate_forge_for_config(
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

    /// Decode once at the service boundary. Adapter IDs are opaque after this point.
    fn ticket_operand(&self, id: &str) -> Result<String> {
        if let Some(key) = crate::tickets::identity::TicketKey::parse(id)? {
            anyhow::ensure!(
                key.0 == self.config.tickets.source_id(),
                "ticket belongs to another tracker"
            );
            Ok(key.1)
        } else {
            Ok(id.to_owned())
        }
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
        for id in opts.parent_id.iter_mut().chain(&mut opts.blocked_by) {
            *id = self.ticket_operand(id)?;
        }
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
            if let Some(id) = &mut opts.parent_id {
                *id = board.tracker_id(id)?
            }
            for id in &mut opts.blocked_by {
                *id = board.tracker_id(id)?
            }
            let ticket = board.create_ticket_with_options(title, body, status, target, &opts)?;
            self.sync_intake_announcement(&mut board, &ticket, None, &self.actor);
            return board.local_projection(ticket);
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
            res.value.ticket,
            &self.config.tickets.source,
            &self.config.base_branch,
        )?;
        // `res.tickets` is the session's effective config (`ready_assignee = "me"` resolved).
        let _ = board.apply_mirrored_ticket_upsert(&ticket, &res.tickets, &self.actor)?;
        Ok(ticket)
    }

    pub fn ticket_list(&self, status: Option<&str>, include_closed: bool) -> Result<Vec<Ticket>> {
        Ok(self.ticket_list_report(status, include_closed)?.tickets)
    }

    /// [`Self::ticket_list`] plus the adapter's non-fatal diagnostics (always empty for the
    /// local source). Diagnostics are carried through untouched; filtering applies to
    /// `tickets` only.
    pub fn ticket_list_report(
        &self,
        status: Option<&str>,
        include_closed: bool,
    ) -> Result<TicketListReport> {
        if let Some(s) = status {
            validate_ticket_status(s)?;
        }
        let mut board = self.open_board()?;
        if !self.uses_external_ticket_source() {
            if let Some(s) = status {
                return Ok(TicketListReport::local(
                    board
                        .list_tickets(Some(s))?
                        .into_iter()
                        .map(|t| board.local_projection(t))
                        .collect::<Result<_>>()?,
                ));
            }
            let mut tickets = board.list_tickets(None)?;
            if !include_closed {
                tickets.retain(|t| !matches!(t.status.as_str(), "done" | "closed"));
            }
            return Ok(TicketListReport::local(
                tickets
                    .into_iter()
                    .map(|t| board.local_projection(t))
                    .collect::<Result<_>>()?,
            ));
        }

        let client = self.ticket_adapter_client()?;
        let Resolved {
            value: res,
            tickets: effective,
        } = client.list(status, include_closed)?;
        let mut tickets = Vec::with_capacity(res.tickets.len());
        for wire in res.tickets {
            let t =
                wire_ticket_to_board(wire, &self.config.tickets.source, &self.config.base_branch)?;
            // Mirror write-through skips individual local-ID collisions with a warning rather
            // than failing the whole listing (NB9).
            // Read write-throughs never post to `#intake`; they only apply ready-cycle state
            // transitions, evaluated with the effective config like the watch.
            if let Err(err) = board.upsert_mirrored_ticket_if_fresh(&t, &effective) {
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
        Ok(TicketListReport {
            tickets,
            diagnostics: res.diagnostics,
        })
    }

    /// `ab ticket search` (tickets.md §7): tickets matching `query` across every status unless
    /// `status` is set, capped at `limit` (default [`DEFAULT_SEARCH_LIMIT`], at most
    /// [`MAX_SEARCH_LIMIT`]). The local source searches the Board; an external source calls
    /// `ticket.search` (refused with an actionable error when the adapter lacks the capability)
    /// and mirrors the results like `ticket list`. Order is the source's: most recently updated
    /// first locally, the adapter's relevance order otherwise.
    pub fn ticket_search_report(
        &self,
        query: &str,
        status: Option<&str>,
        limit: Option<u32>,
    ) -> Result<TicketListReport> {
        let query = query.trim();
        if query.is_empty() {
            bail!("search query must not be empty");
        }
        if let Some(s) = status {
            validate_ticket_status(s)?;
        }
        let limit = limit.unwrap_or(DEFAULT_SEARCH_LIMIT);
        if !(1..=MAX_SEARCH_LIMIT).contains(&limit) {
            bail!("--limit must be between 1 and {MAX_SEARCH_LIMIT} (got {limit})");
        }
        let mut board = self.open_board()?;
        if !self.uses_external_ticket_source() {
            return Ok(TicketListReport::local(
                board
                    .search_tickets(query, status, limit as usize)?
                    .into_iter()
                    .map(|t| board.local_projection(t))
                    .collect::<Result<_>>()?,
            ));
        }

        let client = self.ticket_adapter_client()?;
        let Resolved {
            value: res,
            tickets: effective,
        } = client.search(query, status, limit)?;
        let mut tickets = Vec::with_capacity(res.tickets.len());
        for wire in res.tickets {
            let t =
                wire_ticket_to_board(wire, &self.config.tickets.source, &self.config.base_branch)?;
            // A read write-through like `ticket list`: never posts to `#intake`.
            if let Err(err) = board.upsert_mirrored_ticket_if_fresh(&t, &effective) {
                eprintln!(
                    "warning: skipped mirroring external ticket `{}` during ticket search: {err:#}",
                    t.id
                );
            }
            tickets.push(t);
        }
        // Defense-in-depth in case an adapter ignores `status` / `limit`.
        if let Some(s) = status {
            tickets.retain(|t| t.status == s);
        }
        tickets.truncate(limit as usize);
        Ok(TicketListReport {
            tickets,
            diagnostics: res.diagnostics,
        })
    }

    pub fn probe_ticket(&self, id: &str) -> Result<Option<String>> {
        if !self.uses_external_ticket_source() {
            let board = self.open_board()?;
            return board
                .get_ticket(&board.tracker_id(id)?)?
                .map(|t| board.wire_id(&self.config.tickets, &t.id))
                .transpose();
        }
        match self.ticket_adapter_client()?.get(id) {
            Ok(res) => Ok(res.value.ticket.map(|t| t.id)),
            Err(err)
                if err
                    .downcast_ref::<AdapterRpcError>()
                    .is_some_and(|e| e.code == ERR_NOT_FOUND) =>
            {
                Ok(None)
            }
            Err(err) => Err(err),
        }
    }
    pub fn ticket_show(&self, id: &str) -> Result<Ticket> {
        let report = self.ticket_show_report(id)?;
        match report.ticket {
            Some(t) => Ok(t),
            None => bail!("ticket not found: {}", report.lookup_id),
        }
    }

    /// [`Self::ticket_show`] plus the adapter's non-fatal diagnostics.
    ///
    /// A missing ticket is `Ok` with `ticket: None`: the adapter returned `ticket: null`
    /// (diagnostics kept), answered `not_found` (no diagnostics), or the local source has no
    /// such row. `lookup_id` is the adapter's `resolved_id` when supplied, else `id`.
    /// Transport, other RPC, decode and conversion failures stay `Err`.
    pub fn ticket_show_report(&self, id: &str) -> Result<TicketShowReport> {
        let id = self.ticket_operand(id)?;
        let id = id.as_str();
        let mut board = self.open_board()?;
        if !self.uses_external_ticket_source() {
            return Ok(TicketShowReport {
                ticket: board
                    .get_ticket(&board.tracker_id(id)?)?
                    .map(|t| board.local_projection(t))
                    .transpose()?,
                diagnostics: Vec::new(),
                lookup_id: id.to_string(),
            });
        }
        let client = self.ticket_adapter_client()?;
        match client.get(id) {
            Ok(Resolved {
                value: res,
                tickets: effective,
            }) => {
                let lookup_id = res.resolved_id.unwrap_or_else(|| id.to_string());
                let Some(wire) = res.ticket else {
                    return Ok(TicketShowReport {
                        ticket: None,
                        diagnostics: res.diagnostics,
                        lookup_id,
                    });
                };
                let t = wire_ticket_to_board(
                    wire,
                    &self.config.tickets.source,
                    &self.config.base_branch,
                )?;
                if let Err(err) = board.upsert_mirrored_ticket_if_fresh(&t, &effective) {
                    eprintln!(
                        "warning: skipped mirroring external ticket `{}` during ticket show: {err:#}",
                        t.id
                    );
                }
                Ok(TicketShowReport {
                    ticket: Some(t),
                    diagnostics: res.diagnostics,
                    lookup_id,
                })
            }
            Err(err)
                if err
                    .downcast_ref::<AdapterRpcError>()
                    .is_some_and(|e| e.code == ERR_NOT_FOUND) =>
            {
                Ok(TicketShowReport {
                    ticket: None,
                    diagnostics: Vec::new(),
                    lookup_id: id.to_string(),
                })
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
        let id = self.ticket_operand(id)?;
        let id = id.as_str();
        let mut opts = opts;
        if let Some(Some(pid)) = &mut opts.parent_id {
            *pid = self.ticket_operand(pid)?;
        }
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
            if let Some(Some(pid)) = &mut opts.parent_id {
                *pid = board.tracker_id(pid)?
            }
            let outcome = board.update_ticket_with_options(&board.tracker_id(id)?, &opts)?;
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
            return board.local_projection(outcome.ticket);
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
            res.value.ticket,
            &self.config.tickets.source,
            &self.config.base_branch,
        )?;
        let _ = board.apply_mirrored_ticket_upsert(&ticket, &res.tickets, &self.actor)?;
        Ok(ticket)
    }

    pub fn ticket_block(&self, id: &str, blocker_id: &str) -> Result<Ticket> {
        let id = self.ticket_operand(id)?;
        let id = id.as_str();
        let blocker_id = self.ticket_operand(blocker_id)?;
        let blocker_id = blocker_id.as_str();
        let mut board = self.open_board()?;
        if !self.uses_external_ticket_source() {
            let updated =
                board.add_ticket_blocker(&board.tracker_id(id)?, &board.tracker_id(blocker_id)?)?;
            self.sync_intake_announcement(&mut board, &updated, None, &self.actor);
            return board.local_projection(updated);
        }
        let client = self.ticket_adapter_client()?;
        let res = client.add_blocker(id, blocker_id)?;
        let ticket = wire_ticket_to_board(
            res.value.ticket,
            &self.config.tickets.source,
            &self.config.base_branch,
        )?;
        let _ = board.apply_mirrored_ticket_upsert(&ticket, &res.tickets, &self.actor)?;
        Ok(ticket)
    }

    pub fn ticket_unblock(&self, id: &str, blocker_id: &str) -> Result<Ticket> {
        let id = self.ticket_operand(id)?;
        let id = id.as_str();
        let blocker_id = self.ticket_operand(blocker_id)?;
        let blocker_id = blocker_id.as_str();
        let mut board = self.open_board()?;
        if !self.uses_external_ticket_source() {
            let (updated, previous) = board.remove_ticket_blocker_returning_previous(
                &board.tracker_id(id)?,
                &board.tracker_id(blocker_id)?,
            )?;
            let was_eligible = is_ticket_ready_eligible_fields(&previous, &self.config.tickets);
            self.sync_intake_announcement(&mut board, &updated, Some(was_eligible), &self.actor);
            return board.local_projection(updated);
        }
        let client = self.ticket_adapter_client()?;
        let res = client.remove_blocker(id, blocker_id)?;
        let ticket = wire_ticket_to_board(
            res.value.ticket,
            &self.config.tickets.source,
            &self.config.base_branch,
        )?;
        let _ = board.apply_mirrored_ticket_upsert(&ticket, &res.tickets, &self.actor)?;
        Ok(ticket)
    }

    /// `ab ticket export` (tickets.md §7.1): writes the configured source's tickets to a
    /// portable bundle in `dir`.
    ///
    /// The destination is checked before any ticket source is read. `statuses` (non-empty)
    /// selects exactly those statuses; otherwise open statuses, plus `done`/`closed` with `all`.
    /// Closed tickets are only fetched when the selection needs them.
    pub fn ticket_export(
        &self,
        dir: &Path,
        statuses: Option<Vec<String>>,
        all: bool,
        force: bool,
    ) -> Result<TicketExportReport> {
        use crate::tickets::portable;
        let statuses = validated_status_filter(statuses)?;
        portable::preflight_export_dir(dir, force)?;
        let selected: Vec<String> = match statuses {
            Some(list) => list,
            None if all => crate::board::TICKET_STATUSES
                .iter()
                .map(ToString::to_string)
                .collect(),
            None => ["triage", "icebox", "ready", "in_progress"]
                .iter()
                .map(ToString::to_string)
                .collect(),
        };
        let include_closed = selected.iter().any(|s| s == "done" || s == "closed");
        // `status: None`: a status argument would apply `ready_assignee` filtering on GitHub.
        let report = self.ticket_list_report(None, include_closed)?;
        let mut tickets: Vec<Ticket> = report
            .tickets
            .into_iter()
            .filter(|t| selected.contains(&t.status))
            .collect();
        tickets.sort_by(|a, b| portable::natural_cmp(&a.id, &b.id));
        let mut by_status = std::collections::BTreeMap::new();
        for t in &tickets {
            *by_status.entry(t.status.clone()).or_insert(0) += 1;
        }
        let manifest = portable::BundleManifest {
            format: portable::BUNDLE_FORMAT.to_string(),
            version: portable::BUNDLE_VERSION,
            source: if self.profile_tracker() || self.config.tickets.namespace.is_some() {
                self.config.tickets.source_id().0
            } else {
                self.config.tickets.source.clone()
            },
            adapter: None,
            base_branch: self.config.base_branch.clone(),
            exported_at: crate::board::now_rfc3339(),
            autobuild_version: env!("CARGO_PKG_VERSION").to_string(),
            statuses: selected,
            ticket_count: tickets.len(),
        };
        portable::write_bundle(dir, &manifest, &tickets, force)?;
        Ok(TicketExportReport {
            dir: dir.to_path_buf(),
            source: if self.profile_tracker() || self.config.tickets.namespace.is_some() {
                self.config.tickets.source_id().0
            } else {
                self.config.tickets.source.clone()
            },
            adapter: None,
            count: tickets.len(),
            by_status,
            diagnostics: report.diagnostics,
        })
    }

    /// `ab ticket import` (tickets.md §7.1): reads a 2.0 bundle, a 1.x export or a 1.x file
    /// tracker directory and creates its tickets through the configured source, parents and
    /// blockers first, recording `old → new` in the id-map so an interrupted import resumes.
    ///
    /// Read and plan errors come back in [`TicketImportReport::errors`] with nothing written
    /// (dry-run included); a failure part-way through creating is an `Err` with the resume hint.
    pub fn ticket_import(
        &self,
        dir: &Path,
        opts: TicketImportOptions,
    ) -> Result<TicketImportReport> {
        use crate::tickets::portable::{self, IdMap, StepAction};
        let statuses = validated_status_filter(opts.statuses)?;
        let input = portable::read_input(dir)?;
        let map_file = opts
            .map_file
            .unwrap_or_else(|| dir.join(portable::ID_MAP_FILE));
        let target = if self.profile_tracker() || self.config.tickets.namespace.is_some() {
            self.config.tickets.source_id().0
        } else {
            self.config.tickets.source.clone()
        };
        let mut report = TicketImportReport {
            layout: input.layout,
            origin: input.origin.clone(),
            source: target.clone(),
            dry_run: opts.dry_run,
            map_file: map_file.clone(),
            steps: Vec::new(),
            would_create: 0,
            created: 0,
            skipped: 0,
            deferred_blocks: Vec::new(),
            warnings: input.warnings.clone(),
            errors: input.errors.clone(),
        };
        if !report.errors.is_empty() {
            return Ok(report);
        }
        let mut map = IdMap::load(&map_file, &input.origin, &target)?;
        let plan = portable::plan_import(&input, statuses.as_deref(), &map);
        report.warnings.extend(plan.warnings.iter().cloned());
        report.errors.extend(plan.errors.iter().cloned());
        if !report.errors.is_empty() {
            return Ok(report);
        }
        report.would_create = plan.would_create();
        let mut sink = ServiceTicketSink { svc: self };
        let outcome = portable::execute_plan(&plan, &mut sink, &mut map, &map_file, opts.dry_run)?;
        report.created = outcome.created;
        report.skipped = outcome.skipped;
        report.steps = plan
            .steps
            .iter()
            .map(|s| {
                let mut blocked_by = s.blocked_by_old.clone();
                blocked_by.extend(s.blocked_by_mapped.iter().cloned());
                TicketImportStep {
                    old_id: s.old_id.clone(),
                    new_id: outcome.new_ids.get(&s.old_id).cloned(),
                    action: match s.action {
                        StepAction::Create => "create",
                        StepAction::Skip(_) => "skip",
                    }
                    .to_string(),
                    status: s.status.clone(),
                    kind: s.kind.clone(),
                    parent: s.parent_old.clone().or_else(|| s.parent_mapped.clone()),
                    blocked_by,
                    title: s.title.clone(),
                    from: s.from.clone(),
                }
            })
            .collect();
        report.deferred_blocks = plan
            .deferred_blocks
            .iter()
            .map(|d| TicketImportDeferredBlock {
                id_old: d.dependent.clone(),
                by_old: d.blocker.clone(),
                applied: d.applied
                    || outcome
                        .applied_blocks
                        .iter()
                        .any(|(dep, by)| *dep == d.dependent && *by == d.blocker),
            })
            .collect();
        Ok(report)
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
        Ok(self
            .build_start_detailed(ticket_id, slug, target_branch, opts)?
            .build)
    }

    /// [`Self::build_start_with_options`] plus non-fatal warnings (e.g. the target could not be
    /// synced from `origin`, forge.md §6). Warnings also appear in the kickoff post.
    pub fn build_start_detailed(
        &self,
        ticket_id: &str,
        slug: Option<&str>,
        target_branch: Option<&str>,
        opts: &BuildStartOptions,
    ) -> Result<BuildStartOutcome> {
        use crate::board::assignments::Pin;
        let planning = opts.plan_first || self.profile_tracker();
        anyhow::ensure!(
            !planning || target_branch.is_none(),
            "--target requires worktree provisioning"
        );
        self.require_capability("builds", "start a build", false)?;
        if let Some(turn) = &self.turn_id
            && self.config.roster.is_some()
        {
            let board = self.open_board()?;
            anyhow::ensure!(!board.conn().prepare("SELECT 1 FROM turn_bindings WHERE turn_id=? AND grants IS NOT NULL AND NOT EXISTS(SELECT 1 FROM json_each(grants) WHERE value IN ('builds','*'))")?.exists([turn])?,"permission denied: builds outside turn grants");
        }
        let key = crate::tickets::identity::TicketKey::parse(ticket_id)?;
        if let Some(k) = &key {
            anyhow::ensure!(k.0 == self.config.tickets.source_id(), "tracker mismatch")
        }
        let ticket_id = key.as_ref().map_or(ticket_id, |k| &k.1);
        let mut board = self.open_board()?;
        let external_client = if self.uses_external_ticket_source() {
            Some(self.ticket_adapter_client()?)
        } else {
            None
        };

        let ticket = if let Some(client) = &external_client {
            // The adapter's canonical id (e.g. `#5` for `5`) names a missing ticket; core
            // treats it as opaque display text (tickets.md §3.2).
            let (fetched, lookup_id) = match client.get(ticket_id) {
                Ok(Resolved { value: res, .. }) => (
                    res.ticket,
                    res.resolved_id.unwrap_or_else(|| ticket_id.to_string()),
                ),
                Err(err)
                    if err
                        .downcast_ref::<AdapterRpcError>()
                        .is_some_and(|e| e.code == ERR_NOT_FOUND) =>
                {
                    (None, ticket_id.to_string())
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
                bail!("ticket not found: {lookup_id}");
            };
            let mirrored =
                wire_ticket_to_board(wire, &self.config.tickets.source, &self.config.base_branch)?;
            board
                .upsert_mirrored_ticket_if_fresh(&mirrored, &self.config.tickets)?
                .ticket
        } else {
            board
                .get_ticket(&board.tracker_id(ticket_id)?)?
                .with_context(|| format!("ticket not found: {ticket_id}"))?
        };
        let wire_id = board.wire_id(&self.config.tickets, &ticket.id)?;
        let mut inherited = None;
        let choices = board.project_leads()?;
        let actor_is_project_lead = choices
            .iter()
            .any(|name| self.config.stored_role(name) == self.actor);
        let mut selected = opts.project_lead.clone();
        if selected.is_none()
            && let Some(parent) = &ticket.parent_id
        {
            selected = Board::parent_owner(board.conn(), &ticket.id, parent)?;
            if selected.is_some() {
                inherited = Some(parent.as_str());
            }
        }
        if selected.is_none() {
            anyhow::ensure!(
                self.human() || actor_is_project_lead || self.config.roster.is_none(),
                "independent intake must select --project-lead from {}",
                choices.join(", ")
            );
            selected = self.config.tickets.project_lead.clone();
        }
        if selected.is_none() && actor_is_project_lead {
            selected = Some(self.actor.clone());
        }
        if selected.is_none()
            && choices.len() == 1
            && (self.human() || self.config.roster.is_none())
        {
            selected = Some(choices[0].clone());
        }
        let owner = selected
            .as_deref()
            .map(|s| board.instance(s))
            .transpose()?
            .flatten()
            .filter(|i| choices.contains(&i.address))
            .with_context(|| format!("select --project-lead from {}", choices.join(", ")))?;
        if let Some(roster) = &self.config.roster {
            roster.validate_for_build(self.config.declared_role(&owner))?;
        }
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

        let base = if let Some(explicit) = slug {
            let s = sanitize_slug(explicit);
            if s.is_empty() {
                bail!("could not derive a valid build slug");
            }
            // ADR 028: the slug names the build's channel, so it shares the channel namespace.
            if has_reserved_channel_prefix(&s) {
                bail!(
                    "build slug `{s}` may not start with `dm-` or `build-` (reserved channel prefixes); try `b-{s}`"
                );
            }
            if let Some(why) = slug_conflict(&board, &self.config.channels, &s)? {
                bail!("build slug `{s}` is taken: {why}");
            }
            s
        } else {
            let base = sanitize_slug(&format!("{}-{}", wire_id, ticket.title));
            if base.is_empty() {
                bail!("could not derive a valid build slug");
            }
            base
        };
        let root = (!planning)
            .then(|| self.build_worktrees_root())
            .transpose()?;
        let physical_root = root
            .as_deref()
            .map(config::profile::snapshot::destination)
            .transpose()?;
        let candidates = (1..=if slug.is_some() { 1 } else { 10000 })
            .map(|n| {
                if slug.is_some() {
                    base.clone()
                } else if n == 1 {
                    shape_slug_candidate(&base, "")
                } else {
                    shape_slug_candidate(&base, &format!("-{n}"))
                }
            })
            .filter(|s| {
                !REPO_CHANNELS.contains(&s.as_str()) && !self.config.channels.contains_key(s)
            });
        let target = target_branch.unwrap_or(&ticket.target_branch);
        let checkout = (!planning)
            .then(|| crate::context::CheckoutBinding::new(&self.repo_root))
            .transpose()?;
        let home = opts
            .lead_dir
            .as_deref()
            .or_else(|| planning.then(|| Path::new(&owner.home)))
            .map(Pin::resolve)
            .transpose()?;
        let mode = if planning { "explicit" } else { "automatic" };
        use sha2::Digest;
        let setup = (!planning).then(|| {
            format!(
                "{:x}",
                sha2::Sha256::digest(self.config.commands.setup.as_deref().unwrap_or_default())
            )
        });
        let fingerprint = serde_json::json!({
            "slug": slug,
            "mode": mode,
            "owner": owner.id,
            "parent": inherited,
            "home": home,
            "worktrees_root":root,
            "target": (!planning).then_some(target),
            "setup": setup,
            "ignore_blockers": opts.ignore_blockers,
            "source": self.config.tickets.source_id().0
        })
        .to_string();
        let mut reservation = board.reserve_start(
            &ticket.id,
            candidates,
            self.config.runtime.lease_ttl_seconds,
            Some(crate::board::coordination::StartRequest {
                fingerprint,
                prior_status: &ticket.status,
                git: checkout
                    .as_ref()
                    .zip(physical_root.as_ref())
                    .map(|(c, p)| (c.common_dir.as_path(), p.as_path())),
            }),
        )?;
        let _renewal = reservation.renew()?;
        let derived_slug = reservation.slug.clone();
        anyhow::ensure!(
            !self.config.channels.contains_key(&derived_slug),
            "pending slug now reserved"
        );
        // Planning can also enter rollback during tracker compensation.
        let attempt_lock = start::lock(&board, &reservation.attempt)?;
        let provision = if let Some((checkout, root)) = checkout.as_ref().zip(root) {
            Some(start::Provision {
                base: None,
                checkout,
                path: root.join(&derived_slug),
                physical_root: physical_root.context("missing worktree root")?,
                branch: format!("ab/{derived_slug}"),
                target,
                lock: attempt_lock,
            })
        } else {
            None
        };
        let pre_start_status = reservation.prior.clone();
        let mut sync_warnings = Vec::new();
        let mut compensate = false;
        let mut uncertain = false;
        let result = (|| -> Result<BuildStartOutcome> {
            if let Some(p) = &provision {
                p.prepare(&self.config, &board, &mut reservation, &mut sync_warnings)?;
            } else if reservation.phase == "reserved" {
                reservation.advance("setup_done", None)?;
            }
            let pin = home
                .as_ref()
                .or(reservation.pin.as_ref())
                .context("missing Lead home")?
                .clone();
            pin.check()?;
            if let Some(client) = &external_client {
                if reservation.phase == "setup_done" {
                    reservation.advance("tracker_writing", None)?;
                    reservation.check(board.conn())?;
                    compensate = true;
                    let response = client
                        .update(&TicketUpdateParams {
                            id: wire_id.clone(),
                            status: Some("in_progress".into()),
                            ..Default::default()
                        })
                        .inspect_err(|err| {
                            compensate = err.downcast_ref::<AdapterRpcError>().is_none()
                        })
                        .with_context(|| {
                            format!(
                                "failed to transition external ticket `{}` to `in_progress`",
                                ticket.id
                            )
                        })?;
                    anyhow::ensure!(
                        response.value.ticket.id == wire_id
                            && response.value.ticket.status == "in_progress",
                        "adapter did not confirm ticket transition"
                    );
                    reservation.check(board.conn())?;
                    let mirrored = wire_ticket_to_board(
                        response.value.ticket,
                        &self.config.tickets.source,
                        &self.config.base_branch,
                    )?;
                    board.upsert_mirrored_ticket_if_fresh(&mirrored, &response.tickets)?;
                } else {
                    uncertain = true;
                    let current = client
                        .get(&wire_id)?
                        .value
                        .ticket
                        .context("missing upstream ticket")?;
                    anyhow::ensure!(
                        current.id == wire_id && current.status == "in_progress",
                        "uncertain upstream transition"
                    );
                    uncertain = false;
                    compensate = true;
                }
            }
            if reservation.phase != "tracker_done" {
                reservation.advance("tracker_done", None)?;
            }
            let mut warning_notes = Vec::new();
            if pre_start_status == "icebox" {
                warning_notes.push(format!(
                    "ticket `{}` was started while parked in `icebox` status",
                    wire_id
                ));
            }
            if !ticket.blockers_resolved {
                warning_notes.push(format!(
                "ticket `{}` was started with `--ignore-blockers` despite unresolved blocker(s): {}",
                wire_id,
                unresolved_blockers.join(", ")
            ));
            }
            warning_notes.extend(sync_warnings.iter().cloned());
            let warning_block = if warning_notes.is_empty() {
                String::new()
            } else {
                format!("\n\n> **Warning:** {}", warning_notes.join("; "))
            };
            let details = match &provision {
                Some(p) => format!("Target branch: `{target}`\nBuild branch: `{}`", p.branch),
                None => "Planning only. No Git change or verification yet.".into(),
            };
            let kickoff = format!(
                "@lead Build started for ticket **{} — {}**.\n\n{details}\nProject Lead: `{}`\nCompletion: {mode}\nLead home: `{}`{warning_block}\n\n### Ticket\n{}",
                crate::tickets::intake::ticket_link(&wire_id, &ticket.id),
                ticket.title,
                owner.id,
                pin.home,
                ticket.body
            );
            let changes = provision
                .iter()
                .map(|p| crate::board::NewChange {
                    name: "default",
                    checkout: p.checkout,
                    worktree_path: &p.path,
                    owns_worktree: true,
                    branch: &p.branch,
                    target_branch: p.target,
                    head_sha: reservation.sha.as_deref(),
                    integration_change_id: None,
                })
                .collect::<Vec<_>>();
            if let Some(wt) = &reservation.pin {
                wt.check()?;
            }
            let (build, channel_id) = board.create_coordinated(
                crate::board::BuildCoordination {
                    slug: &derived_slug,
                    ticket_id: Some(&ticket.id),
                    lead_home: Path::new(&pin.home),
                    turns_budget: self.config.runtime.default_turns_budget,
                    owner: Some(&owner.id),
                    inherited,
                },
                &changes,
                !planning,
                Some(&reservation),
                opts.ignore_blockers,
                Some(crate::board::queries::Kickoff {
                    author: &self.actor,
                    turn: self.turn_id.as_deref(),
                    body: &kickoff,
                    pin: &pin,
                    grants: self
                        .config
                        .roster
                        .as_ref()
                        .and_then(|rs| rs.get("lead"))
                        .map(|r| r.allow.as_slice()),
                }),
            )?;
            Ok(BuildStartOutcome {
                build,
                channel_id,
                lead_home: pin.home,
                warnings: sync_warnings,
            })
        })();
        let Err(err) = result else { return result };
        let phase = reservation.phase.clone();
        reservation.advance("rolling_back", None).with_context(|| {
            format!(
                "{err:#}; lost reservation for {derived_slug} during {phase}, inspect with `ab build pending-start {derived_slug}`"
            )
        })?;
        let revert = |board: &mut Board| -> Result<()> {
            reservation.check(board.conn())?;
            let rev = self
                .ticket_adapter_client()?
                .with_timeout(Duration::from_secs(5))
                .update(&TicketUpdateParams {
                    id: wire_id.clone(),
                    status: Some(pre_start_status.clone()),
                    ..Default::default()
                })?;
            anyhow::ensure!(
                rev.value.ticket.id == wire_id,
                "adapter returned another ticket"
            );
            let t = wire_ticket_to_board(
                rev.value.ticket,
                &self.config.tickets.source,
                &self.config.base_branch,
            )?;
            board.upsert_mirrored_ticket_if_fresh(&t, &rev.tickets)?;
            Ok(())
        };
        let mut errors = Vec::new();
        let mut note = String::new();
        if uncertain {
            errors.push("check upstream ticket status manually".to_owned());
        }
        if compensate {
            match revert(&mut board) {
                Ok(()) => {
                    note = format!(
                        " (reverted upstream ticket `{}` back to `{pre_start_status}`)",
                        ticket.id
                    )
                }
                Err(e) => errors.push(format!("best-effort revert failed: {e:#}")),
            }
        }
        if let Some(p) = &provision
            && let Err(e) = p.cleanup(&board, &reservation)
        {
            errors.push(format!("{} at {}: {e:#}", p.branch, p.path.display()));
        }
        if errors.is_empty() {
            reservation.rolled_back()?;
            bail!("{err:#}{note}");
        }
        let evidence = format!(
            "{err:#}{note}; {derived_slug} failed in {phase}, reconcile manually: {}",
            errors.join("; ")
        );
        reservation
            .advance("cleanup_failed", Some(&evidence))
            .context(evidence.clone())?;
        bail!(
            "{evidence}. Inspect with `ab build pending-start {derived_slug}` before `ab build dismiss-start {derived_slug} --attempt {}`",
            reservation.attempt
        )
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
        let channel = match board.channel_for_build(&build.id)? {
            Some(id) => board.get_channel(&id)?,
            None => None,
        };
        let inspection = board.inspect_build(&build, true)?;
        let mut evidence: Vec<_> = inspection["changes"]
            .as_array()
            .context("missing changes")?
            .iter()
            .map(|v| v["evidence"].clone())
            .collect();
        let latest_receipt = if evidence.len() == 1 && evidence[0]["integrity"] == "valid" {
            build
                .verify_receipt_id
                .as_deref()
                .and_then(|id| board.get_receipt(id).ok().flatten())
        } else {
            None
        };
        let specialist_jobs = board.list_specialist_jobs(Some(&build.id), None)?;
        let recent_turns = board.list_turn_runs(Some(&build.id), BUILD_SHOW_RECENT_TURNS)?;
        let held_turns = board.held_turns(HoldScope::Build(&build.id))?;
        let landing_source = match board.get_build_finalization(&build.id) {
            Ok(j) => j.map(|j| j.source),
            Err(_) if evidence.len() == 1 => {
                evidence[0]["journal_integrity"] = serde_json::json!("invalid");
                None
            }
            Err(e) => return Err(e),
        };
        let runner_overrides = BuildRunnerOverridesView {
            build: board.list_build_runner_overrides(Some(&build.id), false)?,
            jobs: self.job_runner_overrides(&board, Some(&build.id))?,
        };
        Ok(BuildDetailResponse {
            lead_home: inspection["lead_home"]
                .as_str()
                .context("missing lead home")?
                .into(),
            inspection,
            build,
            channel,
            evidence,
            latest_receipt,
            specialist_jobs,
            recent_turns,
            held_turns,
            landing_source,
            runner_overrides,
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
        let job = if pr.is_some()
            && self.actor.contains(':')
            && (self.profile_tracker() || board_db_path(&self.repo_root).exists())
        {
            let board = self.open_board()?;
            crate::board::instances::running_job(
                board.conn(),
                &self.actor,
                self.turn_id.as_deref(),
            )?
        } else {
            None
        };
        let write_specialist = job
            .as_ref()
            .filter(|j| {
                j.write
                    && if let Some(rs) = &self.config.roster {
                        rs.get(&j.role).is_some_and(|r| {
                            r.kind == config::roster::Kind::Specialist && r.write_access
                        })
                    } else {
                        matches!(j.role.as_str(), "coder" | "reconciler")
                            || self
                                .config
                                .custom_specialist(&j.role)
                                .is_some_and(|r| r.write_access.unwrap_or(false))
                    }
            })
            .map(|j| j.slug.clone());
        if pr.is_some()
            && self
                .actor
                .split_once(':')
                .is_some_and(|(r, _)| matches!(r, "coder" | "reconciler"))
            && write_specialist.is_none()
        {
            bail!("permission denied: a running writer may only update its own build")
        }
        let resolved = self.resolve_build_slug(slug)?;
        match &write_specialist {
            _ if self.has_capability("builds") => {}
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
            _ if self.config.roster.is_some()
                && self.verified_role().is_ok_and(|r| r == "lead") => {}
            _ => self.require_capability("builds", "update build status", true)?,
        }
        let mut board = self.open_board()?;
        let existing = board
            .get_build_by_slug(&resolved)?
            .with_context(|| format!("build not found: {resolved}"))?;
        let pr_only = pr.is_some() && !protected;
        if pr.is_some() {
            anyhow::ensure!(
                job.is_none() || (pr_only && write_specialist.as_ref() == Some(&resolved)),
                "permission denied: a running writer may only update PR linkage on its own build"
            );
            self.require_pinned_grant("builds")?;
        }
        if pr_only && write_specialist.as_ref() == Some(&resolved) {
            self.verified_role()?;
        } else if pr.is_some() || !self.legacy_specialist_grant("builds") {
            self.require_owner(&resolved, true)?;
        }
        let change = if pr.is_some() {
            Some(self.selected_change(&board, &existing)?)
        } else if existing.worktree_path.is_some() {
            Some(board.single_change(&existing.id)?)
        } else {
            None
        };
        if pr.is_some() {
            change
                .as_ref()
                .context("PR update requires one change")?
                .check_root(&self.repo_root)?;
        }
        let head = change
            .as_ref()
            .filter(|c| !pr_only && c.check_root(&self.repo_root).is_ok())
            .and_then(|c| {
                let p = Path::new(&c.worktree_path);
                (git::common_dir(p).ok()?.to_str()? == c.repository_id)
                    .then(|| git::head_sha(p).ok())
                    .flatten()
            });
        let tx = board.write_tx()?;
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
                    // Legacy callers can override URL parsing by number. Never store
                    // a contradictory URL alongside that number.
                    let url = if number.is_some()
                        && url
                            .as_deref()
                            .and_then(parse_pr_number)
                            .is_some_and(|n| Some(n) != number)
                    {
                        anyhow::ensure!(
                            self.selected.is_none() && existing.change_count == 1,
                            "conflicting PR identifiers"
                        );
                        None
                    } else {
                        url
                    };
                    let number = number.or_else(|| url.as_deref().and_then(parse_pr_number));
                    PrLinkUpdate::Set { url, number }
                }
            };
            Board::pr_tx(
                &tx,
                &existing.slug,
                update,
                write_specialist.as_ref().and(job.as_ref()).map(|j| {
                    (
                        self.actor.as_str(),
                        self.turn_id.as_deref(),
                        j.instance.as_str(),
                    )
                }),
                change.as_ref(),
            )?;
        }
        if !pr_only {
            Board::update_fields_tx(
                &tx,
                &existing.slug,
                status,
                stage,
                summary,
                blocked_reason,
                head.as_deref(),
            )?;
        }
        let current = tx.query_row(
            "SELECT * FROM build_compat WHERE id=?",
            [existing.id],
            crate::board::queries::row_to_build,
        )?;
        let current = if let Some(c) = change {
            crate::board::changes::by_id(&tx, &c.id)?.project(current)
        } else {
            current
        };
        tx.commit()?;
        Ok(current)
    }

    pub fn build_budget(&self, slug: &str, add_turns: i64) -> Result<Build> {
        self.require_capability("builds", "increase build budget", false)?;
        self.require_owner(slug, false)?;
        let mut board = self.open_board()?;
        let updated = board.add_build_budget(slug, add_turns)?;
        let ch = board.build_channel(&updated)?;
        board.post_message_with_options(
            &ch,
            None,
            &self.actor,
            &format!(
                "@lead Budget increased by +{add_turns} turns (now {}/{}).",
                updated.turns_used, updated.turns_budget
            ),
            &[],
            PostOptions {
                author_turn: self.turn_id.as_deref(),
                ..Default::default()
            },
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
        self.require_capability("builds", "reconcile held turns", false)?;
        let reason = reason.trim();
        if reason.is_empty() {
            bail!("--reason must not be empty");
        }
        let board = self.open_board()?;
        let (target, held) = match (slug, director) {
            (Some(_), true) | (None, false) => {
                bail!("pass exactly one of <slug>, --director or --role <name>")
            }
            (Some(slug), false) => {
                self.require_owner(slug, false)?;
                let build = board
                    .get_build_by_slug(slug)?
                    .with_context(|| format!("build `{slug}` not found"))?;
                let held = board.held_turns(HoldScope::Build(&build.id))?;
                (build.slug, held)
            }
            (None, true) => {
                let name = self.recovery_scope(&board, "director")?;
                self.check_peer(&name)?;
                let held = board.held_turns(HoldScope::Actor(&name))?;
                (name, held)
            }
        };
        self.reconcile_held_turns(board, target, held, reason, poll)
    }

    /// `ab build reconcile --role <name> --assume-dead --reason ...`: reconciles held orphaned
    /// turns of a configured reactive custom role. Disabled roles are accepted so cleanup never
    /// depends on the role being active; a removed role must be restored (disabled suffices).
    pub fn role_reconcile_assume_dead(
        &self,
        role: &str,
        reason: &str,
        poll: std::time::Duration,
    ) -> Result<ReconcileResponse> {
        self.require_capability("builds", "reconcile held turns", false)?;
        let reason = reason.trim();
        if reason.is_empty() {
            bail!("--reason must not be empty");
        }
        let board = self.open_board()?;
        self.check_peer(role)?;
        let binding = board.instance(role)?;
        let role = binding.as_ref().map_or(role, |i| i.id.as_str());
        // Chat agents (ADR 027) are accepted archived or not, so a held turn can always be
        // cleaned up.
        if !self
            .config
            .roles
            .get(
                binding
                    .as_ref()
                    .map_or(role, |i| self.config.declared_role(i)),
            )
            .is_some_and(|r| r.kind == Some(config::RoleKind::Reactive))
            && board.chat_agent(role)?.is_none()
        {
            bail!(
                "unknown reactive role or chat agent `{role}`; restore a role in configuration (`enabled = false` is enough) to reconcile its held turns"
            );
        }
        let held = board.held_turns(HoldScope::Actor(role))?;
        self.reconcile_held_turns(board, role.to_string(), held, reason, poll)
    }

    fn reconcile_held_turns(
        &self,
        mut board: Board,
        target: String,
        held: Vec<crate::board::TurnRun>,
        reason: &str,
        poll: std::time::Duration,
    ) -> Result<ReconcileResponse> {
        use crate::supervisor::orphan::{ProcClassifier, RealProcFs, TurnClass, TurnIdentity};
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

    fn terminal_board(&self, slug: &str) -> Result<(Board, Build)> {
        self.require_capability("builds", "finish a build", false)?;
        self.require_owner(slug, false)?;
        self.require_pinned_grant("builds")?;
        let board = self.open_board()?;
        let build = board.get_build_by_slug(slug)?.context("unknown build")?;
        Ok((board, build))
    }
    pub fn build_complete(&self, slug: &str, summary: &str) -> Result<BuildCompleteResponse> {
        use crate::finalize::{FinalizePoint, fire_env_point, terminal};
        let (mut board, b) = self.terminal_board(slug)?;
        anyhow::ensure!(!summary.trim().is_empty(), "nonblank summary required");
        fire_env_point(&FinalizePoint::BeforeCommit);
        board.commit_completion(&b, &self.actor, summary.trim())?;
        fire_env_point(&FinalizePoint::AfterCommit);
        let build = board.get_build_by_slug(&b.id)?.context("missing build")?;
        let landed = terminal::landed(&board, &b.id)?;
        let ctx = crate::finalize::FinalizeCtx::cli(&crate::finalize::CliGate);
        if build.completion_mode == "automatic" && build.change_count == 1 {
            let out = crate::finalize::run_finalization(
                &mut board,
                self.finalize_env(),
                &build.slug,
                &ctx,
            )?;
            return Ok(BuildCompleteResponse {
                build,
                landed,
                effects_pending: !out.finalization_complete,
                warnings: out.warnings,
            });
        }
        let result = terminal::execute(
            &mut board,
            self.finalize_env(),
            self.terminal_profile.as_ref(),
            build.clone(),
            &ctx,
            None,
        );
        let mut state = terminal::state(board.conn(), &b.id)?;
        if let Err(e) = result {
            state
                .stats
                .warnings
                .push(format!("completion committed, recovery pending: {e:#}"))
        }
        Ok(BuildCompleteResponse {
            build,
            landed,
            effects_pending: state.pending,
            warnings: state.stats.warnings,
        })
    }
    pub fn build_abort(&self, slug: &str, reason: Option<&str>) -> Result<BuildAbortResponse> {
        use crate::finalize::{FinalizePoint, fire_env_point, terminal};
        let (mut board, b) = self.terminal_board(slug)?;
        let changes = board.list_changes(&b.id)?;
        let mut reset = None;
        if b.status == "aborted" {
            anyhow::ensure!(
                board
                    .conn()
                    .prepare(
                        "SELECT 1 FROM build_terminals WHERE build_id=? AND completed_at IS NULL"
                    )?
                    .exists([&b.id])?,
                "build `{}` is already aborted",
                b.slug
            );
        } else {
            if let Some(tid) = &b.ticket_id
                && board.get_ticket(tid)?.is_some_and(|t| t.source != "local")
            {
                reset = Some(board.reserve_reset(tid)?);
            }
            fire_env_point(&FinalizePoint::BeforeCommit);
            board.abort_snapshot(slug, &self.actor, reason, &changes)?;
            fire_env_point(&FinalizePoint::AfterCommit);
        }
        let build = board.get_build_by_slug(&b.id)?.context("missing build")?;
        let ctx = crate::finalize::FinalizeCtx::cli(&crate::finalize::CliGate);
        let result = terminal::execute(
            &mut board,
            self.finalize_env(),
            self.terminal_profile.as_ref(),
            build,
            &ctx,
            reset.as_ref(),
        );
        let state = terminal::state(board.conn(), &b.id)?;
        let stats = state.stats;
        let mut warnings = stats.warnings;
        if let Err(e) = result {
            warnings.push(format!("abort committed, recovery pending: {e:#}"))
        }
        Ok(BuildAbortResponse {
            build: stats.build,
            reason: state.summary,
            cancelled_jobs: stats.cancelled_jobs,
            cancelled_wakes: stats.cancelled_wakes,
            cancelled_timers: stats.cancelled_timers,
            lease_released: stats.lease_released,
            ticket_reset: stats.ticket_reset,
            worktree_removed: state.cleanup.removed,
            branch_deleted: state.cleanup.deleted,
            warnings,
            landed: terminal::landed(&board, &b.id)?,
            effects_pending: state.pending,
        })
    }

    // --- Messages ---

    pub fn schedule_list(&self) -> Result<Vec<serde_json::Value>> {
        let board = self.open_board()?;
        let states = board.list_schedule_states()?;
        self.config.schedules.iter().map(|(name,s)| {
            let state=states.iter().find(|r|r.name==*name);
            let zone=crate::board::schedules::effective_zone(board.conn(),s)?;
            Ok(serde_json::json!({"name":name,"enabled":s.enabled,"cron":s.cron,
                "configured_timezone":s.timezone.as_deref().map(crate::timezone::parse_zone).transpose()?.map(|z|z.name()),
                "effective_timezone":zone.name(),"channel":s.channel,"missed":s.missed,
                "next_fire_at":state.map(|s|&s.next_fire_at),"last_fired_at":state.and_then(|s|s.last_fired_at.as_ref()),"fire_count":state.map_or(0,|s|s.fire_count)}))
        }).collect()
    }
    pub fn schedule_run(&self, name: &str) -> Result<Message> {
        self.require_director_or_user("run a schedule")?;
        self.open_board()?
            .run_schedule(&self.config, name, chrono::Utc::now())
    }

    // --- Direct messages (ADR 025) ---

    fn dm_kind(kind: &str) -> bool {
        matches!(kind, "director" | "lead" | "chat" | "reactive")
    }

    /// Suggest preferred addresses only. Archived raw chats cannot be reopened.
    fn dm_choices(board: &Board) -> Result<String> {
        let mut stmt = board.conn().prepare(
            "SELECT id, address, kind FROM instances WHERE lifecycle='active' ORDER BY address",
        )?;
        let mut rows = stmt.query([])?;
        let mut choices = Vec::new();
        while let Some(row) = rows.next()? {
            let kind: String = row.get(2)?;
            if Self::dm_kind(&kind)
                && !(kind == "chat" && board.chat_is_archived(&row.get::<_, String>(0)?)?)
            {
                choices.push(row.get::<_, String>(1)?);
            }
        }
        Ok(if choices.is_empty() {
            "no active DM peers".into()
        } else {
            format!("valid peers: {}", choices.join(", "))
        })
    }

    fn dm_peer_state(&self, board: &Board, peer: &str) -> Result<DmPeerState> {
        if let Some(i) = board.instance(peer)? {
            if i.lifecycle == "active" && Self::dm_kind(&i.kind) {
                return Ok(DmPeerState::Active);
            }
            if i.kind == "lead" {
                return Ok(DmPeerState::ReadOnly("build ended"));
            }
            return Ok(DmPeerState::ReadOnly("role removed or disabled"));
        }
        Ok(DmPeerState::ReadOnly(if peer.starts_with("lead:") {
            "unknown build"
        } else {
            "unknown instance"
        }))
    }

    /// The state of a DM channel: read-only once archived (ADR 027 §4), else its peer's state.
    fn dm_channel_state(&self, board: &Board, channel: &Channel) -> Result<DmPeerState> {
        if channel.archived_at.is_some() {
            return Ok(DmPeerState::ReadOnly("archived"));
        }
        self.dm_peer_state(board, channel.peer.as_deref().unwrap_or_default())
    }

    fn require_user(&self, action: &str) -> Result<()> {
        if self.human() {
            Ok(())
        } else {
            bail!(
                "permission denied: `{}` is not authorized to {action} (requires `user`)",
                self.actor
            );
        }
    }

    /// Opens (creating if needed) the user's DM with `peer` and returns its channel
    /// (`ab dm open`, ADR 025 §3). Idempotent. A leading `@` on the peer is ignored.
    pub fn dm_open(&self, peer: &str) -> Result<Channel> {
        self.require_user("open a direct message")?;
        let peer = peer.trim().trim_start_matches('@');
        let mut board = self.open_board()?;
        // Generic role suggestions can include job-only instances. Offer DM peers below.
        let peer = &crate::board::instances::canonical(board.conn(), peer)?;
        let peer = peer.as_str();
        if let Some(agent) = board.chat_agent(peer)?
            && board.chat_is_archived(peer)?
        {
            bail!(
                "chat-agent archives are final; start a new chat with `ab dm new {}`",
                agent.runner
            );
        }
        // Validate the peer before unarchiving, so an archived chat with a peer that is no longer
        // DM-able stays archived and refused.
        if let DmPeerState::ReadOnly(reason) = self.dm_peer_state(&board, peer)? {
            bail!(
                "cannot open a DM with `{peer}` ({reason}); {}",
                Self::dm_choices(&board)?
            );
        }
        let id = board.ensure_dm_channel(peer)?;
        // ADR 027 §4: reopening a Director, role or Lead chat brings it back with its history.
        board.unarchive_dm(peer)?;
        board
            .get_channel(&id)?
            .with_context(|| format!("DM channel #{id} vanished after creation"))
    }

    /// DMs with their peer, `active | read-only | archived` state, chat-agent runner and model,
    /// and last message time (`ab dm list`). Archived chats are listed only with `archived`, and
    /// then only they are (ADR 027 §4).
    pub fn dm_list(&self, archived: bool) -> Result<Vec<serde_json::Value>> {
        self.require_user("list direct messages")?;
        let board = self.open_board()?;
        let mut out = Vec::new();
        for (c, last_message_at) in board.list_dm_channels()? {
            if c.archived_at.is_some() != archived {
                continue;
            }
            let peer = c.peer.clone().unwrap_or_default();
            let (state, reason) = match self.dm_channel_state(&board, &c)? {
                _ if c.archived_at.is_some() => ("archived", None),
                DmPeerState::Active => ("active", None),
                DmPeerState::ReadOnly(r) => ("read-only", Some(r)),
            };
            let agent = board.chat_agent(&peer)?;
            out.push(serde_json::json!({
                "id": c.id,
                "peer": board.instance(&peer)?.map(|i|i.address).or(c.peer),
                "state": state,
                "reason": reason,
                "runner": agent.as_ref().map(|a| a.runner.clone()),
                "model": agent.and_then(|a| a.model),
                "archived_at": c.archived_at,
                "last_message_at": last_message_at,
                "created_at": c.created_at,
            }));
        }
        Ok(out)
    }

    /// Starts a chat agent on `runner` (`ab dm new`, ADR 027 §2): user only, a built-in harness
    /// whose CLI is on `PATH`. Returns the agent and its DM channel.
    pub fn dm_new(
        &self,
        runner: &str,
        model: Option<&str>,
    ) -> Result<(crate::board::chat_agents::ChatAgent, Channel)> {
        self.dm_new_with_path(runner, model, std::env::var_os("PATH").as_deref())
    }

    /// [`Self::dm_new`] against an explicit `PATH` (tests point it at fake executables).
    pub fn dm_new_with_path(
        &self,
        runner: &str,
        model: Option<&str>,
        path: Option<&std::ffi::OsStr>,
    ) -> Result<(crate::board::chat_agents::ChatAgent, Channel)> {
        self.require_user("start a chat agent")?;
        Self::chat_at(
            &mut self.open_board()?,
            runner,
            model,
            path,
            &self.repo_root,
        )
    }
    pub fn dm_new_at(
        &self,
        runner: &str,
        model: Option<&str>,
        dir: &Path,
    ) -> Result<(crate::board::chat_agents::ChatAgent, Channel)> {
        self.require_user("start a chat agent")?;
        Self::chat_at(
            &mut self.open_board()?,
            runner,
            model,
            std::env::var_os("PATH").as_deref(),
            dir,
        )
    }
    pub fn chat_at(
        board: &mut Board,
        runner: &str,
        model: Option<&str>,
        path: Option<&std::ffi::OsStr>,
        dir: &Path,
    ) -> Result<(crate::board::chat_agents::ChatAgent, Channel)> {
        use crate::board::chat_agents::{CHAT_HARNESSES, chat_harness_label};
        let runner = runner.trim();
        if chat_harness_label(runner).is_none() {
            let known: Vec<&str> = CHAT_HARNESSES.iter().map(|(r, _)| *r).collect();
            bail!(
                "unknown chat harness `{runner}`; choose one of {}",
                known.join(", ")
            );
        }
        if crate::doctor::runners::find_on_path(runner, path).is_none() {
            bail!("`{runner}` is not on PATH");
        }
        let model = model.map(str::trim).filter(|m| !m.is_empty());
        board.create_chat_at(runner, model, Some(dir))
    }

    /// Archives the user's chat with `peer` (`ab dm archive`, ADR 027 §4). Idempotent. A running
    /// chat-agent turn is cancelled by the supervisor's next tick.
    pub fn dm_archive(&self, peer: &str) -> Result<crate::board::chat_agents::ArchiveOutcome> {
        self.require_user("archive a chat")?;
        let peer = peer.trim().trim_start_matches('@');
        let mut board = self.open_board()?;
        let peer = crate::board::instances::recipient(board.conn(), peer)?;
        board.archive_dm(&peer)
    }

    pub fn channel_list(&self, all: bool) -> Result<Vec<serde_json::Value>> {
        let board = self.open_board()?;
        let active: std::collections::HashSet<_> = board
            .list_builds(false)?
            .into_iter()
            .filter(|b| !matches!(b.status.as_str(), "merged" | "aborted"))
            .map(|b| b.id)
            .collect();
        let mut channels = board.list_channels()?;
        channels.sort_by_key(|c| {
            (
                match c.kind.as_str() {
                    "repo" => 0,
                    "custom" => 1,
                    "dm" => 3,
                    _ => 2,
                },
                ["general", "intake", "merges", "escalations"]
                    .iter()
                    .position(|n| *n == c.id)
                    .unwrap_or(4),
                c.id.clone(),
            )
        });
        let mut out = Vec::new();
        for c in channels {
            if c.kind == "dm" {
                // DMs carry their `peer` and no `responder`; read-only ones are history only.
                let enabled =
                    c.peer.is_some() && self.dm_channel_state(&board, &c)? == DmPeerState::Active;
                if !enabled && !all {
                    continue;
                }
                let mut value = serde_json::to_value(&c).expect("channel serialization");
                value["description"] = serde_json::Value::Null;
                value["enabled"] = serde_json::json!(enabled);
                value["archived"] = serde_json::json!(!enabled);
                out.push(value);
                continue;
            }
            let config = self.config.channels.get(&c.id);
            let enabled = c.kind != "custom" || config.is_some_and(|c| c.enabled);
            if (c.kind == "custom" && !enabled && !all)
                || (c.kind == "build" && !c.build_id.as_ref().is_some_and(|id| active.contains(id)))
            {
                continue;
            }
            let mut value = serde_json::to_value(&c).expect("channel serialization");
            value["description"] = serde_json::json!(config.and_then(|c| c.description.as_ref()));
            value["responder"] = serde_json::json!(config.and_then(|c| c.responder.as_ref()));
            value["enabled"] = serde_json::json!(enabled);
            value["archived"] = serde_json::json!(!enabled);
            out.push(value);
        }
        Ok(out)
    }

    pub fn msg_post(
        &self,
        channel: &str,
        body: &str,
        thread_id: Option<i64>,
        attachments: &[Attachment],
    ) -> Result<Message> {
        let mut board = self.open_board()?;
        // Legacy harnesses use role-only specialist labels for attribution in
        // general chat. This does not authorize actions or private messages.
        let legacy_chat = self.config.roster.is_none()
            && self.turn_id.is_none()
            && self.interactive_holder.is_none()
            && channel.trim_start_matches('#') == "general"
            && self.actor.split_once(':').is_some_and(|(role, suffix)| {
                self.managed_role.as_deref() == Some(role)
                    && skills::is_valid_specialist(role)
                    && !suffix.is_empty()
                    && !suffix.contains(':')
            });
        if !legacy_chat {
            self.check_message_identity()?;
        }
        let channel = &crate::board::coordination::channel_id(board.conn(), channel)?;
        self.require_writable_channel(&board, channel)?;
        let responder = self.config.active_channel_responder(channel);
        let reactive_names = self.config.enabled_reactive_names();
        board.post_message_with_options(
            channel,
            thread_id,
            &self.actor,
            body,
            attachments,
            crate::board::PostOptions {
                custom_responder: responder,
                enabled_custom_reactive_roles: &reactive_names,
                author_turn: self.turn_id.as_deref(),
                ..Default::default()
            },
        )
    }

    fn require_writable_channel(&self, board: &Board, channel: &str) -> Result<()> {
        let ch = board.get_channel(channel)?;
        if let Some(ch) = ch.as_ref().filter(|c| c.kind == "dm") {
            // ADR 025 §4: a DM is read-only once its peer is no longer DM-able or (ADR 027 §4)
            // once it is archived.
            let peer = ch.peer.as_deref().unwrap_or_default();
            if let DmPeerState::ReadOnly(reason) = self.dm_channel_state(board, ch)? {
                bail!(
                    "DM with {peer} is read-only ({reason}); history is kept in #{}",
                    ch.id
                );
            }
            return Ok(());
        }
        if ch.is_some_and(|c| c.kind == "custom")
            && !self
                .config
                .channels
                .get(channel.trim().trim_start_matches('#'))
                .is_some_and(|c| c.enabled)
        {
            bail!("channel {channel} is disabled or archived; history is read-only");
        }
        Ok(())
    }

    pub fn msg_read(
        &self,
        channel: &str,
        thread_id: Option<i64>,
        since_id: Option<i64>,
        limit: i64,
    ) -> Result<Vec<Message>> {
        let board = self.open_board()?;
        match since_id {
            // Cursor pagination: ascending forward from `since_id`.
            Some(_) => board.read_messages(Some(channel), thread_id, since_id, limit),
            // No cursor: the newest `limit` messages, ascending (oldest dropped).
            None => board.read_recent_messages(Some(channel), thread_id, limit),
        }
    }

    pub fn msg_pin_summary(&self, channel: &str, summary: &str) -> Result<()> {
        let mut board = self.open_board()?;
        let channel = &crate::board::coordination::channel_id(board.conn(), channel)?;
        let ch = board.get_channel(channel)?;
        self.check_message_identity()?;
        if let Some(b) = board.build_for_channel(channel)? {
            self.require_owner(&b.slug, true)?;
        } else if self.config.roster.is_some() && ch.as_ref().is_some_and(|c| c.kind != "dm") {
            self.check_briefing(channel.trim_start_matches('#'))?;
        } else if let Some(ch) = ch.as_ref().filter(|c| c.kind == "dm") {
            // ADR 025 §5: only the user and the peer may pin a DM (checked before the generic
            // gate, so a reactive-role peer can pin its own DM).
            let peer = ch.peer.as_deref().unwrap_or_default();
            if self.actor != "user"
                && crate::board::instances::canonical(board.conn(), &self.actor)?
                    != crate::board::instances::canonical(board.conn(), peer)?
            {
                bail!(
                    "permission denied: only `user` and `{peer}` may pin #{}",
                    ch.id
                );
            }
        } else if !board
            .instance(&self.actor)?
            .is_some_and(|i| i.kind == "reactive" && i.lifecycle == "active")
            || self
                .config
                .active_channel_responder(channel)
                .map(|r| crate::board::instances::canonical(board.conn(), r))
                .transpose()?
                .as_deref()
                != Some(&crate::board::instances::canonical(
                    board.conn(),
                    &self.actor,
                )?)
        {
            self.require_lead_or_director_or_user("pin a channel summary")?;
        }
        self.require_writable_channel(&board, channel)?;
        board.set_pinned_summary(channel, summary)
    }

    // --- Director Briefing (`#general` pinned summary) ---

    pub fn with_briefing_channel(mut self, channel: &str) -> Self {
        self.briefing_channel = channel.trim_start_matches('#').to_owned();
        self
    }

    fn check_briefing(&self, channel: &str) -> Result<()> {
        if channel == "general" && self.config.roster.is_none() {
            return Ok(());
        }
        let responder = if channel == "general" {
            self.config.intake_responder.as_deref()
        } else {
            self.config.active_channel_responder(channel)
        };
        anyhow::ensure!(
            channel == "general" || responder.is_some(),
            "no responder for #{channel}"
        );
        if self.actor != "user" || self.managed() {
            anyhow::ensure!(
                responder.map(|name| self.config.stored_role(name)) == Some(self.actor.as_str())
                    && self.has_capability("briefing"),
                "permission denied: not the briefing responder"
            )
        }
        Ok(())
    }

    pub fn briefing_show(&self) -> Result<BriefingResponse> {
        self.check_briefing(&self.briefing_channel)?;
        let board = self.open_board()?;
        let briefing = board
            .get_channel(&self.briefing_channel)?
            .and_then(|c| c.pinned_summary)
            .filter(|s| !s.trim().is_empty());
        Ok(BriefingResponse {
            channel: self.briefing_channel.clone(),
            briefing,
        })
    }

    pub fn briefing_set(&self, text: Option<&str>) -> Result<BriefingResponse> {
        self.check_briefing(&self.briefing_channel)?;
        self.require_capability("briefing", "update the Director briefing", false)?;
        let mut board = self.open_board()?;
        let normalized = text
            .map(|s| s.trim_end_matches(['\r', '\n']))
            .filter(|s| !s.trim().is_empty());
        match normalized {
            Some(body) => {
                board.set_pinned_summary(&self.briefing_channel, body)?;
                Ok(BriefingResponse {
                    channel: self.briefing_channel.clone(),
                    briefing: Some(body.to_string()),
                })
            }
            None => {
                board.clear_pinned_summary(&self.briefing_channel)?;
                Ok(BriefingResponse {
                    channel: self.briefing_channel.clone(),
                    briefing: None,
                })
            }
        }
    }

    pub fn briefing_set_from_file(&self, path: &Path) -> Result<BriefingResponse> {
        self.check_briefing(&self.briefing_channel)?;
        self.require_capability("briefing", "update the Director briefing", false)?;
        let contents = fs::read_to_string(path)
            .with_context(|| format!("failed to read briefing file {}", path.display()))?;
        self.briefing_set(Some(&contents))
    }

    pub fn briefing_set_from_reader<R: std::io::Read>(
        &self,
        mut reader: R,
    ) -> Result<BriefingResponse> {
        self.check_briefing(&self.briefing_channel)?;
        self.require_capability("briefing", "update the Director briefing", false)?;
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
        self.spawn_specialist_opts(
            role,
            &SpawnOptions {
                prompt,
                thread_id,
                build: slug,
                change: None,
                dir: None,
                force,
                fresh,
                runner_override: None,
            },
        )
    }

    /// [`Self::spawn_specialist_with`] plus a per-spawn runner request (ADR 009 amendment).
    ///
    /// The request is validated first (same `RunnerSpec` rules as `ab runner override`), then the
    /// build is resolved, then the override authority gate runs (Director / User, or `lead:<slug>`
    /// on its own build only) before any spawn-related write. A continuation inherits the
    /// interrupted job's request only when no override flag is passed; any flag replaces it.
    pub fn spawn_specialist_opts(
        &self,
        role: &str,
        opts: &SpawnOptions<'_>,
    ) -> Result<SpecialistJob> {
        self.require_capability("spawn", "spawn a specialist", true)?;
        if self.config.roster.is_none()
            && !skills::is_valid_specialist(role)
            && self.config.custom_specialist(role).is_none()
        {
            bail!(
                "invalid specialist role `{role}`; expected one of: {}",
                skills::SPECIALIST_ROLES.join(", ")
            );
        }
        if let Some(o) = &opts.runner_override {
            o.validate()?;
        }
        let (prompt, thread_id, force, fresh) =
            (opts.prompt, opts.thread_id, opts.force, opts.fresh);
        let resolved = self.resolve_build_slug(opts.build)?;
        if let Some(rs) = &self.config.roster {
            let specialist = rs
                .get(role)
                .filter(|r| r.kind == config::roster::Kind::Specialist)
                .with_context(|| format!("invalid specialist role `{role}`"))?;
            anyhow::ensure!(specialist.instantiable, "specialist is not instantiable");
        }
        let mut board = self.open_board()?;
        let build = board
            .get_build_by_slug(&resolved)?
            .with_context(|| format!("build not found: {resolved}"))?;
        if opts.runner_override.is_some() {
            self.require_spawn_override_authority(&build)?;
        }
        if !self.legacy_specialist_grant("spawn") {
            self.require_owner(&resolved, true)?;
        }
        let declared = self.config.roster.as_ref().and_then(|rs| rs.get(role));
        if declared.is_some()
            && let Some(turn) = &self.turn_id
        {
            anyhow::ensure!(!board.conn().prepare("SELECT 1 FROM turn_bindings WHERE turn_id=? AND NOT EXISTS(SELECT 1 FROM json_each(grants) WHERE value IN ('spawn','*'))")?.exists([turn])?,"permission denied: spawn grant required");
        }
        let write_access = if let Some(r) = declared {
            r.write_access
        } else if let Some(custom) = self.config.custom_specialist(role) {
            skills::load_custom_skill(&self.layout, role, custom)?;
            custom.write_access.unwrap_or(false)
        } else {
            skills::specialist_requires_write_access(role)
        };
        let change = crate::board::specialists::select(board.conn(), &build.id, opts.change)?;
        let cid = change.as_ref().map(|c| c.id.as_str());
        let selection = crate::board::specialists::Selection {
            name: opts.change,
            dir: opts.dir,
            grants: declared.map(|r| r.allow.as_slice()),
            expected: Some(cid),
        };
        let latest = board.latest_selected_job(&build.id, role, cid)?;
        let mut override_note = String::new();
        let (job, note) = match latest.filter(|l| l.status == "interrupted") {
            Some(prev) => {
                let assignment = prompt.unwrap_or(prev.prompt.as_str()).to_string();
                let thread = thread_id.or(prev.thread_id);
                // Any override flag replaces the predecessor's whole request (never merges).
                let request = match &opts.runner_override {
                    Some(o) => Some(o.clone()),
                    None => prev.spawn_override.clone(),
                };
                if let Some(prev_o) = &prev.spawn_override
                    && request.as_ref() != Some(prev_o)
                {
                    override_note = format!(", replacing previous override {}", prev_o.describe());
                }
                let (mode, note) = if fresh {
                    (RetryMode::FreshContinuation, String::new())
                } else {
                    match self.specialist_resume_precheck(
                        &board,
                        &build,
                        role,
                        &prev,
                        request.as_ref(),
                    )? {
                        Ok(()) => (RetryMode::Resume, String::new()),
                        Err(reason) => (
                            RetryMode::FreshContinuation,
                            format!(" (not resumable: {reason})"),
                        ),
                    }
                };
                // Config changes affect new roots. The lineage keeps its original
                // admission class through manual and automatic retries.
                let job = board.enqueue_selected(
                    &build.id,
                    role,
                    thread,
                    &assignment,
                    prev.write_access,
                    force,
                    Some((&prev.id, mode)),
                    prompt.is_some(),
                    request.as_ref(),
                    selection,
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
                let job = board.enqueue_selected(
                    &build.id,
                    role,
                    thread_id,
                    prompt,
                    write_access,
                    force,
                    None,
                    false,
                    opts.runner_override.as_ref(),
                    selection,
                )?;
                (job, String::new())
            }
        };
        if let Some(o) = &job.spawn_override {
            override_note = format!(" with override {}{override_note}", o.describe());
        }
        let ch = board.build_channel(&build)?;
        let _ = board.post_message_with_options(
            &ch,
            job.thread_id,
            &self.actor,
            &format!(
                "Queued specialist `{role}` ({}){note}{override_note}. Instance `{}`, Build `{}`, change `{}`. ",
                job.id,job.instance_id,job.build_id,job.change_id.as_deref().unwrap_or("none")
            ),
            &[],
            PostOptions {
                suppress_lead_wake: true,
                ..PostOptions::default()
            },
        );
        Ok(job)
    }

    /// Per-spawn override authority (ADR 009 amendment): Director / User anywhere; a Lead only on
    /// its own build. Runs after build resolution and before any spawn-related write.
    fn require_spawn_override_authority(&self, build: &Build) -> Result<()> {
        if self.human() || self.legacy_director() || self.has_capability("spawn") {
            return Ok(());
        }
        if let Some(slug) = self.actor.strip_prefix("lead:") {
            if slug == build.slug
                && self.open_board()?.instance(&self.actor)?.is_some_and(|i| {
                    i.kind == "lead"
                        && i.lifecycle == "active"
                        && i.build_id.as_ref() == Some(&build.id)
                })
            {
                return Ok(());
            }
            bail!(
                "permission denied: `{}` may only override specialists on its own build (requested build `{}`)",
                self.actor,
                build.slug
            );
        }
        bail!(
            "permission denied: `{}` is not authorized to override a specialist's runner",
            self.actor
        );
    }

    /// Active per-spawn jobs as `ab runner list` / status entries. A running job reports its
    /// launch-captured facts; a queued job (or a running one whose turn row is not visible yet)
    /// reports a side-effect-free preview of what it would resolve to now.
    fn job_runner_overrides(
        &self,
        board: &Board,
        build_id: Option<&str>,
    ) -> Result<Vec<JobRunnerOverride>> {
        let mut out = Vec::new();
        for a in board.list_active_spawn_overrides(build_id)? {
            let Some(requested) = a.job.spawn_override.clone() else {
                continue;
            };
            let effective = match a.turn.as_ref().filter(|_| a.job.status == "running") {
                Some(turn) => EffectiveFacts::from_turn(turn),
                None => {
                    let target = RunnerTarget::build(&a.job.role, &a.build.id, Some(&requested));
                    EffectiveFacts::from_preview(&board.preview_effective_runner(
                        &target,
                        &self.config.resolve_role(&a.job.role),
                    )?)
                }
            };
            out.push(JobRunnerOverride {
                build: a.build.slug.clone(),
                build_id: a.build.id.clone(),
                role: a.job.role.clone(),
                job_id: a.job.id.clone(),
                status: a.job.status.clone(),
                requested,
                effective,
            });
        }
        Ok(out)
    }

    /// Resume pre-check for continuing `prev` (linked turn, eligibility against the current
    /// effective runner/model with the successor's per-spawn request folded in, worktree, chain
    /// depth and config).
    fn specialist_resume_precheck(
        &self,
        board: &crate::board::Board,
        build: &crate::board::Build,
        role: &str,
        prev: &SpecialistJob,
        spawn: Option<&PartialRunnerOverride>,
    ) -> Result<std::result::Result<(), String>> {
        let Some(turn_id) = prev.turn_id.as_deref() else {
            return Ok(Err("no linked turn".into()));
        };
        let Some(turn) = board.get_turn_run(turn_id)? else {
            return Ok(Err("linked turn is missing".into()));
        };
        // ADR 009: the effective runner/model (Board overrides included), as dispatch rechecks.
        let runner = board
            .preview_effective_runner(
                &RunnerTarget::build(role, &build.id, spawn),
                &self.config.resolve_role(role),
            )?
            .runner;
        let ctx = crate::board::lifecycle::ResumeContext {
            runner: runner.runner.clone(),
            model: runner.model.clone(),
            adapter_supports_resume: crate::runner::adapter_supports_resume(&runner),
            workdir_exists: board.job_home(&prev.id)?.is_dir(),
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
        let mut board = self.open_board()?;
        self.check_message_identity()?;
        let target_actor = crate::board::instances::delivery(
            board.conn(),
            target.unwrap_or(&self.actor).trim_start_matches('@'),
        )?;
        anyhow::ensure!(
            self.human()
                || target_actor == crate::board::instances::canonical(board.conn(), &self.actor)?,
            "permission denied: agents may only set their own timers"
        );
        let ch = match channel {
            Some(c) => normalize_channel_id(c),
            None => {
                let build_slug = target_actor
                    .strip_prefix("lead:")
                    .or(self.build_context.as_deref());
                match build_slug {
                    Some(slug) => {
                        let build = board
                            .get_build_by_slug(slug)?
                            .with_context(|| format!("build not found: {slug}"))?;
                        board.build_channel(&build)?
                    }
                    None => "general".to_string(),
                }
            }
        };
        board.set_timer(&target_actor, &ch, note, delay_seconds)
    }

    /// Lists timers (`ab timer list`). `target`: `all` = every target; `X` (a leading `@` is
    /// stripped) = that actor; `None` = every target for `user`, otherwise the caller's own actor.
    pub fn timer_list(
        &self,
        status: Option<&str>,
        target: Option<&str>,
    ) -> Result<Vec<TimerEntry>> {
        let target_filter = timer_list_target(&self.actor, target);
        let board = self.open_board()?;
        let target_filter = target_filter
            .map(|t| crate::board::instances::recipient(board.conn(), &t))
            .transpose()?;
        board.list_timer_entries(status, target_filter.as_deref())
    }

    /// Cancels a pending timer (`ab timer cancel`). Returns `false` for an unknown, fired, or
    /// already-cancelled timer; refuses the timer backing the active Director fallback hold.
    pub fn timer_cancel(&self, id: &str) -> Result<bool> {
        self.check_message_identity()?;
        let mut board = self.open_board()?;
        let owner = (!self.human())
            .then(|| crate::board::instances::canonical(board.conn(), &self.actor))
            .transpose()?;
        match board.cancel_timer_for(id, owner.as_deref())? {
            TimerCancel::Cancelled => Ok(true),
            TimerCancel::NotPending => Ok(false),
            TimerCancel::FallbackHold => bail!(
                "timer {id} is the Director fallback-hold cooldown; cancelling it would drop the \
                 scheduled recovery wake at retry_at (the hold lease still expires on its own). \
                 Lift the hold with `ab runner clear director` instead."
            ),
        }
    }

    // --- Display timezone (#1599, board.md §2 `board_settings`) ---

    /// Seeds the display timezone from the host when unset (`ab up` / `ab ui` boot). Never
    /// overwrites a stored value; no role gate.
    pub fn seed_display_timezone(&self) -> Result<()> {
        let zone = crate::timezone::detect_host_zone();
        let mut board = self.open_board()?;
        board
            .seed_setting(crate::timezone::DISPLAY_TIMEZONE_KEY, &zone)
            .context("failed to seed the display timezone")?;
        Ok(())
    }

    /// `ab timezone`: the effective display zone (any actor, read-only).
    pub fn timezone_show(&self) -> Result<TimezoneResponse> {
        let board = self.open_board()?;
        let dt = board.display_timezone()?;
        Ok(TimezoneResponse::new(&dt, chrono::Utc::now()))
    }

    /// `ab timezone set <zone>`: Director / User only. Validates before any write and stores the
    /// canonical IANA name.
    pub fn timezone_set(&self, zone: &str) -> Result<TimezoneResponse> {
        self.require_capability("timezone", "set the display timezone", false)?;
        let tz = crate::timezone::parse_zone(zone)?;
        let mut board = self.open_board()?;
        board.set_setting(
            crate::timezone::DISPLAY_TIMEZONE_KEY,
            tz.name(),
            &self.actor,
        )?;
        let dt = board.display_timezone()?;
        Ok(TimezoneResponse::new(&dt, chrono::Utc::now()))
    }

    // --- Runner overrides (ADR 009) ---

    #[allow(clippy::too_many_arguments)]
    pub fn runner_override(
        &self,
        scope: &str,
        runner: &str,
        model: Option<&str>,
        args: &[String],
        ttl: &str,
        reason: Option<&str>,
    ) -> Result<SetOverrideOutcome> {
        self.require_capability("runners", "set runner overrides", false)?;
        let mut board = self.open_board()?;
        let name = self.recovery_scope(&board, scope)?;
        let scope = name.as_str();
        self.check_peer(scope)?;
        if self.config.custom_role(scope).is_none() {
            validate_override_scope(scope)?;
        }
        validate_runner_spec(runner)?;
        if let Some(m) = model
            && m.trim().is_empty()
        {
            bail!("--model must not be empty");
        }
        let ttl_seconds = parse_required_override_ttl(ttl)?;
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

    /// `ab runner override --build <slug> <scope> [--runner] [--model] [--arg]...` (ADR 009
    /// amendment): a partial override for one build. `director` is not a build scope.
    #[allow(clippy::too_many_arguments)]
    pub fn runner_build_override(
        &self,
        build: &str,
        scope: &str,
        runner: Option<&str>,
        model: Option<&str>,
        args: &[String],
        ttl: Option<&str>,
        reason: Option<&str>,
    ) -> Result<SetBuildOverrideOutcome> {
        self.require_capability("runners", "set runner overrides", false)?;
        self.require_owner(build, false)?;
        if self.config.custom_specialist(scope).is_none() {
            validate_build_override_scope(scope)?;
        }
        let partial = PartialRunnerOverride::from_flags(runner, model, args)
            .context("a per-build override needs at least one of --runner, --model or --arg")?;
        partial.validate()?;
        let ttl_seconds = parse_override_ttl(ttl)?;
        let mut board = self.open_board()?;
        let b = board
            .get_build_by_slug(build)?
            .with_context(|| format!("build not found: {build}"))?;
        if matches!(b.status.as_str(), "merged" | "aborted") {
            bail!(
                "build `{}` is {}; per-build runner overrides need an active build",
                b.slug,
                b.status
            );
        }
        board.set_build_runner_override_config(
            &NewBuildRunnerOverride {
                build_id: b.id,
                scope: scope.to_string(),
                partial,
                ttl_seconds,
                reason: reason.unwrap_or("").trim().to_string(),
            },
            &self.actor,
            &self.config,
        )
    }

    /// `ab runner clear [--build <slug>] <scope>|--all`. Bare `--all` clears every repo-wide and
    /// per-build row in one transaction; `--build <slug> --all` clears only that build's rows and
    /// never lifts the Director fallback hold.
    pub fn runner_clear(
        &self,
        scope: Option<&str>,
        all: bool,
        build: Option<&str>,
    ) -> Result<ClearOverrideOutcome> {
        self.require_capability("runners", "clear runner overrides", false)?;
        let mut board = self.open_board()?;
        let translated = match (build, scope) {
            (None, Some(sc)) => Some(self.recovery_scope(&board, sc)?),
            _ => None,
        };
        let scope = translated.as_deref().or(scope);
        if let Some(slug) = build {
            self.require_owner(slug, false)?
        } else if all {
            anyhow::ensure!(
                self.human() || self.legacy_director(),
                "permission denied: global clear"
            )
        } else if let Some(sc) = scope {
            self.check_peer(sc)?
        }
        let build_id = match build {
            Some(slug) => Some(
                board
                    .get_build_by_slug(slug)?
                    .with_context(|| format!("build not found: {slug}"))?
                    .id,
            ),
            None => None,
        };
        if let Some(sc) = scope {
            if let Some(id) = build_id.as_deref() {
                if self.config.custom_specialist(sc).is_none()
                    && !board
                        .list_build_runner_overrides(Some(id), true)?
                        .iter()
                        .any(|r| r.scope == sc)
                {
                    validate_build_override_scope(sc)?;
                }
            } else if self.config.custom_role(sc).is_none()
                && !board
                    .list_runner_overrides(true)?
                    .iter()
                    .any(|r| r.scope == sc)
            {
                validate_override_scope(sc)?;
            }
        }
        let target = match (build_id, scope, all) {
            (Some(build_id), _, true) => ClearOverrides::BuildAll { build_id },
            (Some(build_id), Some(sc), false) => ClearOverrides::BuildScopes {
                build_id,
                scopes: vec![sc.to_string()],
            },
            (None, _, true) => ClearOverrides::All,
            (None, Some(sc), false) => ClearOverrides::Scopes(vec![sc.to_string()]),
            (_, None, false) => bail!("pass a scope or --all"),
        };
        board.clear_runner_overrides(&target, &self.actor)
    }

    /// `ab runner list [--build <slug>]`: repo-wide rows (always: they apply to every build), then
    /// per-build rows, then active per-spawn jobs (both limited to `--build` when given).
    pub fn runner_list(&self, build: Option<&str>) -> Result<Vec<RunnerListEntry>> {
        self.require_capability("runners", "list runner overrides", false)?;
        let board = self.open_board()?;
        let build_id = match build {
            Some(slug) => Some(
                board
                    .get_build_by_slug(slug)?
                    .with_context(|| format!("build not found: {slug}"))?
                    .id,
            ),
            None => None,
        };
        let mut out: Vec<RunnerListEntry> = board
            .list_runner_overrides(false)?
            .into_iter()
            .map(RunnerListEntry::Repo)
            .collect();
        out.extend(
            board
                .list_build_runner_overrides(build_id.as_deref(), false)?
                .into_iter()
                .map(RunnerListEntry::Build),
        );
        out.extend(
            self.job_runner_overrides(&board, build_id.as_deref())?
                .into_iter()
                .map(RunnerListEntry::Job),
        );
        Ok(out)
    }

    // --- Verify ---

    pub fn verify_build(&self, slug: Option<&str>) -> Result<VerifyReceipt> {
        self.verify_build_in(slug, None)
    }

    /// The absolute path of a receipt's verify log. `receipt.log_path` stays relative to the
    /// artifacts directory (board.md); this is what humans and agents in any cwd can open.
    pub fn verify_log_file(&self, receipt: &VerifyReceipt) -> PathBuf {
        let joined = verify::log_file(&config::state_dir(&self.repo_root), &receipt.log_path);
        std::path::absolute(&joined).unwrap_or(joined)
    }

    /// [`Self::verify_build`]; when no slug resolves from `slug`, `AB_BUILD` or the actor, a
    /// `cwd` inside a non-finished build's worktree (or a subdirectory of it) names the build.
    pub fn verify_build_in(&self, slug: Option<&str>, cwd: Option<&Path>) -> Result<VerifyReceipt> {
        Ok(self.verify_selected(slug, cwd, None, None)?.receipt)
    }

    // --- Merge ---

    pub fn merge_approve(
        &self,
        slug: &str,
        waive_verify: Option<&str>,
        allow_active_children: bool,
    ) -> Result<MergeApproveResponse> {
        self.merge_approve_with_hooks(slug, waive_verify, allow_active_children, None)
    }

    /// [`Service::merge_approve`] with test-only finalization fault injection.
    #[doc(hidden)]
    pub fn merge_approve_with_hooks(
        &self,
        slug: &str,
        waive_verify: Option<&str>,
        allow_active_children: bool,
        hooks: Option<crate::finalize::FinalizeHooks>,
    ) -> Result<MergeApproveResponse> {
        let opts = MergeApproveOptions {
            waive_verify: waive_verify.map(ToString::to_string),
            allow_active_children,
            ..MergeApproveOptions::default()
        };
        self.merge_approve_inner(slug, &opts, hooks)
    }

    /// `ab merge approve` with the forge flags (`--local`, `--method`, `--auto`).
    pub fn merge_approve_with(
        &self,
        slug: &str,
        opts: &MergeApproveOptions,
    ) -> Result<MergeApproveResponse> {
        self.merge_approve_inner(slug, opts, None)
    }

    fn merge_approve_inner(
        &self,
        slug: &str,
        opts: &MergeApproveOptions,
        hooks: Option<crate::finalize::FinalizeHooks>,
    ) -> Result<MergeApproveResponse> {
        let waive_verify = opts.waive_verify.as_deref();
        let allow_active_children = opts.allow_active_children;
        self.require_landing_authority(slug, "approve and execute a merge")?;
        let mut board = self.open_board()?;
        let build = board
            .get_build_by_slug(slug)?
            .with_context(|| format!("build not found: {slug}"))?;
        let change = self.selected_change(&board, &build)?;
        let build = change.project(build);
        if build.status == "merged" || change.landing_state == "merged" {
            // A4: a retry of an approval whose finalization is still owed resumes it.
            let journal = Board::journal_for(board.conn(), &change.id)?;
            let automatic = build.status == "merged"
                && build.completion_mode == "automatic"
                && build.change_count == 1;
            // Pre-journal automatic history has no approval or SHA to return.
            anyhow::ensure!(automatic || journal.is_some(), "missing landing journal");
            if let Some(j) = &journal
                && !j.is_complete()
            {
                anyhow::ensure!(automatic, "incomplete change journal");
                let gate = crate::finalize::CliGate;
                let mut ctx = crate::finalize::FinalizeCtx::cli(&gate);
                ctx.hooks = hooks;
                let mut outcome = crate::finalize::run_finalization(
                    &mut board,
                    self.finalize_env(),
                    &build.slug,
                    &ctx,
                )?;
                if let crate::finalize::RunStatus::InProgressElsewhere { claimant } =
                    &outcome.status
                {
                    bail!(
                        "finalization of `{}` is in progress (claimant {claimant})",
                        build.slug
                    );
                }
                outcome.resumed = true;
                let target = change.target_branch.clone();
                let path = match j.source_kind() {
                    Some(crate::board::finalize::FinalizeSource::LocalMerge) => "local",
                    _ => "forge",
                };
                let mut res = self.merge_response_from_outcome(outcome, &target, None, path);
                res.outcome = "already_merged".to_string();
                return Ok(res);
            }
            // Already merged and finalized: a successful no-op (no posts, lease or
            // finalization), matching `ab merge complete` (forge.md §5.2).
            let path = match journal.as_ref().and_then(|j| j.source_kind()) {
                Some(crate::board::finalize::FinalizeSource::LocalMerge) => "local",
                None if build.pr_number.is_none() => "local",
                _ => "forge",
            };
            let out = crate::finalize::already_finalized_outcome(build, journal);
            return Ok(self.merge_response_from_outcome(out, &change.target_branch, None, path));
        }
        if build.status == "aborted" {
            bail!("cannot merge `{}`: build is aborted", build.slug);
        }
        crate::board::coordination::no_pending(board.conn(), &build.id)?;
        // Preflight active-children guard runs before worktree/receipt checks so parents
        // with stale verify receipts still report the actionable active-children error first.
        let holder = format!("landing:{}:{}", build.id, uuid::Uuid::new_v4());
        let target = change.target_lease(board.conn())?;
        let lease =
            LandingLease::take(&board, target.clone(), &holder, FORGE_MERGE_LEASE_TTL_SECS)?
                .with_context(|| {
                    format!("merge lock `{target}` is currently held by another merge in progress")
                })?;
        let _source = LandingLease::take(
            &board,
            crate::board::changes::source_fence(&change.repository_id, &change.branch),
            &holder,
            FORGE_MERGE_LEASE_TTL_SECS,
        )?
        .context("merge already in progress")?;
        self.require_landing_authority(slug, "approve and execute a merge")?;
        crate::board::coordination::no_pending(board.conn(), &build.id)?;
        change.current(board.conn())?;
        Self::refuse_held_turns(&board, &build)?;
        let parent_build = board.bound_parent(&change)?;
        if let Some(p) = &parent_build {
            Self::refuse_held_turns(&board, p)?;
        }
        let active_children = change.consumers(board.conn())?;
        if !active_children.is_empty() && !allow_active_children {
            let listing = active_children.join(", ");
            bail!(
                "refusing to merge `{}`: {} active child build(s) still target `{}`: {}. Wait for them to merge or abort, or pass `--allow-active-children` to override.",
                build.slug,
                active_children.len(),
                change.branch.as_str(),
                listing
            );
        }

        let (head_sha, receipt_id) =
            verification::merge_evidence(&board, &build, &change, waive_verify)?;
        let approval = crate::board::finalize::ApprovalContext {
            receipt_id: receipt_id.clone(),
            waived_reason: waive_verify.map(ToString::to_string),
            waived_by: waive_verify.map(|_| self.actor.clone()),
            allow_active_children: (allow_active_children && !active_children.is_empty()).then(
                || crate::board::finalize::AllowActiveChildren {
                    actor: self.actor.clone(),
                    remaining: active_children,
                },
            ),
        };

        let forge_path = self.config.forge.is_enabled() && !opts.local && build.has_pr();
        let mut path_warnings = Vec::new();
        if !forge_path && !opts.local && (opts.method.is_some() || opts.auto) {
            path_warnings.push("`--method/--auto` ignored: local merge path".to_string());
        }
        if forge_path {
            if build.change_count > 1 || build.completion_mode == "explicit" {
                let got = self
                    .forge_merge_client()?
                    .pr_get(&ab_forge_protocol::PrGetParams {
                        branch: Some(change.branch.clone()),
                        pr_number: change.pr_number.map(u64::try_from).transpose()?,
                        pr_url: change.pr_url.clone(),
                        include_merge_status: false,
                    })?;
                let pr = got.pr.context("linked PR not found")?;
                anyhow::ensure!(
                    pr.head_sha == head_sha,
                    "remote head differs from approved revision"
                );
                change.validate_pr(&pr)?;
                change.current(board.conn())?;
                self.require_landing_authority(slug, "approve and execute a merge")?;
            }
            return self.merge_via_forge(
                &mut board, &build, &change, &head_sha, approval, opts, hooks, lease,
            );
        }

        let mut writers = Vec::new();
        #[cfg(unix)]
        let mut _parent_lock = None;
        if let Some(parent) = &parent_build {
            let c = crate::board::changes::by_id(
                board.conn(),
                change
                    .integration_change_id
                    .as_deref()
                    .context("missing parent")?,
            )?;
            let pin = crate::board::assignments::Pin::resolve(Path::new(&c.worktree_path))?;
            let key = pin.resource();
            let compat = !self.profile_tracker() && parent.change_count == 1;
            let legacy = format!("worktree-write:{}", parent.slug);
            let busy = format!(
                "parent build `{}` worktree write lease (`{}`) is currently held",
                parent.slug,
                if compat { &legacy } else { &key }
            );
            if compat {
                writers
                    .push(LandingLease::take(&board, legacy, &holder, 300)?.context(busy.clone())?);
            }
            #[cfg(unix)]
            {
                use crate::worktree_lock::{WorktreeLock, describe_holder};
                let context = compat.then_some((self.repo_root.as_path(), parent.slug.as_str()));
                let lock =
                    WorktreeLock::parent(&board, &pin, context, &holder)?.with_context(|| {
                        let description = describe_holder(
                            WorktreeLock::parent_diag(&board, &key, context).as_ref(),
                        );
                        format!("{busy}: its worktree lock is held by {description}")
                    })?;
                lock.mark_in_process(git::LOCAL_MERGE_HOLDER);
                _parent_lock = Some(lock);
            }
            writers.push(
                LandingLease::take(&board, key, &holder, 300)?
                    .context("parent worktree write lease held")?,
            );
            c.check_live(board.conn())?;
            crate::board::coordination::no_pending(board.conn(), &parent.id)?;
        }
        let commit_msg = format!(
            "Merge build {} ({})",
            build.slug,
            build.ticket_id.as_deref().unwrap_or("untracked")
        );

        #[cfg(unix)]
        let merge_lock = _parent_lock.as_ref();
        #[cfg(not(unix))]
        let merge_lock = None;
        let merge_result = git::merge_approved(
            &self.repo_root,
            change.target_branch.as_str(),
            change.branch.as_str(),
            &head_sha,
            &commit_msg,
            merge_lock,
            // Lazy: only a target checked out nowhere (Case 3) needs a temporary worktree, and
            // a resolution error flows through `merge_result` so every lease is released below.
            &|| self.build_worktrees_root(),
        );

        let merged_sha = match merge_result {
            Ok(sha) => sha,
            Err(err) => {
                if err
                    .downcast_ref::<git::DirtyTargetWorktreeError>()
                    .is_some()
                {
                    // The caller reports a dirty target itself; nothing to post.
                } else if err.downcast_ref::<git::TempMergeWorktreeError>().is_some() {
                    // An environment fault on this host, not a branch problem: report the cause
                    // without asking the Lead to rebase, and wake nobody (the caller already gets
                    // the error synchronously). Mentions are suppressed so an `@` in a host path
                    // cannot wake anyone either.
                    let _ = board.post_message_with_options(
                        "merges",
                        None,
                        "system",
                        &format!(
                            "Merge of `{}` into `{}` failed: {}. This is an environment problem on the host running `ab merge approve`, not a branch problem: fix it and retry the merge; no rebase is needed.",
                            build.slug, change.target_branch.as_str(), err
                        ),
                        &[],
                        PostOptions {build_id:Some(&build.id),
                            suppress_lead_wake: true,
                            suppress_director_wake: true,
                            suppress_mentions: true,
                            ..PostOptions::default()
                        },
                    );
                } else {
                    let _ = board.post_message_with_options(
                        "merges",
                        None,
                        "system",
                        &format!(
                            "Merge of `{}` into `{}` failed: {}. @lead:{} please rebase and re-verify.",
                            build.slug, change.target_branch.as_str(), err, build.slug
                        ),
                        &[],PostOptions{build_id:Some(&build.id),..Default::default()},
                    );
                }
                return Err(err);
            }
        };

        let request = crate::finalize::FinalizeRequest {
            source: crate::board::finalize::FinalizeSource::LocalMerge,
            actor: self.actor.clone(),
            summary: "Merged into target branch".to_string(),
            shas: crate::finalize::FinalizeShas {
                merged_sha: Some(merged_sha.clone()),
                sha_kind: crate::board::finalize::ShaKind::LocalMergeCommit,
                approved_sha: Some(head_sha.clone()),
            },
            pr_backed: false,
            pr_number: None,
            merged_by: None,
            approval,
        };
        let gate = crate::finalize::CliGate;
        let mut ctx = crate::finalize::FinalizeCtx::cli(&gate);
        ctx.hooks = hooks;
        let outcome = match crate::finalize::finalize_change(
            &mut board,
            self.finalize_env(),
            &build.slug,
            &change,
            &request,
            &ctx,
            None,
        ) {
            Ok(crate::board::forge::Guarded::Done(o)) => o,
            Ok(crate::board::forge::Guarded::Fenced) => unreachable!("unguarded finalization"),
            Err(err) => {
                return Err(err);
            }
        };

        let mut res = self.merge_response_from_outcome(
            outcome,
            change.target_branch.as_str(),
            Some(merged_sha),
            "local",
        );
        res.warnings.extend(path_warnings);
        Ok(res)
    }

    /// The forge path of `ab merge approve` (forge.md §4): `pr.merge` at the verified HEAD,
    /// then finalize (`merged`/`already_merged`) or record the queued approval (`queued`).
    #[allow(clippy::too_many_arguments)]
    fn merge_via_forge(
        &self,
        board: &mut Board,
        build: &Build,
        change: &crate::board::Change,
        head_sha: &str,
        approval: crate::board::finalize::ApprovalContext,
        opts: &MergeApproveOptions,
        hooks: Option<crate::finalize::FinalizeHooks>,
        lease: LandingLease,
    ) -> Result<MergeApproveResponse> {
        use ab_forge_protocol::{PrMergeParams, PrMergeStatus};
        let gh = &self.config.forge.github;
        let method = opts
            .method
            .clone()
            .or_else(|| (gh.merge_method != "auto").then(|| gh.merge_method.clone()));
        let params = PrMergeParams {
            pr_number: build.pr_number.and_then(|n| u64::try_from(n).ok()),
            pr_url: build.pr_url.clone(),
            head_sha: head_sha.to_string(),
            expected_head_branch: Some(change.branch.clone()),
            expected_base_branch: Some(change.target_branch.clone()),
            method,
            auto_merge: Some(opts.auto || gh.auto_merge),
            delete_branch: Some(gh.delete_branch_on_merge),
        };
        // The PR this request names, captured from the same snapshot as `params`: the queued
        // record is refused as stale if the build is relinked while `pr.merge` is in flight.
        let requested = crate::board::forge::PrIdentity::of(build);
        let pr_label = requested.label();
        let (res, merge_timeout) = match self.forge_merge_client() {
            Ok(client) => (client.merge_checked(&params), client.merge_timeout()),
            Err(err) => (Err(err), crate::forge::client::PR_MERGE_RPC_TIMEOUT),
        };
        let res = match res {
            Ok(r) => r,
            Err(err) => {
                return Err(forge_merge_failure(
                    build,
                    head_sha,
                    &pr_label,
                    merge_timeout,
                    err,
                ));
            }
        };
        self.require_landing_authority(&build.slug, "approve and execute a merge")?;
        match res.status {
            PrMergeStatus::Unknown => {
                // Fail closed: only an explicit `merged` / `already_merged` confirms a landing.

                bail!(
                    "forge adapter returned an unrecognized or missing `pr.merge` status for `{}` ({pr_label}); the merge was NOT confirmed and the build was left active. Check the PR on the forge, then use `ab merge complete {}` once it has landed.",
                    build.slug,
                    build.slug
                );
            }
            PrMergeStatus::Queued => {
                use crate::board::forge::{ForgePost, QueuedMergeOutcome, QueuedMergeRequest};
                let sha7 = crate::forge::short_sha(head_sha, 7);
                let notice = format!(
                    "{pr_label} for `{}` queued for merge (auto-merge/merge queue) at `{sha7}`; finalization runs when the forge reports the merge.",
                    build.slug,
                );
                let notice = if build.change_count > 1 {
                    format!(
                        "{notice} Change {} targets {}.",
                        crate::forge::ForgeText(&change.name),
                        crate::forge::ForgeText(&change.target_branch)
                    )
                } else {
                    notice
                };
                let quiet = PostOptions {
                    suppress_lead_wake: true,
                    ..PostOptions::default()
                };
                let mut notices = vec![ForgePost {
                    channel: "merges".to_string(),
                    body: notice.clone(),
                    options: quiet,
                }];
                // The forge has already queued the merge: a missing (or unreadable) build
                // channel must not skip recording the queued approval or releasing the lease.
                let mut channel_warning = None;
                match board.channel_for_build(&build.id) {
                    Ok(Some(channel)) => notices.push(ForgePost {
                        channel,
                        body: notice,
                        options: quiet,
                    }),
                    Ok(None) => {}
                    Err(err) => {
                        channel_warning = Some(format!(
                            "could not resolve the build channel for `{}`; the queued notice was posted to #merges only: {err:#}",
                            build.slug
                        ));
                    }
                }
                let recorded = board.queue_change(
                    &QueuedMergeRequest {
                        build_id: &build.id,
                        actor: &self.actor,
                        head_sha,
                        approval: &approval,
                        requested: &requested,
                        notices: &notices,
                    },
                    build.pr_head_sha.as_deref(),
                    Some(change),
                );

                let mut warnings: Vec<String> = res
                    .diagnostics
                    .iter()
                    .map(|d| crate::forge::neutralize_mentions(d))
                    .collect();
                warnings.extend(channel_warning);
                let updated = match recorded? {
                    QueuedMergeOutcome::Recorded(b) => b,
                    QueuedMergeOutcome::AlreadyQueued(b) => {
                        warnings.push(format!(
                            "`{}` was already queued for merge at `{sha7}` ({pr_label}); no new notice posted",
                            build.slug
                        ));
                        b
                    }
                    QueuedMergeOutcome::Stale { current } => {
                        let msg = format!(
                            "forge queued {pr_label} for `{slug}` at `{sha7}`, but the build was relinked to {} while `pr.merge` was in flight; the approval was NOT recorded and the stage is unchanged. If {pr_label} should not auto-merge, disable auto-merge on the forge; then re-run `ab merge approve {slug}` for the currently linked PR.",
                            current.label(),
                            slug = build.slug,
                        );
                        // Best-effort and separate from any marker: the CLI error below is the
                        // authoritative report. Routing follows the usual actor-based rules.
                        let _ = board.post_message_with_options(
                            "merges",
                            None,
                            &self.actor,
                            &msg,
                            &[],
                            PostOptions::default(),
                        );
                        if let Ok(ch) = board.build_channel(build) {
                            let _ = board.post_message_with_options(
                                &ch,
                                None,
                                &self.actor,
                                &msg,
                                &[],
                                quiet,
                            );
                        }
                        bail!(msg);
                    }
                };
                Ok(MergeApproveResponse {
                    build: updated,
                    merged_sha: None,
                    target_branch: change.target_branch.clone(),
                    receipt_id: approval.receipt_id,
                    waived_reason: approval.waived_reason,
                    parent_build_slug: None,
                    parent_verify_invalidated: false,
                    parent_update_error: None,
                    cleanup_deferred: false,
                    resumed: false,
                    path: "forge".to_string(),
                    outcome: "queued".to_string(),
                    pr_number: build.pr_number,
                    merged_sha_kind: None,
                    warnings,
                })
            }
            PrMergeStatus::Merged | PrMergeStatus::AlreadyMerged => {
                let shas = crate::finalize::FinalizeShas::from_pr_merge(
                    res.merge_commit_sha.clone(),
                    head_sha,
                );
                let request = crate::finalize::FinalizeRequest {
                    source: crate::board::finalize::FinalizeSource::ForgeMerge,
                    actor: self.actor.clone(),
                    summary: "Merged into target branch via the forge".to_string(),
                    shas,
                    pr_backed: true,
                    pr_number: build.pr_number,
                    merged_by: None,
                    approval,
                };
                let gate = crate::finalize::CliGate;
                let mut ctx = crate::finalize::FinalizeCtx::cli(&gate);
                ctx.hooks = hooks;
                let out = crate::finalize::finalize_change(
                    board,
                    self.finalize_env(),
                    &build.slug,
                    change,
                    &request,
                    &ctx,
                    Some(lease),
                );

                let outcome = match out? {
                    crate::board::forge::Guarded::Done(o) => o,
                    crate::board::forge::Guarded::Fenced => unreachable!("unguarded finalization"),
                };
                let mut resp = self.merge_response_from_outcome(
                    outcome,
                    change.target_branch.as_str(),
                    None,
                    "forge",
                );
                if res.status == PrMergeStatus::AlreadyMerged {
                    resp.outcome = "already_merged".to_string();
                }
                resp.warnings.extend(
                    res.diagnostics
                        .iter()
                        .map(|d| crate::forge::neutralize_mentions(d)),
                );
                Ok(resp)
            }
        }
    }

    /// `ab merge complete [--force]`: finalize a build whose PR already landed upstream (offline
    /// recovery when the Supervisor missed `event.pr_merged`), or resume an incomplete journal.
    pub fn merge_complete(&self, slug: &str, force: bool) -> Result<MergeCompleteResponse> {
        self.merge_complete_with_hooks(slug, force, None)
    }

    #[doc(hidden)]
    pub fn merge_complete_with_hooks(
        &self,
        slug: &str,
        force: bool,
        hooks: Option<crate::finalize::FinalizeHooks>,
    ) -> Result<MergeCompleteResponse> {
        use crate::board::finalize::{FinalizeSource, ShaKind};
        self.require_landing_authority(slug, "complete a merge")?;
        let mut board = self.open_board()?;
        let build = board
            .get_build_by_slug(slug)?
            .with_context(|| format!("build not found: {slug}"))?;
        let change = self.selected_change(&board, &build)?;
        let build = change.project(build);
        if change.landing_state == "merged" {
            let journal = Board::journal_for(board.conn(), &change.id)?;
            let automatic = build.status == "merged"
                && build.completion_mode == "automatic"
                && build.change_count == 1;
            anyhow::ensure!(
                automatic || journal.as_ref().is_some_and(|j| j.is_complete()),
                "missing or incomplete landing journal"
            );
            if journal.as_ref().is_none_or(|j| j.is_complete()) {
                return self.merge_complete_response(
                    crate::finalize::already_finalized_outcome(build, journal),
                    false,
                );
            }
        }
        if build.status == "aborted" {
            bail!(
                "cannot complete merge of `{}`: build is aborted",
                build.slug
            );
        }
        let gate = crate::finalize::CliGate;
        let mut ctx = crate::finalize::FinalizeCtx::cli(&gate);
        ctx.hooks = hooks;
        if build.status == "merged" {
            let was_incomplete = board
                .get_build_finalization(&build.id)?
                .is_some_and(|j| !j.is_complete());
            let mut out = crate::finalize::run_finalization(
                &mut board,
                self.finalize_env(),
                &build.slug,
                &ctx,
            )?;
            out.already_finalized = !was_incomplete;
            return self.merge_complete_response(out, was_incomplete);
        }
        crate::board::coordination::no_pending(board.conn(), &build.id)?;
        let holder = format!("landing:{}:{}", build.id, uuid::Uuid::new_v4());
        let target = change.target_lease(board.conn())?;
        let lease =
            LandingLease::take(&board, target.clone(), &holder, FORGE_MERGE_LEASE_TTL_SECS)?
                .with_context(|| {
                    format!("merge lock `{target}` is currently held by another merge in progress")
                })?;
        change.current(board.conn())?;
        // A12: completion records an existing landing. Held turns defer cleanup and
        // parent sync in the executor, even when the landing was forced.
        change.check_destination(board.conn(), true)?;
        let mut pr_number = build.pr_number;
        let shas = if force {
            crate::finalize::FinalizeShas {
                merged_sha: None,
                sha_kind: ShaKind::Forced,
                approved_sha: None,
            }
        } else {
            if !self.config.forge.is_enabled() {
                bail!("no forge configured; pass `--force` to finalize manually");
            }
            let params = ab_forge_protocol::PrGetParams {
                include_merge_status: false,
                pr_number: build.pr_number.and_then(|n| u64::try_from(n).ok()),
                pr_url: build.pr_url.clone(),
                branch: build.branch.clone(),
            };
            let got = crate::forge::client::ForgeAdapterClient::for_config(
                &self.repo_root,
                &self.config,
            )?
            .pr_get(&params)?;
            let Some(pr) = got.pr else {
                bail!(
                    "no pull request found for `{}` (branch `{}`); pass `--force` to finalize manually",
                    build.slug,
                    build.branch.as_deref().unwrap_or("—")
                );
            };
            let state = pr.state.as_board_state().unwrap_or("unknown");
            if !(pr.merged || state == "merged") {
                bail!(
                    "PR #{} is `{}`, not merged",
                    pr.number,
                    crate::forge::ForgeText(state)
                );
            }
            change.validate_pr(&pr)?;
            pr_number = Some(i64::try_from(pr.number)?);
            crate::finalize::FinalizeShas::from_pr(&pr, build.head_sha.as_deref())
        };
        self.require_landing_authority(slug, "complete a merge")?;
        let request = crate::finalize::FinalizeRequest {
            source: FinalizeSource::MergeComplete,
            actor: self.actor.clone(),
            summary: "Merged into target branch (completed after upstream landing)".to_string(),
            shas,
            pr_backed: build.has_pr() || !force,
            pr_number,
            merged_by: None,
            approval: Default::default(),
        };
        let out = crate::finalize::finalize_change(
            &mut board,
            self.finalize_env(),
            &build.slug,
            &change,
            &request,
            &ctx,
            Some(lease),
        )?;
        let out = match out {
            crate::board::forge::Guarded::Done(o) => o,
            crate::board::forge::Guarded::Fenced => unreachable!("unguarded finalization"),
        };
        let resumed = out.resumed;
        self.merge_complete_response(out, resumed)
    }

    fn merge_complete_response(
        &self,
        out: crate::finalize::FinalizeOutcome,
        resumed: bool,
    ) -> Result<MergeCompleteResponse> {
        if let crate::finalize::RunStatus::InProgressElsewhere { claimant } = &out.status {
            bail!(
                "finalization of `{}` is in progress (claimant {claimant})",
                out.build.slug
            );
        }
        Ok(MergeCompleteResponse {
            parent_build_slug: out.parent_build_slug,
            parent_verify_invalidated: out.parent_verify_invalidated,
            already_finalized: out.already_finalized,
            resumed,
            finalization_complete: out.finalization_complete,
            merged_sha: out.journal.as_ref().and_then(|j| j.merged_sha.clone()),
            merged_sha_kind: out.journal.as_ref().map(|j| j.sha_kind.clone()),
            cleanup_deferred: matches!(
                out.cleanup,
                Some(crate::finalize::CleanupReport::Deferred { .. })
            ),
            build: out.build,
            warnings: out.warnings,
        })
    }

    /// A12 held-turn guard: refuses a merge while the build, or the active parent whose
    /// worktree the landing writes or syncs, has an unreconciled orphaned turn.
    pub(crate) fn refuse_held_turns(board: &Board, build: &Build) -> Result<()> {
        let b = build;
        if let Some(t) = board
            .held_turns(crate::board::lifecycle::HoldScope::Build(&b.id))?
            .into_iter()
            .next()
        {
            bail!(
                "unreconciled orphaned turn {} ({}) on `{}`; see #escalations or run `ab build reconcile`",
                t.id,
                t.actor,
                b.slug
            );
        }
        Ok(())
    }

    pub(crate) fn finalize_env(&self) -> crate::finalize::FinalizeEnv<'_> {
        crate::finalize::FinalizeEnv {
            repo_root: &self.repo_root,
            config: &self.config,
        }
    }

    /// Renders a `MergeApproveResponse` from a finalization outcome (durable journal facts).
    fn merge_response_from_outcome(
        &self,
        outcome: crate::finalize::FinalizeOutcome,
        target_branch: &str,
        fallback_sha: Option<String>,
        path: &str,
    ) -> MergeApproveResponse {
        let approval = outcome
            .journal
            .as_ref()
            .map(|j| j.approval.clone())
            .unwrap_or_default();
        let merged_sha = outcome
            .journal
            .as_ref()
            .and_then(|j| j.merged_sha.clone())
            .or(fallback_sha);
        let merged_sha_kind = outcome.journal.as_ref().map(|j| j.sha_kind.clone());
        let pr_number = outcome
            .journal
            .as_ref()
            .and_then(|j| j.pr_number)
            .or(outcome.build.pr_number);
        let cleanup_deferred = matches!(
            outcome.cleanup,
            Some(crate::finalize::CleanupReport::Deferred { .. })
        );
        MergeApproveResponse {
            build: outcome.build,
            merged_sha,
            target_branch: target_branch.to_string(),
            receipt_id: approval.receipt_id,
            waived_reason: approval.waived_reason,
            parent_build_slug: outcome.parent_build_slug,
            parent_verify_invalidated: outcome.parent_verify_invalidated,
            parent_update_error: outcome.parent_update_error,
            cleanup_deferred,
            resumed: outcome.resumed,
            path: path.to_string(),
            outcome: if outcome.already_finalized || outcome.resumed {
                "already_merged".to_string()
            } else {
                "merged".to_string()
            },
            pr_number,
            merged_sha_kind,
            warnings: outcome.warnings,
        }
    }
}

/// Maps a failed forge `pr.merge` call to the `ab merge approve` error (forge.md §5.2). The
/// caller has already released the merge lease.
///
/// Order: a timeout of the `pr.merge` RPC itself (either phase) means the merge *may have
/// landed*, so it is refused without the `--local` fallback; then the definitive adapter refusals
/// (sha mismatch, not mergeable); everything else (including an `initialize` timeout, where
/// `pr.merge` was never sent) gets the generic forge-outage context.
fn forge_merge_failure(
    build: &Build,
    head_sha: &str,
    pr_label: &str,
    merge_timeout: Duration,
    err: anyhow::Error,
) -> anyhow::Error {
    if err
        .downcast_ref::<crate::adapter_host::RpcTimedOut>()
        .is_some_and(|t| t.method == ab_forge_protocol::METHOD_PR_MERGE)
    {
        return anyhow!(
            "forge `pr.merge` for `{slug}` ({pr_label}) did not return a confirmed result within {secs}s; the merge may have landed on the forge. This attempt did not finalize the build or change its stage (a concurrent `event.pr_merged` may already have). If the PR merged, `event.pr_merged` finalizes the build automatically while `ab up` runs, or run `ab merge complete {slug}` (it confirms via `pr.get`). Re-running `ab merge approve {slug}` is also safe (the adapter reports `already_merged`). Do not land this build locally until you have confirmed on the forge that the PR did not merge. ({err:#})",
            slug = build.slug,
            secs = merge_timeout.as_secs_f64(),
        );
    }
    if let Some(rpc) = err.downcast_ref::<crate::forge::ForgeRpcError>() {
        if rpc.is_sha_mismatch() {
            return anyhow!(
                "refusing to merge `{}`: {pr_label} {} does not match verified HEAD {}. Push the verified commit (`git push --force-with-lease origin {}` from the build worktree) or pull remote changes and re-run `ab verify`. Adapter: {}",
                build.slug,
                sha_mismatch_head(rpc.remote_head_sha(), build.pr_head_sha.as_deref()),
                crate::forge::short_sha(head_sha, 7),
                build.branch.as_deref().unwrap_or("—"),
                crate::forge::ForgeText(&crate::git::bounded::bound_chars(&rpc.message, 300))
            );
        }
        if rpc.is_not_mergeable() {
            return anyhow!(
                "refusing to merge `{}`: {pr_label} is not mergeable: {}; fix conflicts/checks or wait for reviews",
                build.slug,
                crate::forge::ForgeText(&rpc.message)
            );
        }
    }
    err.context(format!(
        "forge merge of `{}` failed; use `ab merge approve {} --local` to land locally during a forge outage",
        build.slug, build.slug
    ))
}

/// `head <sha7>` for a `sha_mismatch` refusal (forge.md §5.2): the adapter's
/// `data.remote_head_sha`, else the cached last-observed PR head, else `head unknown`. Only
/// ASCII-hex values of 7..=64 chars are trusted, so adapter text is never sliced or echoed.
fn sha_mismatch_head(remote: Option<&str>, cached: Option<&str>) -> String {
    let valid = |s: &&str| (7..=64).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_hexdigit());
    if let Some(r) = remote.filter(valid) {
        format!("head {}", crate::forge::short_sha(r, 7))
    } else if let Some(c) = cached.filter(valid) {
        format!("head {} (last observed)", crate::forge::short_sha(c, 7))
    } else {
        "head unknown".to_string()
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

/// Channel-id prefixes a build slug may never take (ADR 028): `dm-` (chats, ADR 025) and
/// `build-` (legacy build channels).
fn has_reserved_channel_prefix(s: &str) -> bool {
    s.starts_with("dm-") || s.starts_with("build-")
}

/// Why `candidate` cannot be a new build slug, or `None` when it is free. A build's channel is
/// named by its slug (ADR 028), so slugs share one namespace with every channel: repo channels,
/// `[channels.*]` entries (enabled or not), existing builds, and any existing channel row.
fn slug_conflict(
    board: &Board,
    channels: &std::collections::BTreeMap<String, crate::config::ChannelConfig>,
    candidate: &str,
) -> Result<Option<String>> {
    if REPO_CHANNELS.contains(&candidate) {
        return Ok(Some(format!("reserved repo channel #{candidate}")));
    }
    if channels.contains_key(candidate) {
        return Ok(Some(format!("configured channel [channels.{candidate}]")));
    }
    if board.get_build_by_slug(candidate)?.is_some() {
        return Ok(Some(format!("build `{candidate}` already exists")));
    }
    if let Some(ch) = board.get_channel(candidate)? {
        return Ok(Some(format!(
            "existing channel #{candidate} (kind {})",
            ch.kind
        )));
    }
    Ok(None)
}

/// One implicit slug candidate from `base` plus `suffix` (`""` or `-N`), capped at 40 chars.
/// A candidate that would start with `dm-` or `build-` gets a `b-` prefix first (ADR 028 §3);
/// the prefix goes on before truncation so it survives it.
fn shape_slug_candidate(base: &str, suffix: &str) -> String {
    let shape = |prefix: &str| {
        let max_prefix = 40usize.saturating_sub(suffix.len());
        let p = prefix[..prefix.len().min(max_prefix)].trim_end_matches('-');
        if p.is_empty() {
            format!("b{suffix}")
        } else {
            format!("{p}{suffix}")
        }
    };
    let plain = shape(base);
    if has_reserved_channel_prefix(&plain) {
        shape(&format!("b-{base}"))
    } else {
        plain
    }
}

#[cfg(test)]
fn resolve_unique_implicit_slug(
    board: &Board,
    channels: &std::collections::BTreeMap<String, crate::config::ChannelConfig>,
    base_slug: &str,
) -> Result<String> {
    let first = shape_slug_candidate(base_slug, "");
    debug_assert!(!has_reserved_channel_prefix(&first));
    if slug_conflict(board, channels, &first)?.is_none() {
        return Ok(first);
    }
    for n in 2usize..=10_000 {
        let candidate = shape_slug_candidate(base_slug, &format!("-{n}"));
        debug_assert!(!has_reserved_channel_prefix(&candidate));
        if slug_conflict(board, channels, &candidate)?.is_none() {
            return Ok(candidate);
        }
    }
    bail!("could not allocate a unique build slug derived from `{base_slug}`");
}

/// Required `--ttl` for a repo-wide `ab runner override` (ADR 009 amendment 2026-12-21):
/// parsed seconds, > 0.
fn parse_required_override_ttl(raw: &str) -> Result<i64> {
    let secs = parse_duration_seconds(raw)?;
    if secs <= 0 {
        bail!("--ttl must be greater than zero (got `{raw}`)");
    }
    Ok(secs)
}

/// Optional `--ttl` for a per-build `ab runner override --build`: `None` = no expiry.
fn parse_override_ttl(ttl: Option<&str>) -> Result<Option<i64>> {
    ttl.map(parse_required_override_ttl).transpose()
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

/// `ab timezone [--json]` output.
#[derive(Debug, Clone, Serialize)]
pub struct TimezoneResponse {
    pub zone: String,
    pub source: crate::timezone::ZoneSource,
    pub set_by: Option<String>,
    pub updated_at: Option<String>,
    /// RFC 3339 UTC (`Z`).
    pub now_utc: String,
    /// RFC 3339 with the zone's offset.
    pub now_local: String,
    /// `±HH:MM`.
    pub utc_offset: String,
    pub abbreviation: String,
}

impl TimezoneResponse {
    pub fn new(dt: &crate::timezone::DisplayTimezone, now: chrono::DateTime<chrono::Utc>) -> Self {
        let now =
            chrono::DateTime::<chrono::Utc>::from_timestamp(now.timestamp(), 0).unwrap_or(now);
        Self {
            zone: dt.tz.name().to_string(),
            source: dt.source,
            set_by: dt.set_by.clone(),
            updated_at: dt.updated_at.clone(),
            now_utc: now.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
            now_local: now
                .with_timezone(&dt.tz)
                .to_rfc3339_opts(chrono::SecondsFormat::Secs, false),
            utc_offset: crate::timezone::utc_offset(dt.tz, now),
            abbreviation: crate::timezone::abbreviation(dt.tz, now),
        }
    }
}

/// Resolves `ab timer list --target` into a Board filter (`None` = every target).
pub fn timer_list_target(actor: &str, target: Option<&str>) -> Option<String> {
    match target.map(str::trim) {
        Some("all") => None,
        Some(t) => Some(t.strip_prefix('@').unwrap_or(t).to_string()),
        None if actor == "user" => None,
        None => Some(actor.to_string()),
    }
}

/// Runs the configured external ticket adapter's `initialize` + `ticket.validate` (read-only) and
/// returns adapter warnings only (no config warnings). For `github` / `command` sources; shared by
/// `ab ticket validate` and `ab doctor`.
pub(crate) fn ticket_adapter_validation(
    repo_root: &std::path::Path,
    config: &Config,
) -> TicketValidateResponse {
    let failed = |err: anyhow::Error| TicketValidateResponse {
        source: config.tickets.source.clone(),
        adapter_name: config.tickets.source.clone(),
        adapter_version: None,
        ok: false,
        errors: vec![format!("{err:#}")],
        warnings: Vec::new(),
    };
    let client = match TicketAdapterClient::for_config(repo_root, config) {
        Ok(c) => c,
        Err(err) => return failed(err),
    };
    match client.validate() {
        Ok((init, val)) => {
            let mut warnings = init.warnings;
            warnings.extend(val.warnings);
            TicketValidateResponse {
                source: config.tickets.source.clone(),
                adapter_name: init.name,
                adapter_version: Some(init.version),
                ok: val.ok && val.errors.is_empty(),
                errors: val.errors,
                warnings,
            }
        }
        Err(err) => failed(err),
    }
}

/// The slug of the non-finished build whose worktree contains `cwd` (the worktree root or any
/// subdirectory of it). `None` when `cwd` cannot be canonicalized or no build matches.
fn build_slug_for_cwd(board: &Board, cwd: &Path) -> Result<Option<String>> {
    let builds = board.list_builds(false)?;
    let mut candidates = Vec::new();
    for b in &builds {
        for c in board.list_changes(&b.id)? {
            if !matches!(c.landing_state.as_str(), "merged" | "aborted") {
                candidates.push((b.slug.as_str(), c.worktree_path));
            }
        }
    }
    Ok(slug_for_cwd(
        candidates.iter().map(|(slug, p)| (*slug, Path::new(p))),
        cwd,
    ))
}

/// [`build_slug_for_cwd`] over `(slug, worktree_path)` pairs. Both sides are canonicalized, so
/// symlinks resolve and `foo` never matches `foo-bar` (component-wise prefix). Worktrees that
/// do not exist are skipped; with nested matches the deepest worktree wins.
fn slug_for_cwd<'a>(
    builds: impl IntoIterator<Item = (&'a str, &'a Path)>,
    cwd: &Path,
) -> Option<String> {
    let cwd = fs::canonicalize(cwd).ok()?;
    let mut matches: Vec<_> = builds
        .into_iter()
        .filter_map(|(slug, wt)| {
            let wt = fs::canonicalize(wt).ok()?;
            cwd.starts_with(&wt)
                .then(|| (wt.components().count(), slug))
        })
        .collect();
    matches.sort_unstable();
    let (depth, slug) = matches.pop()?;
    (!matches.last().is_some_and(|(d, _)| *d == depth)).then(|| slug.to_owned())
}

#[cfg(test)]
mod tests {
    use super::resolve_actor;

    mod slug_for_cwd {
        use super::super::slug_for_cwd;
        use std::fs;
        use std::path::Path;

        #[test]
        fn matches_worktree_root_and_subdirectories_only() {
            let tmp = tempfile::TempDir::new().unwrap();
            let root = tmp.path();
            let wt = root.join("wt");
            let sibling = root.join("wt-other");
            fs::create_dir_all(wt.join("sub/deeper")).unwrap();
            fs::create_dir_all(&sibling).unwrap();
            let builds = [("a", wt.as_path())];

            assert_eq!(slug_for_cwd(builds, &wt).as_deref(), Some("a"));
            assert_eq!(
                slug_for_cwd(builds, &wt.join("sub/deeper")).as_deref(),
                Some("a")
            );
            assert_eq!(slug_for_cwd(builds, root), None);
            assert_eq!(
                slug_for_cwd(builds, &sibling),
                None,
                "prefix is per component"
            );
        }

        #[test]
        fn skips_missing_worktrees_and_missing_cwd_and_prefers_the_deepest() {
            let tmp = tempfile::TempDir::new().unwrap();
            let root = tmp.path();
            let outer = root.join("outer");
            let inner = outer.join("inner");
            fs::create_dir_all(inner.join("sub")).unwrap();
            let gone = root.join("gone");

            let builds: [(&str, &Path); 3] = [
                ("outer", outer.as_path()),
                ("inner", inner.as_path()),
                ("gone", gone.as_path()),
            ];
            assert_eq!(
                slug_for_cwd(builds, &inner.join("sub")).as_deref(),
                Some("inner")
            );
            assert_eq!(slug_for_cwd(builds, &outer).as_deref(), Some("outer"));
            assert_eq!(slug_for_cwd(builds, &gone), None, "cwd that does not exist");
            assert_eq!(slug_for_cwd([("gone", gone.as_path())], root), None);
        }

        #[cfg(unix)]
        #[test]
        fn resolves_symlinked_cwd() {
            let tmp = tempfile::TempDir::new().unwrap();
            let wt = tmp.path().join("wt");
            fs::create_dir_all(&wt).unwrap();
            let link = tmp.path().join("link");
            std::os::unix::fs::symlink(&wt, &link).unwrap();
            assert_eq!(
                slug_for_cwd([("a", wt.as_path())], &link).as_deref(),
                Some("a")
            );
        }
    }

    /// ADR 028: implicit build slugs share one namespace with channels.
    mod slug_allocation {
        use std::collections::BTreeMap;

        use super::super::*;
        use crate::config::ChannelConfig;

        fn board() -> (tempfile::TempDir, Board) {
            let dir = tempfile::TempDir::new().unwrap();
            let board = Board::open_and_init(&dir.path().join("board.db")).unwrap();
            (dir, board)
        }

        fn channels(entries: &[(&str, bool)]) -> BTreeMap<String, ChannelConfig> {
            entries
                .iter()
                .map(|(name, enabled)| {
                    (
                        name.to_string(),
                        ChannelConfig {
                            enabled: *enabled,
                            ..ChannelConfig::default()
                        },
                    )
                })
                .collect()
        }

        fn build(board: &mut Board, slug: &str) {
            board
                .create_build(
                    slug,
                    None,
                    "main",
                    &format!("ab/{slug}"),
                    "/tmp/wt",
                    None,
                    10,
                )
                .unwrap();
        }

        #[test]
        fn shape_slug_candidate_table() {
            let long_dm = format!("dm-{}", "x".repeat(37));
            assert_eq!(long_dm.len(), 40);
            for (base, suffix, want) in [
                ("fix-login", "", "fix-login".to_string()),
                ("fix-login", "-2", "fix-login-2".to_string()),
                ("dm-foo", "", "b-dm-foo".to_string()),
                ("dm-foo", "-2", "b-dm-foo-2".to_string()),
                ("build-foo", "", "b-build-foo".to_string()),
                // Bare `dm` / `build` are free names, but their `-N` successors are guarded.
                ("dm", "", "dm".to_string()),
                ("dm", "-2", "b-dm-2".to_string()),
                ("build", "", "build".to_string()),
                ("build", "-2", "b-build-2".to_string()),
                // `b-` goes on before truncation, so it survives the 40-char cap.
                (long_dm.as_str(), "", format!("b-dm-{}", "x".repeat(35))),
                (long_dm.as_str(), "-2", format!("b-dm-{}-2", "x".repeat(33))),
            ] {
                let got = shape_slug_candidate(base, suffix);
                assert_eq!(got, want, "{base} + {suffix:?}");
                assert!(got.len() <= 40, "{got}");
                assert!(!got.ends_with('-') || suffix.is_empty(), "{got}");
                assert!(!has_reserved_channel_prefix(&got), "{got}");
            }
            // A trailing dash left by truncation is trimmed before the suffix.
            let dashy = format!("{}-abc", "y".repeat(36));
            assert_eq!(
                shape_slug_candidate(&dashy, "-22"),
                format!("{}-22", "y".repeat(36))
            );
        }

        #[test]
        fn implicit_slugs_skip_every_taken_channel_name() {
            let (_dir, mut board) = board();
            let none = BTreeMap::new();
            // Reserved repo channel.
            assert_eq!(
                resolve_unique_implicit_slug(&board, &none, "general").unwrap(),
                "general-2"
            );
            // Configured channels, enabled or not.
            let cfg = channels(&[("feedback", true), ("quiet", false)]);
            for name in ["feedback", "quiet"] {
                assert_eq!(
                    resolve_unique_implicit_slug(&board, &cfg, name).unwrap(),
                    format!("{name}-2")
                );
            }
            // An existing build, and an existing channel row of another kind.
            build(&mut board, "t-1-auth");
            assert_eq!(
                resolve_unique_implicit_slug(&board, &none, "t-1-auth").unwrap(),
                "t-1-auth-2"
            );
            board
                .conn()
                .execute(
                    "INSERT INTO channels (id, kind, created_at) VALUES ('ops', 'custom', ?1)",
                    rusqlite::params![crate::board::now_rfc3339()],
                )
                .unwrap();
            assert_eq!(
                resolve_unique_implicit_slug(&board, &none, "ops").unwrap(),
                "ops-2"
            );
            // A DM id can never be produced: `dm-` slugs get `b-`.
            let dm = board.ensure_dm_channel("director").unwrap();
            assert_eq!(dm, "dm-director");
            assert_eq!(
                resolve_unique_implicit_slug(&board, &none, "dm-director").unwrap(),
                "b-dm-director"
            );
            // A free name is used as is.
            assert_eq!(
                resolve_unique_implicit_slug(&board, &none, "fresh").unwrap(),
                "fresh"
            );
        }

        #[test]
        fn taken_bare_dm_and_build_get_a_guarded_successor() {
            let none = BTreeMap::new();
            for name in ["dm", "build"] {
                // Taken by a configured channel.
                let (_d1, by_config) = board();
                let cfg = channels(&[(name, true)]);
                assert_eq!(
                    resolve_unique_implicit_slug(&by_config, &cfg, name).unwrap(),
                    format!("b-{name}-2")
                );
                // Taken by an earlier build.
                let (_d2, mut by_build) = board();
                build(&mut by_build, name);
                assert_eq!(
                    resolve_unique_implicit_slug(&by_build, &none, name).unwrap(),
                    format!("b-{name}-2")
                );
                // Free: stays bare.
                let (_d3, free) = board();
                assert_eq!(
                    resolve_unique_implicit_slug(&free, &none, name).unwrap(),
                    name
                );
            }
        }

        #[test]
        fn slug_conflict_explains_each_kind_of_clash() {
            let (_dir, mut board) = board();
            build(&mut board, "busy");
            let cfg = channels(&[("feedback", false)]);
            let why = |c: &str| slug_conflict(&board, &cfg, c).unwrap();
            assert_eq!(
                why("merges").as_deref(),
                Some("reserved repo channel #merges")
            );
            assert_eq!(
                why("feedback").as_deref(),
                Some("configured channel [channels.feedback]")
            );
            assert_eq!(why("busy").as_deref(), Some("build `busy` already exists"));
            assert_eq!(why("free"), None);
        }
    }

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

    #[test]
    fn resolve_actor_refuses_external_agent_actors_inside_turn() {
        for actor in ["external", "external:claude"] {
            let err = resolve_actor(Some(actor), Some("trn_1"), None).unwrap_err();
            assert!(
                err.to_string()
                    .contains(&format!("refusing to act as `{actor}`")),
                "{err}"
            );
            assert!(resolve_actor(Some(actor), None, Some("coder")).is_err());
        }
        assert_eq!(
            resolve_actor(Some("external:claude"), None, None).unwrap(),
            "external:claude"
        );
        assert_eq!(
            resolve_actor(Some("externalx"), Some("trn_1"), None).unwrap(),
            "externalx"
        );
    }

    mod msg_post_actor {
        use super::super::{
            EXTERNAL_AGENT_ENV_DETECTORS, normalize_as_actor, resolve_msg_post_actor,
        };
        use std::collections::HashMap;

        fn resolve(as_flag: Option<&str>, vars: &[(&str, &str)]) -> anyhow::Result<String> {
            let map: HashMap<String, String> = vars
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect();
            let env = move |k: &str| map.get(k).cloned();
            resolve_msg_post_actor(as_flag, &env)
        }

        #[test]
        fn generic_detector_value_matrix_and_precedence() {
            let long = "a".repeat(49);
            let max = "A".repeat(48);
            for (raw, want) in [
                ("", "user"),
                ("  ", "user"),
                ("0", "user"),
                (" FaLsE ", "user"),
                ("1", "external"),
                (" TRUE ", "external"),
                ("yes", "external"),
                ("ON", "external"),
                (" AmP ", "external:amp"),
                ("no", "external:no"),
                ("off", "external:off"),
                ("9a._-", "external:9a._-"),
                ("external:amp", "external"),
                ("bad name", "external"),
                ("*bad*", "external"),
                ("a\nb", "external"),
                ("K", "external"),
                (long.as_str(), "external"),
            ] {
                let env = |key: &str| (key == "AI_AGENT").then(|| raw.to_string());
                let detection = super::super::detect_external_agent(&env);
                assert_eq!(
                    resolve(None, &[("AI_AGENT", raw)]).unwrap(),
                    want,
                    "{raw:?}"
                );
                assert_eq!(
                    detection.map(|d| d.harness),
                    (want != "user").then_some("AI_AGENT")
                );
            }
            assert_eq!(
                resolve(None, &[("AI_AGENT", &max)]).unwrap(),
                format!("external:{}", max.to_ascii_lowercase())
            );
            for reserved in crate::skills::ALL_ROLES
                .iter()
                .copied()
                .chain(["system", "user", "external"])
            {
                assert_eq!(
                    resolve(None, &[("AI_AGENT", &reserved.to_ascii_uppercase())]).unwrap(),
                    "external"
                );
            }
            for (var, name) in EXTERNAL_AGENT_ENV_DETECTORS {
                for value in ["1", "0", "false"] {
                    assert_eq!(
                        resolve(None, &[(var, value), ("AI_AGENT", "amp")]).unwrap(),
                        format!("external:{name}")
                    );
                }
                assert_eq!(
                    resolve(None, &[(var, ""), ("AI_AGENT", "amp")]).unwrap(),
                    "external:amp"
                );
            }
            let generic = [("AI_AGENT", "amp")];
            assert_eq!(resolve(Some("user"), &generic).unwrap(), "user");
            assert_eq!(resolve(Some("other"), &generic).unwrap(), "external:other");
            for actor in ["user", "director", "external:My Bot"] {
                assert_eq!(
                    resolve(None, &[("AI_AGENT", "amp"), ("AB_ACTOR", actor)]).unwrap(),
                    actor
                );
            }
            for turn in ["AB_ROLE", "AB_TURN_ID"] {
                assert!(resolve(Some("user"), &[(turn, "x"), ("AI_AGENT", "amp")]).is_err());
                assert!(resolve(None, &[(turn, "x"), ("AI_AGENT", "amp")]).is_err());
                assert_eq!(
                    resolve(
                        None,
                        &[(turn, "x"), ("AI_AGENT", "amp"), ("AB_ACTOR", "coder:x")]
                    )
                    .unwrap(),
                    "coder:x"
                );
            }
        }

        #[test]
        fn detector_table_matches_adr_018_order() {
            assert_eq!(
                EXTERNAL_AGENT_ENV_DETECTORS,
                &[
                    ("ANTIGRAVITY_AGENT", "antigravity"),
                    ("CLAUDECODE", "claude"),
                    ("CLAUDE_CODE_ENTRYPOINT", "claude"),
                    ("CODEX_CI", "codex"),
                    ("CODEX_THREAD_ID", "codex"),
                    ("CODEX_SANDBOX", "codex"),
                    ("OPENCODE", "opencode"),
                    ("CURSOR_AGENT", "cursor"),
                    ("PI_CODING_AGENT", "pi"),
                    ("PI_AGENT", "pi"),
                    ("GEMINI_CLI", "gemini"),
                ]
            );
            assert!(
                !EXTERNAL_AGENT_ENV_DETECTORS
                    .iter()
                    .any(|(var, _)| *var == "TERM_PROGRAM")
            );
        }

        #[test]
        fn inside_turn_refuses_as_and_ignores_detection() {
            let turn = [("AB_TURN_ID", "trn_1"), ("AB_ACTOR", "coder:x")];
            assert!(resolve(Some("claude"), &turn).is_err());
            assert!(
                resolve(
                    Some("user"),
                    &[("AB_ROLE", "coder"), ("AB_ACTOR", "coder:x")]
                )
                .is_err()
            );
            assert_eq!(
                resolve(
                    None,
                    &[
                        ("AB_TURN_ID", "trn_1"),
                        ("AB_ACTOR", "coder:x"),
                        ("CLAUDECODE", "1")
                    ]
                )
                .unwrap(),
                "coder:x"
            );
            // No AB_ACTOR inside a turn: the existing `user` refusal, not detection.
            let err = resolve(None, &[("AB_ROLE", "coder"), ("CLAUDECODE", "1")]).unwrap_err();
            assert!(
                err.to_string().contains("refusing to act as `user`"),
                "{err}"
            );
            assert!(resolve(None, &[("AB_TURN_ID", "trn_1"), ("AB_ACTOR", "external:x")]).is_err());
            assert!(resolve(None, &[("AB_ROLE", "coder"), ("AB_ACTOR", "external")]).is_err());
        }

        #[test]
        fn as_flag_beats_ab_actor_and_detection() {
            assert_eq!(
                resolve(Some("user"), &[("CLAUDECODE", "1")]).unwrap(),
                "user"
            );
            assert_eq!(
                resolve(Some("claude"), &[("AB_ACTOR", "director")]).unwrap(),
                "external:claude"
            );
        }

        #[test]
        fn as_flag_normalizes_values() {
            for (raw, want) in [
                ("claude", "external:claude"),
                ("external:Claude", "external:claude"),
                ("External:Claude", "external:claude"),
                ("external", "external"),
                ("EXTERNAL", "external"),
                ("User", "user"),
                ("user", "user"),
                ("research-bot", "external:research-bot"),
                ("K", "external:k"),
            ] {
                assert_eq!(normalize_as_actor(raw).unwrap(), want, "--as {raw}");
                assert_eq!(resolve(Some(raw), &[]).unwrap(), want, "--as {raw}");
            }
        }

        #[test]
        fn as_flag_rejects_reserved_and_invalid_values() {
            let mut bad: Vec<&str> = crate::skills::ALL_ROLES.to_vec();
            bad.extend([
                "system",
                "DIRECTOR",
                "Lead",
                "lead:x",
                "coder:x",
                "external:",
                "external:a b",
                "external:.x",
                "a:b",
                "",
                " ",
                "bad name",
                // U+212A KELVIN SIGN folds to ASCII `k` under Unicode rules; it must be refused.
                "\u{212A}",
                "external:\u{212A}",
                "external:\u{212A}laude",
                "u\u{017F}er",
                "é",
            ]);
            for raw in bad {
                assert!(
                    normalize_as_actor(raw).is_err(),
                    "--as {raw:?} should be rejected"
                );
                assert!(
                    resolve(Some(raw), &[]).is_err(),
                    "--as {raw:?} should be rejected"
                );
            }
        }

        #[test]
        fn ab_actor_is_verbatim_outside_turns() {
            assert_eq!(
                resolve(None, &[("AB_ACTOR", "director"), ("CLAUDECODE", "1")]).unwrap(),
                "director"
            );
            assert_eq!(
                resolve(None, &[("AB_ACTOR", "user"), ("CLAUDECODE", "1")]).unwrap(),
                "user"
            );
            assert_eq!(
                resolve(None, &[("AB_ACTOR", "external:My Bot")]).unwrap(),
                "external:My Bot"
            );
        }

        #[test]
        fn detection_order_and_mapping() {
            assert_eq!(
                resolve(None, &[("ANTIGRAVITY_AGENT", "1"), ("CLAUDECODE", "1")]).unwrap(),
                "external:antigravity"
            );
            assert_eq!(resolve(None, &[("CLAUDECODE", "")]).unwrap(), "user");
            assert_eq!(
                resolve(
                    None,
                    &[("CLAUDECODE", ""), ("CLAUDE_CODE_ENTRYPOINT", "sdk-cli")]
                )
                .unwrap(),
                "external:claude"
            );
            for (var, name) in EXTERNAL_AGENT_ENV_DETECTORS {
                assert_eq!(
                    resolve(None, &[(var, "1")]).unwrap(),
                    format!("external:{name}"),
                    "{var}"
                );
            }
            assert_eq!(
                resolve(None, &[("TERM_PROGRAM", "vscode")]).unwrap(),
                "user"
            );
            assert_eq!(resolve(None, &[]).unwrap(), "user");
            assert_eq!(resolve(None, &[("AB_ACTOR", "")]).unwrap(), "user");
        }
    }

    mod forge_merge_failure {
        use super::super::{Build, forge_merge_failure};
        use crate::adapter_host::{RpcTimedOut, RpcTimeoutPhase};
        use crate::forge::ForgeRpcError;
        use anyhow::anyhow;
        use std::time::Duration;

        fn build() -> Build {
            Build {
                repository_id: None,
                completion_mode: "automatic".into(),
                change_count: 1,
                project_lead_instance_id: "director".into(),
                id: "b1".into(),
                slug: "feat".into(),
                ticket_id: None,
                target_branch: Some("main".into()),
                branch: Some("ab/feat".into()),
                worktree_path: Some("/wt".into()),
                status: "active".into(),
                stage: "verifying".into(),
                summary: String::new(),
                head_sha: None,
                verify_receipt_id: None,
                verify_sha: None,
                verify_status: Some("passed".into()),
                blocked_reason: None,
                turns_used: 0,
                turns_budget: 0,
                merge_approved_by: None,
                merge_approved_sha: None,
                merge_approved_at: None,
                pr_url: None,
                pr_number: Some(42),
                pr_state: None,
                pr_head_sha: None,
                created_at: String::new(),
                updated_at: String::new(),
            }
        }

        fn map(err: anyhow::Error) -> String {
            format!(
                "{:#}",
                forge_merge_failure(
                    &build(),
                    "0123456789abcdef",
                    "PR #42",
                    Duration::from_secs(420),
                    err
                )
            )
        }

        #[test]
        fn pr_merge_timeout_maps_to_may_have_landed_for_both_phases() {
            for phase in [RpcTimeoutPhase::Write, RpcTimeoutPhase::Response] {
                let bare = || anyhow::Error::new(RpcTimedOut::new("pr.merge", phase, "timed out"));
                for err in [bare(), bare().context("x")] {
                    let text = map(err);
                    assert!(text.contains("may have landed"), "{phase:?}: {text}");
                    assert!(text.contains("within 420s"), "{phase:?}: {text}");
                    assert!(text.contains("ab merge complete feat"), "{phase:?}: {text}");
                    assert!(
                        text.contains("This attempt did not finalize"),
                        "{phase:?}: {text}"
                    );
                    assert!(text.contains("timed out"), "{phase:?}: {text}");
                    assert!(!text.contains("--local"), "{phase:?}: {text}");
                    assert!(!text.contains("forge outage"), "{phase:?}: {text}");
                }
            }
        }

        #[test]
        fn non_merge_timeout_keeps_generic_forge_outage_context() {
            for err in [
                anyhow::Error::new(RpcTimedOut::new(
                    "initialize",
                    RpcTimeoutPhase::Response,
                    "timed out waiting",
                )),
                anyhow!("adapter exited"),
            ] {
                let text = map(err);
                assert!(!text.contains("may have landed"), "{text}");
                assert!(
                    text.contains(
                        "use `ab merge approve feat --local` to land locally during a forge outage"
                    ),
                    "{text}"
                );
            }
            let mismatch = ForgeRpcError {
                adapter: "fake".into(),
                code: ab_forge_protocol::ERR_SHA_MISMATCH,
                message: "head moved".into(),
                data: Some(serde_json::json!({"remote_head_sha": "abcdef0123456"})),
            };
            let text = map(mismatch.into());
            assert!(
                text.starts_with("refusing to merge `feat`: PR #42 head abcdef0 does not match verified HEAD 0123456"),
                "{text}"
            );
            assert!(!text.contains("forge outage"), "{text}");
        }
    }

    /// ADR 019: wake-only inbox/wait for external agents, `--ack` exactness and permissions.
    mod external_wait {
        use super::super::{Service, WaitResponse};
        use crate::board::Board;
        use std::time::{Duration, Instant};
        use tempfile::TempDir;

        fn repo() -> TempDir {
            let dir = TempDir::new().unwrap();
            Service::for_repo(dir.path().to_path_buf(), "user".into(), None)
                .unwrap()
                .open_board()
                .unwrap();
            dir
        }

        fn svc(dir: &TempDir, actor: &str) -> Service {
            Service::for_repo(dir.path().to_path_buf(), actor.into(), None).unwrap()
        }

        #[test]
        fn managed_user_label_has_no_human_authority() {
            let dir = repo();
            let mut caller = svc(&dir, "user");
            caller.managed_role = Some("director".into());
            caller.turn_id = Some("stale".into());
            assert!(caller.runner_clear(None, true, None).is_err());
            assert!(caller.msg_post("general", "spoof", None, &[]).is_err());
            assert!(
                caller
                    .timer_set(60, "spoof", None, Some("director"))
                    .is_err()
            );
            assert!(caller.inbox(Some("director"), true).is_err());
        }

        fn board(dir: &TempDir) -> Board {
            svc(dir, "user").open_board().unwrap()
        }

        fn post(dir: &TempDir, channel: &str, author: &str, body: &str) -> i64 {
            board(dir)
                .post_message(channel, None, author, body, &[])
                .unwrap()
                .id
        }

        /// Every `actor_cursors` row and every wake status, for read-only assertions:
        /// `(actor, channel, last_read_id)` cursor rows and `(wake id, status)` pairs.
        type BoardSnapshot = (Vec<(String, String, i64)>, Vec<(i64, String)>);

        fn snapshot(dir: &TempDir) -> BoardSnapshot {
            let b = board(dir);
            let mut stmt = b
                .conn()
                .prepare(
                    "SELECT actor, channel_id, last_read_message_id FROM actor_cursors
                     ORDER BY actor, channel_id",
                )
                .unwrap();
            let cursors = stmt
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                .unwrap()
                .map(Result::unwrap)
                .collect();
            let mut stmt = b
                .conn()
                .prepare("SELECT id, status FROM wakes ORDER BY id")
                .unwrap();
            let wakes = stmt
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
                .unwrap()
                .map(Result::unwrap)
                .collect();
            (cursors, wakes)
        }

        fn cursor_rows(dir: &TempDir, actor: &str) -> i64 {
            board(dir)
                .conn()
                .query_row(
                    "SELECT COUNT(*) FROM actor_cursors WHERE actor = ?1",
                    [actor],
                    |r| r.get(0),
                )
                .unwrap()
        }

        fn short() -> Option<Duration> {
            Some(Duration::from_millis(400))
        }

        fn message_ids(res: &WaitResponse) -> Vec<(String, i64)> {
            res.unread
                .iter()
                .flat_map(|c| c.messages.iter().map(|m| (c.channel_id.clone(), m.id)))
                .collect()
        }

        #[test]
        fn wake_only_inbox_spans_channels_and_never_touches_cursors() {
            let dir = repo();
            board(&dir)
                .create_build("x", None, "main-v2", "ab/x", "/tmp/x", None, 10)
                .unwrap();
            post(&dir, "general", "user", "backlog one");
            post(&dir, "general", "director", "backlog two");
            let g = post(&dir, "general", "director", "@external:claude in general");
            let b = post(&dir, "x", "lead:x", "@external:claude in build");
            let claude = svc(&dir, "external:claude");
            let before = cursor_rows(&dir, "external:claude");

            let inbox = claude.inbox(None, false).unwrap();
            assert_eq!(inbox.actor, "external:claude");
            assert_eq!(inbox.pending_wakes.len(), 2);
            let got: Vec<(String, Vec<i64>)> = inbox
                .unread
                .iter()
                .map(|c| {
                    (
                        c.channel_id.clone(),
                        c.messages.iter().map(|m| m.id).collect(),
                    )
                })
                .collect();
            assert_eq!(
                got,
                vec![("general".to_string(), vec![g]), ("x".to_string(), vec![b])]
            );

            let res = claude.wait_for(None, short(), true).unwrap();
            assert!(!res.timed_out);
            assert_eq!(res.acked_wake_ids.len(), 2);
            assert!(claude.inbox(None, false).unwrap().pending_wakes.is_empty());
            // Backlog never fires a wake-only wait.
            assert!(claude.wait_for(None, short(), true).unwrap().timed_out);
            post(&dir, "general", "director", "@external:claude again");
            claude.inbox(None, true).unwrap();
            assert_eq!(cursor_rows(&dir, "external:claude"), before);
        }

        #[test]
        fn wait_without_deadline_returns_pending_wake_immediately() {
            let dir = repo();
            post(&dir, "general", "user", "@external:claude ping");
            let start = Instant::now();
            let res = svc(&dir, "external:claude")
                .wait_for(None, None, false)
                .unwrap();
            assert!(!res.timed_out);
            assert!(start.elapsed() < Duration::from_secs(5));
            assert_eq!(res.wakes.len(), 1);
            assert!(res.acked_wake_ids.is_empty());
            // Read-only wait: the wake stays pending.
            assert_eq!(
                board(&dir)
                    .list_pending_wakes(Some("external:claude"))
                    .unwrap()
                    .len(),
                1
            );
        }

        #[test]
        fn ack_completes_exactly_the_returned_wakes() {
            let dir = repo();
            post(&dir, "general", "user", "@external:claude one");
            post(&dir, "general", "director", "@external:claude two");
            let claude = svc(&dir, "external:claude");
            let mut late = None;
            let res = claude
                .wait_for_inner(
                    None,
                    short(),
                    true,
                    &mut |_| Ok(()),
                    &mut |b: &mut Board| {
                        // A mention lands between the snapshot and the ack.
                        b.post_message("general", None, "director", "@external:claude late", &[])?;
                        late = b
                            .list_pending_wakes(Some("external:claude"))?
                            .last()
                            .map(|w| w.id);
                        Ok(())
                    },
                )
                .unwrap();
            let returned: Vec<i64> = res.wakes.iter().map(|w| w.id).collect();
            assert_eq!(returned.len(), 2);
            assert_eq!(res.acked_wake_ids, returned);
            let late = late.unwrap();
            assert!(!returned.contains(&late));
            let pending: Vec<i64> = board(&dir)
                .list_pending_wakes(Some("external:claude"))
                .unwrap()
                .iter()
                .map(|w| w.id)
                .collect();
            assert_eq!(pending, vec![late], "the late wake must stay pending");
            let next = claude.wait_for(None, short(), true).unwrap();
            assert_eq!(next.acked_wake_ids, vec![late]);
        }

        fn broken_pipe() -> anyhow::Error {
            std::io::Error::from(std::io::ErrorKind::BrokenPipe).into()
        }

        fn pending_ids(dir: &TempDir, target: &str) -> Vec<i64> {
            board(dir)
                .list_pending_wakes(Some(target))
                .unwrap()
                .iter()
                .map(|w| w.id)
                .collect()
        }

        #[test]
        fn wait_ack_does_not_commit_when_emit_fails() {
            let dir = repo();
            post(&dir, "general", "user", "@external:claude ping");
            let claude = svc(&dir, "external:claude");
            let wakes = pending_ids(&dir, "external:claude");
            assert_eq!(wakes.len(), 1);
            let before = snapshot(&dir);
            let mut calls = 0;
            let err = claude
                .wait_then_ack(None, short(), true, &mut |_| {
                    calls += 1;
                    Err(broken_pipe())
                })
                .unwrap_err();
            assert_eq!(calls, 1);
            assert_eq!(
                err.downcast_ref::<std::io::Error>()
                    .map(std::io::Error::kind),
                Some(std::io::ErrorKind::BrokenPipe)
            );
            assert_eq!(snapshot(&dir), before, "nothing acknowledged");
            let next = claude.wait_for(None, short(), true).unwrap();
            assert_eq!(next.acked_wake_ids, wakes, "the wake is delivered again");
        }

        #[test]
        fn cursor_wait_ack_does_not_commit_when_emit_fails() {
            let dir = repo();
            post(&dir, "general", "user", "one");
            let last = post(&dir, "general", "user", "@director two");
            let director = svc(&dir, "director");
            let before = snapshot(&dir);
            assert!(!pending_ids(&dir, "director").is_empty());
            assert!(
                director
                    .wait_then_ack(Some("director"), short(), true, &mut |_| Err(broken_pipe()))
                    .is_err()
            );
            assert_eq!(snapshot(&dir), before, "cursors and wakes untouched");
            assert_eq!(board(&dir).get_cursor("director", "general").unwrap(), 0);
            // Timeouts emit too, and an emit failure there is still an error.
            let res = director.wait_for(Some("director"), short(), true).unwrap();
            assert!(!res.timed_out);
            assert_eq!(board(&dir).get_cursor("director", "general").unwrap(), last);
            assert!(
                director
                    .wait_then_ack(Some("director"), short(), true, &mut |r| {
                        assert!(r.timed_out);
                        Err(broken_pipe())
                    })
                    .is_err()
            );
        }

        #[test]
        fn inbox_ack_does_not_commit_when_emit_fails() {
            let dir = repo();
            post(&dir, "general", "user", "hello @director");
            post(&dir, "general", "user", "@external:claude ping");
            for target in ["director", "external:claude"] {
                let actor = svc(&dir, target);
                let wakes = pending_ids(&dir, target);
                assert!(!wakes.is_empty(), "{target}");
                let before = snapshot(&dir);
                let mut seen = Vec::new();
                let err = actor
                    .inbox_then_ack(None, true, &mut |r| {
                        seen = r.pending_wakes.iter().map(|w| w.id).collect();
                        Err(broken_pipe())
                    })
                    .unwrap_err();
                assert_eq!(
                    err.downcast_ref::<std::io::Error>()
                        .map(std::io::Error::kind),
                    Some(std::io::ErrorKind::BrokenPipe)
                );
                assert_eq!(seen, wakes, "{target}");
                assert_eq!(snapshot(&dir), before, "{target}: nothing acknowledged");
                let inbox = actor.inbox(None, false).unwrap();
                assert_eq!(inbox.pending_wakes.len(), wakes.len(), "{target}");
                assert!(!inbox.unread.is_empty(), "{target}");
            }
        }

        #[test]
        fn emit_runs_before_ack() {
            let dir = repo();
            post(&dir, "general", "user", "@external:claude one");
            post(&dir, "general", "user", "hello @director");
            let claude = svc(&dir, "external:claude");
            let res = claude
                .wait_then_ack(None, short(), true, &mut |r| {
                    assert_eq!(r.acked_wake_ids.len(), 1);
                    assert_eq!(pending_ids(&dir, "external:claude"), r.acked_wake_ids);
                    Ok(())
                })
                .unwrap();
            assert!(pending_ids(&dir, "external:claude").is_empty());
            assert_eq!(res.acked_wake_ids.len(), 1);

            let director = svc(&dir, "director");
            director
                .inbox_then_ack(None, true, &mut |r| {
                    let ids: Vec<i64> = r.pending_wakes.iter().map(|w| w.id).collect();
                    assert_eq!(pending_ids(&dir, "director"), ids);
                    assert_eq!(board(&dir).get_cursor("director", "general").unwrap(), 0);
                    Ok(())
                })
                .unwrap();
            assert!(pending_ids(&dir, "director").is_empty());
            assert!(board(&dir).get_cursor("director", "general").unwrap() > 0);
        }

        #[test]
        fn slow_emit_never_regresses_a_concurrently_advanced_cursor() {
            let dir = repo();
            let first = post(&dir, "general", "user", "one");
            let director = svc(&dir, "director");
            let mut newer = 0;
            director
                .wait_then_ack(Some("director"), short(), true, &mut |r| {
                    assert_eq!(r.unread[0].messages.last().unwrap().id, first);
                    // Another reader acks a newer message while this output is being written.
                    newer = post(&dir, "general", "user", "two");
                    board(&dir).set_cursor("director", "general", newer)?;
                    Ok(())
                })
                .unwrap();
            assert!(newer > first);
            assert_eq!(
                board(&dir).get_cursor("director", "general").unwrap(),
                newer
            );
        }

        #[test]
        fn bare_external_actor_end_to_end() {
            let dir = repo();
            let ext = svc(&dir, "external");
            post(&dir, "general", "user", "backlog");
            // Self-mention does not wake it.
            post(&dir, "general", "external", "@external note to self");
            let cursors_before = cursor_rows(&dir, "external");
            assert!(ext.wait_for(None, short(), false).unwrap().timed_out);
            let id = post(&dir, "general", "director", "@external are you there?");
            let res = ext.wait_for(None, short(), true).unwrap();
            assert_eq!(res.actor, "external");
            assert_eq!(message_ids(&res), vec![("general".to_string(), id)]);
            assert_eq!(res.acked_wake_ids.len(), 1);
            assert!(ext.wait_for(None, short(), true).unwrap().timed_out);
            assert!(ext.inbox(Some("external:claude"), false).is_err());
            assert!(ext.inbox(Some("EXTERNAL"), true).is_ok());
            assert_eq!(cursor_rows(&dir, "external"), cursors_before);
        }

        #[test]
        fn permissions_for_external_targets() {
            let dir = repo();
            post(&dir, "general", "user", "@external:claude ping");
            let codex = svc(&dir, "external:codex");
            let err = codex
                .wait_for(Some("external:claude"), short(), false)
                .unwrap_err()
                .to_string();
            assert!(err.contains("permission denied"), "{err}");
            assert!(codex.inbox(Some("external:claude"), false).is_err());
            assert!(codex.inbox(Some("director"), false).is_err());
            assert!(codex.inbox(Some("external:codex"), true).is_ok());

            let director = svc(&dir, "director");
            assert!(director.inbox(Some("external:claude"), true).is_err());
            let read = director.inbox(Some("external:Claude"), false).unwrap();
            assert_eq!(read.actor, "external:claude");
            assert_eq!(read.pending_wakes.len(), 1);
            assert!(
                svc(&dir, "lead:x")
                    .wait_for(Some("external:claude"), short(), true)
                    .is_err()
            );
            assert!(director.inbox(Some("external:_bad"), false).is_err());

            // `AB_ACTOR` is verbatim, so the caller is normalized before comparing.
            let verbatim = svc(&dir, "external:Claude");
            assert_eq!(
                verbatim.inbox(None, false).unwrap().actor,
                "external:claude"
            );

            let user = svc(&dir, "user");
            let err = user.wait_for(None, short(), false).unwrap_err().to_string();
            assert!(err.contains("--for"), "{err}");
            assert_eq!(user.inbox(None, false).unwrap().actor, "user");
            assert_eq!(
                user.inbox(Some("external:claude"), true)
                    .unwrap()
                    .pending_wakes
                    .len(),
                1
            );
            assert!(
                board(&dir)
                    .list_pending_wakes(Some("external:claude"))
                    .unwrap()
                    .is_empty()
            );
        }

        #[test]
        fn read_only_inbox_and_wait_leave_coordinator_state_unchanged() {
            let dir = repo();
            board(&dir)
                .create_build("x", None, "main-v2", "ab/x", "/tmp/x", None, 10)
                .unwrap();
            post(&dir, "general", "user", "hello director");
            post(&dir, "intake", "lead:x", "@director look");
            post(&dir, "x", "user", "hello lead");
            post(&dir, "general", "director", "@external:claude hi");
            for target in ["director", "lead:x", "user"] {
                let before = snapshot(&dir);
                let actor = svc(&dir, target);
                actor.inbox(Some(target), false).unwrap();
                actor.wait_for(Some(target), short(), false).unwrap();
                assert_eq!(snapshot(&dir), before, "{target}");
            }
            // Director inbox never includes external wakes.
            let director = svc(&dir, "director");
            let inbox = director.inbox(Some("director"), false).unwrap();
            assert!(inbox.pending_wakes.iter().all(|w| w.target == "director"));
        }

        #[test]
        fn cursor_wait_ack_advances_cursors_and_completes_wakes() {
            let dir = repo();
            post(&dir, "general", "user", "one");
            let last = post(&dir, "general", "user", "two");
            let director = svc(&dir, "director");
            let res = director.wait_for(Some("director"), short(), true).unwrap();
            assert!(!res.timed_out);
            assert_eq!(res.acked_wake_ids.len(), 2);
            assert_eq!(board(&dir).get_cursor("director", "general").unwrap(), last);
            assert!(
                director
                    .wait_for(Some("director"), short(), true)
                    .unwrap()
                    .timed_out
            );
        }

        #[test]
        fn acked_wake_ids_json_is_additive() {
            let dir = repo();
            post(&dir, "general", "user", "@external:claude ping");
            let claude = svc(&dir, "external:claude");
            let read =
                serde_json::to_value(claude.wait_for(None, short(), false).unwrap()).unwrap();
            assert!(read.get("acked_wake_ids").is_none(), "{read}");
            let acked =
                serde_json::to_value(claude.wait_for(None, short(), true).unwrap()).unwrap();
            assert_eq!(acked["acked_wake_ids"].as_array().unwrap().len(), 1);
            let timed_out =
                serde_json::to_value(claude.wait_for(None, short(), true).unwrap()).unwrap();
            assert_eq!(timed_out["timed_out"], true);
            assert!(timed_out.get("acked_wake_ids").is_none());
        }
    }
}
