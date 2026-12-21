//! External-agent discovery for the non-role skills (`ab-guide`, `ab-tickets`): `ab skills
//! install|uninstall (--user | --local)` ([ADR 026](../../docs/decisions/026-ticket-authoring-and-external-skill-discovery.md)
//! §2, docs/design/setup.md §5).
//!
//! - [`user`]: a user-level copy in `$HOME/.agents/skills/ab-<name>/` with pristine baselines and
//!   `$HOME/.claude/skills/ab-<name>` links. Works anywhere, including outside Git.
//! - [`local`]: Git-ignored links `.agents/skills/ab-<name>` (and `.claude/skills/ab-<name>`)
//!   into a personal setup's `.autobuild/skills/ab-<name>`, excluded through `.git/info/exclude`.
//!
//! Neither ever touches a role skill, and neither runs on its own: `ab init` and `ab up` only ask
//! (setup prompt) and `ab doctor` only reports (`skills.user_skills`, `skills.local_links`).

pub mod local;
pub mod user;

#[cfg(test)]
mod tests;

use std::ffi::OsString;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use anyhow::{Result, bail};
use serde::Serialize;

use crate::skills;

/// Where the discovery copies or links go.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Scope {
    /// `--user`: `$HOME/.agents/skills/`.
    User,
    /// `--local`: ignored links in the current personal repository.
    Local,
}

impl Scope {
    pub fn flag(self) -> &'static str {
        match self {
            Self::User => "--user",
            Self::Local => "--local",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    Install,
    Uninstall,
}

impl Action {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Install => "install",
            Self::Uninstall => "uninstall",
        }
    }
}

/// What happened to one managed skill file (`--user` only).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FileStatus {
    /// Absent before; written with its baseline.
    Installed,
    /// The live file already matched; only the baseline was recorded.
    Baselined,
    /// Nothing to do (including a customized file whose baseline is current).
    Current,
    /// An unmodified file refreshed to this release, with its baseline.
    Updated,
    /// Edited and not replaced: needs `--force` (not ok).
    Preserved,
    /// Replaced under `--force`.
    Overwritten,
    /// Deleted (dropped upstream on install; uninstalled).
    Removed,
    /// Dropped upstream but customized: the live file stays, its baseline goes.
    Released,
    /// Changed or redirected during the run; not written (not ok).
    Blocked,
}

impl FileStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Installed => "installed",
            Self::Baselined => "baselined",
            Self::Current => "current",
            Self::Updated => "updated",
            Self::Preserved => "preserved",
            Self::Overwritten => "overwritten",
            Self::Removed => "removed",
            Self::Released => "released",
            Self::Blocked => "blocked",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FileOutcome {
    /// `ab-<name>`.
    pub skill: String,
    /// `/`-separated, relative to the skill directory.
    pub file: String,
    pub outcome: FileStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// What happened to one discovery link.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LinkStatus {
    Created,
    /// Already exact.
    Kept,
    /// A foreign symlink replaced (`--local --force`, or a stale `--user` link).
    Replaced,
    Removed,
    /// Not managed here (a non-aliasing symlinked parent, a foreign or tracked entry).
    Skipped,
    /// A non-symlink entry left alone.
    Preserved,
}

impl LinkStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Created => "created",
            Self::Kept => "kept",
            Self::Replaced => "replaced",
            Self::Removed => "removed",
            Self::Skipped => "skipped",
            Self::Preserved => "preserved",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LinkOutcome {
    /// Relative to the report's `root`.
    pub path: String,
    pub target: String,
    pub outcome: LinkStatus,
}

/// The result of `ab skills install|uninstall` (`--json` shape).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ExternalSkillsReport {
    /// No `preserved` or `blocked` file.
    pub ok: bool,
    pub scope: Scope,
    pub action: Action,
    /// `$HOME` (`--user`) or the main checkout (`--local`).
    pub root: PathBuf,
    /// `$HOME/.agents/skills` (`--user`) or the linked `.autobuild/skills` (`--local`).
    pub skills_dir: PathBuf,
    pub files: Vec<FileOutcome>,
    pub links: Vec<LinkOutcome>,
    pub excludes_added: Vec<String>,
    pub excludes_removed: Vec<String>,
    pub warnings: Vec<String>,
}

impl ExternalSkillsReport {
    fn new(scope: Scope, action: Action, root: &Path, skills_dir: PathBuf) -> Self {
        Self {
            ok: true,
            scope,
            action,
            root: root.to_path_buf(),
            skills_dir,
            files: Vec::new(),
            links: Vec::new(),
            excludes_added: Vec::new(),
            excludes_removed: Vec::new(),
            warnings: Vec::new(),
        }
    }

    fn file(&mut self, skill: &str, file: &str, outcome: FileStatus, reason: Option<String>) {
        if matches!(outcome, FileStatus::Preserved | FileStatus::Blocked) {
            self.ok = false;
        }
        self.files.push(FileOutcome {
            skill: skill.to_string(),
            file: file.to_string(),
            outcome,
            reason,
        });
    }

