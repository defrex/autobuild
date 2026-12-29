//! `ab skills install|uninstall --user`: the non-role skills in `$HOME/.agents/skills/ab-<name>/`
//! with baselines in `$HOME/.agents/skills/.ab-pristine/ab-<name>/`, and
//! `$HOME/.claude/skills/ab-<name> -> ../../.agents/skills/ab-<name>` links (setup §5).
//!
//! Every path is probed through [`skill_fs`] before anything is written, and any unsafe or
//! unreadable path refuses the whole run with nothing written. Live-only extra files are never
//! touched.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::ErrorKind;
use std::path::Path;

use anyhow::{Result, bail};

use super::{
    Action, ClaudeDir, ExternalSkillsReport, FileStatus, LinkStatus, Scope, claude_dir,
    claude_present,
};
use crate::skill_fs::{self, DirNode, Expect, Node, PathFault};
use crate::skills::{self, LIVE_SKILLS_DIR, SkillDistribution, SkillTree};

const RERUN: &str = "ab skills install --user";

/// Whether any non-role skill (live or baseline) is installed under `home` by
/// `ab skills install --user`. Shared by `ab doctor` (`skills.user_skills`) and `ab upgrade`'s
/// user-level refresh, which never installs uninvited.
pub fn is_installed(home: &Path) -> bool {
    let tree = SkillTree::shared(home);
    skills::non_role_skill_names().iter().any(|n| {
        crate::config::layout::is_present(&home.join(LIVE_SKILLS_DIR).join(n))
            || crate::config::layout::is_present(&home.join(tree.pristine_rel()).join(n))
    })
}

/// One skill's probed state: live and baseline bytes for every managed file.
struct Probed {
    skill: String,
    /// Distributed files (`rel` → incoming bytes).
    incoming: BTreeMap<String, Vec<u8>>,
    /// Every baseline file present.
    baseline: BTreeMap<String, Vec<u8>>,
    /// Live state of every file in `incoming` ∪ `baseline`.
    live: BTreeMap<String, Node>,
}

fn refuse(fault: &PathFault, what: &str) -> anyhow::Error {
    anyhow::anyhow!(
        "refusing to {what} the user-level Autobuild skills: {fault}; Autobuild never writes skills through symlinks (replace it with a real directory or file, or remove it, then re-run)"
    )
}

/// Probes the tree's parents and every managed leaf of `dist`'s skills, read-only. Any fault
/// (a link, a non-file, an I/O error) refuses.
fn preflight(home: &Path, dist: &SkillDistribution, what: &str) -> Result<Vec<Probed>> {
    let tree = SkillTree::shared(home);
    let pristine = tree.pristine_rel();
    for rel in [".agents", LIVE_SKILLS_DIR, pristine.as_str()] {
        skill_fs::probe_dir(home, rel).map_err(|f| refuse(&f, what))?;
    }
    let mut out = Vec::new();
    for skill in dist.skills() {
        let live_dir = format!("{LIVE_SKILLS_DIR}/{skill}");
        let base_dir = format!("{pristine}/{skill}");
        skill_fs::probe_dir(home, &live_dir).map_err(|f| refuse(&f, what))?;
        let baseline: BTreeMap<String, Vec<u8>> = skill_fs::walk_files(home, &base_dir)
            .map_err(|f| refuse(&f, what))?
            .into_iter()
            .collect();
        let incoming = dist.files(skill).cloned().unwrap_or_default();
        let mut live = BTreeMap::new();
        let names: BTreeSet<&String> = incoming.keys().chain(baseline.keys()).collect();
        for rel in names {
            let node = skill_fs::probe(home, &format!("{live_dir}/{rel}"))
                .map_err(|f| refuse(&f, what))?;
            live.insert(rel.clone(), node);
        }
        out.push(Probed {
            skill: skill.to_string(),
            incoming,
            baseline,
            live,
        });
    }
    Ok(out)
}

