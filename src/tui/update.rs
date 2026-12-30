//! Mission Control update badge, Update modal and update-job admission ([ADR 021] §2,
//! `interface.md` §2).
//!
//! Pure logic (titles, the open-upgrade-ticket rule, the badge priority table, job admission)
//! plus an `impl App` block for the badge, the modal and job results. The Board writes run on
//! a worker thread ([`super::update_worker`]); this module only decides what to submit.
//!
//! [ADR 021]: ../../docs/decisions/021-update-alerts-and-restart.md

use crate::board::mechanical_upgrade::MechanicalUpgradePr;
use std::cmp::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

use ratatui::crossterm::event::{
    KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::layout::{Position, Rect};

use crate::board::restart::{RestartMode, RestartRequest, SupervisorRuntime};
use crate::board::{Build, Ticket};
use crate::updates::{AvailableUpdate, RUNNING_VERSION, Version};

use super::app::{App, AppAction, HitRegions};
use super::data::TuiChannelSummary;

/// Ticket statuses that count as open for the upgrade-ticket rule.
pub(crate) const OPEN_TICKET_STATUSES: [&str; 3] = ["triage", "ready", "in_progress"];

/// Lines one scroll-wheel notch or arrow key moves the release notes.
const MODAL_WHEEL_LINES: u16 = 3;
/// Lines `PageUp` / `PageDown` move the release notes.
const MODAL_PAGE_LINES: u16 = 8;

/// The title prefix matched case-insensitively by [`upgrade_ticket_version`].
const UPGRADE_TITLE_PREFIX: &str = "upgrade autobuild to ";

/// `Upgrade Autobuild to <ver>`.
pub(crate) fn upgrade_ticket_title(version: &str) -> String {
    format!("Upgrade Autobuild to {version}")
}

/// The version an `Upgrade Autobuild to <ver>` title targets, normalized (trimmed, one leading
/// `v`/`V` stripped, lowercased). Case-insensitive; `Upgrade Autobuild skills to <ver>` and
/// anything else returns `None`.
pub(crate) fn upgrade_ticket_version(title: &str) -> Option<String> {
    let title = title.trim();
    let head = title.get(..UPGRADE_TITLE_PREFIX.len())?;
    if !head.eq_ignore_ascii_case(UPGRADE_TITLE_PREFIX) {
        return None;
    }
    let rest = title[UPGRADE_TITLE_PREFIX.len()..].trim();
    let rest = rest
        .strip_prefix('v')
        .or_else(|| rest.strip_prefix('V'))
        .unwrap_or(rest);
    (!rest.is_empty()).then(|| rest.to_lowercase())
}

/// The bare upgrade ticket body: versions, the release URL and the Lead skill section. It
/// names no package manager or install path, so agents adapt to the repository.
pub(crate) fn upgrade_ticket_body(current: &str, update: &AvailableUpdate) -> String {
    format!(
        "Upgrade Autobuild from `{current}` to `{}`.\n\nRelease: {}\n\nFollow `## Autobuild Upgrade Builds` in the Lead skill.\n",
        update.version, update.html_url
    )
}

/// One open `Upgrade Autobuild to <ver>` ticket and its live build, if any.
#[derive(Debug, Clone, Copy)]
pub(crate) struct OpenUpgrade<'a> {
    pub ticket: &'a Ticket,
    pub build: Option<&'a Build>,
}

impl OpenUpgrade<'_> {
    pub(crate) fn version(&self) -> String {
        upgrade_ticket_version(&self.ticket.title).unwrap_or_default()
    }
}

fn build_is_live(build: &Build) -> bool {
    !matches!(build.status.as_str(), "merged" | "aborted")
}

/// Every upgrade ticket that is open: its title parses with [`upgrade_ticket_version`] and
/// either its status is open ([`OPEN_TICKET_STATUSES`]) or a build linked to it is neither
/// `merged` nor `aborted`. Builds have no title, so the title comes from the linked ticket.
pub(crate) fn open_upgrade_tickets<'a>(
    tickets: &'a [Ticket],
    builds: &'a [Build],
) -> Vec<OpenUpgrade<'a>> {
    tickets
        .iter()
        .filter(|t| upgrade_ticket_version(&t.title).is_some())
        .filter_map(|ticket| {
            let build = builds
                .iter()
                .find(|b| build_is_live(b) && b.ticket_id.as_deref() == Some(ticket.id.as_str()));
            let open = OPEN_TICKET_STATUSES.contains(&ticket.status.as_str()) || build.is_some();
            open.then_some(OpenUpgrade { ticket, build })
        })
        .collect()
}

