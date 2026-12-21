//! Direct messages in Mission Control (ADR 025, `interface.md` §2 "Direct messages"): the
//! `DIRECT` sidebar section's visibility rules, the `New message` picker and opening a DM.
//!
//! A DM is a `kind = "dm"` channel whose peer comes from `channels.peer` (never the id). Opening
//! one runs `Service::dm_open` as `user`: off the UI thread in the live loop, synchronously in
//! record mode, and never in headless mode (which is read-only).

use anyhow::Result;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use ratatui::layout::{Position, Rect};

use super::app::{App, AppAction, ChannelsFocus, FeedItem, HitRegions, ScreenTab, ToastKind};
use super::data::{ChannelReplyState, FeedLoadTarget, TuiChannelSummary};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DmGroup {
    Repo,
    Lead,
}

impl DmGroup {
    pub fn label(self) -> &'static str {
        match self {
            Self::Repo => "REPO AGENTS",
            Self::Lead => "BUILD LEADS",
        }
    }
}

/// One row of the `New message` picker.
#[derive(Debug, Clone)]
pub struct DmCandidate {
    /// The peer actor (`director`, a reactive role name, `lead:<slug>`).
    pub peer: String,
    pub group: DmGroup,
    /// Muted one-line detail: the role description or the build's ticket title.
    pub detail: String,
    /// The peer has a turn running (`● live`).
    pub running: bool,
    /// A DM with the peer already exists (`open`).
    pub existing: bool,
}

#[derive(Debug, Clone, Default)]
pub struct DmPicker {
    pub query: String,
    pub selected: usize,
}

#[derive(Debug, Clone, Default)]
pub struct DmPickerHits {
    pub area: Option<Rect>,
    pub rows: Vec<(Rect, usize)>,
}

/// The result of an off-thread DM open, delivered back to the live loop.
#[derive(Debug)]
pub struct DmOpenDone {
    pub peer: String,
    pub result: Result<String>,
}

/// Case-insensitive subsequence match.
fn fuzzy_match(query: &str, hay: &str) -> bool {
    let mut hay = hay.chars().flat_map(char::to_lowercase);
    query
        .chars()
        .flat_map(char::to_lowercase)
        .all(|q| hay.any(|h| h == q))
}

impl App {
    /// Whether `peer` can be DM'd right now (ADR 025 §2): the Director, an enabled reactive
    /// role, or the Lead of a build that is not `merged`/`aborted`.
    fn peer_is_dm_able(&self, peer: &str) -> bool {
        if peer == "director" || self.dm_reactive_roles.iter().any(|(n, _)| n == peer) {
            return true;
        }
        peer.strip_prefix("lead:").is_some_and(|slug| {
            self.builds
                .iter()
                .any(|b| b.slug == slug && !matches!(b.status.as_str(), "merged" | "aborted"))
        })
    }

    /// DMs shown under `DIRECT`: rows with a peer that is still DM-able, plus a read-only DM
    /// while it stays selected in the open Channels tab (like a finished build channel).
    pub fn visible_dms(&self) -> Vec<&TuiChannelSummary> {
        self.channels
            .iter()
            .filter(|c| c.kind == "dm")
            .filter(|c| {
                let Some(peer) = c.peer.as_deref() else {
                    return false;
                };
                self.peer_is_dm_able(peer)
                    || (self.channels_open
                        && matches!(&self.selected_feed, FeedLoadTarget::Channel(sel) if *sel == c.id))
            })
            .collect()
    }

    /// The peer of the selected DM, if a DM is selected.
    pub fn selected_dm_peer(&self) -> Option<&str> {
        match &self.selected_feed {
            FeedLoadTarget::Channel(cid) => self
                .channels
                .iter()
                .find(|c| c.id == *cid && c.kind == "dm")
                .and_then(|c| c.peer.as_deref()),
            FeedLoadTarget::Agent(_) => None,
        }
    }

    /// Everyone the user can DM: the Director, enabled reactive roles, then the Lead of every
    /// active build.
    pub fn dm_candidates(&self) -> Vec<DmCandidate> {
        let running = |p: &str| self.active_turn_runs.iter().any(|t| t.actor == p);
        let existing = |p: &str| {
            self.channels
                .iter()
                .any(|c| c.kind == "dm" && c.peer.as_deref() == Some(p))
        };
        let mut out = Vec::new();
        let mut push = |peer: String, group, detail: String| {
            out.push(DmCandidate {
                running: running(&peer),
                existing: existing(&peer),
                peer,
                group,
                detail,
            });
        };
        push(
            "director".into(),
            DmGroup::Repo,
            "Repository-wide Director".into(),
        );
        for (name, desc) in &self.dm_reactive_roles {
            push(name.clone(), DmGroup::Repo, desc.clone());
        }
        for b in &self.builds {
            if matches!(b.status.as_str(), "merged" | "aborted") {
                continue;
            }
            let title = b
                .ticket_id
                .as_ref()
                .and_then(|tid| self.tickets.iter().find(|t| &t.id == tid))
                .map(|t| t.title.clone())
                .unwrap_or_else(|| b.stage.clone());
            push(format!("lead:{}", b.slug), DmGroup::Lead, title);
        }
        out
    }

    /// [`Self::dm_candidates`] filtered by the picker query.
    pub fn filtered_dm_candidates(&self) -> Vec<DmCandidate> {
        let q = self
            .dm_picker
            .as_ref()
            .map(|p| p.query.trim().trim_start_matches('@').to_string())
            .unwrap_or_default();
        self.dm_candidates()
            .into_iter()
            .filter(|c| q.is_empty() || fuzzy_match(&q, &c.peer) || fuzzy_match(&q, &c.detail))
            .collect()
    }