/// A write or delete that raced: `Changed` / `Redirected` block the file; anything else aborts.
fn blocked(fault: PathFault) -> Result<String> {
    match fault {
        PathFault::Changed { .. } | PathFault::Redirected { .. } => Ok(fault.to_string()),
        other => bail!("{other}"),
    }
}

/// `ab skills install --user`. `claude_wanted` is true when the surrounding repository's config
/// uses the `claude` runner; links are also synced whenever `$HOME/.claude` exists.
pub fn install(
    home: &Path,
    dist: &SkillDistribution,
    claude_wanted: bool,
    force: bool,
) -> Result<ExternalSkillsReport> {
    let probed = preflight(home, dist, "install")?;
    let pristine = SkillTree::shared(home).pristine_rel();
    let mut report = ExternalSkillsReport::new(
        Scope::User,
        Action::Install,
        home,
        home.join(LIVE_SKILLS_DIR),
    );

    for p in &probed {
        let live_dir = format!("{LIVE_SKILLS_DIR}/{}", p.skill);
        let base_dir = format!("{pristine}/{}", p.skill);
        for (rel, node) in &p.live {
            let live_rel = format!("{live_dir}/{rel}");
            let base_rel = format!("{base_dir}/{rel}");
            let l = node.bytes();
            let b = p.baseline.get(rel).map(Vec::as_slice);
            let Some(i) = p.incoming.get(rel).map(Vec::as_slice) else {
                // Dropped upstream: only the baseline names it.
                let base = b.expect("a non-distributed managed file has a baseline");
                let customized = l.is_some_and(|l| l != base);
                if !customized
                    && let Some(l) = l
                    && let Err(f) =
                        skill_fs::remove_file(home, &live_rel, Expect::Bytes(l), &live_dir)
                {
                    report.file(&p.skill, rel, FileStatus::Blocked, Some(blocked(f)?));
                    continue;
                }
                if let Err(f) =
                    skill_fs::remove_file(home, &base_rel, Expect::Bytes(base), &base_dir)
                {
                    report.file(&p.skill, rel, FileStatus::Blocked, Some(blocked(f)?));
                    continue;
                }
                let (status, reason) = if customized {
                    (
                        FileStatus::Released,
                        Some("no longer distributed; your edited copy stays".to_string()),
                    )
                } else {
                    (FileStatus::Removed, None)
                };
                report.file(&p.skill, rel, status, reason);
                continue;
            };

            // (write live?, write baseline?, status, reason)
            let (write_live, write_base, status, reason) = match (l, b) {
                (None, _) => (true, true, FileStatus::Installed, None),
                (Some(l), b) if l == i => {
                    if b == Some(i) {
                        (false, false, FileStatus::Current, None)
                    } else {
                        (false, true, FileStatus::Baselined, None)
                    }
                }
                (Some(l), Some(b)) if l == b => (true, true, FileStatus::Updated, None),
                (Some(_), Some(b)) if b == i => {
                    if force {
                        (true, false, FileStatus::Overwritten, None)
                    } else {
                        (
                            false,
                            false,
                            FileStatus::Current,
                            Some("customized; its baseline is current".to_string()),
                        )
                    }
                }
                (Some(_), _) => {
                    if force {
                        (true, true, FileStatus::Overwritten, None)
                    } else {
                        (
                            false,
                            false,
                            FileStatus::Preserved,
                            Some(
                                "edited, and this release changes it: re-run with `--force` to replace your edits; save them first"
                                    .to_string(),
                            ),
                        )
                    }
                }
            };
            if write_live
                && let Err(f) = skill_fs::write_file(home, &live_rel, i, Expect::from_node(node))
            {
                report.file(&p.skill, rel, FileStatus::Blocked, Some(blocked(f)?));
                continue;
            }
            if write_base {
                let expect = match b {
                    Some(b) => Expect::Bytes(b),
                    None => Expect::Absent,
                };
                if let Err(f) = skill_fs::write_file(home, &base_rel, i, expect) {
                    let why = format!("baseline not recorded: {}", blocked(f)?);
                    report.file(&p.skill, rel, FileStatus::Blocked, Some(why));
                    continue;
                }
            }
            report.file(&p.skill, rel, status, reason);
        }
    }

    if claude_present(home) || claude_wanted {
        sync_links(home, dist, &mut report)?;
    }
    Ok(report)
}