/// SemVer precedence (build metadata ignored) when both parse, otherwise a lexical comparison.
fn compare_versions(a: &str, b: &str) -> Ordering {
    match (Version::parse(a).ok(), Version::parse(b).ok()) {
        (Some(a), Some(b)) => a.cmp_precedence(&b),
        _ => a.cmp(b),
    }
}

/// The open upgrade ticket with the highest version (ties: the first in `tickets` order).
pub(crate) fn highest_open_upgrade<'a>(
    tickets: &'a [Ticket],
    builds: &'a [Build],
) -> Option<OpenUpgrade<'a>> {
    open_upgrade_tickets(tickets, builds)
        .into_iter()
        .reduce(|best, next| {
            if compare_versions(&next.version(), &best.version()) == Ordering::Greater {
                next
            } else {
                best
            }
        })
}

/// The top-bar update/restart badge. At most one shows, in this priority order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateBadge {
    Running {
        version: String,
    },
    MechanicalPr {
        number: u64,
        url: String,
        version: String,
    },
    /// `↻ Restart <ver>`: a newer binary is on disk and no restart request is live.
    Restart {
        version: String,
    },
    /// `↻ Restarting…`: a `now` request (or this TUI's click) is live, or a `when_idle` one
    /// with nothing holding it back.
    Restarting,
    /// `↻ Restart pending`: a `when_idle` request waits for an unsent draft.
    RestartPending,
    /// `↑ Upgrading <ver>`: an upgrade ticket (or its build) is open.
    Upgrading {
        version: String,
        ticket_id: String,
        /// `build-<slug>` when the ticket's build is live and its channel exists.
        build_channel: Option<String>,
    },
    /// `↑ <ver>`: a newer release is available.
    Available {
        version: String,
    },
}

impl UpdateBadge {
    pub fn label(&self) -> String {
        match self {
            Self::Restart { version } => format!("↻ Restart {version}"),
            Self::Restarting => "↻ Restarting…".to_string(),
            Self::RestartPending => "↻ Restart pending".to_string(),
            Self::MechanicalPr { number, .. } => format!("↑ PR #{number}"),
            Self::Running { version } | Self::Upgrading { version, .. } => {
                format!("↑ Upgrading {version}")
            }
            Self::Available { version } => format!("↑ {version}"),
        }
    }

    pub fn is_restart(&self) -> bool {
        matches!(
            self,
            Self::Restart { .. } | Self::Restarting | Self::RestartPending
        )
    }
}

/// Everything [`badge_state`] reads.
#[derive(Debug, Clone, Copy)]
pub(crate) struct BadgeInputs<'a> {
    pub transient: Option<&'a str>,
    pub running: Option<&'a str>,
    pub prs: &'a [MechanicalUpgradePr],
    pub supervisor_runtime: Option<&'a SupervisorRuntime>,
    pub restart_request: Option<&'a RestartRequest>,
    /// This TUI clicked `↻ Restart` and the request has not been seen yet.
    pub restart_clicked: bool,
    pub restart_job_in_flight: bool,
    /// The foreground `ab up` TUI (it reports its draft flag to the supervisor).
    pub foreground: bool,
    pub has_unsent_draft: bool,
    pub tickets: &'a [Ticket],
    pub builds: &'a [Build],
    pub channels: &'a [TuiChannelSummary],
    pub available_update: Option<&'a AvailableUpdate>,
}

/// The restart request the supervisor will act on: only one aimed at the current supervisor
/// incarnation (`incarnation == supervisor_runtime.holder`).
pub(crate) fn live_restart_request<'a>(
    runtime: Option<&SupervisorRuntime>,
    request: Option<&'a RestartRequest>,
) -> Option<&'a RestartRequest> {
    match (runtime, request) {
        (Some(rt), Some(req)) if req.incarnation == rt.holder => Some(req),
        _ => None,
    }
}

