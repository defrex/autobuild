//! Desktop entry point before a repository (and therefore a Board) exists.
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail};
use ratatui::Frame;
use ratatui::crossterm::event::{
    self, Event, KeyCode, KeyEventKind, KeyModifiers, MouseButton, MouseEventKind,
};
use ratatui::layout::{Position, Rect};
use ratatui::style::Stylize;
use ratatui::text::Line;
use ratatui::widgets::{Block, List, ListItem, ListState};

use super::terminal::TerminalGuard;
use crate::updates::RUNNING_VERSION;

const LIMIT: usize = 6;

fn recent(file: &Path) -> Vec<PathBuf> {
    fs::read(file)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Vec<PathBuf>>(&bytes).ok())
        .unwrap_or_default()
        .into_iter()
        .filter(|p| p.is_absolute() && p.is_dir())
        .take(LIMIT)
        .collect()
}

fn remember(file: &Path, folder: &Path) -> Result<()> {
    let mut paths = recent(file);
    paths.retain(|p| p != folder);
    paths.insert(0, folder.to_owned());
    paths.truncate(LIMIT);
    let parent = file.parent().unwrap();
    fs::create_dir_all(parent)?;
    let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
    serde_json::to_writer(&mut tmp, &paths)?;
    tmp.persist(file)?;
    Ok(())
}

fn browse() -> Result<Option<PathBuf>> {
    let output = Command::new("zenity")
        .args(["--file-selection", "--directory", "--title=Open Repository"])
        .stdin(Stdio::null())
        .output()
        .context("Cannot start Zenity")?;
    if output.status.code() == Some(1) {
        return Ok(None);
    }
    if !output.status.success() {
        bail!("Cannot open the folder picker");
    }
    let mut path = String::from_utf8(output.stdout)?;
    if path.ends_with('\n') {
        path.pop();
    }
    Ok(Some(PathBuf::from(path)))
}

fn validate(path: &Path) -> Result<PathBuf> {
    let folder = path.canonicalize().context("Folder unavailable")?;
    crate::git::resolve_main_repo_root(&folder)
        .context("Choose a folder inside a Git repository")?;
    Ok(folder)
}

#[derive(Default)]
struct Chooser {
    paths: Vec<PathBuf>,
    list: ListState,
    rows: Rect,
    error: Option<String>,
}

#[derive(Debug, PartialEq)]
enum Action {
    Quit,
    Open(usize),
    Wait,
}

impl Chooser {
    fn draw(&mut self, frame: &mut Frame) {
        let area = frame.area();
        let width = area.width.min(76);
        let height = area.height.min(6 + self.paths.len().max(1) as u16);
        let x = (area.width - width) / 2;
        let y = (area.height - height) / 2;
        if height < 6 {
            frame.render_widget("Enlarge window", area);
            self.rows = Rect::default();
            return;
        }
        let header = Line::from(vec![
            "Autobuild ".white().bold(),
            RUNNING_VERSION.dark_gray(),
        ]);
        frame.render_widget(header, Rect::new(x, y, width, 1));
        let pane = Rect::new(x, y + 2, width, height - 3);
        let block = Block::bordered()
            .title(" Open Repository ".bold())
            .border_style(ratatui::style::Color::Cyan);
        self.rows = block.inner(pane);
        frame.render_widget(block, pane);
        if self.paths.is_empty() && self.rows.height > 1 {
            frame.render_widget("  No recent folders".dark_gray(), self.rows);
            self.rows.y += 1;
            self.rows.height -= 1;
        }
        let mut items: Vec<_> = self
            .paths
            .iter()
            .map(|path| {
                let name = path.file_name().unwrap_or_default().to_string_lossy();
                ListItem::new(Line::from(vec![
                    name.replace(char::is_control, " ").white().bold(),
                    format!("  {}", path.display())
                        .replace(char::is_control, " ")
                        .dark_gray(),
                ]))
            })
            .collect();
        items.push(ListItem::new("+ Open New…".cyan().bold()));
        let list = List::new(items)
            .highlight_symbol("▸ ")
            .highlight_style(ratatui::style::Style::new().black().on_cyan().bold());
        frame.render_stateful_widget(list, self.rows, &mut self.list);
        let footer = match &self.error {
            Some(message) => message.as_str().yellow(),
            None => "↑/↓: select  Enter: open  Ctrl+O: open new  Esc: quit".gray(),
        };
        frame.render_widget(footer, Rect::new(x, y + height - 1, width, 1));
    }

