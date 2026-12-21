//! `ab skills install|uninstall --local`: Git-ignored discovery links in a personal setup
//! (setup §5). `.agents/skills/ab-<name>` (and `.claude/skills/ab-<name>` when Claude Code is in
//! use) point at `../../.autobuild/skills/ab-<name>`, and exact `/<path>` lines in
//! `.git/info/exclude` keep them out of `git status`. Only links are ever created or removed; the
//! editable files stay in `.autobuild/skills/`.

use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use anyhow::{Result, bail};

use super::{
    Action, ClaudeDir, ExternalSkillsReport, LinkStatus, Scope, claude_dir, claude_present,
};
use crate::config::Config;
use crate::config::layout::LayoutBasis;
use crate::git;
use crate::init::InitRefusal;
use crate::skill_fs::{self, DirNode};
use crate::skills::{self, LIVE_SKILLS_DIR, PERSONAL_SKILLS_DIR, non_role_skill_names};

/// The managed exclude line for a link path.
pub fn exclude_line(rel: &str) -> String {
    format!("/{rel}")
}

/// Every managed exclude line (both locations, both skills).
pub fn managed_exclude_lines() -> Vec<String> {
    let mut out = Vec::new();
    for dir in skills::LOCAL_LINK_DIRS {
        for name in non_role_skill_names() {
            out.push(exclude_line(&format!("{dir}/{name}")));
        }
    }
    out
}

fn refuse(message: impl std::fmt::Display, remedy: impl std::fmt::Display) -> anyhow::Error {
    anyhow::anyhow!("{message}; {remedy}")
}

/// Refuses unless `root` (the main checkout) is a Git work tree with a personal primary and no
/// unfinished promotion.
fn require_personal(root: &Path) -> Result<()> {
    if !git::is_inside_work_tree(root) {
        bail!(refuse(
            format!("{} is not inside a Git work tree", root.display()),
            "`--local` links are kept out of commits through `.git/info/exclude`: run `git init` and `ab init` first, or use `ab skills install --user`"
        ));
    }
    match crate::init::promote::unfinished(root) {
        Ok(None) => {}
        Ok(Some(interrupted)) => {
            let refusal = InitRefusal::PromotionInterrupted(Box::new(interrupted));
            bail!(refuse(refusal.message(), refusal.remedy()));
        }
        Err(refusal) => bail!(refuse(refusal.message(), refusal.remedy())),
    }
    match crate::config::resolve_layout(root).basis {
        LayoutBasis::PersonalPrimary => Ok(()),
        LayoutBasis::SharedPrimary | LayoutBasis::SharedRepair { .. } => bail!(refuse(
            "this checkout uses the shared layout",
            "its committed `.agents/skills/` already exposes ab-guide and ab-tickets to outside agents, so there is nothing to link (`ab skills install --user` also works)"
        )),
        LayoutBasis::Conflict => bail!(refuse(
            "both autobuild.toml and .autobuild/autobuild.toml exist",
            "run `ab doctor` to resolve the dual-primary conflict first"
        )),
        LayoutBasis::Fresh => bail!(refuse(
            "there is no personal setup to link",
            "run `ab init` first, then re-run `ab skills install --local`"
        )),
    }
}

fn unsafe_path(fault: impl std::fmt::Display) -> anyhow::Error {
    refuse(
        format!("refusing to use an unsafe path: {fault}"),
        "Autobuild never creates links through symlinks: replace it with a real directory (or remove it), then re-run",
    )
}

/// What one target needs.
enum Plan {
    Create,
    Keep,
    Replace,
}