/// The badge to show, by priority: the restart family, then Upgrading, then Available.
pub(crate) fn badge_state(i: &BadgeInputs<'_>) -> Option<UpdateBadge> {
    let live = live_restart_request(i.supervisor_runtime, i.restart_request);
    if i.restart_clicked || i.restart_job_in_flight {
        return Some(UpdateBadge::Restarting);
    }
    match live.map(|r| r.mode) {
        Some(RestartMode::Now) => return Some(UpdateBadge::Restarting),
        Some(RestartMode::WhenIdle) => {
            // Standalone `ab ui` cannot see `ab up`'s draft flag, so it always shows pending.
            return Some(if !i.foreground || i.has_unsent_draft {
                UpdateBadge::RestartPending
            } else {
                UpdateBadge::Restarting
            });
        }
        None => {}
    }
    if let Some(version) = i
        .supervisor_runtime
        .and_then(SupervisorRuntime::restart_ready)
        .or(i.transient)
    {
        return Some(UpdateBadge::Restart {
            version: version.to_string(),
        });
    }
    if let Some(version) = i.running {
        return Some(UpdateBadge::Running {
            version: version.into(),
        });
    }
    if let Some((p, number)) = i
        .prs
        .iter()
        .filter_map(|p| Some((p, p.pr_number?)))
        .max_by(|(a, _), (b, _)| compare_versions(&a.version, &b.version).then(a.id.cmp(&b.id)))
    {
        return Some(UpdateBadge::MechanicalPr {
            number,
            url: p.pr_url.clone().unwrap_or_default(),
            version: p.version.clone(),
        });
    }
    if let Some(open) = highest_open_upgrade(i.tickets, i.builds) {
        let build_channel = open
            .build
            .and_then(|b| crate::tui::data::build_channel_in(i.channels, &b.id));
        return Some(UpdateBadge::Upgrading {
            version: open.version(),
            ticket_id: open.ticket.id.clone(),
            build_channel,
        });
    }
    i.available_update.map(|u| UpdateBadge::Available {
        version: u.version.clone(),
    })
}

/// What an in-flight update job does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateJobKind {
    /// Upgrading to `<version>` from the modal with id `modal_id`.
    Upgrade { version: String, modal_id: u64 },
    /// Requesting a `now` restart (to `version` when a newer binary was on disk).
    Restart { version: Option<String> },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InFlightUpdateJob {
    pub id: u64,
    pub kind: UpdateJobKind,
}

/// App-scope admission for update jobs: at most one (upgrade **or** restart) is in flight, so
/// a modal reopened after `Esc` still sees the upgrade, a `now` restart never cuts an upgrade
/// off, and "pending until the last job finishes" holds by construction.
#[derive(Debug, Clone, Default)]
pub struct UpdateJobs {
    progress: Option<Arc<AvailableUpdate>>,
    details: std::collections::HashMap<String, UpgradeDetails>,
    hint: Option<RestartHint>,
    next_id: u64,
    in_flight: Option<InFlightUpdateJob>,
}

#[derive(Debug, Clone)]
struct RestartHint {
    holder: Option<String>,
    version: String,
    expires: Instant,
}

#[derive(Debug, Clone)]
struct UpgradeDetails {
    text: String,
    retry: Option<String>,
    read_only: bool,
}

impl UpdateJobs {
    pub(crate) fn retry(&self, version: &str) -> Option<String> {
        self.details.get(version)?.retry.clone()
    }

    /// Admits a job and returns its id; `None` while another job is in flight.
    pub fn admit(&mut self, kind: UpdateJobKind) -> Option<u64> {
        if self.in_flight.is_some() {
            return None;
        }
        self.next_id += 1;
        let id = self.next_id;
        self.in_flight = Some(InFlightUpdateJob { id, kind });
        Some(id)
    }

    /// Finishes job `id`. A stale or unknown id changes nothing and returns `None`.
    pub fn finish(&mut self, id: u64) -> Option<InFlightUpdateJob> {
        if self.in_flight.as_ref().is_some_and(|j| j.id == id) {
            self.in_flight.take()
        } else {
            None
        }
    }

    /// The target version while an upgrade is in flight.
    pub fn upgrading(&self) -> Option<&str> {
        match &self.in_flight {
            Some(InFlightUpdateJob {
                kind: UpdateJobKind::Upgrade { version, .. },
                ..
            }) => Some(version),
            _ => None,
        }
    }

    pub fn restart_in_flight(&self) -> bool {
        matches!(
            self.in_flight,
            Some(InFlightUpdateJob {
                kind: UpdateJobKind::Restart { .. },
                ..
            })
        )
    }

    pub fn busy(&self) -> bool {
        self.in_flight.is_some()
    }

    pub fn in_flight(&self) -> Option<&InFlightUpdateJob> {
        self.in_flight.as_ref()
    }
}

