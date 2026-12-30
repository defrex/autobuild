//! Stable selections survive snapshot replacement. Rendering never queries the Board.
use super::app::{App, AppAction};
use crate::{
    board::Board,
    service::inspection::{agent_text, change_text, field, summary},
};
use anyhow::Result;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::{
    Frame,
    widgets::{Block, Clear, Paragraph, Wrap},
};
use serde_json::Value;

#[derive(Debug, Clone, Default)]
pub struct Rows {
    pub profile: bool,
    pub builds: Vec<Value>,
    pub agents: Vec<Value>,
    pub conversations: std::collections::HashMap<String, String>,
}
impl Rows {
    pub fn load(board: &Board, profile: bool) -> Result<Self> {
        let mut builds = board.list_builds(true)?;
        builds.sort_by_key(|b| matches!(b.status.as_str(), "merged" | "aborted"));
        let mut seen = std::collections::HashSet::new();
        builds.retain(|b| b.ticket_id.as_ref().is_none_or(|t| seen.insert(t.clone())));
        let builds = board.inspect_builds(&builds)?;
        let mut agents = board.profile_instances()?;
        board.agent_histories(&mut agents, "user")?;
        let mut conversations = std::collections::HashMap::new();
        let mut stmt=board.conn().prepare("SELECT id,peer_instance_id,archived_at IS NOT NULL FROM channels WHERE kind='dm' AND peer_instance_id IS NOT NULL")?;
        for row in stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, bool>(2)?,
            ))
        })? {
            let (channel, id, archived) = row?;
            let mut lines = vec![format!(
                "#{} · read-only history{}",
                channel,
                if archived { " · archived" } else { "" }
            )];
            for m in board.read_recent_messages(Some(&channel), None, 20)? {
                lines.push(format!("{} · {}", m.author, m.body));
            }
            conversations.insert(id, lines.join("\n"));
        }
        Ok(Self {
            profile,
            builds,
            agents,
            conversations,
        })
    }
    pub fn peer_id<'a>(&'a self, address: &'a str) -> &'a str {
        self.agents
            .iter()
            .find(|a| a["address"] == address)
            .map_or(address, |a| field(a, "instance_id"))
    }
    pub fn build(&self, id: &str) -> Option<&Value> {
        self.builds.iter().find(|b| b["id"] == id)
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Page {
    Build,
    Picker,
    Agent,
}
#[derive(Debug, Clone)]
pub(super) struct Overlay {
    page: Page,
    id: String,
    scroll: u16,
}
impl Overlay {
    fn items<'a>(&self, rows: &'a Rows) -> (&'a [Value], &'static str) {
        if self.page == Page::Build {
            (&rows.builds, "id")
        } else {
            (&rows.agents, "instance_id")
        }
    }
    fn index(&self, rows: &Rows) -> Option<usize> {
        let (items, key) = self.items(rows);
        items.iter().position(|v| v[key] == self.id)
    }
}
impl App {
    pub(super) fn refresh_inspection(&mut self, rows: Rows) {
        if self
            .overlay
            .as_ref()
            .is_some_and(|o| o.index(&rows).is_none())
        {
            self.overlay = None
        }
        self.inspection = rows;
    }
    pub(super) fn inspect_key(&mut self, k: KeyEvent) -> Option<AppAction> {
        use KeyCode::*;
        if let Some(o) = &mut self.overlay {
            let (items, key) = o.items(&self.inspection);
            let index = o.index(&self.inspection)?;
            match k.code {
                Esc if o.page == Page::Agent => {
                    o.page = Page::Picker;
                    o.scroll = 0
                }
                Esc => self.overlay = None,
                Enter if o.page == Page::Picker => {
                    o.page = Page::Agent;
                    o.scroll = 0;
                }
                Up | Down if o.page == Page::Picker => {
                    let i = if k.code == Up {
                        index.saturating_sub(1)
                    } else {
                        (index + 1).min(items.len() - 1)
                    };
                    o.id = field(&items[i], key).into();
                }
                Left | Right if o.page == Page::Build => {
                    let i = if k.code == Left {
                        index + items.len() - 1
                    } else {
                        index + 1
                    };
                    o.id = field(&items[i % items.len()], key).into();
                    o.scroll = 0;
                }
                _ if o.page == Page::Picker => {}
                Up | PageUp => o.scroll = o.scroll.saturating_sub(if k.code == Up { 1 } else { 8 }),
                Down | PageDown => {
                    o.scroll = o.scroll.saturating_add(if k.code == Down { 1 } else { 8 })
                }
                Home => o.scroll = 0,
                _ => {}
            }
            return Some(AppAction::None);
        }
        if self.is_feed_channel_composer_active() || !(k.modifiers - KeyModifiers::SHIFT).is_empty()
        {
            return None;
        }
        let (page, id) = match k.code {
            Char('A') => (
                Page::Picker,
                self.inspection
                    .agents
                    .first()
                    .map(|a| field(a, "instance_id")),
            ),
            Char('I') => {
                let rows = &self.inspection.builds;
                let b = if self.tickets_open {
                    let t = self.selected_ticket_id.as_deref()?;
                    rows.iter().find(|v| v["ticket_id"] == t)
                } else if let Some(c) = self.selected_channel_id().filter(|c| *c != "general") {
                    rows.iter().find(|v| v["channel_id"] == c)
                } else {
                    rows.first()
                };
                (Page::Build, b.map(|v| field(v, "id")))
            }
            _ => return None,
        };
        if let Some(id) = id {
            self.overlay = Some(Overlay {
                page,
                id: id.into(),
                scroll: 0,
            })
        } else {
            self.show_toast(
                super::app::ToastKind::Warn("No matching record".into()),
                std::time::Instant::now(),
            )
        }
        Some(AppAction::None)
    }
}

