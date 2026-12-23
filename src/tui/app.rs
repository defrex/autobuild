//! Pure TUI application state: Builds Gantt tree, Director Briefing + Chat,
//! full-screen the Channels tab (`#channels` + `@agents`), and `@director` composer.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use chrono::{DateTime, Utc};
use ratatui::crossterm::event::{
    KeyCode, KeyEvent, KeyEventKind, KeyEventState, KeyModifiers, MouseButton, MouseEvent,
    MouseEventKind,
};
use ratatui::layout::{Position, Rect};

use crate::board::{
    Build, BuildRunnerOverride, Message, RunnerOverride, Ticket, TurnRun, build_channel_id,
};
use crate::runner_overrides::{DirectorFallbackHold, SpawnOverrideItem};
use crate::stream::TurnStreamEvent;
use crate::supervisor::SupervisorLogEntry;

use super::attachments::{self, IngestOutcome, MAX_IMAGE_BYTES};
use super::composer::{
    Composer, ComposerEvent, ComposerGeometry, DirectorDraft, PendingAttachment,
};
use super::data::{
    AgentStreamPos, ChannelReplyState, FeedLoadTarget, LoadedVerifyReceipt, TuiChannelSummary,
    TuiDataSnapshot,
};
use super::palette::PulsePalette;
use super::selection::{
    self, Anchor, BlockId, FeedViewKind, SelPhase, SelectPane, SelectableHit, TextSelection,
};
use super::update::{UpdateJobs, UpdateModal, UpdateModalHits};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScreenTab {
    Dashboard,
    Channels,
    Tickets,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TicketsFocus {
    List,
    Detail,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FocusPane {
    Builds,
    DirectorInput,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChannelsFocus {
    List,
    View,
    /// DESIGN STUB (unified dashboard): the Agents pane above the channels UI.
    Agents,
}

/// The most time one Gantt column covers in the `Auto` window (see
/// [`App::gantt_window_secs_for`]).
pub const GANTT_AUTO_MAX_SECS_PER_COL: i64 = 30;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GanttWindow {
    Auto,
    Minutes(i64),
}

impl GanttWindow {
    const STEPS: &'static [GanttWindow] = &[
        GanttWindow::Minutes(5),
        GanttWindow::Minutes(15),
        GanttWindow::Minutes(30),
        GanttWindow::Minutes(60),
        GanttWindow::Minutes(240),
        GanttWindow::Auto,
    ];

    pub fn label(self) -> &'static str {
        match self {
            GanttWindow::Auto => "auto",
            GanttWindow::Minutes(5) => "5m",
            GanttWindow::Minutes(15) => "15m",
            GanttWindow::Minutes(30) => "30m",
            GanttWindow::Minutes(60) => "1h",
            GanttWindow::Minutes(240) => "4h",
            GanttWindow::Minutes(_) => "custom",
        }
    }

    pub fn zoom_in_from(self, current_window_secs: i64) -> Self {
        match self {
            GanttWindow::Auto => {
                let current_mins = (current_window_secs + 59) / 60;
                Self::STEPS
                    .iter()
                    .rev()
                    .find_map(|&w| match w {
                        GanttWindow::Minutes(m) if m < current_mins => Some(w),
                        _ => None,
                    })
                    .unwrap_or(Self::STEPS[0])
            }
            other => other.zoom_in(),
        }
    }

    pub fn zoom_out_from(self, current_window_secs: i64) -> Self {
        match self {
            GanttWindow::Auto => {
                let current_mins = current_window_secs / 60;
                Self::STEPS
                    .iter()
                    .find_map(|&w| match w {
                        GanttWindow::Minutes(m) if m > current_mins => Some(w),
                        _ => None,
                    })
                    .unwrap_or(GanttWindow::Auto)
            }
            other => other.zoom_out(),
        }
    }

    pub fn zoom_in(self) -> Self {
        let idx = Self::STEPS.iter().position(|&w| w == self).unwrap_or(1);
        if idx == 0 {
            Self::STEPS[0]
        } else {
            Self::STEPS[idx - 1]
        }
    }

    pub fn zoom_out(self) -> Self {
        let idx = Self::STEPS.iter().position(|&w| w == self).unwrap_or(1);
        Self::STEPS[(idx + 1).min(Self::STEPS.len() - 1)]
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatusTone {
    /// Holds an active turn slot right now (green).
    Held,
    /// Queued for a turn slot (cyan/teal).
    Requested,
    /// Idle / waiting on merge, children, timer, or budget (amber/yellow).
    Waiting,
    /// Needs human / Director decision (red).
    Blocked,
    /// Merged or aborted (dim).
    Terminal,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuildStatusInfo {
    pub label: String,
    pub tone: StatusTone,
    /// When `tone == StatusTone::Held`, holds the active agent actor so the UI can color the
    /// leading `●` dot with the agent's phase color while keeping the text green (slot held).
    pub active_actor: Option<String>,
}

#[derive(Debug, Clone)]
pub struct BuildTreeRow<'a> {
    pub build: &'a Build,
    pub depth: usize,
    pub is_last_sibling: bool,
    /// Ancestor continuation flags: `true` if ancestor at that depth still has following siblings.
    pub ancestor_has_more: Vec<bool>,
    pub is_integration_branch: bool,
    pub collapsed: bool,
    pub landed_children: usize,
    pub total_children: usize,
    /// Timestamps when merged child builds landed on this integration branch.
    pub landed_timestamps: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FeedItem {
    Channel(String),
    Agent {
        turn_id: String,
        actor: String,
        running: bool,
    },
}

/// The live surface a rendered ticket link belongs to. Hit regions come from the last frame,
/// so clicks and hovers only act on links whose owner is still on screen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LinkOwner {
    /// Dashboard `#general` messages and Pinned briefing.
    Dashboard,
    /// A Channels `#channel` (messages and Pinned), by channel id.
    Channel(String),
    /// The Tickets detail pane, by the shown ticket id.
    Ticket(String),
}

/// Destination of a clickable internal link rendered inside the TUI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LinkTarget {
    Ticket(String),
    Channel(String),
}

/// One rendered cell run of a clickable internal link (`[label](ticket:<id>)`, a `[ticket:…]`
/// chip, a Tickets metadata id/channel link, or a build channel header ticket link).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TicketLinkHit {
    pub rect: Rect,
    pub target: LinkTarget,
    pub owner: LinkOwner,
    /// Frame-unique link id shared by every rect of one (possibly wrapped) link.
    pub group: usize,
}

/// Exact rendered geometry from the last frame, used for zero-drift mouse hit-testing
/// and smooth scroll-wheel clamping.
#[derive(Debug, Clone, Default)]
pub struct HitRegions {
    pub builds_pane: Option<Rect>,
    /// Timeline columns of the Builds Gantt (`0` when it was not drawn).
    pub gantt_bar_cols: usize,
    pub build_rows: Vec<(u16, String)>,
    /// DESIGN STUB (agents pane): channel rows `(screen y, channel id)` and integration-branch
    /// `◈` toggles `(rect, slug)`.
    pub channel_activity_rows: Vec<(u16, String)>,
    pub branch_toggles: Vec<(Rect, String)>,
    pub briefing_pane: Option<Rect>,
    pub briefing_max_scroll: u16,
    pub director_chat_pane: Option<Rect>,
    pub director_chat_max_scroll: u16,
    pub director_input_pane: Option<Rect>,
    pub composer_geometry: Option<ComposerGeometry>,
    /// `×` remove hit regions on the composer's attachment strip: `(rect, attachment index)`.
    pub attachment_remove: Vec<(Rect, usize)>,
    pub back_to_builds: Option<Rect>,
    pub tab_regions: Vec<(Rect, ScreenTab)>,
    pub modal_sidebar: Option<Rect>,
    pub modal_feed_rows: Vec<(u16, FeedItem)>,
    /// The `+ New` row of the Channels sidebar's `CHATS` section (ADR 025).
    pub new_dm_button: Option<Rect>,
    pub dm_picker: super::dm::DmPickerHits,
    pub modal_view: Option<Rect>,
    pub modal_view_max_scroll: u16,
    pub modal_pinned_pane: Option<Rect>,
    pub modal_pinned_max_scroll: u16,
    pub modal_composer_geometry: Option<ComposerGeometry>,
    /// Channel whose composer produced `attachment_remove` and `modal_composer_geometry` in
    /// this frame (`"general"` for the Dashboard composer, `None` when no composer was drawn).
    /// Input pumped between renders can switch channels, so mouse handlers reject regions
    /// whose owner no longer matches the visible composer.
    pub composer_owner: Option<String>,
    /// The Channels view's `v receipt` / `^R receipt` / `v messages` border badge and the channel
    /// it was rendered for.
    pub receipt_toggle: Option<(Rect, String)>,
    pub tickets_sidebar: Option<Rect>,
    pub ticket_rows: Vec<(u16, String)>,
    pub tickets_detail: Option<Rect>,
    pub tickets_detail_max_scroll: u16,
    /// Visible internal ticket link rects, tagged with the surface that drew them.
    pub ticket_links: Vec<TicketLinkHit>,
    /// Next unused [`TicketLinkHit::group`] id in this frame.
    pub next_link_group: usize,
    /// Every selectable text pane drawn in this frame, with all of its rows.
    pub selectables: Vec<SelectableHit>,
    /// Set by the renderer when the current text selection no longer validates against this
    /// frame; [`App::sync_layout_metrics`] then cancels it.
    pub selection_invalid: bool,
    /// The top-bar update/restart badge's glyph and text cells (ADR 021 §2).
    pub update_badge: Option<Rect>,
    /// The open Update modal's geometry.
    pub update_modal: Option<UpdateModalHits>,
}

const DOUBLE_CLICK_WINDOW: Duration = Duration::from_millis(450);
/// How long the copy toast stays on screen.
pub const TOAST_LIFETIME: Duration = Duration::from_millis(1800);
/// Minimum interval between auto-scroll steps while a drag is held past a pane edge.
pub const AUTOSCROLL_STEP: Duration = Duration::from_millis(50);

/// Which edge of a pane a held drag is auto-scrolling past.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EdgeDir {
    Up,
    Down,
}

/// A link pressed in a selectable pane; it opens on release (Decision 1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingLink {
    pub owner: LinkOwner,
    pub target: LinkTarget,
}

/// The left button press of the gesture in progress.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Press {
    pub pos: Position,
    /// The selectable pane pressed, if any.
    pub pane: Option<SelectPane>,
    pub epoch: u64,
    pub anchor: Option<Anchor>,
    pub pending_link: Option<PendingLink>,
    /// The pointer moved at least one cell: this gesture is a drag selection.
    pub selecting: bool,
}

/// The last plain click in a selectable pane, for double/triple-click detection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClickHistory {
    pub pane: SelectPane,
    pub epoch: u64,
    pub block: BlockId,
    pub block_hash: u64,
    pub row_in_block: u32,
    pub at: Instant,
    pub count: u8,
}

/// A drag held past a pane edge, scrolling one row per [`AUTOSCROLL_STEP`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Autoscroll {
    pub pane: SelectPane,
    pub dir: EdgeDir,
    pub x: u16,
    pub last: Instant,
}

/// What the bottom-right toast says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToastKind {
    /// A successful copy of `chars` characters spanning `lines` lines.
    Copied { chars: usize, lines: usize },
    /// A warning (copy failed, copy delayed, selection lost).
    Warn(String),
}

impl ToastKind {
    pub fn copied(text: &str) -> Self {
        Self::Copied {
            chars: text.chars().count(),
            lines: text.split('\n').count(),
        }
    }

    /// The full toast text, then shorter fallbacks.
    pub fn texts(&self) -> Vec<String> {
        match self {
            Self::Copied { chars, lines } => {
                let full = if *lines > 1 {
                    format!("✓ Copied {lines} lines")
                } else if *chars == 1 {
                    "✓ Copied 1 char".to_string()
                } else {
                    format!("✓ Copied {chars} chars")
                };
                vec![full, "✓ Copied".to_string()]
            }
            Self::Warn(msg) => vec![msg.clone()],
        }
    }