/// The result of one update job, from the worker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateJobResult {
    BinaryUpgraded {
        version: String,
        warning: Option<String>,
    },
    AlreadyCurrent {
        version: String,
        warning: Option<String>,
    },
    MechanicalPrOpened {
        number: u64,
        url: String,
        version: String,
        warning: Option<String>,
    },
    ManualRequired {
        path: String,
        reason: String,
        command_hint: Option<String>,
    },
    BranchReady(String),
    SyncPending(String),
    UpgradeFailed(String),
    FileFailed {
        error: String,
        context: String,
    },
    Filed(Box<Ticket>),
    /// Carries the open ticket the worker's re-check found; it may be newer than the App's
    /// snapshot (another session just filed it).
    AlreadyOpen {
        ticket: Box<Ticket>,
        version: String,
    },

    RestartRequested,
    NoSupervisor,
    RestartFailed(String),
}

/// A finished job, correlated by its admission id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateJobDone {
    pub id: u64,
    pub result: UpdateJobResult,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdateButton {
    Upgrade,
    Cancel,
}

/// The open Update modal. It works from the release snapshot taken when it opened, so a checker
/// republish never changes its content.
#[derive(Debug, Clone)]
pub struct UpdateModal {
    pub details: Option<String>,
    pub read_only: bool,
    pub id: u64,
    pub update: Arc<AvailableUpdate>,
    pub current: String,
    pub scroll: u16,
    pub max_scroll: u16,
    /// `max_scroll` comes from a rendered frame. Until then (keys replayed headlessly before
    /// the first draw) scrolling is clamped by the next render instead.
    pub measured: bool,
    pub focus: UpdateButton,
}

/// Rendered Update modal geometry from the last frame.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct UpdateModalHits {
    pub area: Rect,
    pub body: Rect,
    pub body_max_scroll: u16,
    pub upgrade: Option<Rect>,
    pub cancel: Option<Rect>,
}

/// The modal's footer hints.
pub(crate) const UPDATE_MODAL_HINTS: &str =
    "Enter: select  Tab/←/→: button  ↑/↓ PgUp/PgDn: scroll  Esc: cancel";

impl App {
    /// The badge to show right now (see [`badge_state`]).
    pub fn update_badge(&self) -> Option<UpdateBadge> {
        badge_state(&BadgeInputs {
            transient: self.transient_version(),
            running: self.update_jobs.upgrading(),
            prs: &self.mechanical_prs,
            supervisor_runtime: self.supervisor_runtime.as_ref(),
            restart_request: self.restart_request.as_ref(),
            restart_clicked: self.restart_clicked,
            restart_job_in_flight: self.update_jobs.restart_in_flight(),
            foreground: self.restart_foreground,
            has_unsent_draft: self.has_unsent_draft(),
            tickets: &self.tickets,
            builds: &self.builds,
            channels: &self.channels,
            available_update: self.available_update.as_deref(),
        })
    }

    /// True while a composer captures typed characters (`u` types a `u` there).
    fn composer_capturing_keys(&self) -> bool {
        self.is_feed_channel_composer_active()
    }

    /// `u` outside composers opens the release or reopens progress. `None` when the key
    /// is not consumed (it falls through to the normal handlers).
    pub(crate) fn update_hotkey(&mut self, key: KeyEvent) -> Option<AppAction> {
        if key.code != KeyCode::Char('u') || !key.modifiers.is_empty() {
            return None;
        }
        if self.inspection.profile && !self.composer_capturing_keys() {
            self.show_toast(
                super::app::ToastKind::Warn("Upgrade filing requires a checkout".into()),
                std::time::Instant::now(),
            );
            return Some(AppAction::None);
        }
        if self.composer_capturing_keys()
            || !matches!(
                self.update_badge(),
                Some(UpdateBadge::Available { .. } | UpdateBadge::Running { .. })
            )
        {
            return None;
        }
        Some(self.open_update_modal())
    }

    /// Opens release notes or progress for the frozen release.
    pub(crate) fn open_update_modal(&mut self) -> AppAction {
        let Some(update) = self
            .update_jobs
            .progress
            .clone()
            .or_else(|| self.available_update.clone())
        else {
            return AppAction::None;
        };
        if !matches!(
            self.update_badge(),
            Some(UpdateBadge::Available { .. } | UpdateBadge::Running { .. })
        ) {
            return AppAction::None;
        }
        let details = self.update_jobs.details.get(&update.version).cloned();
        self.show_update(update, details)
    }

    fn show_update(
        &mut self,
        update: Arc<AvailableUpdate>,
        details: Option<UpgradeDetails>,
    ) -> AppAction {
        self.cancel_gesture();
        self.clear_selection();
        let read_only = details.as_ref().is_some_and(|d| d.read_only);
        self.next_update_modal_id += 1;
        self.update_modal = Some(UpdateModal {
            id: self.next_update_modal_id,
            details: details.map(|d| d.text),
            read_only,
            update,
            current: RUNNING_VERSION.to_string(),
            scroll: 0,
            max_scroll: 0,
            measured: false,
            focus: if read_only {
                UpdateButton::Cancel
            } else {
                UpdateButton::Upgrade
            },
        });
        AppAction::None
    }