/// `$HOME/.claude/skills/ab-<name>` links, reported per name.
fn sync_links(
    home: &Path,
    dist: &SkillDistribution,
    report: &mut ExternalSkillsReport,
) -> Result<()> {
    let names: Vec<String> = dist.skills().map(str::to_string).collect();
    match claude_dir(home)? {
        ClaudeDir::Aliased => return Ok(()),
        ClaudeDir::Foreign(rel) => {
            report.warnings.push(format!(
                "skipped syncing .claude/skills/ab-* because {rel} is a symlink not aliasing .agents/skills"
            ));
            for name in &names {
                report.link(
                    &format!(".claude/skills/{name}"),
                    &skills::claude_skill_link_target(name),
                    LinkStatus::Skipped,
                );
            }
            return Ok(());
        }
        ClaudeDir::NotADir(rel) => {
            report.warnings.push(format!(
                "skipped syncing .claude/skills/ab-* because {rel} is not a directory"
            ));
            return Ok(());
        }
        ClaudeDir::Absent | ClaudeDir::Real => {}
    }
    let existed: Vec<bool> = names
        .iter()
        .map(|n| fs::symlink_metadata(home.join(".claude/skills").join(n)).is_ok())
        .collect();
    let sync = skills::sync_claude_skill_links(home, &names, false, &format!("re-run `{RERUN}`"))?;
    for (name, existed) in names.iter().zip(existed) {
        let rel = format!(".claude/skills/{name}");
        let target = skills::claude_skill_link_target(name);
        let status = if sync.synced.contains(name) {
            if existed {
                LinkStatus::Replaced
            } else {
                LinkStatus::Created
            }
        } else {
            match fs::symlink_metadata(home.join(&rel)) {
                Ok(m) if m.file_type().is_symlink() => {
                    if fs::read_link(home.join(&rel))
                        .is_ok_and(|t| t.as_os_str() == target.as_os_str())
                    {
                        LinkStatus::Kept
                    } else {
                        LinkStatus::Skipped
                    }
                }
                Ok(_) => LinkStatus::Preserved,
                Err(_) => LinkStatus::Skipped,
            }
        };
        report.link(&rel, &target, status);
    }
    report.warnings.extend(sync.warnings);
    Ok(())
}