    pub fn open_dm_picker(&mut self) -> AppAction {
        self.cancel_gesture();
        self.clear_selection();
        self.dm_picker = Some(DmPicker::default());
        AppAction::None
    }

    pub fn close_dm_picker(&mut self) {
        self.dm_picker = None;
    }

    fn pick_dm(&mut self, idx: usize) -> AppAction {
        let Some(c) = self.filtered_dm_candidates().into_iter().nth(idx) else {
            return AppAction::None;
        };
        self.close_dm_picker();
        AppAction::OpenDm { peer: c.peer }
    }

    /// Switches to the Channels tab and selects the DM `id` with `peer` (inserting a local row
    /// when the Board's has not loaded yet), with its composer focused. Never loads: reloading
    /// is the caller's job.
    pub fn focus_dm_channel(&mut self, id: &str, peer: &str) {
        if !self.channels_open {
            let _ = self.switch_tab(ScreenTab::Channels);
        }
        self.tabs_focused = false;
        if !self.channels.iter().any(|c| c.id == id) {
            self.channels.push(TuiChannelSummary {
                id: id.to_string(),
                kind: "dm".into(),
                build_id: None,
                pinned_summary: None,
                peer: Some(peer.to_string()),
            });
        }
        let _ = self.select_feed_item(&FeedItem::Channel(id.to_string()));
        self.feed_receipt_view = false;
        self.channels_focus = ChannelsFocus::View;
    }

    /// Shows `id` as an empty loaded channel (headless open of a DM not yet on the Board).
    pub fn reset_loaded_channel(&mut self, id: &str) {
        self.loaded_channel_id = Some(id.to_string());
        self.loaded_channel_messages.clear();
        self.loaded_channel_pinned_summary = None;
        self.loaded_channel_build = None;
        self.loaded_channel_receipt = None;
        self.loaded_channel_reply_state = ChannelReplyState::Idle;
    }

    /// Marks an off-thread open of `peer` as started. `false` (ignore the request) while
    /// another open is still pending.
    pub fn begin_dm_open(&mut self, peer: &str) -> bool {
        if self.dm_open_pending.is_some() {
            return false;
        }
        self.dm_open_pending = Some(peer.to_string());
        true
    }

    /// Applies an off-thread open's result. Always clears the pending open; on success focuses
    /// the DM and returns `true` (the caller forces a reload), on failure shows a warning toast
    /// (which, unlike `last_error`, the next successful poll does not clear) so the user can
    /// retry.
    pub fn finish_dm_open(&mut self, done: DmOpenDone) -> bool {
        self.dm_open_pending = None;
        match done.result {
            Ok(id) => {
                self.focus_dm_channel(&id, &done.peer);
                true
            }
            Err(err) => {
                let now = self.instant_now();
                self.show_toast(
                    ToastKind::Warn(format!("Could not open a DM with @{}: {err:#}", done.peer)),
                    now,
                );
                false
            }
        }
    }

    pub fn handle_dm_picker_key(&mut self, key: KeyEvent) -> AppAction {
        let n = self.filtered_dm_candidates().len();
        let Some(picker) = self.dm_picker.as_mut() else {
            return AppAction::None;
        };
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let down = |p: &mut DmPicker| p.selected = (p.selected + 1).min(n.saturating_sub(1));
        match key.code {
            KeyCode::Esc => self.close_dm_picker(),
            KeyCode::Enter => {
                let idx = picker.selected;
                return self.pick_dm(idx);
            }
            KeyCode::Char('p' | 'P') if ctrl => picker.selected = picker.selected.saturating_sub(1),
            KeyCode::Char('n' | 'N') if ctrl => down(picker),
            KeyCode::Up | KeyCode::BackTab => picker.selected = picker.selected.saturating_sub(1),
            KeyCode::Down | KeyCode::Tab => down(picker),
            KeyCode::Backspace => {
                picker.query.pop();
                picker.selected = 0;
            }
            KeyCode::Char(ch) if !ctrl && !key.modifiers.contains(KeyModifiers::ALT) => {
                picker.query.push(ch);
                picker.selected = 0;
            }
            _ => {}
        }
        AppAction::None
    }

    pub fn handle_dm_picker_mouse(&mut self, mouse: MouseEvent, hits: &HitRegions) -> AppAction {
        let pos = Position::new(mouse.column, mouse.row);
        let row_at = |pos| {
            hits.dm_picker
                .rows
                .iter()
                .find(|(r, _)| r.contains(pos))
                .map(|&(_, idx)| idx)
        };
        match mouse.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                if let Some(idx) = row_at(pos) {
                    return self.pick_dm(idx);
                }
                if !hits.dm_picker.area.is_some_and(|r| r.contains(pos)) {
                    self.close_dm_picker();
                }
            }
            MouseEventKind::Moved => {
                if let Some(idx) = row_at(pos)
                    && let Some(p) = self.dm_picker.as_mut()
                {
                    p.selected = idx;
                }
            }
            MouseEventKind::ScrollDown => {
                let n = self.filtered_dm_candidates().len();
                if let Some(p) = self.dm_picker.as_mut() {
                    p.selected = (p.selected + 1).min(n.saturating_sub(1));
                }
            }
            MouseEventKind::ScrollUp => {
                if let Some(p) = self.dm_picker.as_mut() {
                    p.selected = p.selected.saturating_sub(1);
                }
            }
            _ => {}
        }
        AppAction::None
    }
}