    pub(crate) fn close_update_modal(&mut self) {
        self.update_modal = None;
    }

    /// A click on the top-bar badge.
    pub(crate) fn activate_update_badge(&mut self) -> AppAction {
        self.cancel_gesture();
        self.clear_selection();
        match self.update_badge() {
            None => AppAction::None,
            Some(UpdateBadge::Restart { .. } | UpdateBadge::Restarting)
            | Some(UpdateBadge::RestartPending) => self.request_restart_click(),
            Some(UpdateBadge::Upgrading {
                ticket_id,
                build_channel,
                ..
            }) => match build_channel {
                Some(cid) => self.open_channel_link(&cid),
                None => self.open_ticket_link(&ticket_id),
            },
            Some(UpdateBadge::MechanicalPr {
                number,
                url,
                version,
            }) => {
                let text = format!(
                    "Mechanical upgrade PR #{number}\n{}",
                    super::data::sanitize_log_line(&url)
                );
                let release = AvailableUpdate {
                    version,
                    tag: String::new(),
                    name: None,
                    body: String::new(),
                    html_url: url,
                    published_at: None,
                };
                self.show_update(
                    Arc::new(release),
                    Some(UpgradeDetails {
                        text,
                        retry: None,
                        read_only: true,
                    }),
                )
            }
            Some(UpdateBadge::Running { .. } | UpdateBadge::Available { .. }) => {
                self.open_update_modal()
            }
        }
    }

    fn transient_version(&self) -> Option<&str> {
        let hint = self.update_jobs.hint.as_ref()?;
        (Instant::now() < hint.expires
            && self.supervisor_runtime.as_ref().map(|r| &r.holder) == hint.holder.as_ref())
        .then_some(&hint.version)
    }

    /// A `↻ Restart` click: admits one `now` restart request unless one is already live or an
    /// upgrade is in flight.
    fn request_restart_click(&mut self) -> AppAction {
        let live_now = live_restart_request(
            self.supervisor_runtime.as_ref(),
            self.restart_request.as_ref(),
        )
        .is_some_and(|r| r.mode == RestartMode::Now);
        if live_now || self.restart_clicked || self.update_jobs.restart_in_flight() {
            self.set_notice("Restart already in progress", false);
            return AppAction::None;
        }
        if self.update_jobs.upgrading().is_some() {
            self.set_notice("Wait for the upgrade to finish", false);
            return AppAction::None;
        }
        let version = self
            .supervisor_runtime
            .as_ref()
            .and_then(SupervisorRuntime::restart_ready)
            .or_else(|| self.transient_version())
            .map(str::to_string);
        let Some(job_id) = self.update_jobs.admit(UpdateJobKind::Restart {
            version: version.clone(),
        }) else {
            return AppAction::None;
        };
        self.restart_clicked = true;
        self.restart_click_holder = self.supervisor_runtime.as_ref().map(|r| r.holder.clone());
        AppAction::RequestRestartNow { job_id, version }
    }

    /// `[Upgrade]`: admits one upgrade job, unless one is in flight (the button reads
    /// `[Upgrading…]`), a restart request is in flight, or an upgrade ticket is already open.
    fn activate_upgrade(&mut self) -> AppAction {
        let Some(modal) = self.update_modal.as_ref() else {
            return AppAction::None;
        };
        if self.update_jobs.upgrading().is_some() {
            return AppAction::None;
        }
        if self.update_jobs.restart_in_flight() {
            self.set_notice("Restart request in progress", false);
            return AppAction::None;
        }
        if modal.read_only {
            return AppAction::None;
        }
        if matches!(
            self.update_badge(),
            Some(
                UpdateBadge::MechanicalPr { .. }
                    | UpdateBadge::Restart { .. }
                    | UpdateBadge::Restarting
                    | UpdateBadge::RestartPending
            )
        ) {
            self.close_update_modal();
            self.set_notice("Update state changed. Check the top bar.", false);
            return AppAction::None;
        }
        let (modal_id, current, update) =
            (modal.id, modal.current.clone(), Arc::clone(&modal.update));
        // Fast duplicate check on the UI thread; the worker re-checks under the filing lock.
        if let Some(open) = highest_open_upgrade(&self.tickets, &self.builds) {
            let id = open.ticket.id.clone();
            self.close_update_modal();
            let action = self.open_ticket_link(&id);
            self.set_notice(format!("Upgrade ticket {id} is already open"), false);
            return action;
        }
        let Some(job_id) = self.update_jobs.admit(UpdateJobKind::Upgrade {
            version: update.version.clone(),
            modal_id,
        }) else {
            return AppAction::None;
        };
        self.update_jobs.progress = Some(update.clone());
        self.set_notice("Upgrading Autobuild…", false);
        AppAction::RunUpgrade {
            job_id,
            current,
            update,
        }
    }