    fn handle(&mut self, event: Event) -> Action {
        let selected = self.list.selected().unwrap_or(0);
        let count = self.paths.len() + 1;
        let next = match event {
            Event::Key(key) if key.kind != KeyEventKind::Release => match key.code {
                KeyCode::Esc | KeyCode::Char('q') => return Action::Quit,
                KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    return Action::Quit;
                }
                KeyCode::Enter => return Action::Open(selected),
                KeyCode::Char('o') => return Action::Open(count - 1),
                KeyCode::Up | KeyCode::Char('k') => (selected + count - 1) % count,
                KeyCode::Down | KeyCode::Char('j') | KeyCode::Tab => (selected + 1) % count,
                _ => return Action::Wait,
            },
            Event::Mouse(mouse) if self.rows.contains(Position::new(mouse.column, mouse.row)) => {
                let index = self.list.offset() + usize::from(mouse.row - self.rows.y);
                match mouse.kind {
                    MouseEventKind::Down(MouseButton::Left) if index < count => {
                        return Action::Open(index);
                    }
                    MouseEventKind::Moved if index < count => index,
                    MouseEventKind::ScrollDown => (selected + 1).min(count - 1),
                    MouseEventKind::ScrollUp => selected.saturating_sub(1),
                    _ => return Action::Wait,
                }
            }
            _ => return Action::Wait,
        };
        if next != selected {
            self.error = None;
            self.list.select(Some(next));
        }
        Action::Wait
    }

    fn run(&mut self) -> Result<Option<PathBuf>> {
        let mut guard = TerminalGuard::enter(None)?;
        self.list.select(Some(0));
        loop {
            guard.terminal_mut().draw(|frame| self.draw(frame))?;
            let index = match self.handle(event::read()?) {
                Action::Wait => continue,
                Action::Quit => return Ok(None),
                Action::Open(index) => index,
            };
            self.error = None;
            let result = match self.paths.get(index) {
                Some(path) => validate(path).map(Some),
                None => browse().and_then(|path| path.as_deref().map(validate).transpose()),
            };
            match result {
                Ok(Some(folder)) => return Ok(Some(folder)),
                Ok(None) => {}
                Err(error) => self.error = Some(error.to_string()),
            }
        }
    }
}

pub fn select(direct: Option<PathBuf>) -> Result<Option<PathBuf>> {
    let history = crate::config::state_home()
        .ok()
        .map(|home| home.join("autobuild/desktop/recent.json"));
    use ratatui::crossterm::{execute, terminal::SetTitle};
    execute!(std::io::stdout(), SetTitle("Autobuild"))?;
    let folder = if let Some(path) = direct {
        Some(validate(&path)?)
    } else {
        Chooser {
            paths: history.as_deref().map(recent).unwrap_or_default(),
            ..Default::default()
        }
        .run()?
    };
    if let Some(folder) = &folder {
        let name = folder.file_name().unwrap_or_default().to_string_lossy();
        let title = format!("Autobuild — {}", name.replace(char::is_control, " "));
        execute!(std::io::stdout(), SetTitle(title))?;
    }
    if let (Some(file), Some(folder)) = (history, &folder) {
        // Read-only state must not prevent opening a repository.
        let _ = remember(&file, folder);
    }
    Ok(folder)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use ratatui::crossterm::event::{KeyEvent, MouseEvent};

    fn mouse(kind: MouseEventKind, row: u16) -> Event {
        Event::Mouse(MouseEvent {
            kind,
            row,
            column: 20,
            modifiers: KeyModifiers::NONE,
        })
    }

    fn key(code: KeyCode) -> Event {
        Event::Key(KeyEvent::new(code, KeyModifiers::NONE))
    }

    fn draw(chooser: &mut Chooser, height: u16) {
        let mut term = Terminal::new(TestBackend::new(80, height)).unwrap();
        term.draw(|frame| chooser.draw(frame)).unwrap();
    }

    #[test]
    fn empty_state_routes_only_the_action_row_to_the_picker() {
        let mut chooser = Chooser::default();
        draw(&mut chooser, 24);
        let row = chooser.rows.y;
        let click = MouseEventKind::Down(MouseButton::Left);
        assert_eq!(chooser.handle(mouse(click, row - 1)), Action::Wait);
        assert_eq!(chooser.handle(mouse(click, row)), Action::Open(0));
        assert_eq!(chooser.handle(key(KeyCode::Enter)), Action::Open(0));
        assert_eq!(chooser.handle(key(KeyCode::Esc)), Action::Quit);
    }

    #[test]
    fn mouse_and_keyboard_share_the_scrolled_selection() {
        let mut chooser = Chooser {
            paths: vec!["/a".into(), "/b".into(), "/c".into()],
            ..Default::default()
        };
        draw(&mut chooser, 24);
        chooser.handle(mouse(MouseEventKind::Moved, chooser.rows.y + 1));
        assert_eq!(chooser.handle(key(KeyCode::Enter)), Action::Open(1));
        chooser.handle(key(KeyCode::Down));
        draw(&mut chooser, 7);
        assert_eq!(chooser.list.offset(), 1);
        let click = MouseEventKind::Down(MouseButton::Left);
        assert_eq!(
            chooser.handle(mouse(click, chooser.rows.y + 1)),
            Action::Open(2)
        );
        assert_eq!(chooser.handle(key(KeyCode::Char('o'))), Action::Open(3));
    }

    #[test]
    fn recent_history_is_bounded_deduplicated_and_skips_missing_folders() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("recent.json");
        fs::write(&file, "invalid").unwrap();
        assert!(recent(&file).is_empty());
        let paths: Vec<_> = (0..7).map(|n| dir.path().join(n.to_string())).collect();
        for path in &paths {
            fs::create_dir(path).unwrap();
            remember(&file, path).unwrap();
        }
        assert_eq!(recent(&file).len(), LIMIT);
        remember(&file, &paths[3]).unwrap();
        fs::remove_dir(&paths[4]).unwrap();
        assert_eq!(
            recent(&file),
            [3usize, 6, 5, 2, 1].map(|i| paths[i].clone())
        );
    }
}