    fn link(&mut self, path: &str, target: &Path, outcome: LinkStatus) {
        self.links.push(LinkOutcome {
            path: path.to_string(),
            target: target.to_string_lossy().replace('\\', "/"),
            outcome,
        });
    }

    /// The human report.
    pub fn render(&self) -> String {
        let mut out = format!(
            "ab skills {} {}: {}\n",
            self.action.as_str(),
            self.scope.flag(),
            self.skills_dir.display()
        );
        for f in self
            .files
            .iter()
            .filter(|f| f.outcome != FileStatus::Current)
        {
            let reason = f
                .reason
                .as_deref()
                .map(|r| format!(" ({r})"))
                .unwrap_or_default();
            out.push_str(&format!(
                "  {:<11} {}/{}{reason}\n",
                f.outcome.as_str(),
                f.skill,
                f.file
            ));
        }
        for l in self.links.iter().filter(|l| l.outcome != LinkStatus::Kept) {
            out.push_str(&format!(
                "  link {:<9} {} -> {}\n",
                l.outcome.as_str(),
                l.path,
                l.target
            ));
        }
        for e in &self.excludes_added {
            out.push_str(&format!("  exclude added    {e}\n"));
        }
        for e in &self.excludes_removed {
            out.push_str(&format!("  exclude removed  {e}\n"));
        }
        for w in &self.warnings {
            out.push_str(&format!("  warning: {w}\n"));
        }
        let current = self
            .files
            .iter()
            .filter(|f| f.outcome == FileStatus::Current)
            .count();
        let kept = self
            .links
            .iter()
            .filter(|l| l.outcome == LinkStatus::Kept)
            .count();
        let mut summary = Vec::new();
        if current > 0 {
            summary.push(format!("{current} file(s) current"));
        }
        if kept > 0 {
            summary.push(format!("{kept} link(s) already exact"));
        }
        let status = if self.ok { "ok" } else { "not ok" };
        if summary.is_empty() {
            out.push_str(&format!("{status}\n"));
        } else {
            out.push_str(&format!("{status}: {}\n", summary.join(", ")));
        }
        out
    }
}

/// `$HOME` for `--user` (and `skills.user_skills`): set, non-empty and absolute.
pub fn home_dir(raw: Option<OsString>) -> Result<PathBuf> {
    let shown = raw
        .as_ref()
        .map(|v| v.to_string_lossy().into_owned())
        .unwrap_or_default();
    match raw {
        Some(v) if !v.is_empty() && Path::new(&v).is_absolute() => Ok(PathBuf::from(v)),
        Some(v) if !v.is_empty() => {
            bail!("HOME is not absolute (`{shown}`): set HOME to your home directory")
        }
        Some(_) => bail!("HOME is empty: set HOME to your home directory"),
        None => bail!("HOME is unset: set HOME to your home directory"),
    }
}

/// How `.claude` / `.claude/skills` stand for discovery links under a root (never traversing a
/// link).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ClaudeDir {
    /// `.claude` is absent.
    Absent,
    /// `.claude` is a real directory and `.claude/skills` a real directory or absent.
    Real,
    /// `.claude` or `.claude/skills` (or, in reverse, `.agents/skills`) aliases `.agents/skills`:
    /// skills appear through it, so no links are needed.
    Aliased,
    /// A symlinked `.claude` (or `.claude/skills`) that does not alias `.agents/skills`: links
    /// are not managed; the string names it.
    Foreign(&'static str),
    /// `.claude` or `.claude/skills` is a file or another non-directory.
    NotADir(&'static str),
}

pub(crate) fn claude_dir(root: &Path) -> std::io::Result<ClaudeDir> {
    for rel in [".claude", ".claude/skills"] {
        match fs::symlink_metadata(root.join(rel)) {
            Err(err) if matches!(err.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
                return Ok(if rel == ".claude" {
                    ClaudeDir::Absent
                } else if skills::claude_skills_aliases_agents_skills(root) {
                    ClaudeDir::Aliased
                } else {
                    ClaudeDir::Real
                });
            }
            Err(err) => return Err(err),
            Ok(meta) if meta.file_type().is_symlink() => {
                return Ok(if skills::claude_alias_of_agents_skills(root, rel) {
                    ClaudeDir::Aliased
                } else {
                    ClaudeDir::Foreign(rel)
                });
            }
            Ok(meta) if meta.is_dir() => {}
            Ok(_) => return Ok(ClaudeDir::NotADir(rel)),
        }
    }
    // Both real: only the reverse alias (`.agents/skills -> ../.claude/skills`) remains.
    Ok(if skills::claude_skills_aliases_agents_skills(root) {
        ClaudeDir::Aliased
    } else {
        ClaudeDir::Real
    })
}

/// Whether `.claude` exists under `root` (any entry, including a dangling link).
pub(crate) fn claude_present(root: &Path) -> bool {
    crate::config::layout::is_present(&root.join(".claude"))
}