/// `ab skills uninstall --user`: deletes unmodified managed files (`--force`: edited ones too)
/// and their baselines, prunes empty skill and baseline directories (never `.agents/skills` or
/// `.agents`), then removes exact `$HOME/.claude/skills/ab-<name>` links whose skill is gone.
pub fn uninstall(
    home: &Path,
    dist: &SkillDistribution,
    force: bool,
) -> Result<ExternalSkillsReport> {
    let probed = preflight(home, dist, "uninstall")?;
    let pristine = SkillTree::shared(home).pristine_rel();
    let mut report = ExternalSkillsReport::new(
        Scope::User,
        Action::Uninstall,
        home,
        home.join(LIVE_SKILLS_DIR),
    );

    for p in &probed {
        let live_dir = format!("{LIVE_SKILLS_DIR}/{}", p.skill);
        let base_dir = format!("{pristine}/{}", p.skill);
        for (rel, node) in &p.live {
            let l = node.bytes();
            let b = p.baseline.get(rel).map(Vec::as_slice);
            let i = p.incoming.get(rel).map(Vec::as_slice);
            if l.is_none() && b.is_none() {
                continue;
            }
            let managed = match (l, b) {
                (None, _) => true,
                (Some(l), Some(b)) => l == b,
                (Some(l), None) => i == Some(l),
            };
            if !managed && !force {
                report.file(
                    &p.skill,
                    rel,
                    FileStatus::Preserved,
                    Some(
                        "edited: re-run with `--force` to delete your edits too; save them first"
                            .to_string(),
                    ),
                );
                continue;
            }
            if let Some(l) = l
                && let Err(f) = skill_fs::remove_file(
                    home,
                    &format!("{live_dir}/{rel}"),
                    Expect::Bytes(l),
                    LIVE_SKILLS_DIR,
                )
            {
                report.file(&p.skill, rel, FileStatus::Blocked, Some(blocked(f)?));
                continue;
            }
            if let Some(b) = b
                && let Err(f) = skill_fs::remove_file(
                    home,
                    &format!("{base_dir}/{rel}"),
                    Expect::Bytes(b),
                    LIVE_SKILLS_DIR,
                )
            {
                report.file(&p.skill, rel, FileStatus::Blocked, Some(blocked(f)?));
                continue;
            }
            let reason = (!managed).then(|| "edited; deleted under --force".to_string());
            report.file(&p.skill, rel, FileStatus::Removed, reason);
        }
        // Unmanaged extras keep the skill directory.
        match skill_fs::walk_files(home, &live_dir) {
            Ok(extra) if !extra.is_empty() => {
                let names: Vec<String> = extra
                    .into_iter()
                    .map(|(rel, _)| format!("{live_dir}/{rel}"))
                    .filter(|full| {
                        !report.files.iter().any(|f| {
                            f.outcome == FileStatus::Preserved
                                && format!("{LIVE_SKILLS_DIR}/{}/{}", f.skill, f.file) == *full
                        })
                    })
                    .collect();
                if !names.is_empty() {
                    report.warnings.push(format!(
                        "left files Autobuild does not manage: {}",
                        names.join(", ")
                    ));
                }
            }
            Ok(_) => {}
            Err(f) => report
                .warnings
                .push(format!("could not list what is left in {live_dir}: {f}")),
        }
        prune_empty(home, &live_dir);
        prune_empty(home, &base_dir);
    }
    prune_empty(home, &pristine);

    remove_links(home, dist, &mut report);
    Ok(report)
}

/// Removes `rel` and its empty subdirectories, bottom-up, when every one is a real, empty
/// directory. Leaves anything else alone.
fn prune_empty(root: &Path, rel: &str) {
    if skill_fs::probe_dir(root, rel) != Ok(DirNode::Dir) {
        return;
    }
    if let Ok(rd) = fs::read_dir(root.join(rel)) {
        for entry in rd.flatten() {
            if entry.file_type().is_ok_and(|t| t.is_dir())
                && let Some(name) = entry.file_name().to_str()
            {
                prune_empty(root, &format!("{rel}/{name}"));
            }
        }
    }
    let _ = fs::remove_dir(root.join(rel));
}

fn remove_links(home: &Path, dist: &SkillDistribution, report: &mut ExternalSkillsReport) {
    if skill_fs::probe_dir(home, ".claude/skills") != Ok(DirNode::Dir) {
        return;
    }
    for name in dist.skills() {
        let rel = format!(".claude/skills/{name}");
        let full = home.join(&rel);
        let target = skills::claude_skill_link_target(name);
        let exact = fs::symlink_metadata(&full).is_ok_and(|m| m.file_type().is_symlink())
            && fs::read_link(&full).is_ok_and(|t| t.as_os_str() == target.as_os_str());
        if !exact {
            continue;
        }
        let skill_gone = matches!(
            fs::symlink_metadata(home.join(LIVE_SKILLS_DIR).join(name)),
            Err(err) if err.kind() == ErrorKind::NotFound
        );
        if !skill_gone {
            report.link(&rel, &target, LinkStatus::Preserved);
            continue;
        }
        match skills::remove_symlink(&full) {
            Ok(()) => report.link(&rel, &target, LinkStatus::Removed),
            Err(err) => report.warnings.push(format!("{err:#}")),
        }
    }
}