    fn activate_modal_button(&mut self, button: UpdateButton) -> AppAction {
        match button {
            UpdateButton::Upgrade => self.activate_upgrade(),
            UpdateButton::Cancel => {
                self.close_update_modal();
                AppAction::None
            }
        }
    }

    fn scroll_update_modal(&mut self, delta: i32) {
        if let Some(modal) = self.update_modal.as_mut() {
            let max = if modal.measured {
                modal.max_scroll
            } else {
                u16::MAX
            };
            let next = (i32::from(modal.scroll) + delta).clamp(0, i32::from(max));
            modal.scroll = u16::try_from(next).unwrap_or(0);
        }
    }

    /// Keys while the modal is open. Every other key is inert (`q` included); `Ctrl-C` is
    /// handled before this and still quits.
    pub(crate) fn handle_update_modal_key(&mut self, key: KeyEvent) -> AppAction {
        let plain = key.modifiers.is_empty() || key.modifiers == KeyModifiers::SHIFT;
        match key.code {
            KeyCode::Tab | KeyCode::BackTab | KeyCode::Left | KeyCode::Right => {
                self.toggle_modal_focus();
                AppAction::None
            }
            KeyCode::Char('h' | 'l') if key.modifiers.is_empty() => {
                self.toggle_modal_focus();
                AppAction::None
            }
            KeyCode::Enter if plain => {
                let focus = self
                    .update_modal
                    .as_ref()
                    .map_or(UpdateButton::Cancel, |m| m.focus);
                self.activate_modal_button(focus)
            }
            KeyCode::Esc => {
                self.close_update_modal();
                AppAction::None
            }
            KeyCode::Up => {
                self.scroll_update_modal(-1);
                AppAction::None
            }
            KeyCode::Down => {
                self.scroll_update_modal(1);
                AppAction::None
            }
            KeyCode::Char('k') if key.modifiers.is_empty() => {
                self.scroll_update_modal(-1);
                AppAction::None
            }
            KeyCode::Char('j') if key.modifiers.is_empty() => {
                self.scroll_update_modal(1);
                AppAction::None
            }
            KeyCode::PageUp => {
                self.scroll_update_modal(-i32::from(MODAL_PAGE_LINES));
                AppAction::None
            }
            KeyCode::PageDown => {
                self.scroll_update_modal(i32::from(MODAL_PAGE_LINES));
                AppAction::None
            }
            _ => AppAction::None,
        }
    }

    fn toggle_modal_focus(&mut self) {
        if let Some(modal) = self.update_modal.as_mut() {
            if modal.read_only {
                return;
            }
            modal.focus = match modal.focus {
                UpdateButton::Upgrade => UpdateButton::Cancel,
                UpdateButton::Cancel => UpdateButton::Upgrade,
            };
        }
    }

    /// Mouse while the modal is open: the wheel over it scrolls, a left press on a button
    /// activates it, and everything else (outside clicks, tab clicks) is swallowed.
    pub(crate) fn handle_update_modal_mouse(
        &mut self,
        mouse: MouseEvent,
        hits: &HitRegions,
    ) -> AppAction {
        let pos = Position::new(mouse.column, mouse.row);
        let Some(mh) = hits.update_modal else {
            return AppAction::None;
        };
        match mouse.kind {
            MouseEventKind::ScrollDown if mh.area.contains(pos) => {
                self.scroll_update_modal(i32::from(MODAL_WHEEL_LINES));
                AppAction::None
            }
            MouseEventKind::ScrollUp if mh.area.contains(pos) => {
                self.scroll_update_modal(-i32::from(MODAL_WHEEL_LINES));
                AppAction::None
            }
            MouseEventKind::Down(MouseButton::Left) => {
                if mh.upgrade.is_some_and(|r| r.contains(pos)) {
                    if let Some(m) = self.update_modal.as_mut() {
                        m.focus = UpdateButton::Upgrade;
                    }
                    self.activate_modal_button(UpdateButton::Upgrade)
                } else if mh.cancel.is_some_and(|r| r.contains(pos)) {
                    self.activate_modal_button(UpdateButton::Cancel)
                } else {
                    AppAction::None
                }
            }
            _ => AppAction::None,
        }
    }

