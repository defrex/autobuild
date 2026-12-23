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
    /// DESIGN STUB: a raw harness session (no role), started with a chosen model.
    Agent,
    Lead,
}

impl DmGroup {
    pub fn label(self) -> &'static str {
        match self {
            Self::Repo => "REPO AGENTS",
            Self::Agent => "NEW AGENT",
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
    /// DESIGN STUB: `Some((runner, label))` for a `NEW AGENT` harness row.
    pub harness: Option<(String, String)>,
}

/// DESIGN STUB: the picker's second step after choosing a harness: pick its model.
#[derive(Debug, Clone, Default)]
pub struct ModelStep {
    pub runner: String,
    pub label: String,
    pub query: String,
    pub selected: usize,
}

/// One row of the model step: `None` is the harness's own default.
#[derive(Debug, Clone)]
pub struct ModelOption {
    pub model: Option<String>,
    pub detail: String,
}

#[derive(Debug, Clone, Default)]
pub struct DmPicker {
    pub query: String,
    pub selected: usize,
    pub model_step: Option<ModelStep>,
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
        if peer == "director"
            || self.dm_reactive_roles.iter().any(|(n, _)| n == peer)
            || crate::board::is_stub_agent_peer(peer)
        {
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
            .filter(|c| c.kind == "dm" && !self.closed_dms.contains(&c.id))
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
                harness: None,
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
        // DESIGN STUB: `NEW AGENT` harness rows sit between repo agents and build leads.
        let at = out
            .iter()
            .position(|c| c.group == DmGroup::Lead)
            .unwrap_or(out.len());
        let harness_rows: Vec<DmCandidate> = self
            .dm_harnesses
            .iter()
            .map(|h| DmCandidate {
                peer: h.runner.clone(),
                group: DmGroup::Agent,
                detail: h.runner.clone(),
                running: false,
                existing: false,
                harness: Some((h.runner.clone(), h.label.clone())),
            })
            .collect();
        out.splice(at..at, harness_rows);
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
            .filter(|c| {
                q.is_empty()
                    || fuzzy_match(&q, &c.peer)
                    || fuzzy_match(&q, &c.detail)
                    || c.harness.as_ref().is_some_and(|(_, l)| fuzzy_match(&q, l))
            })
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
        if self
            .dm_picker
            .as_ref()
            .is_some_and(|p| p.model_step.is_some())
        {
            return self.pick_model(idx);
        }
        let Some(c) = self.filtered_dm_candidates().into_iter().nth(idx) else {
            return AppAction::None;
        };
        if let Some((runner, label)) = c.harness {
            if let Some(p) = self.dm_picker.as_mut() {
                p.model_step = Some(ModelStep {
                    runner,
                    label,
                    ..ModelStep::default()
                });
            }
            return AppAction::None;
        }
        self.close_dm_picker();
        // Re-picking a closed chat's peer reopens it with its history.
        self.closed_dms
            .remove(&crate::board::dm_channel_id(&c.peer));
        AppAction::OpenDm { peer: c.peer }
    }

    /// DESIGN STUB: archives (closes) the chat `id`: hides it from `DIRECT` (history stays on the Board).
    /// A role chat comes back by picking its peer again; a raw agent chat is gone for good
    /// (a new chat starts a new agent). Selection moves to the next sidebar item.
    pub fn close_dm(&mut self, id: &str) -> AppAction {
        let selected = matches!(&self.selected_feed, FeedLoadTarget::Channel(sel) if sel == id);
        self.closed_dms.insert(id.to_string());
        if !selected {
            return AppAction::None;
        }
        // Next chat down, else the one above, else back to `#general`.
        let dms: Vec<String> = self
            .channels
            .iter()
            .filter(|c| c.kind == "dm")
            .map(|c| c.id.clone())
            .collect();
        let at = dms.iter().position(|c| c == id).unwrap_or(0);
        let visible: Vec<String> = self.visible_dms().iter().map(|c| c.id.clone()).collect();
        let next = dms[at..]
            .iter()
            .chain(dms[..at].iter().rev())
            .find(|c| visible.contains(c))
            .cloned()
            .or_else(|| Some("general".to_string()))
            .map(FeedItem::Channel);
        match next {
            Some(item) => {
                self.channels_focus = ChannelsFocus::List;
                self.select_feed_item(&item)
            }
            None => AppAction::None,
        }
    }