/// `ab skills install --local` (`force` replaces foreign symlinks, never anything else).
pub fn install(root: &Path, config: Option<&Config>, force: bool) -> Result<ExternalSkillsReport> {
    require_personal(root)?;
    let names = non_role_skill_names();
    for name in &names {
        let rel = format!("{PERSONAL_SKILLS_DIR}/{name}");
        match skill_fs::probe_dir(root, &rel) {
            Ok(DirNode::Dir) => {}
            Ok(DirNode::Absent) => bail!(refuse(
                format!("{rel} is missing"),
                "run `ab init` to install the personal skills, then re-run"
            )),
            Err(fault) => bail!(unsafe_path(fault)),
        }
    }
    let mut report = ExternalSkillsReport::new(
        Scope::Local,
        Action::Install,
        root,
        root.join(PERSONAL_SKILLS_DIR),
    );

    // Targets: `.agents/skills` always; `.claude/skills` when Claude Code is in use and not
    // aliased to `.agents/skills`.
    let mut dirs = vec![LIVE_SKILLS_DIR];
    if claude_present(root) || config.is_some_and(Config::uses_claude_runner) {
        match claude_dir(root)? {
            ClaudeDir::Absent | ClaudeDir::Real => dirs.push(".claude/skills"),
            ClaudeDir::Aliased => {}
            ClaudeDir::Foreign(rel) => report.warnings.push(format!(
                "skipped .claude/skills/ab-* because {rel} is a symlink not aliasing .agents/skills; Claude Code links are not managed"
            )),
            ClaudeDir::NotADir(rel) => bail!(unsafe_path(format!("{rel} is not a directory"))),
        }
    }
    let parents: Vec<&str> = dirs.iter().flat_map(|d| [parent_of(d), *d]).collect();
    for parent in &parents {
        skill_fs::probe_dir(root, parent).map_err(unsafe_path)?;
    }

    let mut targets: Vec<(String, String, Plan)> = Vec::new();
    let mut collisions = Vec::new();
    for dir in &dirs {
        for name in &names {
            let rel = format!("{dir}/{name}");
            let full = root.join(&rel);
            let plan = match fs::symlink_metadata(&full) {
                Err(err) if err.kind() == ErrorKind::NotFound => Plan::Create,
                Err(err) => bail!("failed to inspect {rel}: {err}"),
                Ok(_) if skills::is_local_discovery_link(root, &rel) => Plan::Keep,
                Ok(meta) if meta.file_type().is_symlink() && force => Plan::Replace,
                Ok(meta) if meta.file_type().is_symlink() => {
                    let target = fs::read_link(&full)
                        .map(|t| t.display().to_string())
                        .unwrap_or_else(|_| "?".to_string());
                    collisions.push(format!(
                        "{rel} (a symlink to {target}; `--force` replaces it)"
                    ));
                    continue;
                }
                Ok(meta) => {
                    let kind = if meta.is_dir() {
                        "a directory"
                    } else {
                        "a file"
                    };
                    collisions.push(format!("{rel} ({kind})"));
                    continue;
                }
            };
            targets.push((rel, name.clone(), plan));
        }
    }
    if !collisions.is_empty() {
        bail!(refuse(
            format!(
                "refusing to replace existing entries: {}",
                collisions.join(", ")
            ),
            "move them aside (save anything you need), then re-run `ab skills install --local`"
        ));
    }

    let rels: Vec<&str> = targets.iter().map(|(rel, ..)| rel.as_str()).collect();
    let tracked = git::tracked_paths(root, &rels)?;
    if !tracked.is_empty() {
        bail!(refuse(
            format!("Git tracks {}", tracked.join(", ")),
            "`--local` links must stay untracked: `git rm --cached` them yourself (this changes the index), or use `ab init --shared`"
        ));
    }

    // Exclusion: add exact lines where needed, then verify every target is ignored.
    for rel in &rels {
        if git::is_ignored(root, rel) == Some(true) {
            continue;
        }
        let line = exclude_line(rel);
        if git::ensure_info_exclude(root, &line)? {
            report.excludes_added.push(line);
        }
    }
    let not_ignored: Vec<&str> = rels
        .iter()
        .copied()
        .filter(|rel| git::is_ignored(root, rel) != Some(true))
        .collect();
    if let Some(first) = not_ignored.first() {
        let rule = git::ignore_rule(root, first);
        let added: Vec<&str> = report.excludes_added.iter().map(String::as_str).collect();
        let rollback = git::remove_info_exclude_lines(root, &added);
        let mut message = format!(
            "Git does not ignore {}, so the links would show up as committable",
            not_ignored.join(", ")
        );
        if let Some(rule) = &rule {
            message.push_str(&format!(" (decided by `{rule}`)"));
        }
        if let Err(err) = rollback {
            message.push_str(&format!(
                "; the exclude lines this run added could not be removed: {err:#}"
            ));
        }
        bail!(refuse(
            message,
            "remove the overriding `!` rule (or add the exact `/<path>` lines after it), then re-run `ab skills install --local`"
        ));
    }

    // Writes: real parents first, then the links.
    for parent in &parents {
        if skill_fs::probe_dir(root, parent).map_err(unsafe_path)? == DirNode::Absent {
            fs::create_dir(root.join(parent))
                .map_err(|err| anyhow::anyhow!("failed to create {parent}: {err}"))?;
        }
    }
    for (rel, name, plan) in targets {
        let target = skills::local_link_target(&name);
        let full = root.join(&rel);
        let status = match plan {
            Plan::Keep => LinkStatus::Kept,
            Plan::Create => {
                skills::create_dir_symlink(&target, &full)?;
                LinkStatus::Created
            }
            Plan::Replace => {
                skills::remove_symlink(&full)?;
                skills::create_dir_symlink(&target, &full)?;
                LinkStatus::Replaced
            }
        };
        report.link(&rel, &target, status);
    }
    Ok(report)
}