    pub fn is_warn(&self) -> bool {
        matches!(self, Self::Warn(_))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Toast {
    pub kind: ToastKind,
    pub expires_at: Instant,
}

pub const SELECTION_LOST: &str = "Selection lost: content changed";

/// Shared empty draft returned for channels (or agent selections) with no stored draft.
static EMPTY_COMPOSER: LazyLock<Composer> = LazyLock::new(Composer::new);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AppAction {
    None,
    SelectionChanged,
    SendDirectorMessage(DirectorDraft),
    SendChannelMessage {
        channel_id: String,
        draft: DirectorDraft,
    },
    /// Read an image (or text) from the OS clipboard off the UI thread (live mode only).
    /// `channel_id` is the draft the result lands in (`"general"` for the Dashboard).
    ReadClipboard {
        channel_id: String,
    },
    /// Load a dropped/pasted local image path off the UI thread (live mode only). `raw` is the
    /// original pasted text, inserted verbatim if the path is not a readable image.
    /// `channel_id` is the draft the result lands in (`"general"` for the Dashboard).
    IngestPath {
        path: PathBuf,
        raw: String,
        channel_id: String,
    },
    /// Copy a finished text selection to the clipboard (OSC 52 + local tool in live mode;
    /// simulated headlessly).
    CopySelection {
        text: String,
    },
    /// File `Upgrade Autobuild to <ver>` off the UI thread (live mode only; headless only
    /// shows the admitted job).
    FileUpgradeTicket {
        job_id: u64,
        current: String,
        update: std::sync::Arc<crate::updates::AvailableUpdate>,
    },
    /// Request a `now` restart off the UI thread (live mode only).
    RequestRestartNow {
        job_id: u64,
        version: Option<String>,
    },
    /// Open (creating if needed) the DM with `peer` (`ab dm open` semantics, ADR 025), then
    /// select it with its composer focused. Live mode runs it off the UI thread.
    OpenDm {
        peer: String,
    },
    Quit,
}

#[derive(Debug, Clone)]
pub struct App {
    pub builds: Vec<Build>,
    pub build_turn_runs: BTreeMap<String, Vec<TurnRun>>,
    pub queued_build_ids: HashSet<String>,
    /// DESIGN STUB (agents pane): see [`TuiDataSnapshot::channel_turns`].
    pub channel_turns: BTreeMap<String, Vec<TurnRun>>,
    pub queued_channels: HashSet<String>,
    pub tickets: Vec<Ticket>,
    pub channels: Vec<TuiChannelSummary>,
    pub active_turn_runs: Vec<TurnRun>,

    // Always-available Director Briefing + Chat (`#general`)
    pub director_briefing: Option<String>,
    pub director_messages: Vec<Message>,
    pub director_active: bool,
    pub general_reply_state: ChannelReplyState,
    pub director_last_seen_at: Option<String>,
    pub runner_overrides: Vec<RunnerOverride>,
    pub build_runner_overrides: Vec<BuildRunnerOverride>,
    pub spawn_runner_overrides: Vec<SpawnOverrideItem>,
    pub director_fallback_hold: Option<DirectorFallbackHold>,
    /// The Board's stored display timezone; UTC until the first snapshot.
    pub display_tz: chrono_tz::Tz,

    // Loaded Channels tab content (when `channels_open` is true)
    pub loaded_channel_id: Option<String>,
    pub loaded_channel_pinned_summary: Option<String>,
    pub loaded_channel_messages: Vec<Message>,
    pub loaded_channel_build: Option<Build>,
    pub loaded_channel_receipt: Option<LoadedVerifyReceipt>,
    pub loaded_channel_reply_state: ChannelReplyState,
    pub channel_config: std::collections::BTreeMap<String, crate::config::ChannelConfig>,
    pub loaded_agent_turn: Option<TurnRun>,
    pub loaded_agent_events: Vec<TurnStreamEvent>,
    pub loaded_agent_raw_lines: Vec<String>,
    /// Absolute index of `loaded_agent_events[0]` in the tailed transcript.
    pub loaded_agent_events_base: u64,
    /// Transcript reset counter; a change invalidates every transcript anchor.
    pub loaded_agent_epoch: u32,
    /// Absolute line number of `loaded_agent_raw_lines[0]`.
    pub loaded_agent_raw_start: u64,
    /// Running token total of the tailed transcript, shown while the turn is still running.
    pub loaded_agent_live_tokens: Option<i64>,

    // Main screen navigation & layout state
    pub tabs_focused: bool,
    pub focus: FocusPane,
    pub gantt_window: GanttWindow,
    pub gantt_scroll_offset_secs: i64,
    /// Timeline columns of the last rendered Gantt (`0` before the first frame), so keyboard
    /// zoom and scroll use the window the user sees.
    pub gantt_bar_cols: usize,
    pub collapsed_branches: HashSet<String>,
    pub selected_build_slug: Option<String>,

    pub briefing_scroll: u16,
    pub briefing_max_scroll: u16,
    pub director_chat_scroll: u16,
    pub director_chat_max_scroll: u16,
    pub director_chat_follow_bottom: bool,

    // Channels tab state (`f` or `Enter` on a build, or the top-level `Channels` tab)
    pub channels_open: bool,
    pub channels_focus: ChannelsFocus,
    pub selected_feed: FeedLoadTarget,
    /// Sticky agent turn kept visible in the Channels sidebar if a focused running agent finishes
    /// while the Channels tab is open, cleared automatically when switching feeds or closing the Channels tab.
    pub pinned_agent_turn: Option<TurnRun>,
    pub feed_scroll: u16,
    pub feed_max_scroll: u16,
    pub feed_follow_bottom: bool,
    pub feed_pinned_scroll: u16,
    pub feed_pinned_max_scroll: u16,
    pub feed_receipt_view: bool,
    pub agent_raw_mode: bool,

    // Tickets tab state (`2` or the top-level `Tickets` tab)
    pub tickets_open: bool,
    pub tickets_focus: TicketsFocus,
    pub selected_ticket_id: Option<String>,
    pub hovered_ticket_id: Option<String>,
    pub ticket_detail_scroll: u16,
    pub ticket_detail_max_scroll: u16,
    /// A ticket opened from a link that is not in the Tickets sidebar (`done`, `closed`,
    /// `icebox`). It stays selected across snapshot refreshes while it still exists, until
    /// a sidebar ticket is picked or the Tickets tab is left.
    pub pinned_ticket_id: Option<String>,
    /// Mouse position over a ticket link and the surface it was on; the link at that
    /// position in the current frame renders with the hover style.
    pub hovered_ticket_link: Option<(LinkOwner, Position)>,

    // Single @director composer input (also shared when viewing `#general` in Channels)
    pub composer: Composer,
    pub last_composer_width: usize,
    /// Per-channel drafts for non-`#general` channels in the Channels tab, keyed by channel id.
    /// Never holds `"general"`, which shares `composer` with the Dashboard.
    pub channel_drafts: HashMap<String, Composer>,
    pub last_feed_composer_width: usize,
    pub status_notice: Option<String>,
    /// Renders `status_notice` as a warning instead of a success notice.
    pub status_notice_warn: bool,
    /// A `SendDirectorMessage` was returned and its result has not been applied yet.
    pub send_pending: bool,
    /// Ingest outcomes that arrived while a send was pending, with their target channel;
    /// applied after it finishes.
    pub deferred_ingest: Vec<(String, IngestOutcome)>,
    /// Target channel draft of each in-flight ingest request, keyed by the worker's job id.
    pub ingest_targets: HashMap<u64, String>,

    // Mouse hover & double-click tracking
    pub hovered_build_slug: Option<String>,
    pub hovered_feed_item: Option<FeedItem>,
    pub last_build_click: Option<(String, Instant)>,

    pub should_quit: bool,
    pub fixture_label: Option<String>,
    pub supervisor_logs: Vec<SupervisorLogEntry>,
    pub supervisor_stopped: bool,
    pub last_error: Option<String>,

    /// Whether the terminal supports 24-bit color, used for the smooth `● working` pulse.
    /// Set once by `run_live` from `COLORTERM`; headless/`TestBackend` rendering keeps the
    /// deterministic default `false` (slow `●`/`◉` fallback).
    pub truecolor: bool,
    /// Elapsed time driving the `● working` pulse animation phase. Updated before each draw
    /// by `run_live`; headless/`TestBackend` rendering keeps the deterministic default zero.
    pub anim_elapsed: Duration,
    /// Peak/trough endpoints for the truecolor pulse. Defaults to the muted-teal fallback;
    /// `run_live` replaces it when the terminal answers the OSC 4/11 color probe.
    pub pulse_palette: PulsePalette,
    /// Fixed wall-clock instant for deterministic headless renders (`--fixture
    /// --dump-frame`). `None` (the default, and always for live sessions) reads the real clock.
    pub fixed_now: Option<DateTime<Utc>>,
    /// Fixed monotonic instant for tests (double-click windows, toast and auto-scroll
    /// timing). `None` reads the real clock.
    pub fixed_instant: Option<Instant>,

    // Mouse text selection & copy toast
    pub text_selection: Option<TextSelection>,
    pub mouse_press: Option<Press>,
    pub click_history: Option<ClickHistory>,
    pub autoscroll: Option<Autoscroll>,
    pub toast: Option<Toast>,
    /// Bumped whenever the visible content is replaced (tab, channel, ticket, view toggle,
    /// resize, transcript reset). Selections and presses from an older epoch never act.
    pub view_epoch: u64,
    // Update & restart badge, Update modal and update jobs (ADR 021 §2)
    /// The checker's newest release (or a fixture's mock), refreshed before every draw.
    pub available_update: Option<std::sync::Arc<crate::updates::AvailableUpdate>>,
    pub supervisor_runtime: Option<crate::board::restart::SupervisorRuntime>,
    pub restart_request: Option<crate::board::restart::RestartRequest>,
    pub update_modal: Option<UpdateModal>,
    /// The one update job (filing or restart) admitted and not yet finished.
    pub update_jobs: UpdateJobs,
    pub next_update_modal_id: u64,
    /// This TUI clicked `↻ Restart`; shows `↻ Restarting…` until the supervisor takes over.
    pub restart_clicked: bool,
    /// The supervisor incarnation `restart_clicked` was aimed at.
    pub restart_click_holder: Option<String>,
    /// The foreground `ab up` TUI, whose draft flag the supervisor reads.
    pub restart_foreground: bool,

    /// The open `New chat` DM picker (ADR 025, interface.md §2).
    pub dm_picker: Option<super::dm::DmPicker>,
    /// Enabled reactive custom roles `(name, description)` the user can DM.
    pub dm_reactive_roles: Vec<(String, String)>,
    /// The peer of a DM open running off the UI thread; a second open is ignored meanwhile.
    pub dm_open_pending: Option<String>,

    /// Test override standing in for an open overlay modal in [`App::modal_open`].
    #[cfg(test)]
    pub test_modal_open: bool,
}

/// Returns true when a `COLORTERM` value advertises 24-bit color (`truecolor` / `24bit`).
pub fn colorterm_supports_truecolor(colorterm: Option<&str>) -> bool {
    colorterm.is_some_and(|v| {
        let v = v.to_ascii_lowercase();
        v.contains("truecolor") || v.contains("24bit")
    })
}

impl App {
    pub fn new(fixture_label: Option<String>) -> Self {
        Self {
            builds: Vec::new(),
            build_turn_runs: BTreeMap::new(),
            queued_build_ids: HashSet::new(),
            channel_turns: BTreeMap::new(),
            queued_channels: HashSet::new(),
            tickets: Vec::new(),
            channels: Vec::new(),
            active_turn_runs: Vec::new(),
            director_briefing: None,
            director_messages: Vec::new(),
            director_active: false,
            general_reply_state: ChannelReplyState::Idle,
            director_last_seen_at: None,
            runner_overrides: Vec::new(),
            build_runner_overrides: Vec::new(),
            spawn_runner_overrides: Vec::new(),
            director_fallback_hold: None,
            display_tz: chrono_tz::Tz::UTC,
            loaded_channel_id: None,
            loaded_channel_pinned_summary: None,
            loaded_channel_messages: Vec::new(),
            loaded_channel_build: None,
            loaded_channel_receipt: None,
            loaded_channel_reply_state: ChannelReplyState::Idle,
            channel_config: Default::default(),
            loaded_agent_turn: None,
            loaded_agent_events: Vec::new(),
            loaded_agent_raw_lines: Vec::new(),
            loaded_agent_events_base: 0,
            loaded_agent_epoch: 0,
            loaded_agent_raw_start: 0,
            loaded_agent_live_tokens: None,
            tabs_focused: false,
            focus: FocusPane::Builds,
            gantt_window: GanttWindow::Auto,
            gantt_bar_cols: 0,
            gantt_scroll_offset_secs: 0,
            collapsed_branches: HashSet::new(),
            selected_build_slug: None,
            briefing_scroll: 0,
            briefing_max_scroll: 0,
            director_chat_scroll: 0,
            director_chat_max_scroll: 0,
            director_chat_follow_bottom: true,
            // DESIGN STUB (unified dashboard): the channels UI is always open under the Agents
            // pane, with #general selected and the Agents pane focused.
            channels_open: true,
            channels_focus: ChannelsFocus::Agents,
            selected_feed: FeedLoadTarget::Channel("general".to_string()),
            pinned_agent_turn: None,
            feed_scroll: 0,
            feed_max_scroll: 0,
            feed_follow_bottom: true,
            feed_pinned_scroll: 0,
            feed_pinned_max_scroll: 0,
            feed_receipt_view: false,
            agent_raw_mode: false,
            tickets_open: false,
            tickets_focus: TicketsFocus::List,
            selected_ticket_id: None,
            hovered_ticket_id: None,
            ticket_detail_scroll: 0,
            ticket_detail_max_scroll: 0,
            pinned_ticket_id: None,
            hovered_ticket_link: None,
            composer: Composer::new(),
            last_composer_width: 60,
            channel_drafts: HashMap::new(),
            last_feed_composer_width: 60,
            status_notice: None,
            status_notice_warn: false,
            send_pending: false,
            deferred_ingest: Vec::new(),
            ingest_targets: HashMap::new(),
            hovered_build_slug: None,
            hovered_feed_item: None,
            last_build_click: None,
            should_quit: false,
            fixture_label,
            supervisor_logs: Vec::new(),
            supervisor_stopped: false,
            last_error: None,
            truecolor: false,
            anim_elapsed: Duration::ZERO,
            pulse_palette: PulsePalette::default(),
            fixed_now: None,
            fixed_instant: None,
            text_selection: None,
            mouse_press: None,
            click_history: None,
            autoscroll: None,
            toast: None,
            view_epoch: 0,
            available_update: None,
            supervisor_runtime: None,
            restart_request: None,
            update_modal: None,
            update_jobs: UpdateJobs::default(),
            next_update_modal_id: 0,
            restart_clicked: false,
            restart_click_holder: None,
            restart_foreground: false,
            dm_picker: None,
            dm_reactive_roles: Vec::new(),
            dm_open_pending: None,
            #[cfg(test)]
            test_modal_open: false,
        }
    }

    /// Whether a centered overlay modal is open. This is the single list of overlay modals:
    /// every overlay must be added here, because an open modal defers a `when_idle` restart
    /// through [`App::has_unsent_draft`]. The Channels and Tickets tabs are top-level tabs, not
    /// modals, and never count. Overlays: the Update modal and the `New chat` DM picker.
    pub fn modal_open(&self) -> bool {
        #[cfg(test)]
        if self.test_modal_open {
            return true;
        }
        self.update_modal.is_some() || self.dm_picker.is_some()
    }

    /// Whether a restart now could lose user input (ADR 021 §4): a non-empty draft or pending
    /// attachment in any composer, a send in flight, a paste or drop being ingested, a mouse
    /// drag, an open modal, or an update job (upgrade ticket filing or restart request) in
    /// flight.
    pub fn has_unsent_draft(&self) -> bool {
        self.composer.has_draft()
            || self.channel_drafts.values().any(|c| c.has_draft())
            || self.send_pending
            || !self.ingest_targets.is_empty()
            || self.mouse_press.is_some()
            || self.autoscroll.is_some()
            || self.modal_open()
            || self.update_jobs.busy()
    }

    /// The wall-clock instant used for time-relative rendering and Gantt navigation:
    /// [`App::fixed_now`] when set, otherwise the real current time.
    pub fn now(&self) -> DateTime<Utc> {
        self.fixed_now.unwrap_or_else(Utc::now)
    }

    /// Pins (or with `None`, releases) the clock returned by [`App::now`].
    pub fn set_fixed_now(&mut self, now: Option<DateTime<Utc>>) {
        self.fixed_now = now;
    }

    pub fn apply_snapshot(&mut self, snap: TuiDataSnapshot) {
        self.builds = snap.builds;
        self.build_turn_runs = snap.build_turn_runs;
        self.queued_build_ids = snap.queued_build_ids;
        self.channel_turns = snap.channel_turns;
        self.queued_channels = snap.queued_channels;
        self.tickets = snap.tickets;
        self.channels = snap.channels;
        self.active_turn_runs = snap.active_turn_runs;
        self.director_briefing = snap.director_briefing;
        self.director_messages = snap.director_messages;
        self.director_active = snap.director_active;
        self.general_reply_state = snap.general_reply_state;
        self.director_last_seen_at = snap.director_last_seen_at;
        self.runner_overrides = snap.runner_overrides;
        self.build_runner_overrides = snap.build_runner_overrides;
        self.spawn_runner_overrides = snap.spawn_runner_overrides;
        self.director_fallback_hold = snap.director_fallback_hold;
        self.display_tz = snap.display_tz;
        self.apply_restart_rows(snap.supervisor_runtime, snap.restart_request);
        self.loaded_channel_id = snap.loaded_channel_id;
        self.loaded_channel_pinned_summary = snap.loaded_channel_pinned_summary;
        self.loaded_channel_messages = snap.loaded_channel_messages;
        self.loaded_channel_build = snap.loaded_channel_build;
        self.loaded_channel_receipt = snap.loaded_channel_receipt;
        self.loaded_channel_reply_state = snap.loaded_channel_reply_state;
        self.channel_config = snap.channel_config;
        self.dm_reactive_roles = snap.dm_reactive_roles;
        let prev_turn = self.loaded_agent_turn.as_ref().map(|t| t.id.clone());
        let prev_epoch = self.loaded_agent_epoch;
        self.loaded_agent_turn = snap.loaded_agent_turn.clone();
        self.loaded_agent_events = snap.loaded_agent_events;
        self.loaded_agent_raw_lines = snap.loaded_agent_raw_lines;
        self.loaded_agent_events_base = snap.loaded_agent_events_base;
        self.loaded_agent_epoch = snap.loaded_agent_epoch;
        self.loaded_agent_raw_start = snap.loaded_agent_raw_start;
        self.loaded_agent_live_tokens = snap.loaded_agent_live_tokens;
        if prev_turn != self.loaded_agent_turn.as_ref().map(|t| t.id.clone())
            || prev_epoch != self.loaded_agent_epoch
        {
            self.bump_view_epoch();
        }

        // Sticky focused agent handling: if the currently selected `@agent` stopped running
        // while the Channels tab is open, keep it pinned until the user switches feeds or closes
        // the Channels tab.
        if !self.channels_open {
            self.pinned_agent_turn = None;
        } else {
            match &self.selected_feed {
                FeedLoadTarget::Agent(turn_id) => {
                    let still_running = self.active_turn_runs.iter().any(|t| t.id == *turn_id);
                    if still_running {
                        self.pinned_agent_turn = None;
                    } else if let Some(turn) = &snap.loaded_agent_turn {
                        if turn.id == *turn_id {
                            self.pinned_agent_turn = Some(turn.clone());
                        } else {
                            self.pinned_agent_turn = None;
                        }
                    } else if self
                        .pinned_agent_turn
                        .as_ref()
                        .is_some_and(|p| p.id != *turn_id)
                    {
                        self.pinned_agent_turn = None;
                    }
                }
                FeedLoadTarget::Channel(_) => {
                    self.pinned_agent_turn = None;
                }
            }
        }

        // Maintain valid selections for Builds and Channels.
        self.reconcile_selected_build();
        self.reconcile_selected_feed();
        self.reconcile_selected_ticket();

        if self.active_channel_receipt().is_none() {
            self.feed_receipt_view = false;
        }
    }

    /// Returns the loaded `Build` for the currently selected channel only if the snapshot
    /// matches the active channel selection (preventing stale headers after a failed reload).
    pub fn active_channel_build(&self) -> Option<&Build> {
        match &self.selected_feed {
            FeedLoadTarget::Channel(cid)
                if self.loaded_channel_id.as_deref() == Some(cid.as_str()) =>
            {
                self.loaded_channel_build.as_ref()
            }
            _ => None,
        }
    }

    /// Returns the loaded `VerifyReceipt` for the currently selected channel only if the
    /// snapshot matches the active channel selection.
    pub fn active_channel_receipt(&self) -> Option<&LoadedVerifyReceipt> {
        match &self.selected_feed {
            FeedLoadTarget::Channel(cid)
                if self.loaded_channel_id.as_deref() == Some(cid.as_str()) =>
            {
                self.loaded_channel_receipt.as_ref()
            }
            _ => None,
        }
    }

    /// Returns the wake-backed reply state of the currently selected channel only if the
    /// snapshot matches the active channel selection (no carry-over after switching).
    pub fn active_channel_reply_state(&self) -> ChannelReplyState {
        match &self.selected_feed {
            FeedLoadTarget::Channel(cid)
                if self.loaded_channel_id.as_deref() == Some(cid.as_str()) =>
            {
                self.loaded_channel_reply_state
            }
            _ => ChannelReplyState::Idle,
        }
    }

    /// True while the currently visible channel (Dashboard `#general`, or the Channels-selected
    /// `#channel`) shows a Replying indicator, which drives the fast animation poll. The
    /// Tickets tab shows no channel, and the Verify Receipt inspector hides the indicator, so
    /// neither ever requests the fast poll.
    pub fn visible_channel_replying(&self) -> bool {
        match self.active_tab() {
            ScreenTab::Channels => {
                let receipt_view =
                    self.feed_receipt_view && self.active_channel_receipt().is_some();
                !receipt_view && self.active_channel_reply_state() == ChannelReplyState::Replying
            }
            ScreenTab::Dashboard => self.general_reply_state == ChannelReplyState::Replying,
            ScreenTab::Tickets => false,
        }
    }

    /// True when the Channels tab's right pane is focused on a `#channel` (not receipt view)
    /// so its inline channel composer is actively capturing input.
    pub fn is_feed_channel_composer_active(&self) -> bool {
        self.channels_open
            && !self.tabs_focused
            && self.channels_focus == ChannelsFocus::View
            && matches!(self.selected_feed, FeedLoadTarget::Channel(_))
            && !(self.feed_receipt_view && self.active_channel_receipt().is_some())
    }

    /// The draft for `channel_id` (`#general` shares the Dashboard composer). Channels
    /// without a stored draft read as an empty composer.
    pub fn draft_for(&self, channel_id: &str) -> &Composer {
        if channel_id == "general" {
            return &self.composer;
        }
        self.channel_drafts
            .get(channel_id)
            .unwrap_or_else(|| &*EMPTY_COMPOSER)
    }

    fn draft_for_mut(&mut self, channel_id: &str) -> &mut Composer {
        if channel_id == "general" {
            return &mut self.composer;
        }
        self.channel_drafts
            .entry(channel_id.to_owned())
            .or_default()
    }

    /// The Channels-selected channel id, or `None` when an agent turn is selected.
    fn selected_channel_id(&self) -> Option<&str> {
        match &self.selected_feed {
            FeedLoadTarget::Channel(cid) => Some(cid.as_str()),
            FeedLoadTarget::Agent(_) => None,
        }
    }

    /// The channel whose draft a paste or clipboard read targets right now: the Channels-selected
    /// channel while its composer is active, otherwise the Dashboard's `#general`.
    fn paste_target(&self) -> String {
        if self.is_feed_channel_composer_active()
            && let Some(cid) = self.selected_channel_id()
        {
            return cid.to_owned();
        }
        "general".to_owned()
    }

    /// Returns the composer associated with the currently selected channel in Channels
    /// (`#general` shares the Dashboard composer; other channels keep their own draft).
    pub fn active_feed_composer(&self) -> &Composer {
        self.selected_channel_id()
            .map_or(&*EMPTY_COMPOSER, |cid| self.draft_for(cid))
    }

    /// The selected channel's draft and wrap width, or `None` when an agent turn is selected.
    fn active_feed_composer_mut(&mut self) -> Option<(&mut Composer, usize)> {
        let channel_id = self.selected_channel_id()?.to_owned();
        let width = self.last_feed_composer_width.max(8);
        Some((self.draft_for_mut(&channel_id), width))
    }

    /// Syncs layout-dependent bounds computed during the latest frame render so keyboard
    /// scrolling and composer cursor movement match the exact rendered viewport.
    pub fn sync_layout_metrics(&mut self, hits: &HitRegions) {
        if hits.selection_invalid {
            self.selection_lost();
        }
        if let Some(geom) = &hits.composer_geometry {
            self.last_composer_width = geom.text_width;
        }
        if let Some(geom) = &hits.modal_composer_geometry {
            self.last_feed_composer_width = geom.text_width;
        }
        self.sync_update_modal_metrics(hits);
        if hits.gantt_bar_cols > 0 {
            self.gantt_bar_cols = hits.gantt_bar_cols;
        }
        self.briefing_max_scroll = hits.briefing_max_scroll;
        self.briefing_scroll = self.briefing_scroll.min(self.briefing_max_scroll);
        self.feed_pinned_max_scroll = hits.modal_pinned_max_scroll;
        self.feed_pinned_scroll = self.feed_pinned_scroll.min(self.feed_pinned_max_scroll);
        self.ticket_detail_max_scroll = hits.tickets_detail_max_scroll;
        self.ticket_detail_scroll = self.ticket_detail_scroll.min(self.ticket_detail_max_scroll);

        self.director_chat_max_scroll = hits.director_chat_max_scroll;
        if self.director_chat_follow_bottom {
            self.director_chat_scroll = self.director_chat_max_scroll;
        } else {
            self.director_chat_scroll =
                self.director_chat_scroll.min(self.director_chat_max_scroll);
        }

        self.feed_max_scroll = hits.modal_view_max_scroll;
        if self.feed_follow_bottom {
            self.feed_scroll = self.feed_max_scroll;
        } else {
            self.feed_scroll = self.feed_scroll.min(self.feed_max_scroll);
        }
    }

    pub fn gantt_max_age_secs(&self, rows: &[BuildTreeRow<'_>], now: DateTime<Utc>) -> i64 {
        let mut max_age: i64 = 0;
        let age_ceil = |raw: &str| -> Option<i64> {
            let dt = DateTime::parse_from_rfc3339(raw).ok()?.with_timezone(&Utc);
            let ms = (now - dt).num_milliseconds();
            Some(if ms <= 0 { 0 } else { (ms + 999) / 1000 })
        };
        for row in rows {
            let b = row.build;
            if let Some(age) = age_ceil(&b.created_at) {
                max_age = max_age.max(age);
            }
            if let Some(turns) = self.build_turn_runs.get(&b.id)
                && let Some(first) = turns.first()
                && let Some(age) = age_ceil(&first.started_at)
            {
                max_age = max_age.max(age);
            }
            for ts in &row.landed_timestamps {
                if let Some(age) = age_ceil(ts) {
                    max_age = max_age.max(age);
                }
            }
        }
        max_age
    }

    /// The Gantt window at the timeline width of the last rendered frame.
    pub fn gantt_window_secs(&self, rows: &[BuildTreeRow<'_>], now: DateTime<Utc>) -> i64 {
        self.gantt_window_secs_for(rows, now, self.gantt_bar_cols)
    }

    /// The Gantt window for a timeline `bar_cols` wide (`0`: unknown). `Auto` picks the
    /// smallest bucket that holds every visible build's history, but never more than
    /// [`GANTT_AUTO_MAX_SECS_PER_COL`] per column, so a narrow timeline zooms in on recent
    /// work (older history scrolls) instead of squeezing phases into slivers.
    pub fn gantt_window_secs_for(
        &self,
        rows: &[BuildTreeRow<'_>],
        now: DateTime<Utc>,
        bar_cols: usize,
    ) -> i64 {
        if let GanttWindow::Minutes(m) = self.gantt_window {
            return (m.max(1)) * 60;
        }
        let max_age = self.gantt_max_age_secs(rows, now);
        const BUCKETS: &[i64] = &[5 * 60, 10 * 60, 15 * 60, 20 * 60, 30 * 60, 45 * 60, 60 * 60];
        let fit = BUCKETS[1..]
            .iter()
            .copied()
            .find(|&b| max_age <= b)
            .unwrap_or(60 * 60);
        if bar_cols == 0 {
            return fit;
        }
        let cap = bar_cols as i64 * GANTT_AUTO_MAX_SECS_PER_COL;
        let capped = BUCKETS
            .iter()
            .copied()
            .rev()
            .find(|&b| b <= cap)
            .unwrap_or(BUCKETS[0]);
        fit.min(capped)
    }

    pub fn gantt_max_scroll_secs(&self, rows: &[BuildTreeRow<'_>], now: DateTime<Utc>) -> i64 {
        self.gantt_max_scroll_secs_for(rows, now, self.gantt_bar_cols)
    }

    fn gantt_max_scroll_secs_for(
        &self,
        rows: &[BuildTreeRow<'_>],
        now: DateTime<Utc>,
        bar_cols: usize,
    ) -> i64 {
        (self.gantt_max_age_secs(rows, now) - self.gantt_window_secs_for(rows, now, bar_cols))
            .max(0)
    }

    pub fn gantt_effective_offset_secs(
        &self,
        rows: &[BuildTreeRow<'_>],
        now: DateTime<Utc>,
    ) -> i64 {
        self.gantt_effective_offset_secs_for(rows, now, self.gantt_bar_cols)
    }

    pub fn gantt_effective_offset_secs_for(
        &self,
        rows: &[BuildTreeRow<'_>],
        now: DateTime<Utc>,
        bar_cols: usize,
    ) -> i64 {
        self.gantt_scroll_offset_secs
            .clamp(0, self.gantt_max_scroll_secs_for(rows, now, bar_cols))
    }

    fn gantt_scroll_step_secs(window_secs: i64) -> i64 {
        if window_secs <= 15 * 60 {
            60
        } else if window_secs <= 30 * 60 {
            300
        } else if window_secs <= 60 * 60 {
            600
        } else {
            1800
        }
    }

    fn clamp_gantt_scroll(&mut self, now: DateTime<Utc>) {
        let max_scroll = {
            let rows = self.visible_build_rows();
            self.gantt_max_scroll_secs(&rows, now)
        };
        self.gantt_scroll_offset_secs = self.gantt_scroll_offset_secs.clamp(0, max_scroll);
    }

    pub fn scroll_gantt_left(&mut self) {
        let now = self.now();
        let rows = self.visible_build_rows();
        let window_secs = self.gantt_window_secs(&rows, now);
        let max_scroll = self.gantt_max_scroll_secs(&rows, now);
        if max_scroll <= 0 {
            self.gantt_scroll_offset_secs = 0;
            return;
        }
        let step = Self::gantt_scroll_step_secs(window_secs);
        self.gantt_scroll_offset_secs = (self.gantt_scroll_offset_secs + step).min(max_scroll);
    }

    pub fn scroll_gantt_right(&mut self) {
        let now = self.now();
        let rows = self.visible_build_rows();
        let window_secs = self.gantt_window_secs(&rows, now);
        let max_scroll = self.gantt_max_scroll_secs(&rows, now);
        if max_scroll <= 0 {
            self.gantt_scroll_offset_secs = 0;
            return;
        }
        let step = Self::gantt_scroll_step_secs(window_secs);
        self.gantt_scroll_offset_secs = self
            .gantt_scroll_offset_secs
            .min(max_scroll)
            .saturating_sub(step);
    }

    pub fn apply_agent_stream(
        &mut self,
        agent_turn: Option<TurnRun>,
        events: Vec<TurnStreamEvent>,
        raw_lines: Vec<String>,
        pos: AgentStreamPos,
    ) {
        let turn_changed =
            self.loaded_agent_turn.as_ref().map(|t| &t.id) != agent_turn.as_ref().map(|t| &t.id);
        let epoch_changed = self.loaded_agent_epoch != pos.epoch;
        self.loaded_agent_turn = agent_turn;
        self.loaded_agent_events = events;
        self.loaded_agent_raw_lines = raw_lines;
        self.loaded_agent_events_base = pos.events_base;
        self.loaded_agent_epoch = pos.epoch;
        self.loaded_agent_raw_start = pos.raw_start;
        if turn_changed || epoch_changed {
            self.bump_view_epoch();
        }
    }

    /// Returns the feed target to load/tail when the Channels tab is open, or `None` when closed.
    pub fn active_feed_load_target(&self) -> Option<&FeedLoadTarget> {
        if self.channels_open {
            Some(&self.selected_feed)
        } else {
            None
        }
    }

    /// Builds shown in the top Gantt pane: active (non-merged, non-aborted) builds,
    /// plus the currently selected build if it transitioned to merged/aborted while the Builds
    /// pane is focused.
    pub fn visible_builds(&self) -> Vec<&Build> {
        let sticky_selected = !self.tabs_focused
            && !self.channels_open
            && !self.tickets_open
            && self.focus == FocusPane::Builds;
        self.builds
            .iter()
            .filter(|b| {
                let is_done = matches!(b.status.as_str(), "merged" | "aborted");
                if !is_done {
                    return true;
                }
                sticky_selected && self.selected_build_slug.as_deref() == Some(b.slug.as_str())
            })
            .collect()
    }

    /// Returns whether `build` acts as an integration branch (targeted by at least one
    /// non-aborted child build).
    pub fn is_integration_branch(&self, build: &Build) -> bool {
        self.builds.iter().any(|other| {
            other.id != build.id && other.target_branch == build.branch && other.status != "aborted"
        })
    }

    /// Builds arranged into a display tree grouping child builds underneath their parent
    /// integration branch (`child.target_branch == parent.branch`).
    pub fn visible_build_rows(&self) -> Vec<BuildTreeRow<'_>> {
        let visible = self.visible_builds();
        let visible_ids: HashSet<&str> = visible.iter().map(|b| b.id.as_str()).collect();
        let branch_to_visible_parent: HashMap<&str, &str> = visible
            .iter()
            .map(|b| (b.branch.as_str(), b.id.as_str()))
            .collect();

        let mut all_children_by_branch: HashMap<&str, Vec<&Build>> = HashMap::new();
        for b in &self.builds {
            all_children_by_branch
                .entry(b.target_branch.as_str())
                .or_default()
                .push(b);
        }

        let mut visible_children: HashMap<&str, Vec<&Build>> = HashMap::new();
        let mut roots: Vec<&Build> = Vec::new();
        for b in &visible {
            if let Some(&parent_id) = branch_to_visible_parent.get(b.target_branch.as_str())
                && parent_id != b.id
            {
                visible_children.entry(parent_id).or_default().push(b);
            } else {
                roots.push(b);
            }
        }

        roots.sort_by_key(|b| !all_children_by_branch.contains_key(b.branch.as_str()));

        let mut rows = Vec::with_capacity(visible.len());
        let mut visited: HashSet<&str> = HashSet::new();

        #[allow(clippy::too_many_arguments)]
        fn push_subtree<'a>(
            app: &'a App,
            node: &'a Build,
            depth: usize,
            is_last_sibling: bool,
            ancestor_has_more: &[bool],
            visible_children: &HashMap<&str, Vec<&'a Build>>,
            all_children_by_branch: &HashMap<&str, Vec<&'a Build>>,
            visited: &mut HashSet<&'a str>,
            rows: &mut Vec<BuildTreeRow<'a>>,
        ) {
            if !visited.insert(node.id.as_str()) {
                return;
            }
            let all_kids = all_children_by_branch
                .get(node.branch.as_str())
                .map(|v| {
                    v.iter()
                        .copied()
                        .filter(|c| c.id != node.id)
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            let non_aborted_kids: Vec<&Build> = all_kids
                .iter()
                .copied()
                .filter(|c| c.status != "aborted")
                .collect();
            let has_visible_kids = visible_children
                .get(node.id.as_str())
                .is_some_and(|kids| !kids.is_empty());
            let is_integration = !non_aborted_kids.is_empty() || has_visible_kids;
            let total_children = non_aborted_kids.len();
            let mut landed_timestamps = Vec::new();
            for c in &non_aborted_kids {
                if c.status == "merged" {
                    landed_timestamps.push(c.updated_at.clone());
                }
            }
            let landed_children = landed_timestamps.len();
            let collapsed = is_integration && app.collapsed_branches.contains(&node.slug);

            rows.push(BuildTreeRow {
                build: node,
                depth,
                is_last_sibling,
                ancestor_has_more: ancestor_has_more.to_vec(),
                is_integration_branch: is_integration,
                collapsed,
                landed_children,
                total_children,
                landed_timestamps,
            });

            if collapsed {
                fn mark_hidden<'a>(
                    node_id: &'a str,
                    visible_children: &HashMap<&str, Vec<&'a Build>>,
                    visited: &mut HashSet<&'a str>,
                ) {
                    if let Some(kids) = visible_children.get(node_id) {
                        for kid in kids {
                            if visited.insert(kid.id.as_str()) {
                                mark_hidden(kid.id.as_str(), visible_children, visited);
                            }
                        }
                    }
                }
                mark_hidden(node.id.as_str(), visible_children, visited);
                return;
            }
            if let Some(kids) = visible_children.get(node.id.as_str()) {
                let len = kids.len();
                let mut next_ancestors = ancestor_has_more.to_vec();
                if depth > 0 {
                    next_ancestors.push(!is_last_sibling);
                }
                for (idx, kid) in kids.iter().enumerate() {
                    push_subtree(
                        app,
                        kid,
                        depth + 1,
                        idx + 1 == len,
                        &next_ancestors,
                        visible_children,
                        all_children_by_branch,
                        visited,
                        rows,
                    );
                }
            }
        }

        let root_len = roots.len();
        for (idx, root) in roots.into_iter().enumerate() {
            push_subtree(
                self,
                root,
                0,
                idx + 1 == root_len,
                &[],
                &visible_children,
                &all_children_by_branch,
                &mut visited,
                &mut rows,
            );
        }

        for b in visible {
            if !visited.contains(b.id.as_str()) && visible_ids.contains(b.id.as_str()) {
                rows.push(BuildTreeRow {
                    build: b,
                    depth: 0,
                    is_last_sibling: true,
                    ancestor_has_more: Vec::new(),
                    is_integration_branch: false,
                    collapsed: false,
                    landed_children: 0,
                    total_children: 0,
                    landed_timestamps: Vec::new(),
                });
            }
        }

        rows
    }

    /// Closed slot-ownership status vocabulary adapted from Autobuild 1.0:
    /// color encodes who owes the next move; text says why (or which active agent holds the slot).
    pub fn build_status_info(&self, b: &Build, is_integration_branch: bool) -> BuildStatusInfo {
        if b.status == "merged" {
            return BuildStatusInfo {
                label: "MERGED".to_string(),
                tone: StatusTone::Terminal,
                active_actor: None,
            };
        }
        if b.status == "aborted" {
            return BuildStatusInfo {
                label: "ABORTED".to_string(),
                tone: StatusTone::Terminal,
                active_actor: None,
            };
        }

        if let Some(turn) = self.active_turn_for_build(&b.id) {
            let role = turn.actor.split(':').next().unwrap_or("agent");
            let short_role = match role {
                "plan-reviewer" | "code-reviewer" => "review",
                "reconciler" => "reconcile",
                other => other,
            };
            return BuildStatusInfo {
                label: short_role.to_string(),
                tone: StatusTone::Held,
                active_actor: Some(turn.actor.clone()),
            };
        }

        if b.status == "blocked" {
            return BuildStatusInfo {
                label: "BLOCKED".to_string(),
                tone: StatusTone::Blocked,
                active_actor: None,
            };
        }

        if b.turns_used >= b.turns_budget && b.status != "ready_to_merge" {
            return BuildStatusInfo {
                label: "PAUSED".to_string(),
                tone: StatusTone::Waiting,
                active_actor: None,
            };
        }

        if b.status != "ready_to_merge" && self.queued_build_ids.contains(&b.id) {
            return BuildStatusInfo {
                label: "QUEUED".to_string(),
                tone: StatusTone::Requested,
                active_actor: None,
            };
        }

        if is_integration_branch && b.status != "ready_to_merge" {
            return BuildStatusInfo {
                label: "COLLECTING".to_string(),
                tone: StatusTone::Waiting,
                active_actor: None,
            };
        }

        BuildStatusInfo {
            label: "WAITING".to_string(),
            tone: StatusTone::Waiting,
            active_actor: None,
        }
    }

    pub fn selected_build_index(&self) -> Option<usize> {
        let rows = self.visible_build_rows();
        let slug = self.selected_build_slug.as_deref()?;
        rows.iter().position(|r| r.build.slug == slug)
    }

    /// Channels shown in the Channels tab sidebar: repo channels first, then build channels
    /// for active builds (or the currently selected build channel while the Channels tab is open).
    pub fn visible_channels(&self) -> Vec<&TuiChannelSummary> {
        let active_build_channels: Vec<String> = self
            .builds
            .iter()
            .filter(|b| !matches!(b.status.as_str(), "merged" | "aborted"))
            .map(|b| build_channel_id(&b.slug))
            .collect();

        self.channels
            .iter()
            .filter(|c| {
                if c.kind == "dm" {
                    // DMs render in their own `CHATS` section (`visible_dms`).
                    return false;
                }
                if c.kind == "repo" || c.kind == "custom" {
                    return true;
                }
                if self.channels_open
                    && matches!(&self.selected_feed, FeedLoadTarget::Channel(sel) if *sel == c.id)
                {
                    return true;
                }
                active_build_channels.iter().any(|bc| bc == &c.id)
            })
            .collect()
    }

    /// Running agents shown under `AGENTS` in the Channels tab sidebar, plus a sticky finished
    /// agent while the Channels tab is open and it remains selected.
    pub fn visible_agents(&self) -> Vec<(&TurnRun, bool)> {
        // DESIGN STUB (unified dashboard): running agents live in the Agents pane, so the sidebar
        // lists none; only an agent stream opened from elsewhere (pinned) still appears.
        let mut out: Vec<(&TurnRun, bool)> = Vec::new();

        if self.channels_open
            && let Some(pinned) = &self.pinned_agent_turn
            && !out.iter().any(|(t, _)| t.id == pinned.id)
        {
            out.push((pinned, false));
        }

        out
    }

    fn reconcile_selected_build(&mut self) {
        if self.selected_build_index().is_none() {
            self.selected_build_slug = self
                .visible_build_rows()
                .first()
                .map(|r| r.build.slug.clone());
        }
    }

    fn reconcile_selected_feed(&mut self) {
        if !self.channels_open {
            self.pinned_agent_turn = None;
        }

        let target_visible = match &self.selected_feed {
            FeedLoadTarget::Channel(cid) => {
                self.visible_channels().iter().any(|c| c.id == *cid)
                    || self.visible_dms().iter().any(|c| c.id == *cid)
            }
            FeedLoadTarget::Agent(tid) => self.visible_agents().iter().any(|(t, _)| t.id == *tid),
        };

        if !target_visible {
            let fallback_id = self
                .visible_channels()
                .first()
                .copied()
                .or_else(|| self.channels.first())
                .map(|c| c.id.clone())
                .unwrap_or_else(|| "general".to_string());
            let next_target = FeedLoadTarget::Channel(fallback_id);

            if self.selected_feed != next_target {
                self.bump_view_epoch();
                self.selected_feed = next_target;
                self.pinned_agent_turn = None;
                self.loaded_channel_id = None;
                self.loaded_channel_pinned_summary = None;
                self.loaded_channel_messages.clear();
                self.loaded_channel_build = None;
                self.loaded_channel_receipt = None;
                self.loaded_channel_reply_state = ChannelReplyState::Idle;
                self.loaded_agent_turn = None;
                self.loaded_agent_events.clear();
                self.loaded_agent_raw_lines.clear();
                self.loaded_agent_live_tokens = None;
                self.feed_receipt_view = false;
                self.feed_scroll = 0;
                self.feed_follow_bottom = true;
            }
        }
    }

    /// Tickets grouped for the Tickets sidebar in display order:
    /// 1. `ACTIVE` (linked to an active build or `status == "in_progress"`, ordered to match `Builds`)
    /// 2. `QUEUE` (`status == "ready"`, excluding active builds)
    /// 3. `TRIAGE` (`status == "triage"`, excluding active builds)
    pub fn grouped_tickets(&self) -> (Vec<&Ticket>, Vec<&Ticket>, Vec<&Ticket>) {
        let mut active_build_ticket_ids: Vec<&str> = Vec::new();
        let mut active_set: HashSet<&str> = HashSet::new();
        for row in self.visible_build_rows() {
            if !matches!(row.build.status.as_str(), "merged" | "aborted")
                && let Some(tid) = row.build.ticket_id.as_deref()
                && active_set.insert(tid)
            {
                active_build_ticket_ids.push(tid);
            }
        }
        // Also capture any active build whose parent branch is collapsed in `visible_build_rows`.
        for b in &self.builds {
            if !matches!(b.status.as_str(), "merged" | "aborted")
                && let Some(tid) = b.ticket_id.as_deref()
                && active_set.insert(tid)
            {
                active_build_ticket_ids.push(tid);
            }
        }

        let ticket_by_id: HashMap<&str, &Ticket> =
            self.tickets.iter().map(|t| (t.id.as_str(), t)).collect();

        let mut active: Vec<&Ticket> = Vec::new();
        let mut seen_active: HashSet<&str> = HashSet::new();
        for tid in active_build_ticket_ids {
            if let Some(&ticket) = ticket_by_id.get(tid)
                && seen_active.insert(ticket.id.as_str())
            {
                active.push(ticket);
            }
        }
        for ticket in &self.tickets {
            if ticket.status == "in_progress" && seen_active.insert(ticket.id.as_str()) {
                active.push(ticket);
            }
        }

        let mut queue: Vec<&Ticket> = Vec::new();
        let mut triage: Vec<&Ticket> = Vec::new();
        for ticket in &self.tickets {
            if seen_active.contains(ticket.id.as_str()) {
                continue;
            }
            match ticket.status.as_str() {
                "ready" => queue.push(ticket),
                "triage" => triage.push(ticket),
                _ => {}
            }
        }

        (active, queue, triage)
    }

    pub fn ordered_ticket_ids(&self) -> Vec<String> {
        let (active, queue, triage) = self.grouped_tickets();
        active
            .into_iter()
            .chain(queue)
            .chain(triage)
            .map(|t| t.id.clone())
            .collect()
    }

    pub fn selected_ticket(&self) -> Option<&Ticket> {
        let id = self.selected_ticket_id.as_deref()?;
        self.tickets.iter().find(|t| t.id == id)
    }

    pub fn active_build_for_ticket(&self, ticket_id: &str) -> Option<&Build> {
        self.builds.iter().find(|b| {
            !matches!(b.status.as_str(), "merged" | "aborted")
                && b.ticket_id.as_deref() == Some(ticket_id)
        })
    }

    /// Returns the `#build-<slug>` channel id attached to `ticket_id`, preferring an active
    /// build's channel and falling back to any build for that ticket whose channel still exists.
    pub fn channel_for_ticket(&self, ticket_id: &str) -> Option<String> {
        let build = self.active_build_for_ticket(ticket_id).or_else(|| {
            self.builds
                .iter()
                .find(|b| b.ticket_id.as_deref() == Some(ticket_id))
        })?;
        let ch_id = build_channel_id(&build.slug);
        self.channels.iter().any(|c| c.id == ch_id).then_some(ch_id)
    }

    fn reconcile_selected_ticket(&mut self) {
        let ids = self.ordered_ticket_ids();
        if let Some(sel) = self.selected_ticket_id.as_deref() {
            if ids.iter().any(|id| id == sel) {
                if self.pinned_ticket_id.as_deref().is_some_and(|p| p != sel) {
                    self.pinned_ticket_id = None;
                }
                return;
            }
            // A link-opened non-sidebar ticket stays shown while it still exists.
            if self.pinned_ticket_id.as_deref() == Some(sel)
                && self.tickets.iter().any(|t| t.id == sel)
            {
                return;
            }
        }
        self.pinned_ticket_id = None;
        self.selected_ticket_id = ids.into_iter().next();
        self.ticket_detail_scroll = 0;
    }

    /// The issue after (`down`) or before the selection in the sidebar order. A
    /// selection outside the sidebar (a pinned ticket) moves to the first sidebar issue.
    fn adjacent_ticket_id(&self, down: bool) -> Option<String> {
        let ids = self.ordered_ticket_ids();
        if ids.is_empty() {
            return None;
        }
        let curr = self
            .selected_ticket_id
            .as_deref()
            .and_then(|sel| ids.iter().position(|id| id == sel));
        let idx = match curr {
            Some(c) if down => (c + 1).min(ids.len() - 1),
            Some(c) => c.saturating_sub(1),
            None => 0,
        };
        ids.into_iter().nth(idx)
    }

    /// The surface whose rendered ticket links are live right now, or `None` when the
    /// visible screen shows no links (Channels agent transcript or Verify Receipt view, or
    /// Tickets with nothing selected).
    pub fn link_owner(&self) -> Option<LinkOwner> {
        match self.active_tab() {
            ScreenTab::Dashboard => Some(LinkOwner::Dashboard),
            ScreenTab::Channels => match &self.selected_feed {
                FeedLoadTarget::Channel(cid)
                    if !(self.feed_receipt_view && self.active_channel_receipt().is_some()) =>
                {
                    Some(LinkOwner::Channel(cid.clone()))
                }
                FeedLoadTarget::Channel(_) | FeedLoadTarget::Agent(_) => None,
            },
            ScreenTab::Tickets => self.selected_ticket_id.clone().map(LinkOwner::Ticket),
        }
    }

    fn open_link(&mut self, target: &LinkTarget) -> AppAction {
        match target {
            LinkTarget::Ticket(id) => self.open_ticket_link(id),
            LinkTarget::Channel(cid) => self.open_channel_link(cid),
        }
    }

    /// Opens a channel link: switches to the Channels tab directly onto `channel_id` and focuses
    /// the channel pane. An unknown channel leaves the screen unchanged with a warning notice.
    pub(crate) fn open_channel_link(&mut self, channel_id: &str) -> AppAction {
        if !self.channels.iter().any(|c| c.id == channel_id) {
            self.set_notice(format!("Channel #{channel_id} not found"), true);
            return AppAction::None;
        }
        self.bump_view_epoch();
        self.tickets_open = false;
        self.hovered_ticket_id = None;
        self.pinned_ticket_id = None;
        self.hovered_ticket_link = None;
        self.select_channel(channel_id.to_string());
        self.channels_open = true;
        self.channels_focus = ChannelsFocus::View;
        self.reconcile_selected_build();
        AppAction::SelectionChanged
    }

    /// Opens a ticket link: switches to the Tickets tab with the ticket shown and the detail
    /// pane focused, pinning it when it is not in the sidebar. An unknown id leaves the
    /// screen unchanged with a warning notice.
    pub(crate) fn open_ticket_link(&mut self, raw: &str) -> AppAction {
        let canonical = self
            .tickets
            .iter()
            .find(|t| t.id == raw)
            .or_else(|| self.tickets.iter().find(|t| t.id.eq_ignore_ascii_case(raw)))
            .map(|t| t.id.clone());
        let Some(canonical) = canonical else {
            self.set_notice(format!("Ticket {raw} not found"), true);
            return AppAction::None;
        };
        let action = self.switch_tab(ScreenTab::Tickets);
        self.bump_view_epoch();
        self.pinned_ticket_id =
            (!self.ordered_ticket_ids().contains(&canonical)).then(|| canonical.clone());
        self.selected_ticket_id = Some(canonical);
        self.tickets_focus = TicketsFocus::Detail;
        self.ticket_detail_scroll = 0;
        self.hovered_ticket_link = None;
        self.hovered_ticket_id = None;
        action
    }

    fn select_ticket(&mut self, id: String) {
        self.pinned_ticket_id = None;
        if self.selected_ticket_id.as_deref() != Some(id.as_str()) {
            self.selected_ticket_id = Some(id);
            self.ticket_detail_scroll = 0;
            self.bump_view_epoch();
        }
    }

    pub fn active_tab(&self) -> ScreenTab {
        if self.tickets_open {
            ScreenTab::Tickets
        } else if self.channels_open {
            ScreenTab::Channels
        } else {
            ScreenTab::Dashboard
        }
    }

    pub(super) fn switch_tab(&mut self, tab: ScreenTab) -> AppAction {
        // DESIGN STUB (unified dashboard): the Dashboard *is* the channels UI now.
        let tab = if tab == ScreenTab::Dashboard {
            ScreenTab::Channels
        } else {
            tab
        };
        if tab != self.active_tab() {
            self.bump_view_epoch();
        }
        match tab {
            ScreenTab::Dashboard => {
                let was_channels = self.channels_open;
                self.tickets_open = false;
                self.hovered_ticket_id = None;
                self.pinned_ticket_id = None;
                self.hovered_ticket_link = None;
                if was_channels {
                    self.close_channels();
                    AppAction::SelectionChanged
                } else {
                    AppAction::None
                }
            }
            ScreenTab::Channels => {
                self.tickets_open = false;
                self.hovered_ticket_id = None;
                self.pinned_ticket_id = None;
                self.hovered_ticket_link = None;
                if !self.channels_open {
                    self.open_channels_list();
                    self.channels_focus = ChannelsFocus::Agents;
                    AppAction::SelectionChanged
                } else {
                    AppAction::None
                }
            }
            ScreenTab::Tickets => {
                let was_channels = self.channels_open;
                if was_channels {
                    self.close_channels();
                }
                self.tickets_open = true;
                self.reconcile_selected_build();
                self.reconcile_selected_ticket();
                if was_channels {
                    AppAction::SelectionChanged
                } else {
                    AppAction::None
                }
            }
        }
    }

    fn set_focus(&mut self, next: FocusPane) {
        self.focus = next;
        self.reconcile_selected_build();
    }

    fn open_channels_list(&mut self) {
        self.bump_view_epoch();
        self.reconcile_selected_feed();
        self.channels_open = true;
        self.feed_receipt_view = false;
        self.channels_focus = ChannelsFocus::List;
        self.reconcile_selected_build();
    }

    /// DESIGN STUB (unified dashboard): keys while the Agents pane has focus.
    fn handle_agents_pane_key(&mut self, key: KeyEvent) -> AppAction {
        if !key.modifiers.is_empty() && key.code != KeyCode::BackTab {
            return AppAction::None;
        }
        match key.code {
            KeyCode::Char('q') => {
                self.should_quit = true;
                AppAction::Quit
            }
            KeyCode::Esc => {
                self.tabs_focused = true;
                AppAction::None
            }
            KeyCode::Char('2') => self.switch_tab(ScreenTab::Tickets),
            KeyCode::Tab => {
                self.channels_focus = ChannelsFocus::List;
                AppAction::None
            }
            KeyCode::BackTab | KeyCode::Char('i') | KeyCode::Char('/') => {
                self.feed_receipt_view = false;
                self.channels_focus = ChannelsFocus::View;
                self.status_notice = None;
                AppAction::None
            }
            KeyCode::Up | KeyCode::Char('k') | KeyCode::Char('[') => {
                self.zoom_gantt(true);
                AppAction::None
            }
            KeyCode::Down | KeyCode::Char('j') | KeyCode::Char(']') => {
                self.zoom_gantt(false);
                AppAction::None
            }
            KeyCode::Left | KeyCode::Char('h') => {
                self.scroll_gantt_left();
                AppAction::None
            }
            KeyCode::Right | KeyCode::Char('l') => {
                self.scroll_gantt_right();
                AppAction::None
            }
            KeyCode::PageDown => self.move_down_main(8),
            KeyCode::PageUp => self.move_up_main(8),
            _ => AppAction::None,
        }
    }

    /// DESIGN STUB (agents pane): one zoom step of the Gantt window.
    fn zoom_gantt(&mut self, zoom_in: bool) {
        let now = self.now();
        let cur_win = {
            let rows = self.visible_build_rows();
            self.gantt_window_secs(&rows, now)
        };
        self.gantt_window = if zoom_in {
            self.gantt_window.zoom_in_from(cur_win)
        } else {
            self.gantt_window.zoom_out_from(cur_win)
        };
        self.clamp_gantt_scroll(now);
    }

    fn open_build_feed(&mut self, slug: &str) -> bool {
        let ch_id = build_channel_id(slug);
        if self.channels.iter().any(|c| c.id == ch_id) {
            self.bump_view_epoch();
            self.select_channel(ch_id);
            self.channels_open = true;
            self.channels_focus = ChannelsFocus::List;
            self.reconcile_selected_build();
            true
        } else {
            false
        }
    }

    fn close_channels(&mut self) {
        // Reconcile while `channels_open` is still true so a build that finished during Feed
        // inspection cannot become sticky on return to Build mode.
        self.reconcile_selected_build();
        self.bump_view_epoch();
        self.channels_open = false;
        self.feed_receipt_view = false;
        self.hovered_feed_item = None;
        self.pinned_agent_turn = None;
        self.reconcile_selected_feed();
    }

    /// Flattened navigable items in the Channels tab sidebar (`CHANNELS` followed by `AGENTS`).
    pub fn feed_items(&self) -> Vec<FeedItem> {
        let mut items: Vec<FeedItem> = self
            .visible_channels()
            .into_iter()
            .map(|c| FeedItem::Channel(c.id.clone()))
            .collect();
        items.extend(
            self.visible_dms()
                .into_iter()
                .map(|c| FeedItem::Channel(c.id.clone())),
        );

        for (turn, running) in self.visible_agents() {
            items.push(FeedItem::Agent {
                turn_id: turn.id.clone(),
                actor: turn.actor.clone(),
                running,
            });
        }
        items
    }

    pub fn selected_feed_index(&self) -> Option<usize> {
        let items = self.feed_items();
        items
            .iter()
            .position(|item| match (item, &self.selected_feed) {
                (FeedItem::Channel(cid), FeedLoadTarget::Channel(sel)) => cid == sel,
                (FeedItem::Agent { turn_id, .. }, FeedLoadTarget::Agent(sel)) => turn_id == sel,
                _ => false,
            })
    }

    pub fn active_turn_for_build(&self, build_id: &str) -> Option<&TurnRun> {
        self.active_turn_runs
            .iter()
            .find(|t| t.build_id.as_deref() == Some(build_id))
    }

    pub fn select_channel(&mut self, channel_id: String) {
        if !matches!(&self.selected_feed, FeedLoadTarget::Channel(c) if *c == channel_id) {
            self.bump_view_epoch();
        }
        if self.loaded_channel_id.as_deref() != Some(channel_id.as_str()) {
            self.loaded_channel_build = None;
            self.loaded_channel_receipt = None;
            self.loaded_channel_reply_state = ChannelReplyState::Idle;
        }
        self.selected_feed = FeedLoadTarget::Channel(channel_id);
        self.pinned_agent_turn = None;
        self.feed_receipt_view = false;
        self.feed_scroll = 0;
        self.feed_follow_bottom = true;
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> AppAction {
        // A key ends any mouse gesture, so a pressed link can never fire after it. A finished
        // selection survives keys except Esc (which keeps its usual behaviour too).
        self.cancel_gesture();
        if key.code == KeyCode::Esc {
            self.clear_selection();
        }
        // Ctrl-C always quits cleanly, even while typing or inside modals.
        if key.modifiers.contains(KeyModifiers::CONTROL)
            && matches!(key.code, KeyCode::Char('c') | KeyCode::Char('C'))
        {
            self.should_quit = true;
            return AppAction::Quit;
        }

        // The Update modal takes every other key while it is open.
        if self.update_modal.is_some() {
            return self.handle_update_modal_key(key);
        }
        // The DM picker takes every other key while open (so `u` types into `To: @…`).
        if self.dm_picker.is_some() {
            return self.handle_dm_picker_key(key);
        }
        if let Some(action) = self.update_hotkey(key) {
            return action;
        }
        // `Ctrl+N` opens the DM picker from any screen, including inside composers.
        if key.modifiers.contains(KeyModifiers::CONTROL)
            && matches!(key.code, KeyCode::Char('n') | KeyCode::Char('N'))
            && !self.modal_open()
        {
            return self.open_dm_picker();
        }

        if self.tabs_focused {
            return self.handle_tabs_key(key);
        }

        if self.tickets_open {
            return self.handle_tickets_key(key);
        }

        if self.channels_open {
            return self.handle_channels_key(key);
        }

        if self.focus == FocusPane::DirectorInput {
            return self.handle_director_input_key(key);
        }

        // Main screen global controls
        if key.modifiers.is_empty() {
            match key.code {
                KeyCode::Char('q') => {
                    self.should_quit = true;
                    return AppAction::Quit;
                }
                KeyCode::Char('i') | KeyCode::Char('/') => {
                    self.set_focus(FocusPane::DirectorInput);
                    self.status_notice = None;
                    return AppAction::None;
                }
                KeyCode::Char('f') => {
                    return self.switch_tab(ScreenTab::Channels);
                }
                KeyCode::Char('1') => {
                    return self.switch_tab(ScreenTab::Dashboard);
                }
                KeyCode::Char('2') => {
                    return self.switch_tab(ScreenTab::Tickets);
                }
                KeyCode::Char('3') => {
                    return self.switch_tab(ScreenTab::Channels);
                }
                KeyCode::Char(' ') => {
                    if self.focus == FocusPane::Builds
                        && let Some(slug) = self.selected_build_slug.clone()
                        && let Some(b) = self.builds.iter().find(|b| b.slug == slug)
                        && self.is_integration_branch(b)
                        && !self.collapsed_branches.remove(&slug)
                    {
                        self.collapsed_branches.insert(slug);
                    }
                    return AppAction::None;
                }
                KeyCode::Char('[') => {
                    if self.focus == FocusPane::Builds {
                        let now = self.now();
                        let cur_win = {
                            let rows = self.visible_build_rows();
                            self.gantt_window_secs(&rows, now)
                        };
                        self.gantt_window = self.gantt_window.zoom_in_from(cur_win);
                        self.clamp_gantt_scroll(now);
                    }
                    return AppAction::None;
                }
                KeyCode::Char(']') => {
                    if self.focus == FocusPane::Builds {
                        let now = self.now();
                        let cur_win = {
                            let rows = self.visible_build_rows();
                            self.gantt_window_secs(&rows, now)
                        };
                        self.gantt_window = self.gantt_window.zoom_out_from(cur_win);
                        self.clamp_gantt_scroll(now);
                    }
                    return AppAction::None;
                }
                _ => {}
            }
        }

        match key.code {
            KeyCode::Tab | KeyCode::BackTab => {
                self.set_focus(FocusPane::DirectorInput);
                self.status_notice = None;
                AppAction::None
            }
            KeyCode::Esc => {
                self.tabs_focused = true;
                self.reconcile_selected_build();
                AppAction::None
            }
            // DESIGN STUB (agents pane): ↑/↓ zoom the timeline (in/out); rows are not selectable.
            KeyCode::Down | KeyCode::Char('j') if self.focus == FocusPane::Builds => {
                self.zoom_gantt(false);
                AppAction::None
            }
            KeyCode::Up | KeyCode::Char('k') if self.focus == FocusPane::Builds => {
                self.zoom_gantt(true);
                AppAction::None
            }
            KeyCode::Down | KeyCode::Char('j') => self.move_down_main(1),
            KeyCode::Up | KeyCode::Char('k') => self.move_up_main(1),
            KeyCode::Left => {
                if self.focus == FocusPane::Builds {
                    self.scroll_gantt_left();
                }
                AppAction::None
            }
            KeyCode::Right => {
                if self.focus == FocusPane::Builds {
                    self.scroll_gantt_right();
                }
                AppAction::None
            }
            KeyCode::PageDown => self.move_down_main(8),
            KeyCode::PageUp => self.move_up_main(8),
            KeyCode::Enter => {
                if self.focus == FocusPane::Builds
                    && let Some(slug) = self.selected_build_slug.clone()
                    && self.open_build_feed(&slug)
                {
                    return AppAction::SelectionChanged;
                }
                AppAction::None
            }
            _ => AppAction::None,
        }
    }

    /// Flips the Verify Receipt inspector for the selected channel. Returns `false` (no-op)
    /// when the channel has no receipt.
    fn toggle_feed_receipt_view(&mut self) -> bool {
        if self.active_channel_receipt().is_none() {
            return false;
        }
        self.feed_receipt_view = !self.feed_receipt_view;
        self.bump_view_epoch();
        self.feed_scroll = 0;
        self.feed_follow_bottom = !self.feed_receipt_view;
        true
    }

    fn handle_channels_key(&mut self, key: KeyEvent) -> AppAction {
        // `Ctrl+R` toggles the Verify Receipt from any Channels pane (sidebar, channel composer,
        // receipt view) without typing into the composer or moving focus.
        if key.modifiers.contains(KeyModifiers::CONTROL)
            && matches!(key.code, KeyCode::Char('r') | KeyCode::Char('R'))
        {
            self.toggle_feed_receipt_view();
            return AppAction::None;
        }
        if self.channels_focus == ChannelsFocus::Agents {
            return self.handle_agents_pane_key(key);
        }
        if self.is_feed_channel_composer_active() {
            return self.handle_feed_channel_input_key(key);
        }

        if key.modifiers.is_empty() {
            match key.code {
                KeyCode::Char('q') => {
                    self.should_quit = true;
                    return AppAction::Quit;
                }
                KeyCode::Esc => {
                    self.tabs_focused = true;
                    return AppAction::None;
                }
                KeyCode::Char('1') | KeyCode::Char('f') => {
                    return self.switch_tab(ScreenTab::Dashboard);
                }
                KeyCode::Char('2') => {
                    return self.switch_tab(ScreenTab::Tickets);
                }
                KeyCode::Char('3') => {
                    return self.switch_tab(ScreenTab::Channels);
                }
                KeyCode::Char('i') | KeyCode::Char('/') => {
                    if matches!(self.selected_feed, FeedLoadTarget::Channel(_)) {
                        self.feed_receipt_view = false;
                        self.channels_focus = ChannelsFocus::View;
                        self.status_notice = None;
                    }
                    return AppAction::None;
                }
                KeyCode::Char('v') => {
                    self.toggle_feed_receipt_view();
                    return AppAction::None;
                }
                KeyCode::Char('n') if self.channels_focus == ChannelsFocus::List => {
                    return self.open_dm_picker();
                }
                KeyCode::Char('r') => {
                    if matches!(self.selected_feed, FeedLoadTarget::Agent(_)) {
                        self.agent_raw_mode = !self.agent_raw_mode;
                        self.bump_view_epoch();
                        self.feed_follow_bottom = true;
                    }
                    return AppAction::None;
                }
                KeyCode::Char('g') => {
                    if self.channels_focus == ChannelsFocus::View {
                        self.feed_follow_bottom = false;
                        self.feed_scroll = 0;
                    }
                    return AppAction::None;
                }
                KeyCode::Char('h') | KeyCode::Left => {
                    self.channels_focus = ChannelsFocus::List;
                    return AppAction::None;
                }
                KeyCode::Char('l') | KeyCode::Right | KeyCode::Enter => {
                    self.channels_focus = ChannelsFocus::View;
                    return AppAction::None;
                }
                _ => {}
            }
        }

        match key.code {
            KeyCode::Tab => {
                self.channels_focus = match self.channels_focus {
                    ChannelsFocus::List => ChannelsFocus::View,
                    ChannelsFocus::View | ChannelsFocus::Agents => ChannelsFocus::Agents,
                };
                AppAction::None
            }
            KeyCode::BackTab => {
                self.channels_focus = match self.channels_focus {
                    ChannelsFocus::List => ChannelsFocus::Agents,
                    ChannelsFocus::View | ChannelsFocus::Agents => ChannelsFocus::List,
                };
                AppAction::None
            }
            KeyCode::Down | KeyCode::Char('j') => match self.channels_focus {
                ChannelsFocus::List => {
                    let items = self.feed_items();
                    if items.is_empty() {
                        return AppAction::None;
                    }
                    let curr = self.selected_feed_index().unwrap_or(0);
                    let next = (curr + 1).min(items.len() - 1);
                    self.select_feed_item(&items[next])
                }
                ChannelsFocus::View => {
                    self.scroll_feed_view_down(1);
                    AppAction::None
                }
                ChannelsFocus::Agents => AppAction::None,
            },
            KeyCode::Up | KeyCode::Char('k') => match self.channels_focus {
                ChannelsFocus::List => {
                    let items = self.feed_items();
                    if items.is_empty() {
                        return AppAction::None;
                    }
                    let curr = self.selected_feed_index().unwrap_or(0);
                    let prev = curr.saturating_sub(1);
                    self.select_feed_item(&items[prev])
                }
                ChannelsFocus::View => {
                    self.scroll_feed_view_up(1);
                    AppAction::None
                }
                ChannelsFocus::Agents => AppAction::None,
            },
            KeyCode::PageDown => {
                if self.channels_focus == ChannelsFocus::View {
                    self.scroll_feed_view_down(10);
                }
                AppAction::None
            }
            KeyCode::PageUp => {
                if self.channels_focus == ChannelsFocus::View {
                    self.scroll_feed_view_up(10);
                }
                AppAction::None
            }
            _ => AppAction::None,
        }
    }

    fn handle_feed_channel_input_key(&mut self, key: KeyEvent) -> AppAction {
        // DESIGN STUB (unified dashboard): Tab cycles Agents → list → channel → Agents.
        if key.code == KeyCode::Tab {
            self.channels_focus = ChannelsFocus::Agents;
            return AppAction::None;
        }
        if key.code == KeyCode::BackTab {
            self.channels_focus = ChannelsFocus::List;
            return AppAction::None;
        }
        if key.code == KeyCode::PageUp {
            if key.modifiers.contains(KeyModifiers::SHIFT)
                || key.modifiers.contains(KeyModifiers::ALT)
            {
                self.feed_pinned_scroll = self.feed_pinned_scroll.saturating_sub(8);
            } else {
                self.scroll_feed_view_up(8);
            }
            return AppAction::None;
        }
        if key.code == KeyCode::PageDown {
            if key.modifiers.contains(KeyModifiers::SHIFT)
                || key.modifiers.contains(KeyModifiers::ALT)
            {
                self.feed_pinned_scroll = self
                    .feed_pinned_scroll
                    .saturating_add(8)
                    .min(self.feed_pinned_max_scroll);
            } else {
                self.scroll_feed_view_down(8);
            }
            return AppAction::None;
        }
        let Some(channel_id) = self.selected_channel_id().map(str::to_owned) else {
            return AppAction::None;
        };
        if key.modifiers.contains(KeyModifiers::CONTROL)
            && matches!(key.code, KeyCode::Char('v') | KeyCode::Char('V'))
        {
            return AppAction::ReadClipboard { channel_id };
        }
        let Some((composer, width)) = self.active_feed_composer_mut() else {
            return AppAction::None;
        };
        match composer.handle_key(key, width) {
            ComposerEvent::None => AppAction::None,
            ComposerEvent::Cancel => {
                self.tabs_focused = true;
                AppAction::None
            }
            ComposerEvent::Submit(draft) => {
                if self.send_pending {
                    self.set_notice("Send in progress", true);
                    return AppAction::None;
                }
                self.send_pending = true;
                AppAction::SendChannelMessage { channel_id, draft }
            }
        }
    }

    /// Inserts raw pasted text into `channel_id`'s draft (the channel the paste started in).
    pub fn insert_raw_paste(&mut self, channel_id: &str, raw: &str) {
        self.draft_for_mut(channel_id).insert_str(raw);
    }

    /// Applies a `SendChannelMessage` result. Only the sending channel's draft is cleared on
    /// success, even if another channel was selected while the send was in flight.
    pub fn finish_channel_send(&mut self, channel_id: &str, result: Result<usize, String>) {
        self.send_pending = false;
        match result {
            Ok(images) => {
                self.draft_for_mut(channel_id).clear();
                self.feed_follow_bottom = true;
                let msg = match images {
                    0 => format!("Sent to #{channel_id}"),
                    1 => format!("Sent to #{channel_id} (+1 image)"),
                    n => format!("Sent to #{channel_id} (+{n} images)"),
                };
                self.set_notice(msg, false);
            }
            Err(err) => {
                self.set_notice(
                    format!("Send failed: {err} — draft kept (Enter to retry)"),
                    true,
                );
            }
        }
        for (target, outcome) in std::mem::take(&mut self.deferred_ingest) {
            self.apply_ingest_outcome_to(&target, outcome);
        }
    }

    fn handle_tickets_key(&mut self, key: KeyEvent) -> AppAction {
        if key.modifiers.is_empty() {
            match key.code {
                KeyCode::Char('q') => {
                    self.should_quit = true;
                    return AppAction::Quit;
                }
                KeyCode::Esc => {
                    self.tabs_focused = true;
                    return AppAction::None;
                }
                KeyCode::Char('1') => {
                    return self.switch_tab(ScreenTab::Dashboard);
                }
                KeyCode::Char('2') => {
                    return self.switch_tab(ScreenTab::Tickets);
                }
                KeyCode::Char('3') | KeyCode::Char('f') => {
                    return self.switch_tab(ScreenTab::Channels);
                }
                KeyCode::Char('g') => {
                    if self.tickets_focus == TicketsFocus::Detail {
                        self.ticket_detail_scroll = 0;
                    }
                    return AppAction::None;
                }
                KeyCode::Char('h') | KeyCode::Left => {
                    self.tickets_focus = TicketsFocus::List;
                    return AppAction::None;
                }
                KeyCode::Char('l') | KeyCode::Right | KeyCode::Enter => {
                    self.tickets_focus = TicketsFocus::Detail;
                    return AppAction::None;
                }
                _ => {}
            }
        }

        match key.code {
            KeyCode::Tab | KeyCode::BackTab => {
                self.tickets_focus = match self.tickets_focus {
                    TicketsFocus::List => TicketsFocus::Detail,
                    TicketsFocus::Detail => TicketsFocus::List,
                };
                AppAction::None
            }
            KeyCode::Down | KeyCode::Char('j') => match self.tickets_focus {
                TicketsFocus::List => {
                    if let Some(id) = self.adjacent_ticket_id(true) {
                        self.select_ticket(id);
                    }
                    AppAction::None
                }
                TicketsFocus::Detail => {
                    self.ticket_detail_scroll = self
                        .ticket_detail_scroll
                        .saturating_add(1)
                        .min(self.ticket_detail_max_scroll);
                    AppAction::None
                }
            },
            KeyCode::Up | KeyCode::Char('k') => match self.tickets_focus {
                TicketsFocus::List => {
                    if let Some(id) = self.adjacent_ticket_id(false) {
                        self.select_ticket(id);
                    }
                    AppAction::None
                }
                TicketsFocus::Detail => {
                    self.ticket_detail_scroll = self.ticket_detail_scroll.saturating_sub(1);
                    AppAction::None
                }
            },
            KeyCode::PageDown => {
                if self.tickets_focus == TicketsFocus::Detail {
                    self.ticket_detail_scroll = self
                        .ticket_detail_scroll
                        .saturating_add(10)
                        .min(self.ticket_detail_max_scroll);
                }
                AppAction::None
            }
            KeyCode::PageUp => {
                if self.tickets_focus == TicketsFocus::Detail {
                    self.ticket_detail_scroll = self.ticket_detail_scroll.saturating_sub(10);
                }
                AppAction::None
            }
            _ => AppAction::None,
        }
    }

    fn handle_tabs_key(&mut self, key: KeyEvent) -> AppAction {
        const TABS: [ScreenTab; 3] = [
            ScreenTab::Dashboard,
            ScreenTab::Tickets,
            ScreenTab::Channels,
        ];

        if key.modifiers.is_empty() {
            match key.code {
                KeyCode::Char('q') => {
                    self.should_quit = true;
                    return AppAction::Quit;
                }
                KeyCode::Char('1') => {
                    return self.switch_tab(ScreenTab::Dashboard);
                }
                KeyCode::Char('2') => {
                    return self.switch_tab(ScreenTab::Tickets);
                }
                KeyCode::Char('3') => {
                    return self.switch_tab(ScreenTab::Channels);
                }
                KeyCode::Char('i') | KeyCode::Char('/') => {
                    if self.active_tab() == ScreenTab::Dashboard {
                        self.tabs_focused = false;
                        self.set_focus(FocusPane::DirectorInput);
                        self.status_notice = None;
                    } else if self.active_tab() == ScreenTab::Channels
                        && matches!(self.selected_feed, FeedLoadTarget::Channel(_))
                    {
                        self.tabs_focused = false;
                        self.feed_receipt_view = false;
                        self.channels_focus = ChannelsFocus::View;
                        self.status_notice = None;
                    }
                    return AppAction::None;
                }
                _ => {}
            }
        }

        match key.code {
            KeyCode::Left | KeyCode::Char('h') => {
                let idx = TABS
                    .iter()
                    .position(|&t| t == self.active_tab())
                    .unwrap_or(0);
                let prev = TABS[(idx + TABS.len() - 1) % TABS.len()];
                self.switch_tab(prev)
            }
            KeyCode::Right | KeyCode::Char('l') => {
                let idx = TABS
                    .iter()
                    .position(|&t| t == self.active_tab())
                    .unwrap_or(0);
                let next = TABS[(idx + 1) % TABS.len()];
                self.switch_tab(next)
            }
            KeyCode::Tab | KeyCode::Enter => {
                self.tabs_focused = false;
                if self.active_tab() == ScreenTab::Dashboard {
                    self.set_focus(FocusPane::Builds);
                }
                AppAction::None
            }
            KeyCode::BackTab => {
                self.tabs_focused = false;
                if self.active_tab() == ScreenTab::Dashboard {
                    self.set_focus(FocusPane::DirectorInput);
                    self.status_notice = None;
                }
                AppAction::None
            }
            KeyCode::Esc => AppAction::None,
            _ => AppAction::None,
        }
    }

    fn handle_director_input_key(&mut self, key: KeyEvent) -> AppAction {
        if matches!(key.code, KeyCode::Tab | KeyCode::BackTab) {
            self.set_focus(FocusPane::Builds);
            return AppAction::None;
        }
        if key.code == KeyCode::PageUp {
            if key.modifiers.contains(KeyModifiers::SHIFT)
                || key.modifiers.contains(KeyModifiers::ALT)
            {
                self.briefing_scroll = self.briefing_scroll.saturating_sub(8);
            } else {
                let base = if self.director_chat_follow_bottom {
                    self.director_chat_max_scroll
                } else {
                    self.director_chat_scroll.min(self.director_chat_max_scroll)
                };
                self.director_chat_follow_bottom = false;
                self.director_chat_scroll = base.saturating_sub(8);
            }
            return AppAction::None;
        }
        if key.code == KeyCode::PageDown {
            if key.modifiers.contains(KeyModifiers::SHIFT)
                || key.modifiers.contains(KeyModifiers::ALT)
            {
                self.briefing_scroll = self
                    .briefing_scroll
                    .saturating_add(8)
                    .min(self.briefing_max_scroll);
            } else if !self.director_chat_follow_bottom {
                let next = self.director_chat_scroll.saturating_add(8);
                if next >= self.director_chat_max_scroll {
                    self.director_chat_scroll = self.director_chat_max_scroll;
                    self.director_chat_follow_bottom = true;
                } else {
                    self.director_chat_scroll = next;
                }
            }
            return AppAction::None;
        }
        if key.modifiers.contains(KeyModifiers::CONTROL)
            && matches!(key.code, KeyCode::Char('v') | KeyCode::Char('V'))
        {
            return AppAction::ReadClipboard {
                channel_id: "general".to_owned(),
            };
        }
        match self.composer.handle_key(key, self.last_composer_width) {
            ComposerEvent::None => AppAction::None,
            ComposerEvent::Cancel => {
                self.tabs_focused = true;
                AppAction::None
            }
            ComposerEvent::Submit(draft) => {
                if self.send_pending {
                    self.set_notice("Send in progress", true);
                    return AppAction::None;
                }
                self.send_pending = true;
                AppAction::SendDirectorMessage(draft)
            }
        }
    }

    pub(crate) fn set_notice(&mut self, msg: impl Into<String>, warn: bool) {
        self.status_notice = Some(msg.into());
        self.status_notice_warn = warn;
    }

    /// Applies the result of a `SendDirectorMessage`. The composer (text, attachments, cursor)
    /// is only cleared on success; on failure the whole draft is kept for an explicit retry.
    /// `Ok` carries the number of images sent.
    pub fn finish_director_send(&mut self, result: Result<usize, String>) {
        self.send_pending = false;
        match result {
            Ok(images) => {
                self.composer.clear();
                self.set_focus(FocusPane::DirectorInput);
                self.director_chat_follow_bottom = true;
                let msg = match images {
                    0 => "Sent to #general".to_string(),
                    1 => "Sent to #general (+1 image)".to_string(),
                    n => format!("Sent to #general (+{n} images)"),
                };
                self.set_notice(msg, false);
            }
            Err(err) => {
                self.set_notice(
                    format!("Send failed: {err} — draft kept (Enter to retry)"),
                    true,
                );
            }
        }
        for (target, outcome) in std::mem::take(&mut self.deferred_ingest) {
            self.apply_ingest_outcome_to(&target, outcome);
        }
    }

    /// Handles a bracketed paste. Pure: never touches the filesystem or clipboard. An exactly
    /// empty paste (terminals emit this for image clipboards) requests a clipboard read; a
    /// payload that lexically looks like a single local image path requests an off-thread
    /// ingest; anything else (including whitespace-only pastes) is inserted verbatim.
    pub fn handle_paste(&mut self, text: &str) -> AppAction {
        if self.update_modal.is_some() {
            return AppAction::None;
        }
        let on_dashboard_input = !self.tabs_focused
            && !self.channels_open
            && !self.tickets_open
            && self.focus == FocusPane::DirectorInput;
        let on_feed_input = self.is_feed_channel_composer_active();
        if !on_dashboard_input && !on_feed_input {
            return AppAction::None;
        }
        let channel_id = self.paste_target();
        if text.is_empty() {
            return AppAction::ReadClipboard { channel_id };
        }
        if let Some(path) = attachments::lexical_image_path(text) {
            return AppAction::IngestPath {
                path,
                raw: text.to_string(),
                channel_id,
            };
        }
        self.draft_for_mut(&channel_id).insert_str(text);
        AppAction::None
    }

    /// Test shim: applies an outcome to the currently visible composer (the Channels-selected
    /// channel while Channels is open, otherwise `#general`).
    #[cfg(test)]
    pub fn apply_ingest_outcome(&mut self, outcome: IngestOutcome) {
        let target = match self.selected_channel_id() {
            Some(cid) if self.channels_open => cid.to_owned(),
            _ => "general".to_owned(),
        };
        self.apply_ingest_outcome_to(&target, outcome);
    }

    /// Routes a finished ingest (worker job `id`) to the draft that requested it. A result
    /// with no recorded target is dropped with a warning rather than guessed into whichever
    /// draft is visible now.
    pub fn apply_ingest_result(&mut self, id: u64, outcome: IngestOutcome) {
        match self.ingest_targets.remove(&id) {
            Some(target) => self.apply_ingest_outcome_to(&target, outcome),
            None => {
                // Every accepted submit records a target, so reaching this is a routing bug.
                self.set_notice("Dropped clipboard result for an unknown paste", true);
            }
        }
    }

    /// Applies a finished clipboard/path ingest result to `channel_id`'s draft. Outcomes still
    /// attach after focus left the composer or the user switched channels (the draft
    /// persists); while a send is pending they are deferred so a successful send's `clear()`
    /// cannot drop them.
    fn apply_ingest_outcome_to(&mut self, channel_id: &str, outcome: IngestOutcome) {
        if self.send_pending {
            self.deferred_ingest.push((channel_id.to_owned(), outcome));
            return;
        }
        let visible = match self.selected_channel_id() {
            Some(cid) if self.channels_open => cid,
            _ if self.channels_open => "",
            _ => "general",
        };
        let suffix = if channel_id == visible {
            String::new()
        } else {
            format!(" to #{channel_id}")
        };
        match outcome {
            IngestOutcome::Image { bytes, ext, name } => {
                let composer = self.draft_for_mut(channel_id);
                let name = name.unwrap_or_else(|| composer.next_clipboard_name(ext));
                let size = bytes.len();
                match composer.add_attachment(PendingAttachment {
                    display_name: name.clone(),
                    ext,
                    bytes,
                }) {
                    Ok(()) => {
                        let msg = format!(
                            "Attached {name} ({}){suffix}",
                            attachments::human_size(size)
                        );
                        self.set_notice(msg, false);
                    }
                    Err(msg) => self.set_notice(msg, true),
                }
            }
            IngestOutcome::Text(text) => {
                self.draft_for_mut(channel_id).insert_str(&text);
                self.status_notice = None;
                self.status_notice_warn = false;
            }
            IngestOutcome::Empty => self.set_notice("Clipboard is empty", true),
            IngestOutcome::TooLarge => self.set_notice(
                format!(
                    "Image exceeds {} MiB limit",
                    MAX_IMAGE_BYTES / (1024 * 1024)
                ),
                true,
            ),
            IngestOutcome::Unavailable(msg) => self.set_notice(msg, true),
        }
    }

    /// Notice shown when an ingest request is accepted (`Ok(job id)`) or refused (`Err`). An
    /// accepted request records `channel_id` as the draft its result lands in.
    pub fn note_ingest_submit(
        &mut self,
        result: Result<u64, String>,
        clipboard: bool,
        channel_id: String,
    ) {
        match result {
            Ok(id) => {
                self.ingest_targets.insert(id, channel_id);
                if clipboard {
                    self.set_notice("Reading clipboard…", false);
                } else {
                    self.set_notice("Reading image…", false);
                }
            }
            Err(msg) => self.set_notice(msg, true),
        }
    }

    fn scroll_feed_view_up(&mut self, lines: u16) {
        let base = if self.feed_follow_bottom {
            self.feed_max_scroll
        } else {
            self.feed_scroll.min(self.feed_max_scroll)
        };
        self.feed_follow_bottom = false;
        self.feed_scroll = base.saturating_sub(lines);
    }

    fn scroll_feed_view_down(&mut self, lines: u16) {
        if self.feed_follow_bottom {
            return;
        }
        let next = self.feed_scroll.saturating_add(lines);
        if next >= self.feed_max_scroll {
            self.feed_scroll = self.feed_max_scroll;
            self.feed_follow_bottom = true;
        } else {
            self.feed_scroll = next;
        }
    }

    fn move_down_main(&mut self, scroll_lines: u16) -> AppAction {
        match self.focus {
            FocusPane::Builds => {
                let visible: Vec<String> = self
                    .visible_build_rows()
                    .into_iter()
                    .map(|r| r.build.slug.clone())
                    .collect();
                if visible.is_empty() {
                    return AppAction::None;
                }
                let curr = self
                    .selected_build_slug
                    .as_deref()
                    .and_then(|s| visible.iter().position(|v| v == s))
                    .unwrap_or(0);
                let step = if scroll_lines > 1 {
                    scroll_lines as usize
                } else {
                    1
                };
                let next = (curr + step).min(visible.len() - 1);
                if self.selected_build_slug.as_deref() != Some(visible[next].as_str()) {
                    self.selected_build_slug = Some(visible[next].clone());
                }
                AppAction::None
            }
            FocusPane::DirectorInput => AppAction::None,
        }
    }

    fn move_up_main(&mut self, scroll_lines: u16) -> AppAction {
        match self.focus {
            FocusPane::Builds => {
                let visible: Vec<String> = self
                    .visible_build_rows()
                    .into_iter()
                    .map(|r| r.build.slug.clone())
                    .collect();
                if visible.is_empty() {
                    return AppAction::None;
                }
                let curr = self
                    .selected_build_slug
                    .as_deref()
                    .and_then(|s| visible.iter().position(|v| v == s))
                    .unwrap_or(0);
                let step = if scroll_lines > 1 {
                    scroll_lines as usize
                } else {
                    1
                };
                let prev = curr.saturating_sub(step);
                if self.selected_build_slug.as_deref() != Some(visible[prev].as_str()) {
                    self.selected_build_slug = Some(visible[prev].clone());
                }
                AppAction::None
            }
            FocusPane::DirectorInput => AppAction::None,
        }
    }

    pub(super) fn select_feed_item(&mut self, item: &FeedItem) -> AppAction {
        let next_target = match item {
            FeedItem::Channel(cid) => FeedLoadTarget::Channel(cid.clone()),
            FeedItem::Agent { turn_id, .. } => FeedLoadTarget::Agent(turn_id.clone()),
        };
        if self.selected_feed != next_target {
            self.bump_view_epoch();
            self.selected_feed = next_target;
            if !matches!(&self.selected_feed, FeedLoadTarget::Agent(tid)
                if self.pinned_agent_turn.as_ref().is_some_and(|p| p.id == *tid))
            {
                self.pinned_agent_turn = None;
            }
            self.loaded_channel_build = None;
            self.loaded_channel_receipt = None;
            self.loaded_channel_reply_state = ChannelReplyState::Idle;
            self.feed_receipt_view = false;
            self.feed_scroll = 0;
            self.feed_follow_bottom = true;
            self.feed_pinned_scroll = 0;
            // Drafts persist across switches; drop only empty entries so the map stays small.
            self.channel_drafts.retain(|_, c| c.has_draft());
            return AppAction::SelectionChanged;
        }
        AppAction::None
    }

    /// Handles mouse hover, click-to-focus/select, double-click build open, and scroll wheel.
    pub fn handle_mouse(&mut self, mouse: MouseEvent, hits: &HitRegions) -> AppAction {
        let pos = Position::new(mouse.column, mouse.row);

        // The Update modal swallows every mouse event it does not handle.
        if self.update_modal.is_some() {
            return self.handle_update_modal_mouse(mouse, hits);
        }
        // The DM picker swallows every mouse event too: hover selects, a click opens, and a
        // click outside cancels.
        if self.dm_picker.is_some() {
            return self.handle_dm_picker_mouse(mouse, hits);
        }
        if matches!(mouse.kind, MouseEventKind::Down(MouseButton::Left))
            && hits.new_dm_button.is_some_and(|r| r.contains(pos))
        {
            return self.open_dm_picker();
        }
        // The top-bar update badge is clickable from any screen, including while typing.
        if matches!(mouse.kind, MouseEventKind::Down(MouseButton::Left))
            && hits.update_badge.is_some_and(|r| r.contains(pos))
        {
            return self.activate_update_badge();
        }

        if let Some(action) = self.selection_mouse(mouse, pos, hits) {
            return action;
        }

        // Top-level header tabs are clickable from any screen, including while typing.
        if matches!(mouse.kind, MouseEventKind::Down(MouseButton::Left))
            && let Some(&(_, tab)) = hits.tab_regions.iter().find(|(r, _)| r.contains(pos))
        {
            self.tabs_focused = false;
            return self.switch_tab(tab);
        }

        if matches!(mouse.kind, MouseEventKind::Down(MouseButton::Left)) {
            self.tabs_focused = false;
        }

        // Ticket links sit inside panes, so they are checked before any pane-focus fallback.
        match mouse.kind {
            MouseEventKind::Moved => {
                self.hovered_ticket_link = self.link_owner().and_then(|owner| {
                    hits.ticket_links
                        .iter()
                        .any(|h| h.owner == owner && h.rect.contains(pos))
                        .then_some((owner, pos))
                });
            }
            MouseEventKind::Down(MouseButton::Left) => {
                if let Some(hit) = hits.ticket_links.iter().find(|h| h.rect.contains(pos)) {
                    // A link from a stale frame (another screen, channel, or issue) is
                    // consumed and ignored.
                    if Some(&hit.owner) != self.link_owner().as_ref() {
                        return AppAction::None;
                    }
                    return self.open_link(&hit.target);
                }
            }
            _ => {}
        }

        if self.tickets_open {
            return self.handle_tickets_mouse(mouse, pos, hits);
        }

        // DESIGN STUB (unified dashboard): the Agents pane above the channels UI keeps the
        // Dashboard's mouse handling; everything else is the channels UI.
        let in_agents = hits.builds_pane.is_some_and(|r| r.contains(pos));
        if self.channels_open && !in_agents {
            return self.handle_channels_mouse(mouse, pos, hits);
        }
        if self.channels_open && matches!(mouse.kind, MouseEventKind::Down(MouseButton::Left)) {
            self.channels_focus = ChannelsFocus::Agents;
        }

        match mouse.kind {
            MouseEventKind::Moved => {
                self.hovered_feed_item = None;
                self.hovered_build_slug =
                    hits.builds_pane.filter(|r| r.contains(pos)).and_then(|_| {
                        hits.build_rows
                            .iter()
                            .find(|(y, _)| *y == mouse.row)
                            .map(|(_, slug)| slug.clone())
                    });
                AppAction::None
            }
            MouseEventKind::Down(MouseButton::Left) => {
                if let Some(&(_, idx)) =
                    hits.attachment_remove.iter().find(|(r, _)| r.contains(pos))
                {
                    // A chip drawn by a Channels-tab channel composer (stale frame after leaving
                    // Channels) must never remove from the Dashboard draft.
                    if hits.composer_owner.as_deref() != Some("general") {
                        return AppAction::None;
                    }
                    // `×` removes that attachment, keeping text and cursor, focusing the composer.
                    self.composer.remove_attachment(idx);
                    if self.focus != FocusPane::DirectorInput {
                        self.set_focus(FocusPane::DirectorInput);
                    }
                    return AppAction::None;
                }
                if hits.director_input_pane.is_some_and(|r| r.contains(pos)) {
                    if self.focus != FocusPane::DirectorInput {
                        self.set_focus(FocusPane::DirectorInput);
                        self.status_notice = None;
                    }
                    if let Some(geom) = &hits.composer_geometry
                        && geom.inner_rect.contains(pos)
                    {
                        self.composer.set_cursor_from_click(pos, geom);
                    }
                    return AppAction::None;
                }
                if hits.briefing_pane.is_some_and(|r| r.contains(pos))
                    || hits.director_chat_pane.is_some_and(|r| r.contains(pos))
                {
                    if self.focus != FocusPane::DirectorInput {
                        self.set_focus(FocusPane::DirectorInput);
                        self.status_notice = None;
                    }
                    return AppAction::None;
                }
                if hits.builds_pane.is_some_and(|r| r.contains(pos)) {
                    self.set_focus(FocusPane::Builds);
                    // DESIGN STUB (agents pane): `◈` toggles a branch; any other click on a row
                    // opens its channel with the composer focused.
                    if let Some((_, slug)) =
                        hits.branch_toggles.iter().find(|(r, _)| r.contains(pos))
                    {
                        let slug = slug.clone();
                        if !self.collapsed_branches.remove(&slug) {
                            self.collapsed_branches.insert(slug);
                        }
                        return AppAction::None;
                    }
                    if let Some((_, slug)) = hits.build_rows.iter().find(|(y, _)| *y == mouse.row) {
                        let slug = slug.clone();
                        self.selected_build_slug = Some(slug.clone());
                        if self.open_build_feed(&slug) {
                            self.channels_focus = ChannelsFocus::View;
                            return AppAction::SelectionChanged;
                        }
                        return AppAction::None;
                    }
                    if let Some((_, id)) = hits
                        .channel_activity_rows
                        .iter()
                        .find(|(y, _)| *y == mouse.row)
                    {
                        let id = id.clone();
                        self.bump_view_epoch();
                        self.select_channel(id);
                        self.channels_open = true;
                        self.channels_focus = ChannelsFocus::View;
                        return AppAction::SelectionChanged;
                    }
                    if let Some((_, slug)) = hits.build_rows.iter().find(|(y, _)| *y == mouse.row) {
                        let slug = slug.clone();
                        let now = Instant::now();
                        let is_double_click =
                            self.last_build_click
                                .as_ref()
                                .is_some_and(|(prev_slug, prev_at)| {
                                    prev_slug == &slug
                                        && now.duration_since(*prev_at) <= DOUBLE_CLICK_WINDOW
                                });
                        self.selected_build_slug = Some(slug.clone());
                        if is_double_click {
                            self.last_build_click = None;
                            if self.open_build_feed(&slug) {
                                return AppAction::SelectionChanged;
                            }
                        } else {
                            self.last_build_click = Some((slug, now));
                        }
                    }
                    return AppAction::None;
                }
                AppAction::None
            }
            MouseEventKind::ScrollUp => {
                if hits.briefing_pane.is_some_and(|r| r.contains(pos)) {
                    self.scroll_pane(&SelectPane::DashboardPinned, -3, hits.briefing_max_scroll);
                } else if hits.director_chat_pane.is_some_and(|r| r.contains(pos)) {
                    self.scroll_pane(
                        &SelectPane::DashboardChat,
                        -3,
                        hits.director_chat_max_scroll,
                    );
                } else if hits.builds_pane.is_some_and(|r| r.contains(pos)) {
                    let prev_focus = self.focus;
                    self.focus = FocusPane::Builds;
                    self.move_up_main(1);
                    self.focus = prev_focus;
                }
                AppAction::None
            }
            MouseEventKind::ScrollDown => {
                if hits.briefing_pane.is_some_and(|r| r.contains(pos)) {
                    self.scroll_pane(&SelectPane::DashboardPinned, 3, hits.briefing_max_scroll);
                } else if hits.director_chat_pane.is_some_and(|r| r.contains(pos)) {
                    self.scroll_pane(&SelectPane::DashboardChat, 3, hits.director_chat_max_scroll);
                } else if hits.builds_pane.is_some_and(|r| r.contains(pos)) {
                    let prev_focus = self.focus;
                    self.focus = FocusPane::Builds;
                    self.move_down_main(1);
                    self.focus = prev_focus;
                }
                AppAction::None
            }
            _ => AppAction::None,
        }
    }

    fn handle_tickets_mouse(
        &mut self,
        mouse: MouseEvent,
        pos: Position,
        hits: &HitRegions,
    ) -> AppAction {
        match mouse.kind {
            MouseEventKind::Moved => {
                self.hovered_build_slug = None;
                self.hovered_feed_item = None;
                self.hovered_ticket_id =
                    hits.tickets_sidebar
                        .filter(|r| r.contains(pos))
                        .and_then(|_| {
                            hits.ticket_rows
                                .iter()
                                .find(|(y, _)| *y == mouse.row)
                                .map(|(_, id)| id.clone())
                        });
                AppAction::None
            }
            MouseEventKind::Down(MouseButton::Left) => {
                if hits.tickets_sidebar.is_some_and(|r| r.contains(pos)) {
                    self.tickets_focus = TicketsFocus::List;
                    if let Some((_, id)) = hits.ticket_rows.iter().find(|(y, _)| *y == mouse.row) {
                        self.select_ticket(id.clone());
                    }
                    return AppAction::None;
                }
                if hits.tickets_detail.is_some_and(|r| r.contains(pos)) {
                    self.tickets_focus = TicketsFocus::Detail;
                    return AppAction::None;
                }
                AppAction::None
            }
            MouseEventKind::ScrollUp => {
                if hits.tickets_sidebar.is_some_and(|r| r.contains(pos)) {
                    if let Some(id) = self.adjacent_ticket_id(false) {
                        self.select_ticket(id);
                    }
                } else if hits.tickets_detail.is_some_and(|r| r.contains(pos)) {
                    self.scroll_ticket_detail(-3, hits.tickets_detail_max_scroll);
                }
                AppAction::None
            }
            MouseEventKind::ScrollDown => {
                if hits.tickets_sidebar.is_some_and(|r| r.contains(pos)) {
                    if let Some(id) = self.adjacent_ticket_id(true) {
                        self.select_ticket(id);
                    }
                } else if hits.tickets_detail.is_some_and(|r| r.contains(pos)) {
                    self.scroll_ticket_detail(3, hits.tickets_detail_max_scroll);
                }
                AppAction::None
            }
            _ => AppAction::None,
        }
    }

    fn handle_channels_mouse(
        &mut self,
        mouse: MouseEvent,
        pos: Position,
        hits: &HitRegions,
    ) -> AppAction {
        match mouse.kind {
            MouseEventKind::Moved => {
                self.hovered_build_slug = None;
                self.hovered_feed_item =
                    hits.modal_sidebar
                        .filter(|r| r.contains(pos))
                        .and_then(|_| {
                            hits.modal_feed_rows
                                .iter()
                                .find(|(y, _)| *y == mouse.row)
                                .map(|(_, item)| item.clone())
                        });
                AppAction::None
            }
            MouseEventKind::Down(MouseButton::Left) => {
                // Clicking the `← Builds` pill in the top bar returns to Build mode.
                if hits.back_to_builds.is_some_and(|r| r.contains(pos)) {
                    self.close_channels();
                    return AppAction::SelectionChanged;
                }
                if hits.modal_sidebar.is_some_and(|r| r.contains(pos)) {
                    self.channels_focus = ChannelsFocus::List;
                    if let Some((_, item)) =
                        hits.modal_feed_rows.iter().find(|(y, _)| *y == mouse.row)
                    {
                        return self.select_feed_item(&item.clone());
                    }
                    return AppAction::None;
                }
                // Hit regions come from the last frame; input pumped since may have switched
                // channels, so only act on regions drawn for the still-selected channel.
                let owner = hits
                    .composer_owner
                    .as_deref()
                    .filter(|o| Some(*o) == self.selected_channel_id())
                    .map(str::to_owned);
                // The badge sits on the view's border, so it is checked before `modal_view`.
                if let Some((r, cid)) = &hits.receipt_toggle
                    && r.contains(pos)
                {
                    if Some(cid.as_str()) == self.selected_channel_id()
                        && self.toggle_feed_receipt_view()
                    {
                        self.channels_focus = ChannelsFocus::View;
                    }
                    return AppAction::None;
                }
                if let Some(&(_, idx)) =
                    hits.attachment_remove.iter().find(|(r, _)| r.contains(pos))
                {
                    if let Some(owner) = &owner {
                        self.draft_for_mut(owner).remove_attachment(idx);
                        self.channels_focus = ChannelsFocus::View;
                    }
                    return AppAction::None;
                }
                if hits.modal_view.is_some_and(|r| r.contains(pos)) {
                    self.channels_focus = ChannelsFocus::View;
                    if let Some(owner) = &owner
                        && let Some(geom) = &hits.modal_composer_geometry
                        && geom.inner_rect.contains(pos)
                    {
                        self.draft_for_mut(owner).set_cursor_from_click(pos, geom);
                    }
                    return AppAction::None;
                }
                AppAction::None
            }
            MouseEventKind::ScrollUp => {
                if hits.modal_sidebar.is_some_and(|r| r.contains(pos)) {
                    let items = self.feed_items();
                    if !items.is_empty() {
                        let curr = self.selected_feed_index().unwrap_or(0);
                        let prev = curr.saturating_sub(1);
                        return self.select_feed_item(&items[prev]);
                    }
                } else if hits.modal_pinned_pane.is_some_and(|r| r.contains(pos)) {
                    self.scroll_pane(
                        &SelectPane::FeedPinned(String::new()),
                        -3,
                        hits.modal_pinned_max_scroll,
                    );
                } else if hits.modal_view.is_some_and(|r| r.contains(pos)) {
                    self.scroll_pane(
                        &SelectPane::FeedView(FeedViewKind::Channel(String::new())),
                        -3,
                        hits.modal_view_max_scroll,
                    );
                }
                AppAction::None
            }
            MouseEventKind::ScrollDown => {
                if hits.modal_sidebar.is_some_and(|r| r.contains(pos)) {
                    let items = self.feed_items();
                    if !items.is_empty() {
                        let curr = self.selected_feed_index().unwrap_or(0);
                        let next = (curr + 1).min(items.len() - 1);
                        return self.select_feed_item(&items[next]);
                    }
                } else if hits.modal_pinned_pane.is_some_and(|r| r.contains(pos)) {
                    self.scroll_pane(
                        &SelectPane::FeedPinned(String::new()),
                        3,
                        hits.modal_pinned_max_scroll,
                    );
                } else if hits.modal_view.is_some_and(|r| r.contains(pos)) {
                    self.scroll_pane(
                        &SelectPane::FeedView(FeedViewKind::Channel(String::new())),
                        3,
                        hits.modal_view_max_scroll,
                    );
                }
                AppAction::None
            }
            _ => AppAction::None,
        }
    }
}

/// Mouse text selection, copy toast, and per-pane scroll helpers shared by the wheel and
/// drag auto-scroll.
impl App {
    /// The monotonic clock used for click windows, toasts and auto-scroll:
    /// [`App::fixed_instant`] when set, otherwise the real clock.
    pub fn instant_now(&self) -> Instant {
        self.fixed_instant.unwrap_or_else(Instant::now)
    }

    /// Marks the visible content as replaced: selections and presses from before never act
    /// again (a drag in progress is lost with a warning).
    pub fn bump_view_epoch(&mut self) {
        self.view_epoch = self.view_epoch.wrapping_add(1);
        if self.text_selection.is_some() || self.mouse_press.is_some() {
            self.selection_lost();
        }
    }

    /// Ends the gesture in progress: the press, a dragging selection, and auto-scroll.
    pub fn cancel_gesture(&mut self) {
        self.mouse_press = None;
        self.autoscroll = None;
        if self
            .text_selection
            .as_ref()
            .is_some_and(|s| s.phase == SelPhase::Dragging)
        {
            self.text_selection = None;
        }
    }

    /// Clears a finished (copied) selection.
    pub fn clear_selection(&mut self) {
        if self
            .text_selection
            .as_ref()
            .is_some_and(|s| matches!(s.phase, SelPhase::Done { .. }))
        {
            self.text_selection = None;
        }
    }

    /// The selection no longer matches the content: cancel it, warning if a drag was live.
    fn selection_lost(&mut self) {
        let was_dragging = self
            .text_selection
            .as_ref()
            .is_some_and(|s| s.phase == SelPhase::Dragging);
        self.cancel_gesture();
        self.clear_selection();
        if was_dragging {
            let now = self.instant_now();
            self.show_toast(ToastKind::Warn(SELECTION_LOST.to_string()), now);
        }
    }

    pub fn show_toast(&mut self, kind: ToastKind, now: Instant) {
        self.toast = Some(Toast {
            kind,
            expires_at: now + TOAST_LIFETIME,
        });
    }

    /// Drops the toast once its lifetime has passed.
    pub fn expire_toast(&mut self, now: Instant) {
        if self.toast.as_ref().is_some_and(|t| now >= t.expires_at) {
            self.toast = None;
        }
    }

    /// Time until the toast expires (caps the input poll so it disappears on time).
    pub fn toast_remaining(&self, now: Instant) -> Option<Duration> {
        self.toast
            .as_ref()
            .map(|t| t.expires_at.saturating_duration_since(now))
    }

    /// Headless copy: no clipboard is touched, only the success toast is shown.
    pub fn note_copy_simulated(&mut self, text: &str) {
        let now = self.instant_now();
        self.show_toast(ToastKind::copied(text), now);
    }

    /// `(scroll, follow_bottom)` fields of a pane (`None` follow for panes that never follow).
    fn pane_scroll(&self, pane: &SelectPane) -> (u16, Option<bool>) {
        match pane {
            SelectPane::DashboardPinned => (self.briefing_scroll, None),
            SelectPane::DashboardChat => (
                self.director_chat_scroll,
                Some(self.director_chat_follow_bottom),
            ),
            SelectPane::TicketMeta(_) => (0, None),
            SelectPane::TicketBody(_) => (self.ticket_detail_scroll, None),
            SelectPane::FeedView(_) => (self.feed_scroll, Some(self.feed_follow_bottom)),
            SelectPane::FeedPinned(_) => (self.feed_pinned_scroll, None),
        }
    }

    fn set_pane_scroll(&mut self, pane: &SelectPane, scroll: u16, follow: Option<bool>) {
        match pane {
            SelectPane::DashboardPinned => self.briefing_scroll = scroll,
            SelectPane::DashboardChat => {
                self.director_chat_scroll = scroll;
                if let Some(f) = follow {
                    self.director_chat_follow_bottom = f;
                }
            }
            SelectPane::TicketMeta(_) => {}
            SelectPane::TicketBody(_) => self.ticket_detail_scroll = scroll,
            SelectPane::FeedView(_) => {
                self.feed_scroll = scroll;
                if let Some(f) = follow {
                    self.feed_follow_bottom = f;
                }
            }
            SelectPane::FeedPinned(_) => self.feed_pinned_scroll = scroll,
        }
    }

    /// The pane's **current** effective top row (reflecting scrolls made since the last
    /// frame), given its `max` scroll.
    pub fn pane_top(&self, pane: &SelectPane, max: u16) -> usize {
        let (scroll, follow) = self.pane_scroll(pane);
        if follow == Some(true) {
            max as usize
        } else {
            scroll.min(max) as usize
        }
    }

    /// Scrolls a pane by `delta` rows within `[0, max]` (the wheel). Scrolling up stops
    /// following new content; scrolling down to the bottom of a following pane resumes it.
    pub fn scroll_pane(&mut self, pane: &SelectPane, delta: i32, max: u16) {
        self.scroll_pane_with(pane, delta, max, true);
    }

    /// [`Self::scroll_pane`], where `refollow` decides whether reaching the bottom resumes
    /// following. Drag auto-scroll passes `false`: a drag pins the pane (Decision 7), so
    /// content appended while the pointer is held (or after release) never moves it.
    fn scroll_pane_with(&mut self, pane: &SelectPane, delta: i32, max: u16, refollow: bool) {
        let (scroll, follow) = self.pane_scroll(pane);
        let n = delta.unsigned_abs().min(u16::MAX as u32) as u16;
        match follow {
            Some(following) => {
                if delta < 0 {
                    let base = if following { max } else { scroll.min(max) };
                    self.set_pane_scroll(pane, base.saturating_sub(n), Some(false));
                } else if delta > 0 && !following {
                    let next = scroll.saturating_add(n);
                    if next >= max {
                        self.set_pane_scroll(pane, max, Some(refollow));
                    } else {
                        self.set_pane_scroll(pane, next, None);
                    }
                }
            }
            None => {
                let base = scroll.min(max);
                let next = if delta < 0 {
                    base.saturating_sub(n)
                } else {
                    base.saturating_add(n).min(max)
                };
                self.set_pane_scroll(pane, next, None);
            }
        }
    }

    /// Wheel scrolling of the Tickets detail pane.
    fn scroll_ticket_detail(&mut self, delta: i32, max: u16) {
        self.scroll_pane(&SelectPane::TicketBody(String::new()), delta, max);
    }

    /// Stops a pane from following new content, keeping its current top (Decision 7).
    fn pin_pane(&mut self, pane: &SelectPane, max: u16) {
        if let (_, Some(true)) = self.pane_scroll(pane) {
            self.set_pane_scroll(pane, max, Some(false));
        }
    }

    /// Absolute row under screen row `y` (clamped into the pane's text rect).
    fn point_to_row(&self, hit: &SelectableHit, y: u16) -> usize {
        let tr = hit.text_rect;
        let y = y.clamp(tr.y, tr.bottom().saturating_sub(1).max(tr.y));
        self.pane_top(&hit.pane, hit.max_scroll) + (y - tr.y) as usize
    }

    fn col_at(hit: &SelectableHit, x: u16) -> u16 {
        let tr = hit.text_rect;
        x.clamp(tr.x, tr.right().saturating_sub(1).max(tr.x)) - tr.x
    }

    /// Validates the selection against `hits`, cancelling it when it no longer matches.
    fn selection_still_valid(&mut self, hits: &HitRegions) -> bool {
        let Some(sel) = &self.text_selection else {
            return false;
        };
        if selection::validate(sel, &hits.selectables, self.view_epoch).is_some() {
            return true;
        }
        self.selection_lost();
        false
    }

    /// Selection handling that runs before every other mouse behaviour. `Some(action)` means
    /// the event was consumed.
    fn selection_mouse(
        &mut self,
        mouse: MouseEvent,
        pos: Position,
        hits: &HitRegions,
    ) -> Option<AppAction> {
        match mouse.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                // The clearing rule: the next press clears any selection.
                self.cancel_gesture();
                self.clear_selection();
                let Some(hit) = hits.selectables.iter().find(|h| h.pane_rect.contains(pos)) else {
                    self.click_history = None;
                    return None;
                };
                let row = self.point_to_row(hit, pos.y);
                let anchor = hit.anchor_at(row, Self::col_at(hit, pos.x));
                let mut press = Press {
                    pos,
                    pane: Some(hit.pane.clone()),
                    epoch: self.view_epoch,
                    anchor,
                    pending_link: None,
                    selecting: false,
                };
                if let Some(link) = hits.ticket_links.iter().find(|h| h.rect.contains(pos)) {
                    self.tabs_focused = false;
                    // A link from a stale frame (another screen, channel, or issue) is
                    // consumed and ignored.
                    if Some(&link.owner) != self.link_owner().as_ref() {
                        return Some(AppAction::None);
                    }
                    press.pending_link = Some(PendingLink {
                        owner: link.owner.clone(),
                        target: link.target.clone(),
                    });
                    self.mouse_press = Some(press);
                    return Some(AppAction::None);
                }
                self.mouse_press = Some(press);
                None
            }
            MouseEventKind::Drag(MouseButton::Left) => {
                self.handle_drag(pos, hits);
                Some(AppAction::None)
            }
            MouseEventKind::Up(MouseButton::Left) => Some(self.handle_release(pos, hits)),
            _ => None,
        }
    }

    fn handle_drag(&mut self, pos: Position, hits: &HitRegions) {
        let Some(press) = self.mouse_press.as_ref() else {
            return;
        };
        let Some(pane) = press.pane.clone() else {
            return;
        };
        if press.epoch != self.view_epoch {
            self.cancel_gesture();
            return;
        }
        let Some(hit) = hits.selectables.iter().find(|h| h.pane == pane) else {
            self.cancel_gesture();
            return;
        };
        if !press.selecting {
            if pos == press.pos {
                return;
            }
            let Some(anchor) = press.anchor.filter(|a| hit.resolve(a).is_some()) else {
                self.cancel_gesture();
                return;
            };
            if let Some(press) = self.mouse_press.as_mut() {
                press.selecting = true;
                press.pending_link = None;
            }
            self.click_history = None;
            self.pin_pane(&pane, hit.max_scroll);
            self.text_selection = Some(TextSelection {
                pane,
                epoch: self.view_epoch,
                text_width: hit.text_rect.width,
                anchor,
                head: anchor,
                phase: SelPhase::Dragging,
            });
        } else if !self.selection_still_valid(hits) {
            return;
        }
        self.drag_head_to(hit, pos.x, pos.y);
    }

    /// Moves the dragging selection's head to screen `(x, y)`. Past the top or bottom edge
    /// the pane scrolls one row, the head lands on the new edge row, and auto-scroll arms.
    fn drag_head_to(&mut self, hit: &SelectableHit, x: u16, y: u16) {
        let tr = hit.text_rect;
        let dir = if y < tr.y {
            Some(EdgeDir::Up)
        } else if y >= tr.bottom() {
            Some(EdgeDir::Down)
        } else {
            None
        };
        let row = match dir {
            Some(dir) => {
                self.edge_step(hit, dir);
                let now = self.instant_now();
                self.autoscroll = Some(Autoscroll {
                    pane: hit.pane.clone(),
                    dir,
                    x,
                    last: now,
                });
                self.edge_row(hit, dir)
            }
            None => {
                self.autoscroll = None;
                self.point_to_row(hit, y)
            }
        };
        if let Some(head) = hit.anchor_at(row, Self::col_at(hit, x))
            && let Some(sel) = self.text_selection.as_mut()
        {
            sel.head = head;
        }
    }

    fn edge_step(&mut self, hit: &SelectableHit, dir: EdgeDir) {
        let delta = if dir == EdgeDir::Up { -1 } else { 1 };
        self.scroll_pane_with(&hit.pane, delta, hit.max_scroll, false);
    }

    fn edge_row(&self, hit: &SelectableHit, dir: EdgeDir) -> usize {
        let top = self.pane_top(&hit.pane, hit.max_scroll);
        match dir {
            EdgeDir::Up => top,
            EdgeDir::Down => top + (hit.text_rect.height as usize).saturating_sub(1),
        }
    }

    /// One auto-scroll step while a drag is held past a pane edge (at most one per
    /// [`AUTOSCROLL_STEP`]).
    pub fn tick_autoscroll(&mut self, hits: &HitRegions, now: Instant) {
        let Some(auto) = self.autoscroll.clone() else {
            return;
        };
        if now.saturating_duration_since(auto.last) < AUTOSCROLL_STEP {
            return;
        }
        if !self.selection_still_valid(hits) {
            return;
        }
        let Some(hit) = hits.selectables.iter().find(|h| h.pane == auto.pane) else {
            self.cancel_gesture();
            return;
        };
        self.edge_step(hit, auto.dir);
        let row = self.edge_row(hit, auto.dir);
        if let Some(head) = hit.anchor_at(row, Self::col_at(hit, auto.x))
            && let Some(sel) = self.text_selection.as_mut()
        {
            sel.head = head;
        }
        if let Some(a) = self.autoscroll.as_mut() {
            a.last = now;
        }
    }

    /// Time until the next auto-scroll step is due, while armed.
    pub fn autoscroll_due(&self, now: Instant) -> Option<Duration> {
        self.autoscroll
            .as_ref()
            .map(|a| (a.last + AUTOSCROLL_STEP).saturating_duration_since(now))
    }

    fn handle_release(&mut self, pos: Position, hits: &HitRegions) -> AppAction {
        self.autoscroll = None;
        let Some(press) = self.mouse_press.take() else {
            return AppAction::None;
        };
        if press.selecting {
            if !self.selection_still_valid(hits) {
                return AppAction::None;
            }
            let text = self
                .text_selection
                .as_ref()
                .and_then(|sel| {
                    let hit = hits.selectables.iter().find(|h| h.pane == sel.pane)?;
                    hit.text_between(&sel.anchor, &sel.head)
                })
                .unwrap_or_default();
            return self.finish_selection(text);
        }
        if let Some(link) = press.pending_link {
            self.click_history = None;
            let still_there = hits
                .ticket_links
                .iter()
                .any(|h| h.rect.contains(pos) && h.owner == link.owner && h.target == link.target);
            if press.epoch == self.view_epoch
                && self.link_owner().as_ref() == Some(&link.owner)
                && still_there
            {
                return self.open_link(&link.target);
            }
            return AppAction::None;
        }
        let (Some(pane), Some(anchor)) = (press.pane, press.anchor) else {
            return AppAction::None;
        };
        if press.epoch != self.view_epoch {
            self.click_history = None;
            return AppAction::None;
        }
        let now = self.instant_now();
        let count = match &self.click_history {
            Some(h)
                if h.pane == pane
                    && h.epoch == press.epoch
                    && h.block == anchor.block
                    && h.block_hash == anchor.block_hash
                    && h.row_in_block == anchor.row_in_block
                    && now.saturating_duration_since(h.at) <= DOUBLE_CLICK_WINDOW =>
            {
                h.count % 3 + 1
            }
            _ => 1,
        };
        self.click_history = Some(ClickHistory {
            pane: pane.clone(),
            epoch: press.epoch,
            block: anchor.block,
            block_hash: anchor.block_hash,
            row_in_block: anchor.row_in_block,
            at: now,
            count,
        });
        if count < 2 {
            return AppAction::None;
        }
        let Some(hit) = hits.selectables.iter().find(|h| h.pane == pane) else {
            return AppAction::None;
        };
        let Some(p) = hit.resolve(&anchor) else {
            return AppAction::None;
        };
        let range = if count == 2 {
            hit.word_at(p.row, p.col)
        } else {
            hit.line_at(p.row)
        };
        let Some((start, end)) = range else {
            return AppAction::None;
        };
        let (Some(a), Some(b)) = (
            hit.anchor_at(start.row, start.col),
            hit.anchor_at(end.row, end.col),
        ) else {
            return AppAction::None;
        };
        let text = selection::selection_text(&hit.rows, &hit.meta, start, end);
        self.text_selection = Some(TextSelection {
            pane,
            epoch: self.view_epoch,
            text_width: hit.text_rect.width,
            anchor: a,
            head: b,
            phase: SelPhase::Dragging,
        });
        self.finish_selection(text)
    }

    /// Ends a selection gesture: a non-empty selection stays highlighted and is copied, an
    /// empty one is cleared.
    fn finish_selection(&mut self, text: String) -> AppAction {
        if text.is_empty() {
            self.text_selection = None;
            return AppAction::None;
        }
        if let Some(sel) = self.text_selection.as_mut() {
            sel.phase = SelPhase::Done {
                fingerprint: selection::fingerprint(&text),
            };
        }
        AppAction::CopySelection { text }
    }
}

/// Parses a `<W>x<H>` terminal dimension string (case-insensitive `x`).
pub fn parse_frame_size(spec: &str) -> Result<(u16, u16)> {
    let trimmed = spec.trim();
    let Some((w_str, h_str)) = trimmed.split_once(['x', 'X']) else {
        bail!("invalid frame size `{spec}` (expected `<W>x<H>`, e.g. `120x40`)");
    };
    let width: u16 = w_str
        .trim()
        .parse()
        .map_err(|_| anyhow::anyhow!("invalid frame width in `{spec}`"))?;
    let height: u16 = h_str
        .trim()
        .parse()
        .map_err(|_| anyhow::anyhow!("invalid frame height in `{spec}`"))?;
    if width == 0 || height == 0 {
        bail!("frame size `{spec}` must have non-zero width and height");
    }
    Ok((width, height))
}

/// One scripted input event for headless `--keys` replay.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScriptEvent {
    Key(KeyEvent),
    Mouse(MouseEvent),
}

fn left_mouse(kind: MouseEventKind, x: u16, y: u16) -> ScriptEvent {
    ScriptEvent::Mouse(MouseEvent {
        kind,
        column: x,
        row: y,
        modifiers: KeyModifiers::NONE,
    })
}

/// Parses a comma-separated `--keys` script: key tokens (see [`parse_key_sequence`]) plus
/// mouse tokens `click:X:Y` (left press + release) and `drag:X1:Y1:X2:Y2` (press at
/// `X1,Y1`, drag to and release at `X2,Y2`), in 0-based terminal cells.
pub fn parse_input_script(spec: &str) -> Result<Vec<ScriptEvent>> {
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }
    let mut events = Vec::new();
    for raw_token in trimmed.split(',') {
        let token = raw_token.trim();
        if token.is_empty() {
            bail!("empty key token in `--keys` sequence `{spec}`");
        }
        let lower = token.to_ascii_lowercase();
        let coords = |rest: &str, n: usize| -> Result<Vec<u16>> {
            let parts: Vec<&str> = rest.split(':').collect();
            if parts.len() != n {
                bail!("invalid mouse token `{token}`");
            }
            parts
                .iter()
                .map(|p| {
                    p.trim()
                        .parse::<u16>()
                        .map_err(|_| anyhow::anyhow!("invalid coordinate in `{token}`"))
                })
                .collect()
        };
        if let Some(rest) = lower.strip_prefix("click:") {
            let c = coords(rest, 2)?;
            events.push(left_mouse(
                MouseEventKind::Down(MouseButton::Left),
                c[0],
                c[1],
            ));
            events.push(left_mouse(
                MouseEventKind::Up(MouseButton::Left),
                c[0],
                c[1],
            ));
        } else if let Some(rest) = lower.strip_prefix("drag:") {
            let c = coords(rest, 4)?;
            events.push(left_mouse(
                MouseEventKind::Down(MouseButton::Left),
                c[0],
                c[1],
            ));
            events.push(left_mouse(
                MouseEventKind::Drag(MouseButton::Left),
                c[2],
                c[3],
            ));
            events.push(left_mouse(
                MouseEventKind::Up(MouseButton::Left),
                c[2],
                c[3],
            ));
        } else {
            events.push(ScriptEvent::Key(parse_single_key(token)?));
        }
    }
    Ok(events)
}

/// Parses a comma-separated sequence of key tokens (e.g. `"j,Enter,Tab,Ctrl+c"`) into [`KeyEvent`]s.
pub fn parse_key_sequence(spec: &str) -> Result<Vec<KeyEvent>> {
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }
    let mut events = Vec::new();
    for raw_token in trimmed.split(',') {
        let token = raw_token.trim();
        if token.is_empty() {
            bail!("empty key token in `--keys` sequence `{spec}`");
        }
        events.push(parse_single_key(token)?);
    }
    Ok(events)
}

fn make_key(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
    KeyEvent {
        code,
        modifiers,
        kind: KeyEventKind::Press,
        state: KeyEventState::NONE,
    }
}

fn parse_single_key(token: &str) -> Result<KeyEvent> {
    let lower = token.to_ascii_lowercase();
    // Named modified-Enter chords, matched before the single-char `alt+` prefix branch.
    match lower.as_str() {
        "shift+enter" | "shift-enter" | "shift+return" | "shift-return" => {
            return Ok(make_key(KeyCode::Enter, KeyModifiers::SHIFT));
        }
        "alt+enter" | "alt-enter" | "alt+return" | "alt-return" => {
            return Ok(make_key(KeyCode::Enter, KeyModifiers::ALT));
        }
        _ => {}
    }
    if let Some(rest) = lower
        .strip_prefix("ctrl+")
        .or_else(|| lower.strip_prefix("ctrl-"))
    {
        let mut chars = rest.chars();
        if let (Some(ch), None) = (chars.next(), chars.next()) {
            return Ok(make_key(KeyCode::Char(ch), KeyModifiers::CONTROL));
        }
        bail!("unsupported Ctrl key token `{token}`");
    }
    if let Some(rest) = lower
        .strip_prefix("alt+")
        .or_else(|| lower.strip_prefix("alt-"))
    {
        let mut chars = rest.chars();
        if let (Some(ch), None) = (chars.next(), chars.next()) {
            return Ok(make_key(KeyCode::Char(ch), KeyModifiers::ALT));
        }
        bail!("unsupported Alt key token `{token}`");
    }

    match lower.as_str() {
        "enter" | "return" => Ok(make_key(KeyCode::Enter, KeyModifiers::NONE)),
        "tab" => Ok(make_key(KeyCode::Tab, KeyModifiers::NONE)),
        "backtab" | "shift+tab" | "shift-tab" => {
            Ok(make_key(KeyCode::BackTab, KeyModifiers::SHIFT))
        }
        "esc" | "escape" => Ok(make_key(KeyCode::Esc, KeyModifiers::NONE)),
        "space" => Ok(make_key(KeyCode::Char(' '), KeyModifiers::NONE)),
        "backspace" => Ok(make_key(KeyCode::Backspace, KeyModifiers::NONE)),
        "delete" | "del" => Ok(make_key(KeyCode::Delete, KeyModifiers::NONE)),
        "up" => Ok(make_key(KeyCode::Up, KeyModifiers::NONE)),
        "down" => Ok(make_key(KeyCode::Down, KeyModifiers::NONE)),
        "left" => Ok(make_key(KeyCode::Left, KeyModifiers::NONE)),
        "right" => Ok(make_key(KeyCode::Right, KeyModifiers::NONE)),
        "home" => Ok(make_key(KeyCode::Home, KeyModifiers::NONE)),
        "end" => Ok(make_key(KeyCode::End, KeyModifiers::NONE)),
        "pageup" | "pgup" => Ok(make_key(KeyCode::PageUp, KeyModifiers::NONE)),
        "pagedown" | "pgdn" => Ok(make_key(KeyCode::PageDown, KeyModifiers::NONE)),
        _ => {
            let mut chars = token.chars();
            if let (Some(ch), None) = (chars.next(), chars.next()) {
                Ok(make_key(KeyCode::Char(ch), KeyModifiers::NONE))
            } else {
                bail!("unknown key token `{token}`")
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn has_unsent_draft_truth_table() {
        let fresh = || App::new(None);
        let mut app = fresh();
        assert!(!app.has_unsent_draft());
        // Channels and Tickets are tabs, not modals: open tabs with empty composers never defer.
        app.channels_open = true;
        assert!(!app.has_unsent_draft());
        app.channels_open = false;
        app.tickets_open = true;
        assert!(!app.has_unsent_draft());
        assert!(!app.modal_open());

        let mut app = fresh();
        app.composer.insert_str("hi");
        assert!(app.has_unsent_draft());

        let mut app = fresh();
        app.composer
            .add_attachment(crate::tui::composer::PendingAttachment {
                display_name: "image-1".into(),
                ext: "png",
                bytes: vec![1],
            })
            .unwrap();
        assert!(app.has_unsent_draft());

        let mut app = fresh();
        let mut draft = Composer::new();
        app.channel_drafts.insert("build-x".into(), Composer::new());
        assert!(
            !app.has_unsent_draft(),
            "an empty channel draft does not count"
        );
        draft.insert_str("note");
        app.channel_drafts.insert("build-x".into(), draft);
        assert!(app.has_unsent_draft());

        let mut app = fresh();
        app.send_pending = true;
        assert!(app.has_unsent_draft());

        let mut app = fresh();
        app.ingest_targets.insert(1, "general".into());
        assert!(app.has_unsent_draft());

        let mut app = fresh();
        app.mouse_press = Some(Press {
            pos: Position::new(1, 1),
            pane: None,
            epoch: 0,
            anchor: None,
            pending_link: None,
            selecting: true,
        });
        assert!(app.has_unsent_draft());

        let mut app = fresh();
        app.test_modal_open = true;
        assert!(app.modal_open());
        assert!(app.has_unsent_draft());
        app.test_modal_open = false;
        assert!(!app.has_unsent_draft());
    }

    #[test]
    fn colorterm_supports_truecolor_detects_24bit_values() {
        for yes in ["truecolor", "24bit", "TrueColor", "24BIT"] {
            assert!(colorterm_supports_truecolor(Some(yes)), "{yes}");
        }
        assert!(!colorterm_supports_truecolor(None));
        for no in ["", "256color", "xterm"] {
            assert!(!colorterm_supports_truecolor(Some(no)), "{no}");
        }
    }

    #[test]
    fn app_new_uses_deterministic_animation_defaults() {
        let app = App::new(None);
        assert!(!app.truecolor);
        assert_eq!(app.anim_elapsed, Duration::ZERO);
    }

    #[test]
    fn parse_frame_size_valid_and_invalid() {
        assert_eq!(parse_frame_size("120x40").unwrap(), (120, 40));
        assert_eq!(parse_frame_size("80X24").unwrap(), (80, 24));
        assert_eq!(parse_frame_size(" 100x30 ").unwrap(), (100, 30));

        for bad in [
            "", "0x40", "120x0", "0x0", "120", "120x", "x40", "bad", "-1x20",
        ] {
            assert!(
                parse_frame_size(bad).is_err(),
                "expected `{bad}` to be rejected"
            );
        }
    }

    #[test]
    fn parse_key_sequence_valid_and_invalid() {
        let keys =
            parse_key_sequence("j,k,Enter,Tab,BackTab,Shift+Tab,Ctrl+c,Alt-x,Esc,Up,Down,PageDown")
                .unwrap();
        assert_eq!(keys.len(), 12);
        assert_eq!(keys[0].code, KeyCode::Char('j'));
        assert_eq!(keys[2].code, KeyCode::Enter);
        assert_eq!(keys[3].code, KeyCode::Tab);
        assert_eq!(keys[4].code, KeyCode::BackTab);
        assert_eq!(keys[5].code, KeyCode::BackTab);
        assert_eq!(keys[6].code, KeyCode::Char('c'));
        assert!(keys[6].modifiers.contains(KeyModifiers::CONTROL));
        assert_eq!(keys[7].code, KeyCode::Char('x'));
        assert!(keys[7].modifiers.contains(KeyModifiers::ALT));
        assert_eq!(keys[8].code, KeyCode::Esc);
        assert_eq!(keys[9].code, KeyCode::Up);
        assert_eq!(keys[10].code, KeyCode::Down);
        assert_eq!(keys[11].code, KeyCode::PageDown);

        assert!(parse_key_sequence("").unwrap().is_empty());
        assert!(parse_key_sequence("j,,k").is_err());
        assert!(parse_key_sequence("NotAKey").is_err());
        assert!(parse_key_sequence("Ctrl+long").is_err());
    }

    #[test]
    fn parse_key_sequence_supports_modified_enter_tokens() {
        let keys = parse_key_sequence(
            "Shift+Enter,shift-enter,Shift+Return,SHIFT-RETURN,Alt+Enter,alt-enter,Alt+Return,alt-return,Ctrl+J",
        )
        .unwrap();
        assert_eq!(keys.len(), 9);
        for k in &keys[..4] {
            assert_eq!((k.code, k.modifiers), (KeyCode::Enter, KeyModifiers::SHIFT));
        }
        for k in &keys[4..8] {
            assert_eq!((k.code, k.modifiers), (KeyCode::Enter, KeyModifiers::ALT));
        }
        assert_eq!(
            (keys[8].code, keys[8].modifiers),
            (KeyCode::Char('j'), KeyModifiers::CONTROL)
        );
        // Plain Enter is unchanged; unknown Shift chords still error.
        assert_eq!(
            parse_key_sequence("Enter").unwrap()[0].modifiers,
            KeyModifiers::NONE
        );
        assert!(parse_key_sequence("Shift+Foo").is_err());
        assert!(parse_key_sequence("Alt+Foo").is_err());
    }

    fn key_with(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
        make_key(code, modifiers)
    }

    /// T-32/T-75: `g`, `G` (headless) and Shift+G (real terminals) are unbound on the
    /// Dashboard's Builds focus: they fall through as no-ops and leave focus, selection
    /// and the `#general` Pinned/message scroll offsets untouched.
    #[test]
    fn g_and_shift_g_are_noops_on_builds_focus() {
        let g_keys = [
            KeyEvent::new(KeyCode::Char('g'), KeyModifiers::NONE),
            KeyEvent::new(KeyCode::Char('G'), KeyModifiers::NONE),
            KeyEvent::new(KeyCode::Char('G'), KeyModifiers::SHIFT),
        ];

        let mut app = App::new(None);
        app.apply_snapshot(make_test_snapshot(
            vec![
                make_test_build("alpha", "active"),
                make_test_build("beta", "active"),
            ],
            make_test_channels(&["alpha", "beta"]),
        ));
        app.focus = FocusPane::Builds;
        app.selected_build_slug = Some("beta".to_string());
        app.briefing_max_scroll = 20;
        app.briefing_scroll = 3;
        app.director_chat_max_scroll = 20;
        app.director_chat_follow_bottom = false;
        app.director_chat_scroll = 3;
        for g in g_keys {
            assert_eq!(app.handle_key(g), AppAction::None);
            assert_eq!(app.focus, FocusPane::Builds, "{g:?} must not move focus");
            assert!(!app.tabs_focused, "{g:?} must not focus the tab bar");
            assert_eq!(
                app.selected_build_slug.as_deref(),
                Some("beta"),
                "{g:?} must not move the build selection"
            );
            assert_eq!(app.briefing_scroll, 3, "{g:?} must not scroll Pinned");
            assert_eq!(app.director_chat_scroll, 3, "{g:?} must not scroll chat");
            assert!(!app.director_chat_follow_bottom, "{g:?} must not follow");
        }
    }

    #[test]
    fn director_input_shift_enter_inserts_newline_then_enter_sends_multiline() {
        let mut app = App::new(None);
        assert_eq!(press(&mut app, "i"), AppAction::None);
        assert_eq!(app.focus, FocusPane::DirectorInput);
        for k in parse_key_sequence("a,Shift+Enter,b").unwrap() {
            assert_eq!(app.handle_key(k), AppAction::None);
        }
        assert_eq!(app.composer.text(), "a\nb");
        assert_eq!(app.focus, FocusPane::DirectorInput);
        let AppAction::SendDirectorMessage(draft) = press(&mut app, "Enter") else {
            panic!("Enter must send");
        };
        assert_eq!(draft.text, "a\nb");
        assert!(draft.attachments.is_empty());
    }

    #[test]
    fn director_input_newline_fallbacks_still_insert_newlines() {
        let mut app = App::new(None);
        press(&mut app, "i");
        let action = press(&mut app, "a,Alt+Enter,b,Ctrl+J,c");
        assert_eq!(action, AppAction::None);
        // Kitty reports Ctrl+Shift+J as `j` with CONTROL|SHIFT.
        app.handle_key(key_with(
            KeyCode::Char('j'),
            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
        ));
        press(&mut app, "d");
        assert_eq!(app.composer.text(), "a\nb\nc\nd");
    }

    #[test]
    fn kitty_encoded_ctrl_c_with_shift_still_quits() {
        for focus_composer in [false, true] {
            let mut app = App::new(None);
            if focus_composer {
                press(&mut app, "i");
            }
            let action = app.handle_key(key_with(
                KeyCode::Char('c'),
                KeyModifiers::CONTROL | KeyModifiers::SHIFT,
            ));
            assert_eq!(action, AppAction::Quit, "focus_composer={focus_composer}");
            assert!(app.should_quit);
        }
    }

    #[test]
    fn tab_and_shift_tab_keep_their_behavior_with_shift_carrying_events() {
        // Dashboard: Tab and BackTab+SHIFT (legacy `CSI Z` / Kitty) toggle cleanly between
        // Builds and `#general` input, keeping any unsent draft intact.
        let mut app = App::new(None);
        assert_eq!(app.focus, FocusPane::Builds);
        app.handle_key(key_with(KeyCode::Tab, KeyModifiers::NONE));
        assert_eq!(app.focus, FocusPane::DirectorInput);
        app.handle_key(key_with(KeyCode::BackTab, KeyModifiers::SHIFT));
        assert_eq!(app.focus, FocusPane::Builds);
        app.handle_key(key_with(KeyCode::BackTab, KeyModifiers::SHIFT));
        assert_eq!(app.focus, FocusPane::DirectorInput);

        // Composer: Tab / Shift+Tab return focus to Builds while preserving draft text.
        let mut app = App::new(None);
        press(&mut app, "i,a,b");
        assert_eq!(app.focus, FocusPane::DirectorInput);
        assert_eq!(
            app.handle_key(key_with(KeyCode::Tab, KeyModifiers::NONE)),
            AppAction::None
        );
        assert_eq!(app.focus, FocusPane::Builds);
        assert_eq!(app.composer.text(), "ab");

        // Re-entering and pressing Shift+Tab also returns to Builds without altering draft.
        app.handle_key(key_with(KeyCode::Tab, KeyModifiers::NONE));
        assert_eq!(app.focus, FocusPane::DirectorInput);
        assert_eq!(
            app.handle_key(key_with(KeyCode::BackTab, KeyModifiers::SHIFT)),
            AppAction::None
        );
        assert_eq!(app.focus, FocusPane::Builds);
        assert_eq!(app.composer.text(), "ab");
    }

    #[test]
    fn visible_build_rows_excludes_aborted_children_from_total_children() {
        let make_build = |id: &str, slug: &str, target: &str, branch: &str, status: &str| Build {
            id: id.to_string(),
            slug: slug.to_string(),
            ticket_id: None,
            target_branch: target.to_string(),
            branch: branch.to_string(),
            worktree_path: format!("/tmp/{slug}"),
            status: status.to_string(),
            stage: "coding".to_string(),
            summary: String::new(),
            head_sha: None,
            verify_receipt_id: None,
            verify_sha: None,
            verify_status: "none".to_string(),
            blocked_reason: None,
            turns_used: 0,
            turns_budget: 25,
            merge_approved_by: None,
            merge_approved_sha: None,
            merge_approved_at: None,
            pr_url: None,
            pr_number: None,
            pr_state: None,
            pr_head_sha: None,
            created_at: "2026-12-04T00:00:00Z".to_string(),
            updated_at: "2026-12-04T00:00:00Z".to_string(),
        };

        let mut app = App::new(None);
        app.builds = vec![
            make_build("b_parent", "parent", "main-v2", "ab/parent", "active"),
            make_build("b_c1", "child-1", "ab/parent", "ab/child-1", "merged"),
            make_build("b_c2", "child-2", "ab/parent", "ab/child-2", "aborted"),
        ];

        let rows = app.visible_build_rows();
        let parent_row = rows.iter().find(|r| r.build.slug == "parent").unwrap();
        assert!(parent_row.is_integration_branch);
        assert_eq!(parent_row.landed_children, 1);
        assert_eq!(parent_row.total_children, 1);
    }

    fn make_test_build(slug: &str, status: &str) -> Build {
        Build {
            id: format!("bld_{slug}"),
            slug: slug.to_string(),
            ticket_id: None,
            target_branch: "main-v2".to_string(),
            branch: format!("ab/{slug}"),
            worktree_path: format!("/tmp/{slug}"),
            status: status.to_string(),
            stage: "coding".to_string(),
            summary: String::new(),
            head_sha: None,
            verify_receipt_id: None,
            verify_sha: None,
            verify_status: "none".to_string(),
            blocked_reason: None,
            turns_used: 0,
            turns_budget: 25,
            merge_approved_by: None,
            merge_approved_sha: None,
            merge_approved_at: None,
            pr_url: None,
            pr_number: None,
            pr_state: None,
            pr_head_sha: None,
            created_at: "2026-12-04T00:00:00Z".to_string(),
            updated_at: "2026-12-04T00:00:00Z".to_string(),
        }
    }

    fn make_test_channels(build_slugs: &[&str]) -> Vec<TuiChannelSummary> {
        let mut chs = vec![TuiChannelSummary {
            id: "general".to_string(),
            kind: "repo".to_string(),
            build_id: None,
            pinned_summary: None,
            peer: None,
        }];
        for slug in build_slugs {
            chs.push(TuiChannelSummary {
                id: build_channel_id(slug),
                kind: "build".to_string(),
                build_id: Some(format!("bld_{slug}")),
                pinned_summary: None,
                peer: None,
            });
        }
        chs
    }

    fn make_test_snapshot(builds: Vec<Build>, channels: Vec<TuiChannelSummary>) -> TuiDataSnapshot {
        TuiDataSnapshot {
            builds,
            build_turn_runs: BTreeMap::new(),
            queued_build_ids: HashSet::new(),
            channel_turns: BTreeMap::new(),
            queued_channels: HashSet::new(),
            tickets: Vec::new(),
            channels,
            active_turn_runs: Vec::new(),
            dm_reactive_roles: Vec::new(),
            director_briefing: None,
            director_messages: Vec::new(),
            director_active: false,
            general_reply_state: ChannelReplyState::Idle,
            director_last_seen_at: None,
            runner_overrides: Vec::new(),
            build_runner_overrides: Vec::new(),
            spawn_runner_overrides: Vec::new(),
            director_fallback_hold: None,
            display_tz: chrono_tz::Tz::UTC,
            supervisor_runtime: None,
            restart_request: None,
            loaded_channel_id: None,
            loaded_channel_pinned_summary: None,
            loaded_channel_messages: Vec::new(),
            loaded_channel_build: None,
            loaded_channel_receipt: None,
            loaded_channel_reply_state: ChannelReplyState::Idle,
            channel_config: Default::default(),
            loaded_agent_turn: None,
            loaded_agent_events: Vec::new(),
            loaded_agent_raw_lines: Vec::new(),
            loaded_agent_events_base: 0,
            loaded_agent_epoch: 0,
            loaded_agent_raw_start: 0,
            loaded_agent_live_tokens: None,
        }
    }

    fn make_test_turn(id: &str, actor: &str, ended: bool) -> TurnRun {
        TurnRun {
            id: id.to_string(),
            actor: actor.to_string(),
            build_id: Some("bld_alpha".to_string()),
            runner: "codex".to_string(),
            model: Some("gpt-5".to_string()),
            started_at: "2026-12-04T00:00:00Z".to_string(),
            ended_at: ended.then(|| "2026-12-04T00:01:00Z".to_string()),
            duration_ms: ended.then_some(60_000),
            exit_code: ended.then_some(0),
            transcript_path: Some(format!("/tmp/{id}.log")),
            input_tokens: None,
            output_tokens: None,
            cached_tokens: None,
            total_tokens: None,
            ..Default::default()
        }
    }

    #[test]
    fn sticky_finished_build_only_retained_while_builds_pane_focused() {
        let setup_sticky = || {
            let mut app = App::new(None);
            app.apply_snapshot(make_test_snapshot(
                vec![
                    make_test_build("alpha", "active"),
                    make_test_build("beta", "active"),
                ],
                make_test_channels(&["alpha", "beta"]),
            ));
            assert_eq!(app.focus, FocusPane::Builds);
            assert_eq!(app.selected_build_slug.as_deref(), Some("alpha"));

            // `alpha` merges while Builds pane is focused: stays sticky and selected.
            app.apply_snapshot(make_test_snapshot(
                vec![
                    make_test_build("alpha", "merged"),
                    make_test_build("beta", "active"),
                ],
                make_test_channels(&["alpha", "beta"]),
            ));
            assert_eq!(app.selected_build_slug.as_deref(), Some("alpha"));
            assert_eq!(
                app.visible_builds()
                    .iter()
                    .map(|b| b.slug.as_str())
                    .collect::<Vec<_>>(),
                vec!["alpha", "beta"]
            );
            // Sticky build in Builds must NOT leak into visible_channels when Channels is closed.
            assert!(!app.visible_channels().iter().any(|c| c.id == "build-alpha"));
            app
        };

        // 1. Leaving Builds via Tab (`#general`), 2 (Channels), i (`#general`), f (Channels), or Esc (tabs)
        //    drops the finished build immediately and returning focus does not resurrect it.
        for key_seq in ["Tab", "2", "i", "f", "Esc"] {
            let mut app = setup_sticky();
            let key = parse_key_sequence(key_seq).unwrap()[0];
            app.handle_key(key);
            assert_eq!(
                app.selected_build_slug.as_deref(),
                Some("beta"),
                "leaving Builds via `{key_seq}` should fall back to beta"
            );
            assert_eq!(
                app.visible_builds()
                    .iter()
                    .map(|b| b.slug.as_str())
                    .collect::<Vec<_>>(),
                vec!["beta"],
                "leaving Builds via `{key_seq}` should drop merged alpha"
            );

            // Return focus to Builds; merged alpha must stay gone.
            if app.tabs_focused {
                app.handle_key(parse_key_sequence("Tab").unwrap()[0]);
            } else if app.channels_open {
                app.handle_key(parse_key_sequence("1").unwrap()[0]);
            } else if app.focus == FocusPane::DirectorInput {
                app.handle_key(parse_key_sequence("Tab").unwrap()[0]);
            }
            assert!(!app.tabs_focused);
            assert!(!app.channels_open);
            assert_eq!(app.focus, FocusPane::Builds);
            assert_eq!(app.selected_build_slug.as_deref(), Some("beta"));
            assert_eq!(
                app.visible_builds()
                    .iter()
                    .map(|b| b.slug.as_str())
                    .collect::<Vec<_>>(),
                vec!["beta"]
            );
        }

        // 2. Leaving Builds via mouse click on `#general`'s Pinned column focuses `#general` input
        //    and drops the finished build immediately.
        let mut app = setup_sticky();
        let hits = HitRegions {
            briefing_pane: Some(Rect::new(0, 10, 40, 10)),
            ..HitRegions::default()
        };
        app.handle_mouse(
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: 5,
                row: 12,
                modifiers: KeyModifiers::NONE,
            },
            &hits,
        );
        assert_eq!(app.focus, FocusPane::DirectorInput);
        assert_eq!(app.selected_build_slug.as_deref(), Some("beta"));
        assert_eq!(
            app.visible_builds()
                .iter()
                .map(|b| b.slug.as_str())
                .collect::<Vec<_>>(),
            vec!["beta"]
        );
    }

    #[test]
    fn build_finishing_while_unfocused_drops_immediately_and_handles_empty_fallback() {
        let mut app = App::new(None);
        app.apply_snapshot(make_test_snapshot(
            vec![
                make_test_build("alpha", "active"),
                make_test_build("beta", "active"),
            ],
            make_test_channels(&["alpha", "beta"]),
        ));
        app.focus = FocusPane::DirectorInput;

        // `alpha` merges while Builds is unfocused -> drops immediately, selects `beta`.
        app.apply_snapshot(make_test_snapshot(
            vec![
                make_test_build("alpha", "merged"),
                make_test_build("beta", "active"),
            ],
            make_test_channels(&["alpha", "beta"]),
        ));
        assert_eq!(app.selected_build_slug.as_deref(), Some("beta"));
        assert_eq!(
            app.visible_builds()
                .iter()
                .map(|b| b.slug.as_str())
                .collect::<Vec<_>>(),
            vec!["beta"]
        );

        // Last remaining build (`beta`) aborts while unfocused -> drops to empty / None.
        app.apply_snapshot(make_test_snapshot(
            vec![
                make_test_build("alpha", "merged"),
                make_test_build("beta", "aborted"),
            ],
            make_test_channels(&["alpha", "beta"]),
        ));
        assert!(app.visible_builds().is_empty());
        assert_eq!(app.selected_build_slug, None);
    }

    #[test]
    fn gantt_horizontal_scroll_only_moves_when_timeline_exceeds_window() {
        let mut app = App::new(None);
        let now = Utc::now();
        let mut b = make_test_build("alpha", "active");
        b.created_at = (now - chrono::Duration::minutes(14)).to_rfc3339();
        app.builds = vec![b];
        app.focus = FocusPane::Builds;

        // Auto window fits 14m inside 15m -> Left/Right stay clamped at 0 (NOW).
        app.handle_key(parse_key_sequence("Left").unwrap()[0]);
        assert_eq!(app.gantt_scroll_offset_secs, 0);

        // Zoom in (`[`) from Auto (15m) -> 5m window; now 14m overflows 5m.
        app.handle_key(parse_key_sequence("[").unwrap()[0]);
        assert_eq!(app.gantt_window, GanttWindow::Minutes(5));
        app.handle_key(parse_key_sequence("Left").unwrap()[0]);
        assert_eq!(app.gantt_scroll_offset_secs, 60);
        app.handle_key(parse_key_sequence("Left").unwrap()[0]);
        assert_eq!(app.gantt_scroll_offset_secs, 120);
        app.handle_key(parse_key_sequence("Right").unwrap()[0]);
        assert_eq!(app.gantt_scroll_offset_secs, 60);

        // Zooming back out to 15m clamps scroll back to 0 (NOW).
        app.handle_key(parse_key_sequence("]").unwrap()[0]);
        assert_eq!(app.gantt_window, GanttWindow::Minutes(15));
        assert_eq!(app.gantt_scroll_offset_secs, 0);
    }

    #[test]
    fn sticky_finished_build_enter_esc_round_trip_and_build_finishing_in_feeds() {
        let mut app = App::new(None);
        app.apply_snapshot(make_test_snapshot(
            vec![
                make_test_build("alpha", "active"),
                make_test_build("beta", "active"),
            ],
            make_test_channels(&["alpha", "beta"]),
        ));

        // `alpha` merges while Builds is focused -> sticky in Builds.
        app.apply_snapshot(make_test_snapshot(
            vec![
                make_test_build("alpha", "merged"),
                make_test_build("beta", "active"),
            ],
            make_test_channels(&["alpha", "beta"]),
        ));
        assert_eq!(app.selected_build_slug.as_deref(), Some("alpha"));

        // Press Enter on sticky finished build -> opens `#build-alpha` in the Channels tab.
        let act = app.handle_key(parse_key_sequence("Enter").unwrap()[0]);
        assert_eq!(act, AppAction::SelectionChanged);
        assert!(app.channels_open);
        assert_eq!(
            app.selected_feed,
            FeedLoadTarget::Channel("build-alpha".to_string())
        );
        // Channel stays visible in `visible_channels()` while the Channels tab is open.
        assert!(app.visible_channels().iter().any(|c| c.id == "build-alpha"));

        // Press Esc -> focuses tabs, then Left -> returns to Dashboard; both finished build and
        // its channel disappear, and `selected_feed` falls back to repo channel `#general`.
        assert_eq!(
            app.handle_key(parse_key_sequence("Esc").unwrap()[0]),
            AppAction::None
        );
        assert!(app.tabs_focused);
        let act = app.handle_key(parse_key_sequence("Left").unwrap()[0]);
        assert_eq!(act, AppAction::SelectionChanged);
        assert!(!app.channels_open);
        assert_eq!(app.selected_build_slug.as_deref(), Some("beta"));
        assert!(!app.visible_builds().iter().any(|b| b.slug == "alpha"));
        assert!(!app.visible_channels().iter().any(|c| c.id == "build-alpha"));
        assert_eq!(
            app.selected_feed,
            FeedLoadTarget::Channel("general".to_string())
        );

        // Drop back into Builds, then open Channels (`f`) while `beta` is selected, then `beta` merges.
        app.handle_key(parse_key_sequence("Tab").unwrap()[0]);
        assert!(!app.tabs_focused);
        app.handle_key(parse_key_sequence("f").unwrap()[0]);
        assert!(app.channels_open);
        app.apply_snapshot(make_test_snapshot(
            vec![
                make_test_build("alpha", "merged"),
                make_test_build("beta", "merged"),
            ],
            make_test_channels(&["alpha", "beta"]),
        ));
        // Closing Channels via `1` must NOT make `beta` sticky on return to Dashboard.
        app.handle_key(parse_key_sequence("1").unwrap()[0]);
        assert!(!app.channels_open);
        assert!(app.visible_builds().is_empty());
        assert_eq!(app.selected_build_slug, None);
    }

    #[test]
    fn apply_snapshot_keeps_agent_pin_on_transient_none_and_preserves_loaded_data() {
        let mut app = App::new(None);
        let turn = make_test_turn("turn_1", "coder:alpha", true);

        // Open the Channels tab inspecting a finished pinned agent.
        app.channels_open = true;
        app.selected_feed = FeedLoadTarget::Agent("turn_1".to_string());
        let mut snap = make_test_snapshot(
            vec![make_test_build("alpha", "active")],
            make_test_channels(&["alpha"]),
        );
        snap.loaded_agent_turn = Some(turn.clone());
        snap.loaded_agent_raw_lines = vec!["line 1".to_string()];
        app.apply_snapshot(snap);
        assert_eq!(
            app.pinned_agent_turn.as_ref().map(|t| t.id.as_str()),
            Some("turn_1")
        );
        assert_eq!(
            app.selected_feed,
            FeedLoadTarget::Agent("turn_1".to_string())
        );
        assert_eq!(app.loaded_agent_raw_lines, vec!["line 1".to_string()]);

        // Transient `loaded_agent_turn: None` while Channels is open must NOT drop the pin or kick
        // `selected_feed` back to `#general`.
        let transient_snap = make_test_snapshot(
            vec![make_test_build("alpha", "active")],
            make_test_channels(&["alpha"]),
        );
        app.apply_snapshot(transient_snap);
        assert_eq!(
            app.pinned_agent_turn.as_ref().map(|t| t.id.as_str()),
            Some("turn_1")
        );
        assert_eq!(
            app.selected_feed,
            FeedLoadTarget::Agent("turn_1".to_string())
        );
        assert_eq!(app.visible_agents().len(), 1);

        // When `loaded_agent_turn` is `Some` with a different turn ID, clear the pin and reconcile.
        let mut mismatched_snap = make_test_snapshot(
            vec![make_test_build("alpha", "active")],
            make_test_channels(&["alpha"]),
        );
        mismatched_snap.loaded_agent_turn = Some(make_test_turn("turn_other", "coder:beta", true));
        app.apply_snapshot(mismatched_snap);
        assert!(app.pinned_agent_turn.is_none());
        assert_eq!(
            app.selected_feed,
            FeedLoadTarget::Channel("general".to_string())
        );
    }

    fn png_outcome(name: Option<&str>) -> IngestOutcome {
        IngestOutcome::Image {
            bytes: b"\x89PNG\r\n\x1a\nB".to_vec(),
            ext: "png",
            name: name.map(str::to_string),
        }
    }

    fn pending(name: &str) -> PendingAttachment {
        PendingAttachment {
            display_name: name.to_string(),
            ext: "png",
            bytes: b"\x89PNG\r\n\x1a\nA".to_vec(),
        }
    }

    fn input_app() -> App {
        let mut app = App::new(None);
        app.handle_key(parse_key_sequence("i").unwrap()[0]);
        assert_eq!(app.focus, FocusPane::DirectorInput);
        app
    }

    fn press(app: &mut App, keys: &str) -> AppAction {
        let mut last = AppAction::None;
        for k in parse_key_sequence(keys).unwrap() {
            last = app.handle_key(k);
        }
        last
    }

    fn click(app: &mut App, x: u16, y: u16, hits: &HitRegions) -> AppAction {
        app.handle_mouse(
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: x,
                row: y,
                modifiers: KeyModifiers::NONE,
            },
            hits,
        )
    }

    #[test]
    fn paste_routes_images_clipboard_and_text_without_fs_access() {
        let mut app = input_app();
        assert_eq!(
            app.handle_paste("/tmp/does-not-need-to-exist.png"),
            AppAction::IngestPath {
                path: PathBuf::from("/tmp/does-not-need-to-exist.png"),
                raw: "/tmp/does-not-need-to-exist.png".to_string(),
                channel_id: "general".to_string(),
            }
        );
        assert_eq!(
            app.composer.text(),
            "",
            "path paste leaves the composer untouched"
        );

        assert_eq!(
            app.handle_paste(""),
            AppAction::ReadClipboard {
                channel_id: "general".to_string()
            }
        );
        for ws in [" ", "\t", "\n", "  \n "] {
            let mut app = input_app();
            assert_eq!(app.handle_paste(ws), AppAction::None, "{ws:?}");
            assert_eq!(
                app.composer.text(),
                ws,
                "whitespace paste inserted verbatim"
            );
        }
        assert_eq!(app.handle_paste("hello there"), AppAction::None);
        assert_eq!(app.composer.text(), "hello there");

        // Not focused on the composer: ignored entirely.
        let mut app = App::new(None);
        assert_eq!(app.handle_paste(""), AppAction::None);
        assert_eq!(app.handle_paste("/tmp/a.png"), AppAction::None);
    }

    #[test]
    fn ctrl_v_requests_clipboard_read() {
        let mut app = input_app();
        assert_eq!(
            press(&mut app, "ctrl+v"),
            AppAction::ReadClipboard {
                channel_id: "general".to_string()
            }
        );
        assert_eq!(app.composer.text(), "");
    }

    #[test]
    fn apply_ingest_outcome_variants_and_notices() {
        let mut app = input_app();
        app.apply_ingest_outcome(png_outcome(None));
        assert_eq!(app.composer.attachments()[0].display_name, "image-1.png");
        assert_eq!(
            app.status_notice.as_deref(),
            Some("Attached image-1.png (9 B)")
        );
        assert!(!app.status_notice_warn);

        app.apply_ingest_outcome(png_outcome(Some("shot.png")));
        assert_eq!(app.composer.attachments()[1].display_name, "shot.png");

        app.apply_ingest_outcome(IngestOutcome::Text("/tmp/x.png".to_string()));
        assert_eq!(
            app.composer.text(),
            "/tmp/x.png",
            "path fallback inserts raw text"
        );
        assert!(app.status_notice.is_none());

        let cases = [
            (IngestOutcome::Empty, "Clipboard is empty"),
            (IngestOutcome::TooLarge, "Image exceeds 10 MiB limit"),
            (
                IngestOutcome::Unavailable("No clipboard tool found".to_string()),
                "No clipboard tool found",
            ),
        ];
        for (outcome, notice) in cases {
            app.apply_ingest_outcome(outcome);
            assert_eq!(app.status_notice.as_deref(), Some(notice));
            assert!(app.status_notice_warn);
        }

        for i in 3..=8 {
            app.apply_ingest_outcome(png_outcome(Some(&format!("{i}.png"))));
        }
        assert_eq!(app.composer.attachments().len(), 8);
        app.apply_ingest_outcome(png_outcome(None));
        assert_eq!(
            app.status_notice.as_deref(),
            Some("Max 8 images per message")
        );
        assert!(app.status_notice_warn);
        assert_eq!(app.composer.attachments().len(), 8);
    }

    #[test]
    fn failed_send_keeps_draft_and_retry_sends_equal_draft() {
        let mut app = input_app();
        app.composer.insert_str("hello");
        app.composer.add_attachment(pending("a.png")).unwrap();
        press(&mut app, "Left,Left");
        let cursor = app.composer.cursor();

        let AppAction::SendDirectorMessage(first) = press(&mut app, "Enter") else {
            panic!("expected send");
        };
        assert!(app.send_pending);
        assert_eq!(first.text, "hello");
        assert_eq!(first.attachments, vec![pending("a.png")]);
        assert_eq!(app.composer.text(), "hello", "Enter does not clear");

        // A second Enter while pending does not send again.
        assert_eq!(press(&mut app, "Enter"), AppAction::None);
        assert_eq!(app.status_notice.as_deref(), Some("Send in progress"));

        app.finish_director_send(Err("disk full".to_string()));
        assert!(!app.send_pending);
        assert_eq!(app.composer.text(), "hello");
        assert_eq!(app.composer.attachments().len(), 1);
        assert_eq!(app.composer.cursor(), cursor);
        assert_eq!(app.focus, FocusPane::DirectorInput);
        assert!(app.status_notice_warn);
        assert!(
            app.status_notice
                .as_deref()
                .unwrap()
                .contains("Send failed: disk full — draft kept")
        );

        let AppAction::SendDirectorMessage(retry) = press(&mut app, "Enter") else {
            panic!("expected retry send");
        };
        assert_eq!(retry, first);
        app.finish_director_send(Ok(1));
        assert!(!app.composer.has_draft());
        assert_eq!(app.composer.cursor(), 0);
        assert_eq!(app.focus, FocusPane::DirectorInput);
        assert_eq!(
            app.status_notice.as_deref(),
            Some("Sent to #general (+1 image)")
        );
        assert!(!app.status_notice_warn);
    }

    #[test]
    fn esc_focuses_top_tabs_arrows_switch_tabs_and_i_or_paste_work_in_feeds_channels() {
        let mut app = App::new(None);
        app.apply_snapshot(make_test_snapshot(Vec::new(), make_test_channels(&[])));

        // Esc from `#general` input pops focus up to top-level tabs (idempotent).
        press(&mut app, "Tab");
        assert_eq!(app.focus, FocusPane::DirectorInput);
        press(&mut app, "Esc");
        assert!(app.tabs_focused);
        assert_eq!(app.active_tab(), ScreenTab::Dashboard);
        press(&mut app, "Esc");
        assert!(app.tabs_focused);

        // Right arrow cycles Dashboard -> Tickets -> Channels; Tab enters Channels list.
        press(&mut app, "Right");
        assert_eq!(app.active_tab(), ScreenTab::Tickets);
        assert!(app.tabs_focused);
        let act = press(&mut app, "Right");
        assert_eq!(act, AppAction::SelectionChanged);
        assert_eq!(app.active_tab(), ScreenTab::Channels);
        assert!(app.tabs_focused);
        press(&mut app, "Tab");
        assert!(!app.tabs_focused);
        assert_eq!(app.channels_focus, ChannelsFocus::List);

        // Select `#intake` and press `i`: focuses channel composer; bracketed paste inserts text.
        app.select_channel("intake".to_string());
        press(&mut app, "i");
        assert!(app.is_feed_channel_composer_active());
        assert_eq!(app.handle_paste("voice dictation"), AppAction::None);
        assert_eq!(app.active_feed_composer().text(), "voice dictation");

        // Enter submits `SendChannelMessage` targeting `#intake`.
        let AppAction::SendChannelMessage { channel_id, draft } = press(&mut app, "Enter") else {
            panic!("expected SendChannelMessage");
        };
        assert_eq!(channel_id, "intake");
        assert_eq!(draft.text, "voice dictation");
        app.finish_channel_send("intake", Ok(0));
        assert!(app.active_feed_composer().is_empty());
        assert_eq!(app.status_notice.as_deref(), Some("Sent to #intake"));

        // Esc from Channels-tab channel composer pops straight back to top-level tabs; paste ignored on tabs.
        press(&mut app, "Esc");
        assert!(app.tabs_focused);
        assert_eq!(app.handle_paste("ignored"), AppAction::None);
        assert!(app.active_feed_composer().is_empty());
    }

    #[test]
    fn ingest_result_after_send_joins_the_next_draft() {
        let mut app = input_app();
        app.composer.insert_str("hi");
        app.apply_ingest_outcome(png_outcome(Some("A.png")));
        let AppAction::SendDirectorMessage(draft) = press(&mut app, "Enter") else {
            panic!("expected send");
        };
        app.finish_director_send(Ok(1));
        app.apply_ingest_outcome(png_outcome(Some("B.png")));

        let names: Vec<_> = app
            .composer
            .attachments()
            .iter()
            .map(|a| a.display_name.as_str())
            .collect();
        assert_eq!(names, vec!["B.png"]);
        assert_eq!(app.composer.text(), "");
        assert_eq!(draft.attachments.len(), 1);
        assert_eq!(draft.attachments[0].display_name, "A.png");
        assert!(
            app.status_notice
                .as_deref()
                .unwrap()
                .starts_with("Attached B.png")
        );
    }

    #[test]
    fn ingest_results_while_send_pending_are_deferred() {
        for ok in [true, false] {
            let mut app = input_app();
            app.composer.insert_str("hi");
            app.apply_ingest_outcome(png_outcome(Some("A.png")));
            assert!(matches!(
                press(&mut app, "Enter"),
                AppAction::SendDirectorMessage(_)
            ));
            app.apply_ingest_outcome(png_outcome(Some("B.png")));
            assert_eq!(
                app.composer.attachments().len(),
                1,
                "deferred while pending"
            );

            app.finish_director_send(if ok { Ok(1) } else { Err("x".to_string()) });
            let names: Vec<_> = app
                .composer
                .attachments()
                .iter()
                .map(|a| a.display_name.as_str())
                .collect();
            if ok {
                assert_eq!(names, vec!["B.png"]);
                assert_eq!(app.composer.text(), "");
            } else {
                assert_eq!(names, vec!["A.png", "B.png"]);
                assert_eq!(app.composer.text(), "hi");
            }
            assert!(app.deferred_ingest.is_empty());
        }
    }

    #[test]
    fn clicking_remove_drops_chip_and_keeps_text_cursor_and_focus() {
        let mut app = App::new(None);
        app.composer.insert_str("draft text");
        app.composer.add_attachment(pending("a.png")).unwrap();
        app.composer.add_attachment(pending("b.png")).unwrap();
        let cursor = app.composer.cursor();
        let input = Rect::new(50, 20, 40, 5);
        let text_rect = Rect::new(52, 21, 36, 2);
        let hits = HitRegions {
            director_input_pane: Some(input),
            composer_geometry: Some(ComposerGeometry {
                inner_rect: text_rect,
                text_width: 33,
                prefix_width: 2,
                scroll_y: 0,
                visual_lines: app.composer.wrap_lines(33),
            }),
            attachment_remove: vec![(Rect::new(65, 23, 2, 1), 0), (Rect::new(81, 23, 2, 1), 1)],
            composer_owner: Some("general".to_string()),
            ..HitRegions::default()
        };

        // Chip body (strip row, not on `×`): focuses but neither removes nor moves the cursor.
        assert_eq!(click(&mut app, 55, 23, &hits), AppAction::None);
        assert_eq!(app.focus, FocusPane::DirectorInput);
        assert_eq!(app.composer.attachments().len(), 2);
        assert_eq!(app.composer.cursor(), cursor);

        assert_eq!(click(&mut app, 82, 23, &hits), AppAction::None);
        let names: Vec<_> = app
            .composer
            .attachments()
            .iter()
            .map(|a| a.display_name.as_str())
            .collect();
        assert_eq!(names, vec!["a.png"]);
        assert_eq!(app.composer.text(), "draft text");
        assert_eq!(app.composer.cursor(), cursor);
        assert_eq!(app.focus, FocusPane::DirectorInput);

        // From another pane, clicking `×` also focuses the composer.
        app.set_focus(FocusPane::Builds);
        click(&mut app, 65, 23, &hits);
        assert!(!app.composer.has_attachments());
        assert_eq!(app.focus, FocusPane::DirectorInput);
        assert_eq!(app.composer.text(), "draft text");
    }

    fn make_test_ticket(id: &str, title: &str, status: &str) -> crate::board::Ticket {
        crate::board::Ticket {
            id: id.to_string(),
            title: title.to_string(),
            body: format!("## Context\n\nBody for {id}"),
            status: status.to_string(),
            target_branch: "main-v2".to_string(),
            labels: Vec::new(),
            priority: "normal".to_string(),
            assignees: Vec::new(),
            blocked_by: Vec::new(),
            blockers_resolved: true,
            unresolved_blockers: Vec::new(),
            kind: "work".to_string(),
            parent_id: None,
            external_url: None,
            source: "local".to_string(),
            created_at: "2026-12-04T00:00:00Z".to_string(),
            updated_at: "2026-12-04T00:00:00Z".to_string(),
        }
    }

    #[test]
    fn issues_tab_grouping_deduplicates_active_and_orders_active_queue_triage() {
        let mut active_build = make_test_build("t-10-active", "active");
        active_build.ticket_id = Some("T-10".to_string());
        let mut merged_build = make_test_build("t-99-merged", "merged");
        merged_build.ticket_id = Some("T-99".to_string());

        let mut snap = make_test_snapshot(
            vec![active_build, merged_build],
            make_test_channels(&["t-10-active"]),
        );
        snap.tickets = vec![
            make_test_ticket("T-16", "Closed item", "closed"),
            make_test_ticket("T-15", "Done item", "done"),
            make_test_ticket("T-14", "Icebox item", "icebox"),
            make_test_ticket("T-13", "Triage item", "triage"),
            make_test_ticket("T-12", "Queued item", "ready"),
            make_test_ticket("T-11", "In progress without build", "in_progress"),
            // Even if ticket status still reads `ready`, active build places it under ACTIVE only.
            make_test_ticket("T-10", "Active build ticket", "ready"),
        ];

        let mut app = App::new(None);
        app.apply_snapshot(snap);

        let (active, queue, triage) = app.grouped_tickets();
        assert_eq!(
            active.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(),
            vec!["T-10", "T-11"]
        );
        assert_eq!(
            queue.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(),
            vec!["T-12"]
        );
        assert_eq!(
            triage.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(),
            vec!["T-13"]
        );
        assert_eq!(
            app.ordered_ticket_ids(),
            vec!["T-10", "T-11", "T-12", "T-13"]
        );
        assert_eq!(app.selected_ticket_id.as_deref(), Some("T-10"));
    }

    #[test]
    fn issues_tab_navigation_keys_and_mouse() {
        let mut snap = make_test_snapshot(Vec::new(), make_test_channels(&[]));
        snap.tickets = vec![
            make_test_ticket("T-1", "First active", "in_progress"),
            make_test_ticket("T-2", "Queued work", "ready"),
            make_test_ticket("T-3", "Triage item", "triage"),
        ];
        let mut app = App::new(None);
        app.apply_snapshot(snap);

        // Esc -> Right -> Right cycles Dashboard -> Tickets -> Channels, then Left back to Tickets.
        press(&mut app, "Esc");
        assert!(app.tabs_focused);
        assert_eq!(app.active_tab(), ScreenTab::Dashboard);
        press(&mut app, "Right");
        assert_eq!(app.active_tab(), ScreenTab::Tickets);
        press(&mut app, "Right");
        assert_eq!(app.active_tab(), ScreenTab::Channels);
        press(&mut app, "Left");
        assert_eq!(app.active_tab(), ScreenTab::Tickets);
        assert!(app.tabs_focused);

        // Tab drops into the Tickets sidebar; j selects next ticket.
        press(&mut app, "Tab");
        assert!(!app.tabs_focused);
        assert_eq!(app.tickets_focus, TicketsFocus::List);
        assert_eq!(app.selected_ticket_id.as_deref(), Some("T-1"));
        press(&mut app, "j");
        assert_eq!(app.selected_ticket_id.as_deref(), Some("T-2"));

        // Enter / Tab / Right focuses detail; scroll works and resets when switching issues.
        press(&mut app, "Enter");
        assert_eq!(app.tickets_focus, TicketsFocus::Detail);
        app.ticket_detail_max_scroll = 25;
        press(&mut app, "PageDown");
        assert_eq!(app.ticket_detail_scroll, 10);
        press(&mut app, "j");
        assert_eq!(app.ticket_detail_scroll, 11);
        press(&mut app, "g");
        assert_eq!(app.ticket_detail_scroll, 0);

        // Paste is a no-op on the read-only Tickets tab.
        assert_eq!(app.handle_paste("ignored"), AppAction::None);

        // Mouse hover, click, and scroll wheel operate on sidebar & detail.
        let hits = HitRegions {
            tickets_sidebar: Some(Rect::new(0, 1, 30, 20)),
            ticket_rows: vec![
                (3, "T-1".to_string()),
                (6, "T-2".to_string()),
                (9, "T-3".to_string()),
            ],
            tickets_detail: Some(Rect::new(30, 1, 70, 20)),
            tickets_detail_max_scroll: 20,
            ..HitRegions::default()
        };
        app.handle_mouse(
            MouseEvent {
                kind: MouseEventKind::Moved,
                column: 5,
                row: 9,
                modifiers: KeyModifiers::NONE,
            },
            &hits,
        );
        assert_eq!(app.hovered_ticket_id.as_deref(), Some("T-3"));

        click(&mut app, 5, 9, &hits);
        assert_eq!(app.selected_ticket_id.as_deref(), Some("T-3"));
        assert_eq!(app.tickets_focus, TicketsFocus::List);

        app.handle_mouse(
            MouseEvent {
                kind: MouseEventKind::ScrollDown,
                column: 45,
                row: 10,
                modifiers: KeyModifiers::NONE,
            },
            &hits,
        );
        assert_eq!(app.ticket_detail_scroll, 3);

        // Direct `1` / `2` / `3` tab jumps work cleanly.
        press(&mut app, "1");
        assert_eq!(app.active_tab(), ScreenTab::Dashboard);
        press(&mut app, "2");
        assert_eq!(app.active_tab(), ScreenTab::Tickets);
        press(&mut app, "3");
        assert_eq!(app.active_tab(), ScreenTab::Channels);
        press(&mut app, "2");
        assert_eq!(app.active_tab(), ScreenTab::Tickets);
    }

    #[test]
    fn active_channel_reply_state_requires_loaded_channel_to_match_selection() {
        let mut app = App::new(None);
        app.channels_open = true;
        app.selected_feed = FeedLoadTarget::Channel("build-alpha".to_string());
        app.loaded_channel_id = Some("build-alpha".to_string());
        app.loaded_channel_reply_state = ChannelReplyState::Queued;
        assert_eq!(app.active_channel_reply_state(), ChannelReplyState::Queued);

        // Stale snapshot for another channel never leaks onto the new selection.
        app.selected_feed = FeedLoadTarget::Channel("intake".to_string());
        assert_eq!(app.active_channel_reply_state(), ChannelReplyState::Idle);

        // Selecting a different channel resets the loaded state immediately.
        app.select_channel("build-beta".to_string());
        assert_eq!(app.loaded_channel_reply_state, ChannelReplyState::Idle);
    }

    #[test]
    fn visible_channel_replying_follows_the_channel_on_screen() {
        let mut app = App::new(None);

        // Dashboard: #general Replying -> animate.
        app.general_reply_state = ChannelReplyState::Replying;
        assert!(app.visible_channel_replying());

        // Channels on #build-alpha Replying -> animate.
        app.channels_open = true;
        app.selected_feed = FeedLoadTarget::Channel("build-alpha".to_string());
        app.loaded_channel_id = Some("build-alpha".to_string());
        app.loaded_channel_reply_state = ChannelReplyState::Replying;
        assert!(app.visible_channel_replying());

        // Channels on #build-alpha Idle while #general Replying -> no animation.
        app.loaded_channel_reply_state = ChannelReplyState::Idle;
        assert!(!app.visible_channel_replying());

        // Verify Receipt inspector open over the Replying channel hides the indicator ->
        // no animation; closing it resumes the fast poll.
        app.loaded_channel_reply_state = ChannelReplyState::Replying;
        app.loaded_channel_receipt = Some(LoadedVerifyReceipt {
            receipt: crate::board::VerifyReceipt {
                id: "vfy_1".to_string(),
                build_id: "bld_alpha".to_string(),
                commit_sha: "1111111".to_string(),
                tree_sha: "2222222".to_string(),
                clean: true,
                passed: true,
                commands: Vec::new(),
                log_path: "verify/vfy_1.log".to_string(),
                created_at: "2026-01-01T12:00:00Z".to_string(),
            },
            log_lines: Vec::new(),
            log_truncated: false,
            log_error: None,
        });
        app.feed_receipt_view = true;
        assert!(!app.visible_channel_replying());
        app.feed_receipt_view = false;
        assert!(app.visible_channel_replying());

        // `@agent` feed -> no animation.
        app.selected_feed = FeedLoadTarget::Agent("trn_x".to_string());
        assert!(!app.visible_channel_replying());

        // Tickets tab shows no channel -> no animation, even while #general is Replying.
        app.channels_open = false;
        app.tickets_open = true;
        app.general_reply_state = ChannelReplyState::Replying;
        assert!(!app.visible_channel_replying());
    }

    // --- T-74: per-channel Channels drafts and the receipt toggle -----------------------------

    const CH_A: &str = "build-a";
    const CH_B: &str = "build-b";

    /// Channels open on `#general` (sidebar focused) with `#build-a` and `#build-b` listed.
    fn feeds_app() -> App {
        let mut app = App::new(None);
        app.apply_snapshot(make_test_snapshot(
            vec![
                make_test_build("a", "running"),
                make_test_build("b", "running"),
            ],
            make_test_channels(&["a", "b"]),
        ));
        press(&mut app, "3");
        assert!(app.channels_open);
        app.channels_focus = ChannelsFocus::List;
        app
    }

    /// Selects `cid` from the sidebar and focuses its composer with `i`.
    fn focus_channel(app: &mut App, cid: &str) {
        app.channels_focus = ChannelsFocus::List;
        app.select_feed_item(&FeedItem::Channel(cid.to_string()));
        press(app, "i");
        assert!(app.is_feed_channel_composer_active());
    }

    fn test_receipt() -> LoadedVerifyReceipt {
        LoadedVerifyReceipt {
            receipt: crate::board::VerifyReceipt {
                id: "vfy_1".to_string(),
                build_id: "bld_a".to_string(),
                commit_sha: "1111111".to_string(),
                tree_sha: "2222222".to_string(),
                clean: true,
                passed: true,
                commands: Vec::new(),
                log_path: "verify/vfy_1.log".to_string(),
                created_at: "2026-01-01T12:00:00Z".to_string(),
            },
            log_lines: Vec::new(),
            log_truncated: false,
            log_error: None,
        }
    }

    fn attachment_names(c: &Composer) -> Vec<&str> {
        c.attachments()
            .iter()
            .map(|a| a.display_name.as_str())
            .collect()
    }

    #[test]
    fn feeds_channel_drafts_persist_across_switches() {
        let mut app = feeds_app();
        app.composer.insert_str("dash");

        focus_channel(&mut app, CH_A);
        press(&mut app, "a,a");
        app.apply_ingest_outcome(png_outcome(Some("a.png")));
        press(&mut app, "Left");
        assert_eq!(app.active_feed_composer().cursor(), 1);

        // Sidebar `j` moves from `#build-a` to `#build-b`, whose draft starts empty.
        press(&mut app, "Tab");
        assert_eq!(press(&mut app, "j"), AppAction::SelectionChanged);
        assert_eq!(app.selected_feed, FeedLoadTarget::Channel(CH_B.to_string()));
        assert!(app.active_feed_composer().is_empty());
        assert!(!app.active_feed_composer().has_attachments());
        press(&mut app, "i,b,b");

        // Back to `#build-a`: text, attachment and cursor are intact; `#build-b` kept its own.
        press(&mut app, "Tab,k");
        let a = app.active_feed_composer();
        assert_eq!(a.text(), "aa");
        assert_eq!(attachment_names(a), vec!["a.png"]);
        assert_eq!(a.cursor(), 1);
        assert_eq!(app.draft_for(CH_B).text(), "bb");

        // `#general` in Channels still shares the Dashboard draft.
        press(&mut app, "k");
        assert_eq!(
            app.selected_feed,
            FeedLoadTarget::Channel("general".to_string())
        );
        assert_eq!(app.active_feed_composer().text(), "dash");
        assert!(!app.channel_drafts.contains_key("general"));
    }

    #[test]
    fn empty_drafts_are_pruned_on_switch() {
        let mut app = feeds_app();
        focus_channel(&mut app, CH_A);
        press(&mut app, "x,Backspace");
        assert!(app.channel_drafts.contains_key(CH_A));
        focus_channel(&mut app, CH_B);
        press(&mut app, "y");
        focus_channel(&mut app, CH_A);
        assert!(
            app.channel_drafts.contains_key(CH_B),
            "non-empty draft kept"
        );
        app.select_feed_item(&FeedItem::Channel("general".to_string()));
        assert!(!app.channel_drafts.contains_key(CH_A), "empty draft pruned");
        assert_eq!(app.draft_for(CH_B).text(), "y");
    }

    #[test]
    fn active_feed_composer_mut_is_none_for_agent() {
        let mut app = feeds_app();
        app.selected_feed = FeedLoadTarget::Agent("trn_x".to_string());
        assert!(app.active_feed_composer_mut().is_none());
        assert!(app.active_feed_composer().is_empty());
        assert!(app.channel_drafts.is_empty());
    }

    #[test]
    fn ingest_lands_in_originating_channel() {
        let mut app = feeds_app();

        // Ctrl+V clipboard image, completing after a switch to `#build-b`.
        focus_channel(&mut app, CH_A);
        assert_eq!(
            press(&mut app, "ctrl+v"),
            AppAction::ReadClipboard {
                channel_id: CH_A.to_string()
            }
        );
        app.note_ingest_submit(Ok(7), true, CH_A.to_string());
        focus_channel(&mut app, CH_B);
        app.apply_ingest_result(7, png_outcome(Some("shot.png")));
        assert_eq!(attachment_names(app.draft_for(CH_A)), vec!["shot.png"]);
        assert!(!app.draft_for(CH_B).has_attachments());
        let notice = app.status_notice.clone().unwrap();
        assert!(
            notice.starts_with("Attached shot.png") && notice.ends_with(" to #build-a"),
            "{notice}"
        );
        assert!(!app.status_notice_warn);

        // Dropped image path, also completing after a switch.
        focus_channel(&mut app, CH_A);
        assert_eq!(
            app.handle_paste("/tmp/drop.png"),
            AppAction::IngestPath {
                path: PathBuf::from("/tmp/drop.png"),
                raw: "/tmp/drop.png".to_string(),
                channel_id: CH_A.to_string(),
            }
        );
        app.note_ingest_submit(Ok(8), false, CH_A.to_string());
        focus_channel(&mut app, CH_B);
        app.apply_ingest_result(8, png_outcome(Some("drop.png")));
        assert_eq!(
            attachment_names(app.draft_for(CH_A)),
            vec!["shot.png", "drop.png"]
        );

        // Text clipboard results land in the originating draft too.
        focus_channel(&mut app, CH_A);
        assert_eq!(
            app.handle_paste(""),
            AppAction::ReadClipboard {
                channel_id: CH_A.to_string()
            }
        );
        app.note_ingest_submit(Ok(9), true, CH_A.to_string());
        focus_channel(&mut app, CH_B);
        app.apply_ingest_result(9, IngestOutcome::Text("pasted".to_string()));
        assert_eq!(app.draft_for(CH_A).text(), "pasted");
        assert!(app.draft_for(CH_B).is_empty());
        assert!(app.ingest_targets.is_empty());
    }

    #[test]
    fn dashboard_ingest_targets_general_after_opening_feeds() {
        let mut app = input_app();
        app.apply_snapshot(make_test_snapshot(
            Vec::new(),
            make_test_channels(&["a", "b"]),
        ));
        assert_eq!(
            press(&mut app, "ctrl+v"),
            AppAction::ReadClipboard {
                channel_id: "general".to_string()
            }
        );
        app.note_ingest_submit(Ok(3), true, "general".to_string());
        app.switch_tab(ScreenTab::Channels);
        focus_channel(&mut app, CH_A);
        app.apply_ingest_result(3, png_outcome(Some("dash.png")));
        assert_eq!(attachment_names(&app.composer), vec!["dash.png"]);
        assert!(!app.draft_for(CH_A).has_attachments());
        assert!(
            app.status_notice
                .as_deref()
                .unwrap()
                .ends_with(" to #general")
        );
    }

    #[test]
    fn unknown_ingest_id_is_dropped_with_warning() {
        let mut app = feeds_app();
        focus_channel(&mut app, CH_A);
        press(&mut app, "h,i");
        app.apply_ingest_result(99, png_outcome(Some("lost.png")));
        app.apply_ingest_result(100, IngestOutcome::Text("lost".to_string()));
        assert_eq!(app.draft_for(CH_A).text(), "hi");
        assert!(!app.draft_for(CH_A).has_attachments());
        assert!(app.composer.is_empty());
        assert_eq!(
            app.status_notice.as_deref(),
            Some("Dropped clipboard result for an unknown paste")
        );
        assert!(app.status_notice_warn);
        assert!(app.ingest_targets.is_empty());
    }

    #[test]
    fn ingest_target_removed_after_result() {
        let mut app = feeds_app();
        focus_channel(&mut app, CH_A);
        app.note_ingest_submit(Ok(1), true, CH_A.to_string());
        app.note_ingest_submit(Ok(2), false, CH_A.to_string());
        assert_eq!(app.status_notice.as_deref(), Some("Reading image…"));
        assert_eq!(app.ingest_targets.len(), 2);
        app.apply_ingest_result(1, IngestOutcome::Unavailable("timed out".to_string()));
        assert_eq!(app.status_notice.as_deref(), Some("timed out"));
        assert!(app.status_notice_warn);
        app.apply_ingest_result(2, png_outcome(Some("ok.png")));
        assert!(app.ingest_targets.is_empty());

        // A refused submit records no target.
        app.note_ingest_submit(Err("busy".to_string()), true, CH_A.to_string());
        assert!(app.ingest_targets.is_empty());
        assert_eq!(app.status_notice.as_deref(), Some("busy"));
    }

    #[test]
    fn deferred_ingest_keeps_target() {
        let mut app = feeds_app();
        focus_channel(&mut app, CH_A);
        assert_eq!(
            press(&mut app, "ctrl+v"),
            AppAction::ReadClipboard {
                channel_id: CH_A.to_string()
            }
        );
        app.note_ingest_submit(Ok(5), true, CH_A.to_string());

        focus_channel(&mut app, CH_B);
        press(&mut app, "h,i");
        assert!(matches!(
            press(&mut app, "Enter"),
            AppAction::SendChannelMessage { .. }
        ));
        app.apply_ingest_result(5, png_outcome(Some("late.png")));
        assert_eq!(app.deferred_ingest.len(), 1);
        assert_eq!(app.deferred_ingest[0].0, CH_A);
        assert!(
            !app.draft_for(CH_A).has_attachments(),
            "deferred while pending"
        );

        app.finish_channel_send(CH_B, Ok(0));
        assert!(app.draft_for(CH_B).is_empty());
        assert_eq!(attachment_names(app.draft_for(CH_A)), vec!["late.png"]);
        assert!(app.deferred_ingest.is_empty());
    }

    #[test]
    fn finish_channel_send_clears_only_sent_channel() {
        let mut app = feeds_app();
        focus_channel(&mut app, CH_A);
        press(&mut app, "a,a");
        let AppAction::SendChannelMessage { channel_id, .. } = press(&mut app, "Enter") else {
            panic!("expected SendChannelMessage");
        };
        assert_eq!(channel_id, CH_A);
        press(&mut app, "Tab,j,i,b,b");
        assert_eq!(app.active_feed_composer().text(), "bb");

        app.finish_channel_send(CH_A, Ok(0));
        assert!(app.draft_for(CH_A).is_empty());
        assert_eq!(app.draft_for(CH_B).text(), "bb");
        assert_eq!(app.status_notice.as_deref(), Some("Sent to #build-a"));

        // A failed send keeps the draft.
        let mut app = feeds_app();
        focus_channel(&mut app, CH_A);
        press(&mut app, "a,Enter");
        app.finish_channel_send(CH_A, Err("down".to_string()));
        assert_eq!(app.draft_for(CH_A).text(), "a");
    }

    #[test]
    fn insert_raw_paste_targets_given_channel() {
        let mut app = feeds_app();
        focus_channel(&mut app, CH_B);
        app.insert_raw_paste(CH_A, "/tmp/raw.png");
        assert_eq!(app.draft_for(CH_A).text(), "/tmp/raw.png");
        assert!(app.draft_for(CH_B).is_empty());
        app.insert_raw_paste("general", "g");
        assert_eq!(app.composer.text(), "g");
    }

    #[test]
    fn clipboard_names_are_numbered_per_channel() {
        let mut app = feeds_app();
        focus_channel(&mut app, CH_A);
        app.apply_ingest_outcome(png_outcome(None));
        focus_channel(&mut app, CH_B);
        app.apply_ingest_outcome(png_outcome(None));
        assert_eq!(attachment_names(app.draft_for(CH_A)), vec!["image-1.png"]);
        assert_eq!(attachment_names(app.draft_for(CH_B)), vec!["image-1.png"]);
    }

    #[test]
    fn ctrl_r_toggles_receipt_from_channel_composer() {
        let mut app = feeds_app();
        focus_channel(&mut app, CH_A);
        app.loaded_channel_id = Some(CH_A.to_string());
        app.loaded_channel_receipt = Some(test_receipt());
        press(&mut app, "w,i,p");

        assert_eq!(press(&mut app, "ctrl+r"), AppAction::None);
        assert!(app.feed_receipt_view);
        assert!(!app.feed_follow_bottom);
        assert!(!app.is_feed_channel_composer_active());
        assert_eq!(app.draft_for(CH_A).text(), "wip", "no `r` typed");
        assert_eq!(app.channels_focus, ChannelsFocus::View);

        // Ctrl+R again returns to the active composer with the draft intact.
        press(&mut app, "ctrl+r");
        assert!(!app.feed_receipt_view);
        assert!(app.feed_follow_bottom);
        assert!(app.is_feed_channel_composer_active());
        assert_eq!(app.draft_for(CH_A).text(), "wip");
        press(&mut app, "!");
        assert_eq!(app.draft_for(CH_A).text(), "wip!");

        // From the sidebar, Ctrl+R and `v` both toggle.
        press(&mut app, "Tab");
        assert_eq!(app.channels_focus, ChannelsFocus::List);
        press(&mut app, "ctrl+r");
        assert!(app.feed_receipt_view);
        press(&mut app, "v");
        assert!(!app.feed_receipt_view);

        // Without a receipt Ctrl+R is a no-op and never reaches the composer.
        app.loaded_channel_receipt = None;
        press(&mut app, "i,ctrl+r");
        assert!(!app.feed_receipt_view);
        assert!(app.is_feed_channel_composer_active());
        assert_eq!(app.draft_for(CH_A).text(), "wip!");
    }

    #[test]
    fn stale_chip_click_after_channel_switch_is_ignored() {
        let mut app = feeds_app();
        for name in ["a1.png", "a2.png"] {
            app.draft_for_mut(CH_A)
                .add_attachment(pending(name))
                .unwrap();
        }
        app.draft_for_mut(CH_B)
            .add_attachment(pending("b1.png"))
            .unwrap();
        app.draft_for_mut(CH_B).insert_str("hello");
        app.select_feed_item(&FeedItem::Channel(CH_A.to_string()));

        // Hit regions of the last frame, which drew `#build-a`'s composer.
        let text_rect = Rect::new(5, 20, 30, 2);
        let mut hits = HitRegions {
            modal_view: Some(Rect::new(0, 0, 80, 30)),
            modal_composer_geometry: Some(ComposerGeometry {
                inner_rect: text_rect,
                text_width: 28,
                prefix_width: 2,
                scroll_y: 0,
                visual_lines: app.draft_for(CH_A).wrap_lines(28),
            }),
            attachment_remove: vec![(Rect::new(10, 23, 2, 1), 0)],
            composer_owner: Some(CH_A.to_string()),
            ..HitRegions::default()
        };

        // Input pumped before the next render switches to `#build-b`.
        app.select_feed_item(&FeedItem::Channel(CH_B.to_string()));
        assert_eq!(click(&mut app, 10, 23, &hits), AppAction::None);
        assert_eq!(attachment_names(app.draft_for(CH_B)), vec!["b1.png"]);
        assert_eq!(app.draft_for(CH_A).attachments().len(), 2);

        // A stale cursor click does not move `#build-b`'s cursor (focus still follows).
        app.channels_focus = ChannelsFocus::List;
        assert_eq!(app.draft_for(CH_B).cursor(), 5);
        click(&mut app, 7, 20, &hits);
        assert_eq!(app.draft_for(CH_B).cursor(), 5);
        assert_eq!(app.channels_focus, ChannelsFocus::View);

        // Once the frame is redrawn for `#build-b`, the chip applies to it.
        hits.composer_owner = Some(CH_B.to_string());
        click(&mut app, 10, 23, &hits);
        assert!(!app.draft_for(CH_B).has_attachments());
        assert_eq!(app.draft_for(CH_A).attachments().len(), 2);
        click(&mut app, 7, 20, &hits);
        assert_eq!(app.draft_for(CH_B).cursor(), 0);
    }

    #[test]
    fn stale_receipt_badge_click_is_ignored() {
        let mut app = feeds_app();
        focus_channel(&mut app, CH_B);
        press(&mut app, "h,i");
        app.loaded_channel_id = Some(CH_B.to_string());
        app.loaded_channel_receipt = Some(test_receipt());
        app.channels_focus = ChannelsFocus::List;

        let badge = Rect::new(60, 29, 10, 1);
        let mut hits = HitRegions {
            modal_view: Some(Rect::new(0, 0, 80, 30)),
            modal_composer_geometry: Some(ComposerGeometry {
                inner_rect: Rect::new(0, 28, 80, 2),
                text_width: 78,
                prefix_width: 2,
                scroll_y: 0,
                visual_lines: app.draft_for(CH_B).wrap_lines(78),
            }),
            composer_owner: Some(CH_B.to_string()),
            receipt_toggle: Some((badge, CH_A.to_string())),
            ..HitRegions::default()
        };

        // Badge drawn for `#build-a`: swallowed, no toggle, no cursor placement.
        assert_eq!(click(&mut app, 62, 29, &hits), AppAction::None);
        assert!(!app.feed_receipt_view);
        assert_eq!(app.draft_for(CH_B).cursor(), 2);
        assert_eq!(app.channels_focus, ChannelsFocus::List);

        // Badge drawn for the selected channel toggles and focuses the view.
        hits.receipt_toggle = Some((badge, CH_B.to_string()));
        click(&mut app, 62, 29, &hits);
        assert!(app.feed_receipt_view);
        assert_eq!(app.channels_focus, ChannelsFocus::View);
        click(&mut app, 69, 29, &hits);
        assert!(!app.feed_receipt_view);
        assert!(app.is_feed_channel_composer_active());
        assert_eq!(app.draft_for(CH_B).text(), "hi");
    }

    #[test]
    fn dashboard_chip_click_ignores_feed_owned_hits() {
        let mut app = App::new(None);
        app.composer.add_attachment(pending("dash.png")).unwrap();
        let mut hits = HitRegions {
            attachment_remove: vec![(Rect::new(10, 20, 2, 1), 0)],
            composer_owner: Some("build-x".to_string()),
            ..HitRegions::default()
        };
        assert_eq!(click(&mut app, 10, 20, &hits), AppAction::None);
        assert_eq!(attachment_names(&app.composer), vec!["dash.png"]);
        hits.composer_owner = Some("general".to_string());
        click(&mut app, 10, 20, &hits);
        assert!(!app.composer.has_attachments());
    }

    // --- T-83: internal ticket links -------------------------------------------------------

    fn link_hit(x: u16, y: u16, id: &str, owner: LinkOwner) -> TicketLinkHit {
        TicketLinkHit {
            rect: Rect::new(x, y, 4, 1),
            target: LinkTarget::Ticket(id.to_string()),
            owner,
            group: 0,
        }
    }

    fn ticket_snapshot(extra: &[(&str, &str)]) -> TuiDataSnapshot {
        let mut snap = make_test_snapshot(
            vec![
                make_test_build("a", "running"),
                make_test_build("b", "running"),
            ],
            make_test_channels(&["a", "b"]),
        );
        snap.tickets = vec![
            make_test_ticket("T-1", "Active", "in_progress"),
            make_test_ticket("T-2", "Queued", "ready"),
            make_test_ticket("T-42", "Done", "done"),
            make_test_ticket("T-43", "Iced", "icebox"),
            make_test_ticket("T-44", "Closed", "closed"),
        ];
        for (id, status) in extra {
            snap.tickets.push(make_test_ticket(id, id, status));
        }
        snap
    }

    fn ticket_app() -> App {
        let mut app = App::new(None);
        app.apply_snapshot(ticket_snapshot(&[]));
        app
    }

    fn hover(app: &mut App, x: u16, y: u16, hits: &HitRegions) {
        app.handle_mouse(
            MouseEvent {
                kind: MouseEventKind::Moved,
                column: x,
                row: y,
                modifiers: KeyModifiers::NONE,
            },
            hits,
        );
    }

    #[test]
    fn dashboard_link_clicks_open_issue_detail_before_pane_focus() {
        for (id, pinned) in [("T-2", None), ("T-42", Some("T-42"))] {
            let mut app = ticket_app();
            app.ticket_detail_scroll = 7;
            app.tickets_focus = TicketsFocus::List;
            let hits = HitRegions {
                briefing_pane: Some(Rect::new(0, 10, 40, 10)),
                director_chat_pane: Some(Rect::new(40, 10, 40, 10)),
                ticket_links: vec![
                    link_hit(5, 12, id, LinkOwner::Dashboard),
                    link_hit(45, 12, id, LinkOwner::Dashboard),
                ],
                ..HitRegions::default()
            };
            for x in [5, 45] {
                let mut app = app.clone();
                assert_eq!(click(&mut app, x, 12, &hits), AppAction::None);
                assert_eq!(app.active_tab(), ScreenTab::Tickets);
                assert_eq!(app.selected_ticket_id.as_deref(), Some(id));
                assert_eq!(app.pinned_ticket_id.as_deref(), pinned);
                assert_eq!(app.tickets_focus, TicketsFocus::Detail);
                assert_eq!(app.ticket_detail_scroll, 0);
                assert_eq!(app.focus, FocusPane::Builds, "no composer focus");
            }
            // Outside the link, the pane-focus fallback still applies.
            let mut app = app.clone();
            click(&mut app, 20, 15, &hits);
            assert_eq!(app.active_tab(), ScreenTab::Dashboard);
            assert_eq!(app.focus, FocusPane::DirectorInput);
        }
    }

    #[test]
    fn feeds_link_click_closes_feeds_and_resolves_case_insensitively() {
        let mut app = ticket_app();
        press(&mut app, "3");
        assert_eq!(
            app.link_owner(),
            Some(LinkOwner::Channel("general".to_string()))
        );
        let hits = HitRegions {
            ticket_links: vec![link_hit(
                30,
                5,
                "t-42",
                LinkOwner::Channel("general".to_string()),
            )],
            ..HitRegions::default()
        };
        assert_eq!(click(&mut app, 31, 5, &hits), AppAction::SelectionChanged);
        assert!(!app.channels_open);
        assert_eq!(app.active_tab(), ScreenTab::Tickets);
        assert_eq!(app.selected_ticket_id.as_deref(), Some("T-42"));
    }

    #[test]
    fn missing_ticket_link_warns_and_keeps_the_screen() {
        let mut app = ticket_app();
        let hits = HitRegions {
            director_chat_pane: Some(Rect::new(0, 0, 80, 20)),
            ticket_links: vec![link_hit(5, 5, "T-999", LinkOwner::Dashboard)],
            ..HitRegions::default()
        };
        assert_eq!(click(&mut app, 5, 5, &hits), AppAction::None);
        assert_eq!(app.active_tab(), ScreenTab::Dashboard);
        assert_eq!(app.focus, FocusPane::Builds);
        assert_eq!(app.status_notice.as_deref(), Some("Ticket T-999 not found"));
        assert!(app.status_notice_warn);
    }

    #[test]
    fn stale_link_hits_from_another_surface_are_ignored() {
        let dash_hits = HitRegions {
            ticket_links: vec![link_hit(5, 5, "T-1", LinkOwner::Dashboard)],
            ..HitRegions::default()
        };

        // Channels-tab channel A rendered, then channel B selected.
        let mut app = ticket_app();
        press(&mut app, "3");
        app.select_feed_item(&FeedItem::Channel(CH_A.to_string()));
        let a_hits = HitRegions {
            ticket_links: vec![link_hit(5, 5, "T-1", LinkOwner::Channel(CH_A.to_string()))],
            ..HitRegions::default()
        };
        app.select_feed_item(&FeedItem::Channel(CH_B.to_string()));
        assert_eq!(click(&mut app, 5, 5, &a_hits), AppAction::None);
        assert_eq!(app.active_tab(), ScreenTab::Channels);
        assert_eq!(app.selected_channel_id(), Some(CH_B));

        // Dashboard rendered, then a Channels agent transcript is shown.
        let mut app = ticket_app();
        press(&mut app, "3");
        app.selected_feed = FeedLoadTarget::Agent("turn_1".to_string());
        assert_eq!(app.link_owner(), None);
        assert_eq!(click(&mut app, 5, 5, &dash_hits), AppAction::None);
        assert_eq!(app.active_tab(), ScreenTab::Channels);

        // Dashboard rendered, then the Channels Verify Receipt view is shown.
        let mut app = ticket_app();
        press(&mut app, "3");
        app.select_feed_item(&FeedItem::Channel(CH_A.to_string()));
        app.loaded_channel_id = Some(CH_A.to_string());
        app.loaded_channel_receipt = Some(test_receipt());
        app.feed_receipt_view = true;
        assert_eq!(app.link_owner(), None);
        assert_eq!(click(&mut app, 5, 5, &dash_hits), AppAction::None);
        assert_eq!(click(&mut app, 5, 5, &a_hits), AppAction::None);
        assert_eq!(app.active_tab(), ScreenTab::Channels);

        // Ticket T-1 rendered, then T-2 selected.
        let mut app = ticket_app();
        press(&mut app, "2");
        assert_eq!(app.selected_ticket_id.as_deref(), Some("T-1"));
        let ticket_hits = HitRegions {
            ticket_links: vec![link_hit(5, 5, "T-42", LinkOwner::Ticket("T-1".to_string()))],
            ..HitRegions::default()
        };
        press(&mut app, "j");
        assert_eq!(app.selected_ticket_id.as_deref(), Some("T-2"));
        click(&mut app, 5, 5, &ticket_hits);
        assert_eq!(app.selected_ticket_id.as_deref(), Some("T-2"));
        assert_eq!(app.pinned_ticket_id, None);

        // Tickets with nothing selected owns no links.
        let mut app = App::new(None);
        press(&mut app, "2");
        assert_eq!(app.link_owner(), None);
        click(&mut app, 5, 5, &ticket_hits);
        assert_eq!(app.selected_ticket_id, None);
    }

    #[test]
    fn link_owner_follows_the_visible_surface() {
        let mut app = ticket_app();
        assert_eq!(app.link_owner(), Some(LinkOwner::Dashboard));
        press(&mut app, "3");
        app.select_feed_item(&FeedItem::Channel(CH_A.to_string()));
        assert_eq!(app.link_owner(), Some(LinkOwner::Channel(CH_A.to_string())));
        app.loaded_channel_id = Some(CH_A.to_string());
        app.loaded_channel_receipt = Some(test_receipt());
        app.feed_receipt_view = true;
        assert_eq!(app.link_owner(), None);
        app.feed_receipt_view = false;
        assert_eq!(app.link_owner(), Some(LinkOwner::Channel(CH_A.to_string())));
        app.selected_feed = FeedLoadTarget::Agent("turn_1".to_string());
        assert_eq!(app.link_owner(), None);
        press(&mut app, "2");
        assert_eq!(app.link_owner(), Some(LinkOwner::Ticket("T-1".to_string())));
    }

    #[test]
    fn hover_is_tracked_only_for_links_of_the_visible_surface() {
        let mut app = ticket_app();
        let hits = HitRegions {
            ticket_links: vec![
                link_hit(5, 5, "T-1", LinkOwner::Dashboard),
                link_hit(5, 7, "T-2", LinkOwner::Channel("general".to_string())),
            ],
            ..HitRegions::default()
        };
        hover(&mut app, 6, 5, &hits);
        assert_eq!(
            app.hovered_ticket_link,
            Some((LinkOwner::Dashboard, Position::new(6, 5)))
        );
        hover(&mut app, 30, 5, &hits);
        assert_eq!(app.hovered_ticket_link, None);
        hover(&mut app, 6, 7, &hits);
        assert_eq!(app.hovered_ticket_link, None, "stale owner");

        hover(&mut app, 6, 5, &hits);
        assert!(app.hovered_ticket_link.is_some());
        press(&mut app, "3");
        assert_eq!(
            app.hovered_ticket_link, None,
            "leaving the screen clears hover"
        );
        app.selected_feed = FeedLoadTarget::Agent("turn_1".to_string());
        hover(&mut app, 6, 5, &hits);
        hover(&mut app, 6, 7, &hits);
        assert_eq!(app.hovered_ticket_link, None, "no owner");
    }

    #[test]
    fn link_opened_non_sidebar_tickets_stay_pinned_until_released() {
        let open = |app: &mut App, id: &str| {
            let owner = app.link_owner().unwrap();
            let hits = HitRegions {
                ticket_links: vec![link_hit(5, 5, id, owner)],
                ..HitRegions::default()
            };
            click(app, 5, 5, &hits);
        };

        for id in ["T-42", "T-43", "T-44"] {
            let mut app = ticket_app();
            open(&mut app, id);
            assert_eq!(app.selected_ticket_id.as_deref(), Some(id));
            assert_eq!(app.pinned_ticket_id.as_deref(), Some(id));
            app.apply_snapshot(ticket_snapshot(&[]));
            assert_eq!(
                app.selected_ticket_id.as_deref(),
                Some(id),
                "survives refresh"
            );
            assert_eq!(app.selected_ticket().map(|t| t.id.as_str()), Some(id));
            // Re-clicking the tab keeps it.
            press(&mut app, "2");
            assert_eq!(app.selected_ticket_id.as_deref(), Some(id));
        }

        // A sidebar click releases the pin.
        let mut app = ticket_app();
        open(&mut app, "T-42");
        let hits = HitRegions {
            tickets_sidebar: Some(Rect::new(0, 1, 30, 20)),
            ticket_rows: vec![(3, "T-2".to_string())],
            ..HitRegions::default()
        };
        click(&mut app, 5, 3, &hits);
        assert_eq!(app.selected_ticket_id.as_deref(), Some("T-2"));
        assert_eq!(app.pinned_ticket_id, None);

        // `↓` / `↑` from a pinned ticket select the first sidebar issue.
        for key in ["j", "k"] {
            let mut app = ticket_app();
            open(&mut app, "T-42");
            press(&mut app, "h");
            press(&mut app, key);
            assert_eq!(app.selected_ticket_id.as_deref(), Some("T-1"), "{key}");
            assert_eq!(app.pinned_ticket_id, None);
        }

        // Leaving Tickets releases the pin; coming back shows the sidebar selection.
        let mut app = ticket_app();
        open(&mut app, "T-42");
        press(&mut app, "1");
        assert_eq!(app.pinned_ticket_id, None);
        press(&mut app, "2");
        assert_eq!(app.selected_ticket_id.as_deref(), Some("T-1"));

        // A pruned pinned ticket falls back to the sidebar.
        let mut app = ticket_app();
        open(&mut app, "T-42");
        app.ticket_detail_scroll = 4;
        let mut snap = ticket_snapshot(&[]);
        snap.tickets.retain(|t| t.id != "T-42");
        app.apply_snapshot(snap);
        assert_eq!(app.selected_ticket_id.as_deref(), Some("T-1"));
        assert_eq!(app.pinned_ticket_id, None);
        assert_eq!(app.ticket_detail_scroll, 0);

        // A link to the already-shown issue resets focus and scroll.
        let mut app = ticket_app();
        press(&mut app, "2");
        app.tickets_focus = TicketsFocus::List;
        app.ticket_detail_scroll = 5;
        open(&mut app, "T-1");
        assert_eq!(app.selected_ticket_id.as_deref(), Some("T-1"));
        assert_eq!(app.tickets_focus, TicketsFocus::Detail);
        assert_eq!(app.ticket_detail_scroll, 0);
        assert_eq!(app.pinned_ticket_id, None);
    }

    #[test]
    fn channel_link_click_opens_feeds_on_channel_and_warns_when_missing() {
        let mut build = make_test_build("a", "running");
        build.ticket_id = Some("T-1".to_string());
        let mut app = App::new(None);
        app.apply_snapshot(make_test_snapshot(vec![build], make_test_channels(&["a"])));
        app.tickets = vec![
            make_test_ticket("T-1", "First", "in_progress"),
            make_test_ticket("T-2", "Second", "ready"),
        ];
        assert_eq!(app.channel_for_ticket("T-1").as_deref(), Some(CH_A));
        assert_eq!(app.channel_for_ticket("T-2"), None);

        press(&mut app, "2");
        assert_eq!(app.active_tab(), ScreenTab::Tickets);

        let hits = HitRegions {
            ticket_links: vec![TicketLinkHit {
                rect: Rect::new(10, 3, 8, 1),
                target: LinkTarget::Channel(CH_A.to_string()),
                owner: LinkOwner::Ticket("T-1".to_string()),
                group: 0,
            }],
            ..HitRegions::default()
        };
        assert_eq!(click(&mut app, 12, 3, &hits), AppAction::SelectionChanged);
        assert_eq!(app.active_tab(), ScreenTab::Channels);
        assert_eq!(app.selected_channel_id(), Some(CH_A));
        assert_eq!(app.channels_focus, ChannelsFocus::View);

        // Missing channel leaves the screen unchanged with a warning notice.
        press(&mut app, "Esc,2");
        let missing_hits = HitRegions {
            ticket_links: vec![TicketLinkHit {
                rect: Rect::new(10, 3, 8, 1),
                target: LinkTarget::Channel("build-missing".to_string()),
                owner: LinkOwner::Ticket("T-1".to_string()),
                group: 0,
            }],
            ..HitRegions::default()
        };
        assert_eq!(click(&mut app, 12, 3, &missing_hits), AppAction::None);
        assert_eq!(app.active_tab(), ScreenTab::Tickets);
        assert!(app.status_notice_warn);
        assert!(
            app.status_notice
                .as_deref()
                .unwrap_or("")
                .contains("Channel #build-missing not found")
        );
    }
}