    /// DESIGN STUB: the model step's rows: the harness default, models the config already
    /// uses with this runner (filtered by the query), then the typed query as a custom model.
    pub fn model_options(&self) -> Vec<ModelOption> {
        let Some(step) = self.dm_picker.as_ref().and_then(|p| p.model_step.as_ref()) else {
            return Vec::new();
        };
        let q = step.query.trim();
        let mut out = Vec::new();
        if q.is_empty() || fuzzy_match(q, "default") {
            out.push(ModelOption {
                model: None,
                detail: format!("{}'s own default", step.runner),
            });
        }
        if let Some(h) = self.dm_harnesses.iter().find(|h| h.runner == step.runner) {
            for (m, at) in &h.models {
                if q.is_empty() || fuzzy_match(q, m) {
                    out.push(ModelOption {
                        model: Some(m.clone()),
                        detail: format!("used by {at}"),
                    });
                }
            }
        }
        if !q.is_empty() && !out.iter().any(|o| o.model.as_deref() == Some(q)) {
            out.push(ModelOption {
                model: Some(q.to_string()),
                detail: "custom model".into(),
            });
        }
        out
    }

    /// DESIGN STUB: starts a raw agent DM: picks the next free `<runner>-<n>` peer and opens
    /// it. Fixture-only until the backend lands.
    fn pick_model(&mut self, idx: usize) -> AppAction {
        let Some(opt) = self.model_options().into_iter().nth(idx) else {
            return AppAction::None;
        };
        let Some(step) = self.dm_picker.as_ref().and_then(|p| p.model_step.clone()) else {
            return AppAction::None;
        };
        self.close_dm_picker();
        if self.fixture_label.is_none() {
            let now = self.instant_now();
            self.show_toast(
                ToastKind::Warn(
                    "Raw agent DMs are a fixture-only prototype for now (`ab ui --fixture`)".into(),
                ),
                now,
            );
            return AppAction::None;
        }
        let taken = |p: &str| {
            self.dm_agent_meta.contains_key(p)
                || self.channels.iter().any(|c| c.peer.as_deref() == Some(p))
        };
        let peer = (1..)
            .map(|n| format!("{}-{n}", step.runner))
            .find(|p| !taken(p))
            .unwrap_or_default();
        self.dm_agent_meta
            .insert(peer.clone(), (step.runner.clone(), opt.model));
        AppAction::OpenDm { peer }
    }

    /// DESIGN STUB: `@claude-1 · claude-opus-5-5`-style detail for a raw agent peer.
    pub fn dm_agent_model_label(&self, peer: &str) -> Option<String> {
        let (runner, model) = self.dm_agent_meta.get(peer)?;
        Some(model.clone().unwrap_or_else(|| format!("{runner} default")))
    }

    fn picker_len(&self) -> usize {
        match self.dm_picker.as_ref() {
            Some(p) if p.model_step.is_some() => self.model_options().len(),
            Some(_) => self.filtered_dm_candidates().len(),
            None => 0,
        }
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
        let n = self.picker_len();
        let Some(picker) = self.dm_picker.as_mut() else {
            return AppAction::None;
        };
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if key.code == KeyCode::Esc {
            // Esc steps back from the model step, else closes the picker.
            if picker.model_step.take().is_none() {
                self.close_dm_picker();
            }
            return AppAction::None;
        }
        if key.code == KeyCode::Enter {
            let idx = match &picker.model_step {
                Some(m) => m.selected,
                None => picker.selected,
            };
            return self.pick_dm(idx);
        }
        let (query, selected) = match picker.model_step.as_mut() {
            Some(m) => (&mut m.query, &mut m.selected),
            None => (&mut picker.query, &mut picker.selected),
        };
        let down = |sel: &mut usize| *sel = (*sel + 1).min(n.saturating_sub(1));
        match key.code {
            KeyCode::Char('p' | 'P') if ctrl => *selected = selected.saturating_sub(1),
            KeyCode::Char('n' | 'N') if ctrl => down(selected),
            KeyCode::Up | KeyCode::BackTab => *selected = selected.saturating_sub(1),
            KeyCode::Down | KeyCode::Tab => down(selected),
            KeyCode::Backspace => {
                query.pop();
                *selected = 0;
            }
            KeyCode::Char(ch) if !ctrl && !key.modifiers.contains(KeyModifiers::ALT) => {
                query.push(ch);
                *selected = 0;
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
                    && let Some(sel) = self.picker_selected_mut()
                {
                    *sel = idx;
                }
            }
            MouseEventKind::ScrollDown => {
                let n = self.picker_len();
                if let Some(sel) = self.picker_selected_mut() {
                    *sel = (*sel + 1).min(n.saturating_sub(1));
                }
            }
            MouseEventKind::ScrollUp => {
                if let Some(sel) = self.picker_selected_mut() {
                    *sel = sel.saturating_sub(1);
                }
            }
            _ => {}
        }
        AppAction::None
    }

    fn picker_selected_mut(&mut self) -> Option<&mut usize> {
        let p = self.dm_picker.as_mut()?;
        Some(match p.model_step.as_mut() {
            Some(m) => &mut m.selected,
            None => &mut p.selected,
        })
    }
}