fn parent_of(rel: &str) -> &str {
    rel.rsplit_once('/').map_or(rel, |(p, _)| p)
}

/// `ab skills uninstall --local`: removes exact `--local` links (never a tracked one), the
/// managed exclude lines, and `.agents/skills`, `.agents` and `.claude/skills` when they are
/// real, empty directories (never `.claude`). `--force` has no effect.
pub fn uninstall(root: &Path) -> Result<ExternalSkillsReport> {
    if !git::is_inside_work_tree(root) {
        bail!(refuse(
            format!("{} is not inside a Git work tree", root.display()),
            "there are no `--local` links outside Git"
        ));
    }
    if crate::config::resolve_layout(root).basis == LayoutBasis::Conflict {
        bail!(refuse(
            "both autobuild.toml and .autobuild/autobuild.toml exist",
            "run `ab doctor` to resolve the dual-primary conflict first"
        ));
    }
    let mut report = ExternalSkillsReport::new(
        Scope::Local,
        Action::Uninstall,
        root,
        root.join(PERSONAL_SKILLS_DIR),
    );
    let mut candidates: Vec<(String, String)> = Vec::new();
    for dir in skills::LOCAL_LINK_DIRS {
        if skill_fs::probe_dir(root, dir) != Ok(DirNode::Dir) {
            continue;
        }
        for name in non_role_skill_names() {
            candidates.push((format!("{dir}/{name}"), name));
        }
    }
    let rels: Vec<&str> = candidates.iter().map(|(rel, _)| rel.as_str()).collect();
    let tracked = if rels.is_empty() {
        Vec::new()
    } else {
        git::tracked_paths(root, &rels)?
    };
    for (rel, name) in &candidates {
        let target = skills::local_link_target(name);
        if tracked.iter().any(|t| t == rel) {
            report
                .warnings
                .push(format!("left {rel} alone: Git tracks it"));
            report.link(rel, &target, LinkStatus::Skipped);
            continue;
        }
        if !skills::is_local_discovery_link(root, rel) {
            continue;
        }
        skills::remove_symlink(&root.join(rel))?;
        report.link(rel, &target, LinkStatus::Removed);
    }
    let lines = managed_exclude_lines();
    let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
    report.excludes_removed = git::remove_info_exclude_lines(root, &refs)?;
    for dir in [LIVE_SKILLS_DIR, ".agents", ".claude/skills"] {
        remove_empty_dir(root, dir);
    }
    Ok(report)
}

fn remove_empty_dir(root: &Path, rel: &str) {
    if skill_fs::probe_dir(root, rel) != Ok(DirNode::Dir) {
        return;
    }
    let full: PathBuf = root.join(rel);
    if fs::read_dir(&full).is_ok_and(|mut rd| rd.next().is_none()) {
        let _ = fs::remove_dir(&full);
    }
}