    /// Copies the modal body's scroll bound from the last frame.
    pub(crate) fn sync_update_modal_metrics(&mut self, hits: &HitRegions) {
        if let (Some(modal), Some(mh)) = (self.update_modal.as_mut(), hits.update_modal) {
            modal.max_scroll = mh.body_max_scroll;
            modal.measured = true;
            modal.scroll = modal.scroll.min(modal.max_scroll);
        }
    }

    /// Copies the restart rows from a snapshot and retires the optimistic `restart_clicked`
    /// once the supervisor took over: a live `now` request is visible, or the supervisor
    /// incarnation it was aimed at is gone.
    pub(crate) fn apply_restart_rows(
        &mut self,
        runtime: Option<SupervisorRuntime>,
        request: Option<RestartRequest>,
    ) {
        self.supervisor_runtime = runtime;
        if self.transient_version().is_none()
            || self
                .supervisor_runtime
                .as_ref()
                .and_then(SupervisorRuntime::restart_ready)
                .is_some()
        {
            self.update_jobs.hint = None;
        }
        self.restart_request = request;
        if self.update_jobs.restart_in_flight() {
            return;
        }
        self.retire_restart_click_if_taken_over();
    }

    /// Clears `restart_clicked` when the restart rows this App holds show the supervisor
    /// took over. Runs on every snapshot and again when the restart job finishes, because a
    /// poll can deliver the job's own `now` row while the job is still in flight.
    fn retire_restart_click_if_taken_over(&mut self) {
        if !self.restart_clicked {
            return;
        }
        let live_now = live_restart_request(
            self.supervisor_runtime.as_ref(),
            self.restart_request.as_ref(),
        )
        .is_some_and(|r| r.mode == RestartMode::Now);
        let holder_gone = self.supervisor_runtime.as_ref().map(|r| &r.holder)
            != self.restart_click_holder.as_ref();
        if live_now || holder_gone {
            self.restart_clicked = false;
            self.restart_click_holder = None;
        }
    }

    fn upgrade_notice(&mut self, message: String, warning: Option<String>) {
        if let Some(w) = warning {
            self.set_notice(
                super::data::sanitize_log_line(&format!("{message} {w}")),
                true,
            );
        } else {
            self.set_notice(message, false);
        }
    }

    fn show_result(
        &mut self,
        version: String,
        text: String,
        retry: Option<String>,
        read_only: bool,
    ) -> bool {
        if let Some(m) = &mut self.update_modal
            && m.update.version == version
        {
            m.details = Some(text.clone());
            m.read_only = read_only;
            if read_only {
                m.scroll = 0;
                m.measured = false;
                m.focus = UpdateButton::Cancel;
            }
        }
        self.set_notice(
            format!(
                "{} · See Update for details",
                text.lines().next().unwrap_or_default()
            ),
            true,
        );
        self.update_jobs.details.insert(
            version,
            UpgradeDetails {
                text,
                retry,
                read_only,
            },
        );
        true
    }