pub(super) fn render(f: &mut Frame, app: &App) {
    let Some(o) = &app.overlay else { return };
    let rows = &app.inspection;
    let Some(i) = o.index(rows) else { return };
    let area = f.area();
    let (title, body) = match o.page {
        Page::Picker => {
            let start = (i + 1).saturating_sub(area.height.saturating_sub(2) as usize);
            (
                " Agents · ↑↓ select · Enter inspect · Esc back ",
                rows.agents
                    .iter()
                    .enumerate()
                    .skip(start)
                    .take(area.height.saturating_sub(2) as usize)
                    .map(|(idx, a)| {
                        format!(
                            "{} @{} · {} · {} · {}",
                            if idx == i { "›" } else { " " },
                            field(a, "address"),
                            field(a, "role"),
                            field(a, "lifecycle"),
                            field(a, "home")
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("\n"),
            )
        }
        Page::Agent => (
            " Agent · ↑↓ scroll · Esc back ",
            format!(
                "{}\n\n{}",
                agent_text(&rows.agents[i]),
                rows.conversations.get(&o.id).map_or("", String::as_str)
            ),
        ),
        Page::Build => {
            let b = &rows.builds[i];
            let mut lines = vec![
                format!("{} · {}", field(b, "slug"), summary(b)),
                format!(
                    "Lead home {} · {}",
                    field(b, "lead_home"),
                    field(b, "completion_mode")
                ),
            ];
            for c in b["changes"].as_array().unwrap() {
                lines.push(change_text(c))
            }
            for a in &rows.agents {
                if a["build_id"] == b["id"] || a["instance_id"] == b["lead_instance_id"] {
                    lines.push(format!(
                        "@{} · {} · {} · {}",
                        field(a, "address"),
                        field(a, "role"),
                        field(a, "change"),
                        field(a, "home")
                    ))
                }
            }
            (
                " Delivery · ←→ ticket · ↑↓ scroll · Esc back ",
                lines.join("\n\n"),
            )
        }
    };
    let block = Block::bordered().title(title);
    let mut p = Paragraph::new(body);
    if o.page != Page::Picker {
        let inner = block.inner(area);
        p = p.wrap(Wrap { trim: false });
        // Attach the block after measuring because line_count includes its vertical borders.
        let max = p
            .line_count(inner.width)
            .saturating_sub(usize::from(inner.height));
        p = p.scroll((usize::from(o.scroll).min(max) as u16, 0));
    }
    f.render_widget(Clear, area);
    f.render_widget(p.block(block), area);
}