    /// Applies a finished job. A stale or unknown id is dropped without any change. Returns
    /// true when the Board should be refreshed.
    pub fn apply_update_job_result(&mut self, done: UpdateJobDone) -> bool {
        let Some(job) = self.update_jobs.finish(done.id) else {
            return false;
        };
        let mut target = String::new();
        if let UpdateJobKind::Upgrade { version, .. } = &job.kind {
            target.clone_from(version);
            self.update_jobs.progress = None;
        }
        match done.result {
            UpdateJobResult::BinaryUpgraded { version, warning }
            | UpdateJobResult::AlreadyCurrent { version, warning } => {
                self.update_jobs.details.remove(&target);
                self.close_update_modal();
                let rt = self.supervisor_runtime.as_ref();
                let running = rt.map_or(RUNNING_VERSION, |r| r.running_version.as_str());
                let message = if compare_versions(&version, running).is_gt() {
                    if rt.and_then(SupervisorRuntime::restart_ready).is_none() {
                        self.update_jobs.hint = Some(RestartHint {
                            version: version.clone(),
                            holder: rt.map(|r| r.holder.clone()),
                            expires: Instant::now() + Duration::from_secs(60),
                        });
                    }
                    format!("Installed {version}. Restart Autobuild to use it.")
                } else {
                    format!("Already current ({version})")
                };
                self.upgrade_notice(message, warning);
                true
            }
            UpdateJobResult::MechanicalPrOpened {
                number,
                url,
                version,
                warning,
            } => {
                self.close_update_modal();
                self.update_jobs.details.remove(&target);
                self.mechanical_prs.push(MechanicalUpgradePr {
                    pr_number: Some(number),
                    pr_url: Some(url),
                    version,
                    status: "open".into(),
                    ..Default::default()
                });
                self.upgrade_notice(format!("Upgrade PR #{number} open"), warning);
                true
            }
            UpdateJobResult::SyncPending(details) => {
                self.close_update_modal();
                self.update_jobs.details.remove(&target);
                self.set_notice(
                    format!(
                        "Upgrade merged. Dependency sync pending. {}",
                        super::data::sanitize_log_line(&details)
                    ),
                    false,
                );
                true
            }
            UpdateJobResult::ManualRequired {
                path,
                reason,
                command_hint,
            } => {
                let mut text = format!("Manual upgrade required\n{path}\n{reason}");
                if let Some(cmd) = command_hint {
                    text.push_str(&format!("\n\n{cmd}"));
                }
                self.show_result(target, text, None, true)
            }
            UpdateJobResult::BranchReady(details) => self.show_result(
                target,
                format!("Upgrade branch ready\n{details}"),
                None,
                true,
            ),
            UpdateJobResult::UpgradeFailed(error) => {
                let retry = self.update_jobs.retry(&target);
                self.show_result(target, format!("Upgrade failed\n{error}"), retry, false)
            }
            UpdateJobResult::FileFailed { error, context } => {
                let message =
                    format!("Upgrade ticket failed: {error} (check Tickets before retrying)");
                self.show_result(
                    target,
                    format!("{message}\n{context}"),
                    Some(context),
                    false,
                );
                self.set_notice(super::data::sanitize_log_line(&message), true);
                true
            }
            UpdateJobResult::Filed(ticket) => {
                self.update_jobs.details.remove(&target);
                let id = ticket.id.clone();
                let title = match &job.kind {
                    UpdateJobKind::Upgrade { version, .. } => upgrade_ticket_title(version),
                    UpdateJobKind::Restart { .. } => ticket.title.clone(),
                };
                if !self.tickets.iter().any(|t| t.id == ticket.id) {
                    self.tickets.push(*ticket);
                }
                // An open upgrade ticket ends the Available state every modal belongs to.
                self.close_update_modal();
                self.set_notice(format!("Filed {id}: {title}"), false);
                true
            }
            UpdateJobResult::AlreadyOpen { ticket, .. } => {
                self.update_jobs.details.remove(&target);
                let id = ticket.id.clone();
                // The re-check may have seen a ticket this App has not polled yet; insert it so
                // the badge and the navigation below see it before the refresh lands.
                if !self.tickets.iter().any(|t| t.id == id) {
                    self.tickets.push(*ticket);
                }
                let waiting_modal = match &job.kind {
                    UpdateJobKind::Upgrade { modal_id, .. } => self
                        .update_modal
                        .as_ref()
                        .is_some_and(|m| m.id == *modal_id),
                    UpdateJobKind::Restart { .. } => false,
                };
                self.close_update_modal();
                // Navigate only for the user still waiting in the modal that started the job.
                if waiting_modal {
                    let _ = self.open_ticket_link(&id);
                }
                self.set_notice(format!("Upgrade ticket {id} is already open"), false);
                true
            }
            UpdateJobResult::RestartRequested => {
                let msg = match &job.kind {
                    UpdateJobKind::Restart {
                        version: Some(version),
                    } => format!("Restart requested ({version})"),
                    _ => "Restart requested".to_string(),
                };
                // A poll may already have delivered this request's `now` row while the job was
                // in flight (apply_restart_rows skips the check then), and the forced refresh
                // can come back unchanged, so check the rows already held.
                self.retire_restart_click_if_taken_over();
                self.set_notice(msg, false);
                true
            }
            UpdateJobResult::NoSupervisor => {
                self.restart_clicked = false;
                self.restart_click_holder = None;
                self.set_notice(
                    "No ab up supervisor is running; start ab up to restart",
                    true,
                );
                false
            }
            UpdateJobResult::RestartFailed(err) => {
                self.restart_clicked = false;
                self.restart_click_holder = None;
                self.set_notice(format!("Restart failed: {err}"), true);
                false
            }
        }
    }
}

#[cfg(test)]
#[path = "update_tests.rs"]
mod tests;
