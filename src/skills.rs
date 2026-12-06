use std::collections::BTreeMap;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

use crate::skill_fs::{self, Expect, Node, PathFault};

pub const LEGACY_1X_SKILL_NAMES: &[&str] = &[
    "ab-code-review",
    "ab-finalize",
    "ab-guide",
    "ab-harvest",
    "ab-harvest-review",
    "ab-implement",
    "ab-judge",
    "ab-operate",
    "ab-plan",
    "ab-plan-review",
    "ab-propose",
    "ab-reconcile",
    "ab-spec",
    "ab-tickets",
];

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ClaudeSkillSyncResult {
    pub synced: Vec<String>,
    pub warnings: Vec<String>,
}

pub const ALL_ROLES: &[&str] = &[
    "director",
    "lead",
    "planner",
    "plan-reviewer",
    "coder",
    "code-reviewer",
    "tester",
    "reconciler",
];

pub const SPECIALIST_ROLES: &[&str] = &[
    "planner",
    "plan-reviewer",
    "coder",
    "code-reviewer",
    "tester",
    "reconciler",
];

pub fn is_valid_specialist(role: &str) -> bool {
    SPECIALIST_ROLES.contains(&role)
}

pub fn specialist_requires_write_access(role: &str) -> bool {
    matches!(role, "coder" | "reconciler")
}

pub fn default_skill_content(role: &str) -> Option<&'static str> {
    match role {
        "director" => Some(include_str!("../skills/director/SKILL.md")),
        "lead" => Some(include_str!("../skills/lead/SKILL.md")),
        "planner" => Some(include_str!("../skills/planner/SKILL.md")),
        "plan-reviewer" => Some(include_str!("../skills/plan-reviewer/SKILL.md")),
        "coder" => Some(include_str!("../skills/coder/SKILL.md")),
        "code-reviewer" => Some(include_str!("../skills/code-reviewer/SKILL.md")),
        "tester" => Some(include_str!("../skills/tester/SKILL.md")),
        "reconciler" => Some(include_str!("../skills/reconciler/SKILL.md")),
        _ => None,
    }
}

/// Loads a role's skill from `.agents/skills/ab-<role>/SKILL.md` if present in the repo,
/// falling back to the embedded canonical default.
pub fn load_skill(repo_root: &Path, role: &str) -> Result<String> {
    let vendored = repo_root
        .join(".agents")
        .join("skills")
        .join(format!("ab-{role}"))
        .join("SKILL.md");
    if vendored.exists() {
        return fs::read_to_string(&vendored)
            .with_context(|| format!("failed to read vendored skill {}", vendored.display()));
    }
    match default_skill_content(role) {
        Some(content) => Ok(content.to_string()),
        None => bail!("unknown Autobuild role: `{role}`"),
    }
}

/// Live skill tree, relative to a repository or worktree root.
pub const LIVE_SKILLS_DIR: &str = ".agents/skills";

/// Directory (under `.agents/skills/`) holding the pristine baseline: the exact bytes Autobuild
/// last installed or adopted for every distributed file of `ab-<role>` (ADR 017 §1). It is
/// repository content, never loaded as a skill and never linked from `.claude/skills/`.
pub const PRISTINE_DIR: &str = ".ab-pristine";

/// `.agents/skills/.ab-pristine`, relative to a root.
pub fn pristine_root_rel() -> String {
    format!("{LIVE_SKILLS_DIR}/{PRISTINE_DIR}")
}

/// The set of skill files Autobuild distributes: `ab-<role>` → (`/`-separated path) → bytes.
///
/// [`SkillDistribution::embedded`] is the product default. [`SkillDistribution::from_files`] is a
/// test seam (not reachable from the CLI or environment) used to simulate an upgraded default.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillDistribution {
    skills: Vec<(String, BTreeMap<String, Vec<u8>>)>,
}

impl SkillDistribution {
    /// The embedded canonical skills: one `SKILL.md` per role in [`ALL_ROLES`] order.
    pub fn embedded() -> Self {
        let skills = ALL_ROLES
            .iter()
            .filter_map(|role| {
                default_skill_content(role).map(|content| {
                    let mut files = BTreeMap::new();
                    files.insert("SKILL.md".to_string(), content.as_bytes().to_vec());
                    (format!("ab-{role}"), files)
                })
            })
            .collect();
        Self { skills }
    }

    /// Builds a distribution from `(skill, rel_path, bytes)` triples, keeping the first-seen
    /// skill order. Panics on a skill name not starting with `ab-` or an invalid relative path
    /// (test seam only).
    pub fn from_files<S, R, B>(files: impl IntoIterator<Item = (S, R, B)>) -> Self
    where
        S: Into<String>,
        R: Into<String>,
        B: Into<Vec<u8>>,
    {
        let mut skills: Vec<(String, BTreeMap<String, Vec<u8>>)> = Vec::new();
        for (skill, rel, bytes) in files {
            let skill = skill.into();
            let rel = rel.into();
            assert!(
                skill.starts_with("ab-") && !skill.contains('/') && skill.len() > 3,
                "invalid distributed skill name `{skill}`"
            );
            assert!(
                !rel.is_empty()
                    && rel
                        .split('/')
                        .all(|p| !p.is_empty() && p != "." && p != ".."),
                "invalid distributed file path `{rel}`"
            );
            match skills.iter_mut().find(|(s, _)| *s == skill) {
                Some((_, map)) => {
                    map.insert(rel, bytes.into());
                }
                None => {
                    let mut map = BTreeMap::new();
                    map.insert(rel, bytes.into());
                    skills.push((skill, map));
                }
            }
        }
        Self { skills }
    }

    /// Distributed skill names (`ab-<role>`), in distribution order.
    pub fn skills(&self) -> impl Iterator<Item = &str> {
        self.skills.iter().map(|(s, _)| s.as_str())
    }

    pub fn contains_skill(&self, skill: &str) -> bool {
        self.skills.iter().any(|(s, _)| s == skill)
    }

    /// The files of `skill`, or `None` when it is not distributed.
    pub fn files(&self, skill: &str) -> Option<&BTreeMap<String, Vec<u8>>> {
        self.skills
            .iter()
            .find(|(s, _)| s == skill)
            .map(|(_, files)| files)
    }

    pub fn file(&self, skill: &str, rel: &str) -> Option<&[u8]> {
        self.files(skill)
            .and_then(|files| files.get(rel))
            .map(Vec::as_slice)
    }

    /// Stable identity of this distribution (32 hex characters): FNV-1a-128 over every
    /// length-prefixed `(skill, rel path, bytes)` in distribution and path order. `ab up` keys
    /// its skill-upgrade notice deduplication on it (ADR 017 §4.1).
    pub fn fingerprint(&self) -> String {
        let mut h = crate::fnv::Fnv1a128::new();
        h.hash_bytes(&(self.skills.len() as u64).to_le_bytes());
        for (skill, files) in &self.skills {
            h.hash_str(skill);
            h.hash_bytes(&(files.len() as u64).to_le_bytes());
            for (rel, bytes) in files {
                h.hash_str(rel);
                h.hash_bytes(bytes);
            }
        }
        format!("{:032x}", h.finish())
    }
}

/// Outcome of [`install_skills`]: the skills whose live files were written, plus non-fatal
/// warnings (skipped unsafe paths, unrecorded baselines).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InstallReport {
    pub installed: Vec<String>,
    pub warnings: Vec<String>,
}

const NEVER_THROUGH_LINKS: &str = "Autobuild never writes skills through symlinks";

/// Vendors the embedded default skills; see [`install_skills`].
pub fn install_default_skills(repo_root: &Path, overwrite: bool) -> Result<InstallReport> {
    install_skills(repo_root, &SkillDistribution::embedded(), overwrite)
}

/// Vendors `dist` into `.agents/skills/ab-<role>/` and records the pristine baseline under
/// `.agents/skills/.ab-pristine/ab-<role>/` (ADR 017 §1).
///
/// - A missing live file is written; an existing one is replaced only with `overwrite`.
/// - Every live path is probed before any write in that role. A symlinked (or dangling-symlink)
///   leaf, role directory or nested directory, or a non-file leaf, skips the whole role with a
///   warning; a symlinked `.agents` / `.agents/skills` skips every role with one warning.
///   Nothing is ever written through a link.
/// - The baseline is recorded only for files actually written. Any fault on the baseline side
///   skips the baseline with a warning while the live install stands. `overwrite` resets the
///   role's baseline (removing extra files) before recording it.
/// - Live-side I/O errors abort with `Err`.
pub fn install_skills(
    repo_root: &Path,
    dist: &SkillDistribution,
    overwrite: bool,
) -> Result<InstallReport> {
    let mut report = InstallReport::default();

    for shared in [".agents", LIVE_SKILLS_DIR] {
        match skill_fs::probe_dir(repo_root, shared) {
            Ok(_) => {}
            Err(fault @ (PathFault::Redirected { .. } | PathFault::NotAFile { .. })) => {
                report.warnings.push(format!(
                    "skipped installing Autobuild skills: {fault}; {NEVER_THROUGH_LINKS}"
                ));
                return Ok(report);
            }
            Err(fault) => bail!("failed to inspect {shared}: {fault}"),
        }
    }

    let pristine_root = pristine_root_rel();
    // Probed once, lazily; a fault skips every baseline with a single warning.
    let mut pristine_root_ok: Option<bool> = None;

    'roles: for skill in dist.skills() {
        let files = dist.files(skill).expect("distributed skill has files");
        let live_dir = format!("{LIVE_SKILLS_DIR}/{skill}");

        // 1. Plan: probe the role dir and every leaf (ancestors included) before any write.
        let mut planned: Vec<(&str, &[u8], Node)> = Vec::new();
        let role_probe = skill_fs::probe_dir(repo_root, &live_dir).map(|_| ());
        let leaf_probes = files.iter().map(|(rel, bytes)| {
            skill_fs::probe(repo_root, &format!("{live_dir}/{rel}"))
                .map(|node| (rel.as_str(), bytes.as_slice(), node))
        });
        let mut fault: Option<PathFault> = role_probe.err();
        if fault.is_none() {
            for probed in leaf_probes {
                match probed {
                    Ok(entry) => planned.push(entry),
                    Err(f) => {
                        fault = Some(f);
                        break;
                    }
                }
            }
        }
        if let Some(fault) = fault {
            match fault {
                PathFault::Redirected { .. } | PathFault::NotAFile { .. } => {
                    report.warnings.push(format!(
                        "skipped installing {skill}: {fault}; {NEVER_THROUGH_LINKS}"
                    ));
                    continue 'roles;
                }
                other => bail!("failed to inspect skill {skill}: {other}"),
            }
        }

        // 2. Live writes.
        let mut written: Vec<(&str, &[u8])> = Vec::new();
        for (rel, bytes, node) in &planned {
            let expect = match node {
                Node::Absent => Expect::Absent,
                Node::File(current) if overwrite => Expect::Bytes(current),
                Node::File(_) => continue,
            };
            let rel_path = format!("{live_dir}/{rel}");
            match skill_fs::write_file(repo_root, &rel_path, bytes, expect) {
                Ok(()) => written.push((rel, bytes)),
                Err(fault @ (PathFault::Changed { .. } | PathFault::Redirected { .. })) => {
                    report.warnings.push(format!(
                        "stopped installing {skill}: {fault}; {NEVER_THROUGH_LINKS}"
                    ));
                    break;
                }
                Err(fault) => bail!("failed to write skill {rel_path}: {fault}"),
            }
        }
        if written.is_empty() {
            continue;
        }
        report.installed.push(skill.to_string());

        // 3. Baseline (faults here never abort the live install).
        let root_ok = *pristine_root_ok.get_or_insert_with(|| {
            match skill_fs::probe_dir(repo_root, &pristine_root) {
                Ok(_) => true,
                Err(fault) => {
                    report.warnings.push(format!(
                        "baseline not recorded: {fault}; {NEVER_THROUGH_LINKS}"
                    ));
                    false
                }
            }
        });
        if !root_ok {
            continue;
        }
        let base_dir = format!("{pristine_root}/{skill}");
        if overwrite && let Err(fault) = skill_fs::remove_tree(repo_root, &base_dir) {
            report.warnings.push(format!(
                "baseline not reset for {skill}: {fault}; {NEVER_THROUGH_LINKS}"
            ));
            continue;
        }
        for (rel, bytes) in written {
            let rel_path = format!("{base_dir}/{rel}");
            let result = skill_fs::probe(repo_root, &rel_path).and_then(|node| {
                skill_fs::write_file(repo_root, &rel_path, bytes, Expect::from_node(&node))
            });
            if let Err(fault) = result {
                report.warnings.push(format!(
                    "baseline not recorded for {skill}: {fault}; {NEVER_THROUGH_LINKS}"
                ));
                break;
            }
        }
    }
    Ok(report)
}

/// Returns `true` if `.claude` exists in `repo_root` (detected via `symlink_metadata`,
/// including dangling symlinks) or if any canonical role in `config` uses `runner = "claude"`.
pub fn should_sync_claude_skills(repo_root: &Path, config: &crate::config::Config) -> bool {
    let claude_present = match fs::symlink_metadata(repo_root.join(".claude")) {
        Ok(_) => true,
        Err(err) if err.kind() == ErrorKind::NotFound => false,
        Err(_) => true, // surface unexpected I/O errors in sync_claude_skills
    };
    claude_present || config.uses_claude_runner()
}

fn claude_skills_aliases_agents_skills(repo_root: &Path) -> bool {
    let agents_skills = repo_root.join(".agents").join("skills");
    let claude_skills = repo_root.join(".claude").join("skills");
    match (
        fs::canonicalize(&agents_skills),
        fs::canonicalize(&claude_skills),
    ) {
        (Ok(a), Ok(c)) => a == c,
        _ => false,
    }
}

fn removal_guard_warning(
    link_path: &Path,
    skill_name: &str,
    link_is_symlink: bool,
    agents_skills_dir: &Path,
    canon_agents_skills: Option<&Path>,
) -> Option<String> {
    if let (Some(agents_canon), Some(parent)) = (canon_agents_skills, link_path.parent())
        && let Ok(parent_canon) = fs::canonicalize(parent)
        && parent_canon == agents_canon
    {
        return Some(format!(
            "skipped .claude/skills/{skill_name} because its canonical parent resolves to .agents/skills"
        ));
    }

    let agents_entry = agents_skills_dir.join(skill_name);
    let agents_entry_is_symlink = fs::symlink_metadata(&agents_entry)
        .map(|m| m.file_type().is_symlink())
        .unwrap_or(false);

    if (!link_is_symlink || agents_entry_is_symlink)
        && let (Ok(link_canon), Ok(agents_entry_canon)) =
            (fs::canonicalize(link_path), fs::canonicalize(&agents_entry))
        && link_canon == agents_entry_canon
    {
        return Some(format!(
            "skipped .claude/skills/{skill_name} because it resolves to the same target as .agents/skills/{skill_name}"
        ));
    }

    None
}

fn create_dir_symlink(target: &Path, link: &Path) -> Result<()> {
    #[cfg(unix)]
    let res = std::os::unix::fs::symlink(target, link);
    #[cfg(windows)]
    let res = std::os::windows::fs::symlink_dir(target, link);
    #[cfg(not(any(unix, windows)))]
    let res: std::io::Result<()> = Err(std::io::Error::new(
        ErrorKind::Unsupported,
        "symlinks are unsupported on this platform",
    ));

    res.with_context(|| {
        format!(
            "failed to create symlink {} -> {}",
            link.display(),
            target.display()
        )
    })
}

fn remove_symlink(link: &Path) -> Result<()> {
    #[cfg(unix)]
    let res = fs::remove_file(link);
    #[cfg(windows)]
    let res = fs::remove_dir(link).or_else(|_| fs::remove_file(link));
    #[cfg(not(any(unix, windows)))]
    let res = fs::remove_file(link);

    res.with_context(|| format!("failed to remove symlink {}", link.display()))
}

/// Relative target of the `.claude/skills/<skill_name>` symlink that [`sync_claude_skills`]
/// installs (`../../.agents/skills/<skill_name>`). Shared with the merge guard's
/// managed-artifact check so the two definitions cannot drift.
pub fn claude_skill_link_target(skill_name: &str) -> PathBuf {
    PathBuf::from("..")
        .join("..")
        .join(".agents")
        .join("skills")
        .join(skill_name)
}

/// Ensures `.claude/skills/ab-<role>` symlinks point to `../../.agents/skills/ab-<role>`
/// for all 8 canonical roles in `ALL_ROLES`, safely handling symlinked `.claude` / `.claude/skills`.
pub fn sync_claude_skills(repo_root: &Path, overwrite: bool) -> Result<ClaudeSkillSyncResult> {
    let claude_dir = repo_root.join(".claude");
    let claude_skills_dir = claude_dir.join("skills");

    match fs::symlink_metadata(&claude_dir) {
        Ok(meta) if meta.file_type().is_symlink() => {
            if claude_skills_aliases_agents_skills(repo_root) {
                return Ok(ClaudeSkillSyncResult::default());
            }
            return Ok(ClaudeSkillSyncResult {
                synced: Vec::new(),
                warnings: vec![
                    "skipped syncing .claude/skills/ab-* because .claude is a symlink not aliasing .agents/skills"
                        .to_string(),
                ],
            });
        }
        Ok(meta) if meta.is_dir() => match fs::symlink_metadata(&claude_skills_dir) {
            Ok(smeta) if smeta.file_type().is_symlink() => {
                if claude_skills_aliases_agents_skills(repo_root) {
                    return Ok(ClaudeSkillSyncResult::default());
                }
                return Ok(ClaudeSkillSyncResult {
                    synced: Vec::new(),
                    warnings: vec![
                        "skipped syncing .claude/skills/ab-* because .claude/skills is a symlink not aliasing .agents/skills"
                            .to_string(),
                    ],
                });
            }
            Ok(_) => {}
            Err(err) if err.kind() == ErrorKind::NotFound => {}
            Err(err) => {
                return Err(err)
                    .with_context(|| format!("failed to inspect {}", claude_skills_dir.display()));
            }
        },
        Ok(_) => {}
        Err(err) if err.kind() == ErrorKind::NotFound => {}
        Err(err) => {
            return Err(err).with_context(|| format!("failed to inspect {}", claude_dir.display()));
        }
    }

    // Handle reverse directory-level alias (e.g., `.agents/skills -> ../.claude/skills`).
    if claude_skills_aliases_agents_skills(repo_root) {
        return Ok(ClaudeSkillSyncResult::default());
    }

    fs::create_dir_all(&claude_skills_dir)
        .with_context(|| format!("failed to create {}", claude_skills_dir.display()))?;

    let agents_skills_dir = repo_root.join(".agents").join("skills");
    let canon_agents_skills = fs::canonicalize(&agents_skills_dir).ok();

    let mut result = ClaudeSkillSyncResult::default();
    for &role in ALL_ROLES {
        let skill_name = format!("ab-{role}");
        let link_path = claude_skills_dir.join(&skill_name);
        let expected_target = claude_skill_link_target(&skill_name);

        match fs::symlink_metadata(&link_path) {
            Err(err) if err.kind() == ErrorKind::NotFound => {
                create_dir_symlink(&expected_target, &link_path)?;
                result.synced.push(skill_name);
            }
            Err(err) => {
                return Err(err)
                    .with_context(|| format!("failed to inspect {}", link_path.display()));
            }
            Ok(meta) if meta.file_type().is_symlink() => {
                let current_target = fs::read_link(&link_path)
                    .with_context(|| format!("failed to read symlink {}", link_path.display()))?;
                if current_target == expected_target {
                    continue;
                }
                if let Some(warning) = removal_guard_warning(
                    &link_path,
                    &skill_name,
                    true,
                    &agents_skills_dir,
                    canon_agents_skills.as_deref(),
                ) {
                    result.warnings.push(warning);
                    continue;
                }
                remove_symlink(&link_path)?;
                create_dir_symlink(&expected_target, &link_path)?;
                result.synced.push(skill_name);
            }
            Ok(meta) => {
                if let Some(warning) = removal_guard_warning(
                    &link_path,
                    &skill_name,
                    false,
                    &agents_skills_dir,
                    canon_agents_skills.as_deref(),
                ) {
                    result.warnings.push(warning);
                    continue;
                }
                if !overwrite {
                    result.warnings.push(format!(
                        "preserved existing non-symlink .claude/skills/{skill_name} (re-run with --overwrite-skills to replace with symlink)"
                    ));
                    continue;
                }
                if meta.is_dir() {
                    fs::remove_dir_all(&link_path).with_context(|| {
                        format!("failed to remove directory {}", link_path.display())
                    })?;
                } else {
                    fs::remove_file(&link_path).with_context(|| {
                        format!("failed to remove file {}", link_path.display())
                    })?;
                }
                create_dir_symlink(&expected_target, &link_path)?;
                result.synced.push(skill_name);
            }
        }
    }

    Ok(result)
}

fn path_entry_exists(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(err) if matches!(err.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
            Ok(false)
        }
        Err(err) => Err(err).with_context(|| format!("failed to inspect {}", path.display())),
    }
}

/// Detects leftover Autobuild 1.x skill artifacts in `.agents/skills/` and `.claude/skills/`
/// (skipping `.claude/skills/` when it aliases `.agents/skills/`).
/// Returns deterministic repo-relative forward-slash paths (e.g. `.agents/skills/.ab-pristine`).
pub fn detect_legacy_1x_skills(repo_root: &Path) -> Result<Vec<String>> {
    let mut found = Vec::new();
    let agents_skills = repo_root.join(".agents").join("skills");

    // `.ab-pristine/` is the 2.0 baseline (ADR 017 §1): only entries that are not 2.0 roles are
    // 1.x leftovers. A non-directory `.ab-pristine` is flagged whole.
    let pristine_path = agents_skills.join(PRISTINE_DIR);
    match fs::symlink_metadata(&pristine_path) {
        Ok(meta) if meta.file_type().is_dir() => {
            let mut extras = Vec::new();
            let entries = fs::read_dir(&pristine_path)
                .with_context(|| format!("failed to read {}", pristine_path.display()))?;
            for entry in entries {
                let entry =
                    entry.with_context(|| format!("failed to read {}", pristine_path.display()))?;
                let name = entry.file_name().to_string_lossy().into_owned();
                let is_role = name
                    .strip_prefix("ab-")
                    .is_some_and(|role| ALL_ROLES.contains(&role));
                if !is_role {
                    extras.push(format!(".agents/skills/{PRISTINE_DIR}/{name}"));
                }
            }
            extras.sort();
            found.extend(extras);
        }
        Ok(_) => found.push(format!(".agents/skills/{PRISTINE_DIR}")),
        Err(err) if matches!(err.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {}
        Err(err) => {
            return Err(err)
                .with_context(|| format!("failed to inspect {}", pristine_path.display()));
        }
    }

    for &name in LEGACY_1X_SKILL_NAMES {
        if path_entry_exists(&agents_skills.join(name))? {
            found.push(format!(".agents/skills/{name}"));
        }
    }

    if !claude_skills_aliases_agents_skills(repo_root) {
        let claude_skills = repo_root.join(".claude").join("skills");
        for &name in LEGACY_1X_SKILL_NAMES {
            if path_entry_exists(&claude_skills.join(name))? {
                found.push(format!(".claude/skills/{name}"));
            }
        }
    }

    Ok(found)
}

/// Formats a human-readable non-fatal warning when legacy 1.x artifacts are present.
pub fn format_legacy_1x_skills_warning(legacy_entries: &[String]) -> Option<String> {
    if legacy_entries.is_empty() {
        return None;
    }
    Some(format!(
        "detected leftover Autobuild 1.x skill artifact(s) (not deleted automatically; inspect for local customizations and remove manually): {}",
        legacy_entries.join(", ")
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use tempfile::TempDir;

    #[test]
    fn director_skill_documents_briefing_repo_agnostically() {
        let canonical = include_str!("../skills/director/SKILL.md");

        assert!(canonical.contains("NEEDS YOUR INPUT"));
        assert!(canonical.contains("FYI"));
        assert!(canonical.contains("ab briefing show"));
        assert!(canonical.contains("ab briefing set"));
        assert!(canonical.contains("ab briefing set --clear"));
        assert!(
            canonical
                .contains("Only call `ab briefing set` when the Briefing content actually changes")
        );
        assert!(canonical.contains("Do NOT use `FYI` to repeat basic ongoing build status"));
        assert!(canonical.contains("strictly for non-obvious, high-signal information"));
        assert!(canonical.contains("Default to empty / omit `FYI` entirely"));
        assert!(!canonical.contains("<notable landed merge, bottleneck, or milestone shift>"));

        for repo_specific in ["main-v2", "autobuild-v2", "cargo test", "cargo clippy"] {
            assert!(
                !canonical.contains(repo_specific),
                "director skill must remain repo-agnostic; found `{repo_specific}`"
            );
        }

        assert_midturn_check_documented(canonical, "director");
        for trigger in ["ab merge approve", "ab build abort", "--waive-verify"] {
            assert!(canonical.contains(trigger));
        }
        assert!(canonical.contains("`--ack` is for interactive sessions only"));
        assert!(canonical.contains("ab msg read <channel> --since <id> --limit <n>"));
    }

    const MIDTURN_HEADING: &str = "## Check for Newer Messages Before Irreversible Actions";

    /// Phrases every coordinator skill's read-only newer-messages check must contain (ADR 011).
    fn assert_midturn_check_documented(skill: &str, role: &str) {
        for phrase in [
            MIDTURN_HEADING,
            "ab --json inbox",
            "pending_wakes",
            "--since <message_id minus 1> --limit 1",
            "`[#<message_id>]`",
            "--limit 50",
            "not as clearance",
            "read-only — never pass `--ack` here",
            "Never run `ab inbox --ack` mid-turn: it retires the wake, so the follow-up turn would never see the message.",
            "Stop signal only.",
        ] {
            assert!(
                skill.contains(phrase),
                "{role} skill must document the mid-turn check; missing `{phrase}`"
            );
        }
    }

    #[test]
    fn lead_skill_documents_turn_budget_churn_escalation() {
        let canonical = include_str!("../skills/lead/SKILL.md");
        assert!(canonical.contains("**Watch your turn budget for churn:**"));
        // Must match the Lead prompt's budget line.
        assert!(canonical.contains("`Turns used: N/B`"));
        assert!(canonical.contains("churning without progress"));
        assert!(canonical.contains("Escalate to `@director` in `#escalations`"));
    }

    #[test]
    fn director_skill_documents_queue_promotion_health_check_and_blocker_guard() {
        let canonical = include_str!("../skills/director/SKILL.md");
        for phrase in [
            "## Queue Promotion",
            "## Health Check",
            "**ORPHANED**",
            "`urgent` > `high` > `normal` > `low`",
            "`max_concurrent_turns`",
            "--ignore-blockers",
            "ab ticket block <id> --by <blocker_id>",
            "never replaces the metadata",
            "no post, and no `ab briefing set`",
            "A `health_check` wake carries no message by design and is never a stop signal",
            "## Intake",
            "ab build start <id> --target ab/<parent>",
            "ab ticket update <id> --status icebox",
            "`ab ticket validate`",
        ] {
            assert!(
                canonical.contains(phrase),
                "director skill missing `{phrase}`"
            );
        }
        // The section heading the skill references must match the prompt section.
        let section = crate::supervisor::health_check::format_health_check_section(
            &crate::supervisor::health_check::HealthCheckSnapshot {
                capacity_used: 0,
                capacity_total: 1,
                queue: vec![],
                builds: vec![],
                only_trigger: true,
            },
            chrono::Utc::now(),
        );
        assert!(section.starts_with("## Health Check\n"));
    }

    #[test]
    fn director_skill_documents_turn_review_notices() {
        let canonical = include_str!("../skills/director/SKILL.md");
        assert!(canonical.contains("**Turn review notices:**"));
        assert!(canonical.contains("let it run"));
        assert!(canonical.contains("nudge `@lead:<slug>`"));
        assert!(canonical.contains("`ab build abort`"));
        // The quoted notice text must track the body the daemon actually posts (ADR 013).
        let quoted = "has used N/B turns. Review whether it is making progress; it keeps running.";
        assert!(canonical.contains(quoted));
        let posted = crate::board::lifecycle::review_notice_body("x", 7, 9);
        assert!(posted.contains(&quoted.replace("N/B", "7/9")), "{posted}");
    }

    #[test]
    fn lead_skill_documents_midturn_check() {
        let canonical = include_str!("../skills/lead/SKILL.md");

        assert_midturn_check_documented(canonical, "lead");
        assert!(canonical.contains("before posting your merge request to `#merges`"));
        assert!(canonical.contains("#merges"));
        assert!(canonical.contains("ab msg read build-<slug> --since"));
        assert!(canonical.contains(
            "Run the newer-messages check (below) first; if it stops you, end the turn without posting."
        ));
        // The check section sits before Reactive Habits.
        let heading = canonical.find(MIDTURN_HEADING).unwrap();
        assert!(heading < canonical.find("## Reactive Habits").unwrap());

        for repo_specific in ["main-v2", "autobuild-v2", "cargo", "src/", "T-4"] {
            assert!(
                !canonical.contains(repo_specific),
                "lead skill must remain repo-agnostic; found `{repo_specific}`"
            );
        }
    }

    #[test]
    fn specialist_skills_document_scratch_root_guidance() {
        let skills = [
            ("planner", include_str!("../skills/planner/SKILL.md")),
            ("coder", include_str!("../skills/coder/SKILL.md")),
            ("tester", include_str!("../skills/tester/SKILL.md")),
        ];
        for (role, canonical) in skills {
            assert_eq!(Some(canonical), default_skill_content(role));
            for phrase in [
                "AB_REPO_ROOT=\"$PWD\" ab init",
                "mktemp -d",
                "inherited `AB_REPO_ROOT` doesn't match",
                "`git init` the scratch directory",
            ] {
                assert!(
                    canonical.contains(phrase),
                    "{role} skill must document scratch AB_REPO_ROOT usage; missing `{phrase}`"
                );
            }
            for repo_specific in ["main-v2", "autobuild-v2", "cargo", "src/"] {
                assert!(
                    !canonical.contains(repo_specific),
                    "{role} skill must remain repo-agnostic; found `{repo_specific}`"
                );
            }
        }
    }

    /// Phrases that must survive verbatim in forge SOPs; each matches an actual CLI example in
    /// the skill text (command and placeholder together, so a reworded example fails loudly).
    const LEAD_CODER_FORGE_PHRASES: &[&str] = &[
        "gh pr create --base <target> --head ab/<slug>",
        "ab build update --pr <url>",
        "git push --force-with-lease origin ab/<slug>",
        "gh run view <run-id> --log-failed",
        "gh pr view <url> --comments",
        "verification evidence",
        "Closes #N",
    ];

    /// Words that would tie a shipped SOP to this repository (or to one forge layout).
    const FORGE_SOP_REPO_SPECIFIC: &[&str] = &[
        "main-v2",
        "autobuild-v2",
        "cargo",
        "src/",
        "origin/main",
        "defrex",
        "T-6",
    ];

    fn assert_forge_sop_repo_agnostic(role: &str, skill: &str) {
        for repo_specific in FORGE_SOP_REPO_SPECIFIC {
            assert!(
                !skill.contains(repo_specific),
                "{role} skill must remain repo-agnostic; found `{repo_specific}`"
            );
        }
    }

    #[test]
    fn lead_and_coder_skills_document_agent_led_pr_workflow() {
        let lead = include_str!("../skills/lead/SKILL.md");
        let coder = include_str!("../skills/coder/SKILL.md");
        for (role, skill) in [("lead", lead), ("coder", coder)] {
            for phrase in LEAD_CODER_FORGE_PHRASES {
                assert!(skill.contains(phrase), "{role} skill missing `{phrase}`");
            }
            assert_forge_sop_repo_agnostic(role, skill);
            assert!(
                !skill.contains("--force "),
                "{role}: never document a bare --force"
            );
        }
        for phrase in [
            "## Pull Request Workflow (forge repos)",
            "gh pr checks <url>",
            "gh run rerun <run-id> --failed",
            "`changes_requested`",
            "`#merges`",
            "stacked PRs",
            "`upstream_unreachable`",
            "ab merge approve <slug> --local",
            "Only the verified `HEAD` may be the PR head.",
            "`sha_mismatch`",
        ] {
            assert!(lead.contains(phrase), "lead skill missing `{phrase}`");
        }
        // The PR section sits with the other workflow sections, before the newer-messages check.
        assert!(
            lead.find("## Pull Request Workflow (forge repos)").unwrap()
                < lead.find(MIDTURN_HEADING).unwrap()
        );
        assert!(coder.contains("## Pull Requests (forge repos)"));
        // The Lead SOP's CI notice wording must keep matching the router's posted text.
        let router = include_str!("forge/router.rs");
        assert!(router.contains("CI failed on {} at `{sha7}`"));
        assert!(router.contains("inspect with `gh run view --log-failed`"));
        assert!(lead.contains("CI failed on PR #n"));
        assert!(router.contains("{} New {} {} by {}{state}{quote}{url}"));
        assert!(lead.contains("New PR #n review by"));
    }

    #[test]
    fn director_skill_documents_forge_landing_and_merge_policy() {
        let director = include_str!("../skills/director/SKILL.md");
        for phrase in [
            "## Pull Requests & Forge Landing",
            "`merge_policy = \"director\"`",
            "`merge_policy = \"human\"`",
            "never `ab merge approve` a PR-backed build",
            "NEEDS YOUR INPUT: <slug> — PR #n ready for review/merge: <url>",
            "ab merge approve <slug> --local",
            "ab merge complete <slug>",
            "ab merge complete <slug> [--force]",
            "[--method <merge|squash|rebase>] [--auto]",
            "stacked PRs",
            "`upstream_unreachable`",
            "`upstream_recovered`",
            "`sha_mismatch`",
            "one PR at a time per target branch",
            "CI green",
        ] {
            assert!(
                director.contains(phrase),
                "director skill missing `{phrase}`"
            );
        }
        assert_forge_sop_repo_agnostic("director", director);
        // Merge-policy names in the SOP must be the ones config validation accepts.
        for policy in ["director", "human"] {
            let mut cfg = crate::config::Config::default();
            cfg.forge.merge_policy = policy.to_string();
            let ctx = crate::forge::PromptForgeContext {
                provider: "github".into(),
                merge_policy: cfg.forge.merge_policy.clone(),
                repo: None,
            };
            assert!(
                ctx.render_section()
                    .contains(&format!("merge_policy: `{policy}`"))
            );
        }
    }

    /// B1 (T-65 plan review): specialist prompts never carry a `## Forge` section, so the
    /// coder/reconciler SOPs must gate on the Lead's assignment or repo state, never on it.
    #[test]
    fn specialist_forge_sops_gate_on_assignment_or_repo_state_not_prompt_section() {
        let specialists = [
            ("coder", include_str!("../skills/coder/SKILL.md")),
            ("reconciler", include_str!("../skills/reconciler/SKILL.md")),
        ];
        for (role, skill) in specialists {
            for phrase in [
                "ab build show <slug>",
                "`pr:`",
                "[forge] provider",
                "autobuild.toml",
                "assignment",
                "`Forge:`",
                "keep the build local",
                "git push --force-with-lease origin ab/<slug>",
            ] {
                assert!(skill.contains(phrase), "{role} skill missing `{phrase}`");
            }
            assert!(
                !skill.contains("## Forge"),
                "{role} skill must not gate on a `## Forge` prompt section"
            );
            assert_forge_sop_repo_agnostic(role, skill);
        }
        let reconciler = include_str!("../skills/reconciler/SKILL.md");
        assert!(reconciler.contains("do not force it; report to the Lead"));

        // The Lead is told to hand forge context to specialists, with local-only precedence.
        let lead = include_str!("../skills/lead/SKILL.md");
        assert!(
            lead.contains("every `coder` and `reconciler` assignment must include a `Forge:` line")
        );
        assert!(lead.contains("keep this build local; do not push or open a PR"));
        assert!(lead.contains("always wins over the repo's provider"));

        // `runner::tests::specialist_prompt_has_no_forge_section_but_keeps_forge_assignment`
        // pins the prompt-side assumption this gate rests on.
    }

    #[test]
    fn all_role_skills_document_ticket_links() {
        let skills = [
            ("director", include_str!("../skills/director/SKILL.md")),
            ("lead", include_str!("../skills/lead/SKILL.md")),
            ("planner", include_str!("../skills/planner/SKILL.md")),
            (
                "plan-reviewer",
                include_str!("../skills/plan-reviewer/SKILL.md"),
            ),
            ("coder", include_str!("../skills/coder/SKILL.md")),
            (
                "code-reviewer",
                include_str!("../skills/code-reviewer/SKILL.md"),
            ),
            ("tester", include_str!("../skills/tester/SKILL.md")),
            ("reconciler", include_str!("../skills/reconciler/SKILL.md")),
        ];
        assert_eq!(skills.len(), ALL_ROLES.len());
        let roles: Vec<&str> = skills.iter().map(|(r, _)| *r).collect();
        assert_eq!(roles, ALL_ROLES, "cover every role");
        for (role, canonical) in skills {
            assert_eq!(Some(canonical), default_skill_content(role));
            assert!(
                canonical.contains("`[<id>](ticket:<id>)`"),
                "{role} skill must document internal ticket links"
            );
            assert_forge_sop_repo_agnostic(role, canonical);
        }
        for (role, canonical) in &skills[..2] {
            for phrase in [
                "## Ticket References",
                "`[<id>: <short title>](ticket:<id>)`",
                "`[#42](ticket:#42)`",
                "`#general` Briefing items (`NEEDS YOUR INPUT` / `FYI`)",
                "ticket bodies",
            ] {
                assert!(
                    canonical.contains(phrase),
                    "{role} skill missing `{phrase}`"
                );
            }
        }
        for (role, canonical) in &skills[2..] {
            assert!(
                canonical.contains("in `#build-<slug>` reports"),
                "{role} skill must scope ticket links to build reports"
            );
        }
    }

    /// ADR 017 §3: the one-line merge note every canonical skill carries right after its
    /// frontmatter. Promote out of `cfg(test)` once upgrade code (`ab skills upgrade --check`)
    /// needs it.
    const SKILL_MERGE_NOTE: &str = "<!-- Vendored from Autobuild and three-way merged on upgrade. Put repository policy in \"## Repository Customizations\" at the end of this file; change the text above it only to deliberately change a default. -->";

    /// ADR 017 §3: the customization slot every canonical skill ends with, from its heading to
    /// the end of the file. Repositories add their policy below the placeholder.
    const SKILL_CUSTOMIZATIONS_SECTION: &str = "## Repository Customizations\n\nThis section holds this repository's policy for this role.\nWhere it conflicts with the defaults above, this section takes precedence.\n";

    /// ADR 017 §3: every shipped skill keeps the merge-friendly contract (merge note right after
    /// the frontmatter, `## Repository Customizations` placeholder as the last section) so
    /// three-way skill upgrades rarely conflict. See `skills/README.md`.
    #[test]
    fn canonical_skills_are_merge_friendly() {
        for &role in ALL_ROLES {
            let skill = default_skill_content(role).unwrap();
            let after_open = skill
                .strip_prefix("---\n")
                .unwrap_or_else(|| panic!("{role} skill must open with frontmatter"));
            let close = after_open
                .find("\n---\n")
                .unwrap_or_else(|| panic!("{role} skill frontmatter must close"));
            let frontmatter = &after_open[..close];
            assert!(
                frontmatter
                    .lines()
                    .any(|line| line == format!("name: ab-{role}")),
                "{role} skill frontmatter must name `ab-{role}`"
            );
            let body = &after_open[close + "\n---\n".len()..];
            assert!(
                body.starts_with(&format!("{SKILL_MERGE_NOTE}\n")),
                "{role} skill must carry the merge note on the line right after its frontmatter"
            );
            assert!(
                skill.ends_with(&format!("\n\n{SKILL_CUSTOMIZATIONS_SECTION}")),
                "{role} skill must end with the unedited `## Repository Customizations` placeholder"
            );

            let mut in_fence = false;
            let mut headings = Vec::new();
            for line in body.lines() {
                if line.trim_start().starts_with("```") {
                    in_fence = !in_fence;
                } else if !in_fence && line.starts_with('#') {
                    headings.push(line);
                }
            }
            assert!(!in_fence, "{role} skill has an unclosed code fence");
            assert_eq!(
                headings.last(),
                Some(&"## Repository Customizations"),
                "{role} skill: `## Repository Customizations` must be the last section"
            );
            assert_eq!(
                headings
                    .iter()
                    .filter(|h| **h == "## Repository Customizations")
                    .count(),
                1,
                "{role} skill must have exactly one `## Repository Customizations` heading"
            );
        }
    }

    /// ADR 017 §4: the Director, Lead, reconciler and code-reviewer document skill-upgrade builds.
    #[test]
    fn skills_document_skill_upgrade_builds() {
        let cases: &[(&str, &[&str])] = &[
            (
                "director",
                &[
                    "## Skill Upgrades",
                    "`Autobuild skill upgrade available`",
                    "it is not a ticket, so follow Skill Upgrades instead",
                    "wake reason `skill_upgrade`",
                    "no user approval is needed",
                    "ab ticket create \"Upgrade Autobuild skills to <version>\" --body \"$(ab skills upgrade --ticket-body)\" --status ready",
                    "ab ticket update <id> --title \"Upgrade Autobuild skills to <version>\" --body \"$(ab skills upgrade --ticket-body)\"",
                    "Add a Briefing `FYI` only if the merge request says `reconciler` resolved conflicts",
                ],
            ),
            (
                "lead",
                &[
                    "## Skill Upgrade Builds",
                    "**Workflow exception:**",
                    "## Lead procedure",
                    "ab skills upgrade --ticket-body",
                    "## Reconciler handoff` section pasted verbatim",
                    "## Code review` section pasted verbatim",
                ],
            ),
            (
                "reconciler",
                &[
                    "## Skill-Merge Resolution (skill upgrade builds)",
                    "follow Skill-Merge Resolution instead of steps 1–2",
                    "only inside a conflict hunk gives no exemption",
                ],
            ),
            ("code-reviewer", &["**Skill-upgrade diffs**"]),
        ];
        for (role, phrases) in cases {
            let skill = default_skill_content(role).unwrap();
            for phrase in *phrases {
                assert!(skill.contains(phrase), "{role} skill lacks `{phrase}`");
            }
        }
    }

    /// The skill summaries and the binary-shipped procedure (single source of truth) name the
    /// same key commands, so they cannot silently drift apart.
    #[test]
    fn skill_upgrade_sections_match_the_embedded_procedure() {
        let procedure = crate::skill_upgrade::procedure::UPGRADE_PROCEDURE_TEMPLATE;
        let lead = default_skill_content("lead").unwrap();
        let reconciler = default_skill_content("reconciler").unwrap();
        for (skill, commands) in [
            (
                lead,
                &[
                    "ab skills upgrade --json",
                    "ab skills upgrade --check",
                    "ab verify",
                    "#escalations",
                    "Upgrade Autobuild skills to",
                    "Stage only the skill paths that exist and changed",
                    "Commit only when the index has staged changes (`git diff --cached --quiet` exits non-zero)",
                    "skip the commit and go straight to step 3",
                ][..],
            ),
            (
                reconciler,
                &[
                    "## Repository Customizations",
                    "git log -p",
                    "advances the baseline",
                    "copy `incoming` to `pristine_path`",
                    ".autobuild/skills-upgrade/",
                    "ab skills upgrade --check",
                ][..],
            ),
        ] {
            for command in commands {
                assert!(procedure.contains(command), "procedure lacks `{command}`");
                assert!(skill.contains(command), "skill lacks `{command}`");
            }
        }
    }

    /// forge.md §7.1: every role that posts on PRs tags its posts so the host can drop them.
    #[test]
    fn forge_skills_require_agent_attribution() {
        for role in ["lead", "coder", "reconciler", "director"] {
            let skill = default_skill_content(role).unwrap();
            for phrase in [
                "**Tag every PR comment and review.**",
                &format!("`🤖 Autobuild · {role} · <slug>`"),
                "`<!-- autobuild -->`",
                "turn off visible agent identification",
                "Never post untagged",
                "always pass `--body`",
            ] {
                assert!(skill.contains(phrase), "{role} skill missing `{phrase}`");
            }
            assert_forge_sop_repo_agnostic(role, skill);
        }
        // The literals must be the ones the adapter matches on.
        let model = include_str!("../crates/ab-forge-github/src/model.rs");
        assert!(model.contains(r#"first.starts_with("🤖 Autobuild")"#));
        assert!(model.contains(r#"first.contains("<!-- autobuild -->")"#));
        assert!(include_str!("forge/router.rs").contains("ev.agent_authored"));
    }

    #[test]
    fn install_default_skills_vendors_midturn_check() {
        let tmp = TempDir::new().unwrap();
        install_default_skills(tmp.path(), false).unwrap();
        for role in ["director", "lead"] {
            let vendored = fs::read_to_string(
                tmp.path()
                    .join(".agents")
                    .join("skills")
                    .join(format!("ab-{role}"))
                    .join("SKILL.md"),
            )
            .unwrap();
            assert_eq!(Some(vendored.as_str()), default_skill_content(role));
            assert!(vendored.contains(MIDTURN_HEADING));
            assert!(vendored.contains("ab --json inbox"));
        }
    }

    #[test]
    fn legacy_1x_skill_names_do_not_overlap_canonical_2x_roles() {
        assert_eq!(LEGACY_1X_SKILL_NAMES.len(), 14);
        let canonical_2x: Vec<String> = ALL_ROLES.iter().map(|r| format!("ab-{r}")).collect();
        for &legacy in LEGACY_1X_SKILL_NAMES {
            assert!(
                !canonical_2x.iter().any(|c| c == legacy),
                "legacy 1.x skill `{legacy}` must not overlap canonical 2.0 roles"
            );
        }
    }

    #[test]
    fn sync_claude_skills_creates_relative_symlinks_and_is_idempotent() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        install_default_skills(root, false).unwrap();

        let first = sync_claude_skills(root, false).unwrap();
        assert_eq!(first.synced.len(), ALL_ROLES.len());
        assert!(first.warnings.is_empty());

        for &role in ALL_ROLES {
            let skill_name = format!("ab-{role}");
            assert!(first.synced.contains(&skill_name));
            let link = root.join(".claude").join("skills").join(&skill_name);
            let meta = fs::symlink_metadata(&link).unwrap();
            assert!(meta.file_type().is_symlink());
            let expected_target = PathBuf::from("..")
                .join("..")
                .join(".agents")
                .join("skills")
                .join(&skill_name);
            assert_eq!(fs::read_link(&link).unwrap(), expected_target);
            let content = fs::read_to_string(link.join("SKILL.md")).unwrap();
            assert_eq!(content, default_skill_content(role).unwrap());
        }

        // Re-running is idempotent: nothing synced, no warnings.
        let second = sync_claude_skills(root, false).unwrap();
        assert!(second.synced.is_empty());
        assert!(second.warnings.is_empty());
    }

    #[test]
    fn sync_claude_skills_updates_dangling_and_outdated_symlinks_without_overwrite() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        install_default_skills(root, false).unwrap();

        let claude_skills = root.join(".claude").join("skills");
        fs::create_dir_all(&claude_skills).unwrap();

        // Broken / dangling symlink at ab-coder.
        create_dir_symlink(
            Path::new("../../.agents/skills/does-not-exist"),
            &claude_skills.join("ab-coder"),
        )
        .unwrap();

        // Outdated absolute symlink pointing to .agents/skills/ab-lead.
        let abs_lead = root.join(".agents").join("skills").join("ab-lead");
        create_dir_symlink(&abs_lead, &claude_skills.join("ab-lead")).unwrap();

        let res = sync_claude_skills(root, false).unwrap();
        assert!(res.warnings.is_empty());
        assert!(res.synced.contains(&"ab-coder".to_string()));
        assert!(res.synced.contains(&"ab-lead".to_string()));

        assert_eq!(
            fs::read_link(claude_skills.join("ab-coder")).unwrap(),
            PathBuf::from("../../.agents/skills/ab-coder")
        );
        assert_eq!(
            fs::read_link(claude_skills.join("ab-lead")).unwrap(),
            PathBuf::from("../../.agents/skills/ab-lead")
        );
        assert!(abs_lead.join("SKILL.md").exists());
    }

    #[test]
    fn sync_claude_skills_preserves_non_symlink_file_and_dir_until_overwrite() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        install_default_skills(root, false).unwrap();

        let claude_skills = root.join(".claude").join("skills");
        fs::create_dir_all(&claude_skills).unwrap();

        // Regular file at ab-director.
        let custom_file = claude_skills.join("ab-director");
        fs::write(&custom_file, "custom director file").unwrap();

        // Real directory at ab-tester with custom SKILL.md.
        let custom_dir = claude_skills.join("ab-tester");
        fs::create_dir_all(&custom_dir).unwrap();
        fs::write(custom_dir.join("SKILL.md"), "custom tester skill").unwrap();

        // Without overwrite: both preserved, other 6 synced, 2 warnings.
        let res = sync_claude_skills(root, false).unwrap();
        assert_eq!(res.synced.len(), ALL_ROLES.len() - 2);
        assert!(!res.synced.contains(&"ab-director".to_string()));
        assert!(!res.synced.contains(&"ab-tester".to_string()));
        assert_eq!(res.warnings.len(), 2);
        assert!(res.warnings.iter().any(|w| w.contains("ab-director")));
        assert!(res.warnings.iter().any(|w| w.contains("ab-tester")));
        assert!(
            !fs::symlink_metadata(&custom_file)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(
            fs::read_to_string(&custom_file).unwrap(),
            "custom director file"
        );
        assert!(
            !fs::symlink_metadata(&custom_dir)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(
            fs::read_to_string(custom_dir.join("SKILL.md")).unwrap(),
            "custom tester skill"
        );

        // With overwrite: both replaced by valid relative symlinks, no warnings.
        let res_ow = sync_claude_skills(root, true).unwrap();
        assert_eq!(res_ow.synced, vec!["ab-director", "ab-tester"]);
        assert!(res_ow.warnings.is_empty());
        assert_eq!(
            fs::read_link(&custom_file).unwrap(),
            PathBuf::from("../../.agents/skills/ab-director")
        );
        assert_eq!(
            fs::read_link(&custom_dir).unwrap(),
            PathBuf::from("../../.agents/skills/ab-tester")
        );
        assert_eq!(
            fs::read_to_string(custom_dir.join("SKILL.md")).unwrap(),
            default_skill_content("tester").unwrap()
        );
    }

    #[test]
    fn sync_claude_skills_treats_directory_symlink_alias_as_satisfied_even_with_overwrite() {
        // Case 1: `.claude/skills -> ../.agents/skills`
        {
            let tmp = TempDir::new().unwrap();
            let root = tmp.path();
            install_default_skills(root, false).unwrap();
            fs::create_dir_all(root.join(".claude")).unwrap();
            create_dir_symlink(
                Path::new("../.agents/skills"),
                &root.join(".claude").join("skills"),
            )
            .unwrap();

            for overwrite in [false, true] {
                let res = sync_claude_skills(root, overwrite).unwrap();
                assert!(res.synced.is_empty(), "overwrite={overwrite}");
                assert!(res.warnings.is_empty(), "overwrite={overwrite}");
                assert_eq!(
                    fs::read_link(root.join(".claude").join("skills")).unwrap(),
                    PathBuf::from("../.agents/skills")
                );
                for &role in ALL_ROLES {
                    let skill_dir = root
                        .join(".agents")
                        .join("skills")
                        .join(format!("ab-{role}"));
                    assert!(
                        !fs::symlink_metadata(&skill_dir)
                            .unwrap()
                            .file_type()
                            .is_symlink()
                    );
                    assert_eq!(
                        fs::read_to_string(skill_dir.join("SKILL.md")).unwrap(),
                        default_skill_content(role).unwrap()
                    );
                }
            }

            // Legacy detection does not double-report through the alias.
            fs::create_dir_all(root.join(".agents").join("skills").join("ab-plan")).unwrap();
            let legacy = detect_legacy_1x_skills(root).unwrap();
            assert_eq!(legacy, vec![".agents/skills/ab-plan"]);
        }

        // Case 2: `.claude -> .agents`
        {
            let tmp = TempDir::new().unwrap();
            let root = tmp.path();
            install_default_skills(root, false).unwrap();
            create_dir_symlink(Path::new(".agents"), &root.join(".claude")).unwrap();

            for overwrite in [false, true] {
                let res = sync_claude_skills(root, overwrite).unwrap();
                assert!(res.synced.is_empty(), "overwrite={overwrite}");
                assert!(res.warnings.is_empty(), "overwrite={overwrite}");
                for &role in ALL_ROLES {
                    let skill_md = root
                        .join(".agents")
                        .join("skills")
                        .join(format!("ab-{role}"))
                        .join("SKILL.md");
                    assert_eq!(
                        fs::read_to_string(&skill_md).unwrap(),
                        default_skill_content(role).unwrap()
                    );
                }
            }
        }

        // Case 3: Reverse alias `.agents/skills -> ../.claude/skills`
        {
            let tmp = TempDir::new().unwrap();
            let root = tmp.path();
            fs::create_dir_all(root.join(".claude").join("skills")).unwrap();
            fs::create_dir_all(root.join(".agents")).unwrap();
            create_dir_symlink(
                Path::new("../.claude/skills"),
                &root.join(".agents").join("skills"),
            )
            .unwrap();
            // Seed the alias target directly: the installer never writes through a symlinked
            // `.agents/skills` (ADR 017 path safety).
            for &role in ALL_ROLES {
                let dir = root
                    .join(".claude")
                    .join("skills")
                    .join(format!("ab-{role}"));
                fs::create_dir_all(&dir).unwrap();
                fs::write(dir.join("SKILL.md"), default_skill_content(role).unwrap()).unwrap();
            }
            let report = install_default_skills(root, false).unwrap();
            assert!(report.installed.is_empty());
            assert_eq!(report.warnings.len(), 1, "{:?}", report.warnings);
            assert!(
                report.warnings[0].starts_with(
                    "skipped installing Autobuild skills: .agents/skills is a symlink"
                ),
                "{}",
                report.warnings[0]
            );
            assert!(!root.join(".claude/skills").join(PRISTINE_DIR).exists());

            let res = sync_claude_skills(root, true).unwrap();
            assert!(res.synced.is_empty());
            assert!(res.warnings.is_empty());
            for &role in ALL_ROLES {
                let skill_md = root
                    .join(".claude")
                    .join("skills")
                    .join(format!("ab-{role}"))
                    .join("SKILL.md");
                assert_eq!(
                    fs::read_to_string(&skill_md).unwrap(),
                    default_skill_content(role).unwrap()
                );
            }
        }
    }

    #[test]
    fn sync_claude_skills_warns_and_skips_external_and_dangling_claude_symlinks() {
        let non_claude_cfg = Config::from_toml_bytes(
            b"base_branch = \"main\"\n[director]\nrunner = \"agy\"\n[roles.default]\nrunner = \"agy\"\n",
            Path::new("autobuild.toml"),
        )
        .unwrap();

        // Case A: `.claude` symlinked to an external temp directory outside the repo.
        {
            let tmp = TempDir::new().unwrap();
            let ext = TempDir::new().unwrap();
            let root = tmp.path();
            install_default_skills(root, false).unwrap();
            create_dir_symlink(ext.path(), &root.join(".claude")).unwrap();

            assert!(should_sync_claude_skills(root, &non_claude_cfg));
            let res = sync_claude_skills(root, true).unwrap();
            assert!(res.synced.is_empty());
            assert_eq!(res.warnings.len(), 1);
            assert!(res.warnings[0].contains(".claude"));
            assert!(
                fs::read_dir(ext.path()).unwrap().next().is_none(),
                "must not write anything inside external symlink target"
            );
        }

        // Case B: `.claude` is a dangling symlink (even with non-claude config).
        {
            let tmp = TempDir::new().unwrap();
            let root = tmp.path();
            install_default_skills(root, false).unwrap();
            create_dir_symlink(Path::new("does-not-exist"), &root.join(".claude")).unwrap();

            assert!(should_sync_claude_skills(root, &non_claude_cfg));
            let res = sync_claude_skills(root, false).unwrap();
            assert!(res.synced.is_empty());
            assert_eq!(res.warnings.len(), 1);
            assert!(res.warnings[0].contains(".claude"));
        }

        // Case C: `.claude` is a real dir and `.claude/skills` is a dangling symlink.
        {
            let tmp = TempDir::new().unwrap();
            let root = tmp.path();
            install_default_skills(root, false).unwrap();
            fs::create_dir_all(root.join(".claude")).unwrap();
            create_dir_symlink(
                Path::new("../nonexistent-skills"),
                &root.join(".claude").join("skills"),
            )
            .unwrap();

            let res = sync_claude_skills(root, true).unwrap();
            assert!(res.synced.is_empty());
            assert_eq!(res.warnings.len(), 1);
            assert!(res.warnings[0].contains(".claude/skills"));
        }
    }

    #[test]
    fn sync_claude_skills_preserves_per_entry_reverse_symlink_under_overwrite() {
        // H1: `.agents/skills/ab-director -> ../../.claude/skills/ab-director` with a real
        // directory at `.claude/skills/ab-director`. Under overwrite=true, must NOT remove
        // `.claude/skills/ab-director` or create a self-referential symlink loop.
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();

        let claude_director = root.join(".claude").join("skills").join("ab-director");
        fs::create_dir_all(&claude_director).unwrap();
        fs::write(
            claude_director.join("SKILL.md"),
            "hand-migrated director skill",
        )
        .unwrap();

        let agents_skills = root.join(".agents").join("skills");
        fs::create_dir_all(&agents_skills).unwrap();
        create_dir_symlink(
            Path::new("../../.claude/skills/ab-director"),
            &agents_skills.join("ab-director"),
        )
        .unwrap();

        let report = install_default_skills(root, false).unwrap();
        assert!(!report.installed.contains(&"ab-director".to_string()));
        assert_eq!(report.installed.len(), ALL_ROLES.len() - 1);
        assert_eq!(report.warnings.len(), 1, "{:?}", report.warnings);
        assert!(report.warnings[0].starts_with(
            "skipped installing ab-director: .agents/skills/ab-director is a symlink"
        ));
        assert!(
            !agents_skills
                .join(PRISTINE_DIR)
                .join("ab-director")
                .exists()
        );
        assert!(
            agents_skills
                .join(PRISTINE_DIR)
                .join("ab-coder/SKILL.md")
                .exists()
        );

        let res = sync_claude_skills(root, true).unwrap();
        assert!(!res.synced.contains(&"ab-director".to_string()));
        assert_eq!(res.synced.len(), ALL_ROLES.len() - 1);
        assert_eq!(res.warnings.len(), 1);
        assert!(res.warnings[0].contains("ab-director"));

        // Real directory and SKILL.md survive untouched.
        let meta = fs::symlink_metadata(&claude_director).unwrap();
        assert!(meta.is_dir() && !meta.file_type().is_symlink());
        assert_eq!(
            fs::read_to_string(claude_director.join("SKILL.md")).unwrap(),
            "hand-migrated director skill"
        );
    }

    #[test]
    fn detect_legacy_1x_skills_finds_pristine_dirs_files_and_dangling_symlinks_only() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        install_default_skills(root, false).unwrap();

        let agents_skills = root.join(".agents").join("skills");
        let claude_skills = root.join(".claude").join("skills");
        // 2.0 baselines (written by install) are not leftovers; non-role entries are.
        assert!(
            agents_skills
                .join(".ab-pristine/ab-coder/SKILL.md")
                .exists()
        );
        fs::create_dir_all(agents_skills.join(".ab-pristine/ab-plan")).unwrap();
        fs::write(agents_skills.join(".ab-pristine/notes.txt"), "x").unwrap();
        fs::create_dir_all(agents_skills.join("ab-plan")).unwrap();
        fs::create_dir_all(agents_skills.join("verify-acceptance")).unwrap();
        fs::create_dir_all(&claude_skills).unwrap();
        create_dir_symlink(
            Path::new("../../.agents/skills/ab-tickets"),
            &claude_skills.join("ab-tickets"),
        )
        .unwrap();

        let detected = detect_legacy_1x_skills(root).unwrap();
        assert_eq!(
            detected,
            vec![
                ".agents/skills/.ab-pristine/ab-plan",
                ".agents/skills/.ab-pristine/notes.txt",
                ".agents/skills/ab-plan",
                ".claude/skills/ab-tickets",
            ]
        );

        let warning = format_legacy_1x_skills_warning(&detected).unwrap();
        assert!(warning.contains(".agents/skills/.ab-pristine/ab-plan"));
        assert!(warning.contains(".agents/skills/ab-plan"));
        assert!(warning.contains(".claude/skills/ab-tickets"));
        assert!(warning.contains("not deleted automatically"));

        // Verify nothing was deleted.
        assert!(agents_skills.join(".ab-pristine").exists());
        assert!(agents_skills.join("ab-plan").exists());
        assert!(fs::symlink_metadata(claude_skills.join("ab-tickets")).is_ok());
        assert!(agents_skills.join("verify-acceptance").exists());
        assert!(agents_skills.join("ab-director").exists());

        assert!(format_legacy_1x_skills_warning(&[]).is_none());
    }

    #[test]
    fn detect_legacy_flags_a_non_directory_pristine_entry_whole() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        fs::create_dir_all(root.join(".agents/skills")).unwrap();
        fs::write(root.join(".agents/skills/.ab-pristine"), "x").unwrap();
        assert_eq!(
            detect_legacy_1x_skills(root).unwrap(),
            vec![".agents/skills/.ab-pristine"]
        );
        // Only 2.0 baselines: nothing to report.
        let tmp = TempDir::new().unwrap();
        install_default_skills(tmp.path(), false).unwrap();
        assert!(detect_legacy_1x_skills(tmp.path()).unwrap().is_empty());
    }

    #[test]
    fn install_records_pristine_baseline_equal_to_embedded() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        let report = install_default_skills(root, false).unwrap();
        assert_eq!(report.installed.len(), ALL_ROLES.len());
        assert!(report.warnings.is_empty());
        for &role in ALL_ROLES {
            let baseline = root
                .join(".agents/skills")
                .join(PRISTINE_DIR)
                .join(format!("ab-{role}/SKILL.md"));
            assert_eq!(
                fs::read_to_string(baseline).unwrap(),
                default_skill_content(role).unwrap()
            );
        }
        // `.claude/skills` links never target the baseline.
        sync_claude_skills(root, false).unwrap();
        for entry in fs::read_dir(root.join(".claude/skills")).unwrap() {
            let target = fs::read_link(entry.unwrap().path()).unwrap();
            assert!(
                !target.to_string_lossy().contains(PRISTINE_DIR),
                "{target:?}"
            );
        }
        assert!(!root.join(".claude/skills").join(PRISTINE_DIR).exists());
    }

    #[test]
    fn customized_live_skill_gets_no_baseline_and_overwrite_resets_it() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        let coder = root.join(".agents/skills/ab-coder/SKILL.md");
        fs::create_dir_all(coder.parent().unwrap()).unwrap();
        fs::write(&coder, "custom\n").unwrap();
        let report = install_default_skills(root, false).unwrap();
        assert!(!report.installed.contains(&"ab-coder".to_string()));
        assert_eq!(fs::read_to_string(&coder).unwrap(), "custom\n");
        let base_dir = root
            .join(".agents/skills")
            .join(PRISTINE_DIR)
            .join("ab-coder");
        assert!(!base_dir.exists());

        // Tampered baseline + an extra file: overwrite restores both trees exactly.
        fs::create_dir_all(&base_dir).unwrap();
        fs::write(base_dir.join("SKILL.md"), "tampered\n").unwrap();
        fs::write(base_dir.join("extra.md"), "extra\n").unwrap();
        let report = install_default_skills(root, true).unwrap();
        assert_eq!(report.installed.len(), ALL_ROLES.len());
        assert!(report.warnings.is_empty(), "{:?}", report.warnings);
        let expected = default_skill_content("coder").unwrap();
        assert_eq!(fs::read_to_string(&coder).unwrap(), expected);
        assert_eq!(
            fs::read_to_string(base_dir.join("SKILL.md")).unwrap(),
            expected
        );
        assert!(!base_dir.join("extra.md").exists());
    }

    #[cfg(unix)]
    #[test]
    fn install_new_files_are_0644_and_overwrite_keeps_mode() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        install_default_skills(root, false).unwrap();
        let coder = root.join(".agents/skills/ab-coder/SKILL.md");
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&coder), 0o644);
        assert_eq!(
            mode(&root.join(".agents/skills/.ab-pristine/ab-coder/SKILL.md")),
            0o644
        );
        fs::set_permissions(&coder, fs::Permissions::from_mode(0o600)).unwrap();
        install_default_skills(root, true).unwrap();
        assert_eq!(mode(&coder), 0o600);
    }

    /// Every installed role other than `skipped` has live + baseline equal to the embedded skill.
    fn assert_other_roles_installed(root: &Path, skipped: &str) {
        for &role in ALL_ROLES.iter().filter(|r| **r != skipped) {
            let live = root.join(format!(".agents/skills/ab-{role}/SKILL.md"));
            let base = root.join(format!(".agents/skills/.ab-pristine/ab-{role}/SKILL.md"));
            let expected = default_skill_content(role).unwrap();
            assert_eq!(fs::read_to_string(live).unwrap(), expected, "{role}");
            assert_eq!(fs::read_to_string(base).unwrap(), expected, "{role}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn install_never_writes_through_live_symlinks() {
        use std::os::unix::fs::symlink;
        for overwrite in [false, true] {
            // 1. Live leaf symlink to an outside file.
            let tmp = TempDir::new().unwrap();
            let outside = TempDir::new().unwrap();
            let root = tmp.path();
            let outside_file = outside.path().join("f.md");
            fs::write(&outside_file, "OUTSIDE").unwrap();
            let leaf = root.join(".agents/skills/ab-coder/SKILL.md");
            fs::create_dir_all(leaf.parent().unwrap()).unwrap();
            symlink(&outside_file, &leaf).unwrap();
            let report = install_default_skills(root, overwrite).unwrap();
            assert_eq!(fs::read_to_string(&outside_file).unwrap(), "OUTSIDE");
            assert_eq!(fs::read_link(&leaf).unwrap(), outside_file);
            assert_eq!(report.warnings.len(), 1, "{:?}", report.warnings);
            assert!(report.warnings[0].starts_with(
                "skipped installing ab-coder: .agents/skills/ab-coder/SKILL.md is a symlink"
            ));
            assert!(!root.join(".agents/skills/.ab-pristine/ab-coder").exists());
            assert!(!report.installed.contains(&"ab-coder".to_string()));
            assert_other_roles_installed(root, "coder");

            // 2. Dangling leaf: nothing is created at the target.
            let tmp = TempDir::new().unwrap();
            let outside = TempDir::new().unwrap();
            let root = tmp.path();
            let missing = outside.path().join("missing.md");
            let leaf = root.join(".agents/skills/ab-coder/SKILL.md");
            fs::create_dir_all(leaf.parent().unwrap()).unwrap();
            symlink(&missing, &leaf).unwrap();
            let report = install_default_skills(root, overwrite).unwrap();
            assert!(!missing.exists(), "overwrite={overwrite}");
            assert!(report.warnings[0].contains("is a dangling symlink"));
            assert!(!root.join(".agents/skills/.ab-pristine/ab-coder").exists());
            assert_other_roles_installed(root, "coder");

            // 3. Live role dir symlink to an empty outside dir.
            let tmp = TempDir::new().unwrap();
            let outside = TempDir::new().unwrap();
            let root = tmp.path();
            fs::create_dir_all(root.join(".agents/skills")).unwrap();
            symlink(outside.path(), root.join(".agents/skills/ab-coder")).unwrap();
            let report = install_default_skills(root, overwrite).unwrap();
            assert!(fs::read_dir(outside.path()).unwrap().next().is_none());
            assert!(
                report.warnings[0].starts_with(
                    "skipped installing ab-coder: .agents/skills/ab-coder is a symlink"
                )
            );
            assert_other_roles_installed(root, "coder");

            // 4. Shared parents: `.agents/skills` and `.agents` symlinked outside.
            for shared in [".agents/skills", ".agents"] {
                let tmp = TempDir::new().unwrap();
                let outside = TempDir::new().unwrap();
                let root = tmp.path();
                fs::create_dir_all(root.join(".agents")).unwrap();
                if shared == ".agents" {
                    fs::remove_dir(root.join(".agents")).unwrap();
                }
                symlink(outside.path(), root.join(shared)).unwrap();
                let report = install_default_skills(root, overwrite).unwrap();
                assert!(report.installed.is_empty(), "{shared}");
                assert_eq!(report.warnings.len(), 1, "{shared}: {:?}", report.warnings);
                assert!(report.warnings[0].contains(&format!("{shared} is a symlink")));
                assert!(
                    fs::read_dir(outside.path()).unwrap().next().is_none(),
                    "{shared}"
                );
            }

            // 5. Baseline-only: `.ab-pristine` symlinked outside; live still installs.
            let tmp = TempDir::new().unwrap();
            let outside = TempDir::new().unwrap();
            let root = tmp.path();
            fs::create_dir_all(root.join(".agents/skills")).unwrap();
            symlink(outside.path(), root.join(".agents/skills/.ab-pristine")).unwrap();
            let report = install_default_skills(root, overwrite).unwrap();
            assert_eq!(report.installed.len(), ALL_ROLES.len());
            assert_eq!(report.warnings.len(), 1, "{:?}", report.warnings);
            assert!(
                report.warnings[0]
                    .starts_with("baseline not recorded: .agents/skills/.ab-pristine is a symlink")
            );
            assert!(fs::read_dir(outside.path()).unwrap().next().is_none());
            assert!(root.join(".agents/skills/ab-coder/SKILL.md").is_file());
        }
    }

    #[cfg(unix)]
    #[test]
    fn overwrite_never_resets_a_redirected_role_baseline() {
        use std::os::unix::fs::symlink;
        let tmp = TempDir::new().unwrap();
        let outside = TempDir::new().unwrap();
        let root = tmp.path();
        install_default_skills(root, false).unwrap();
        let base = root.join(".agents/skills/.ab-pristine/ab-coder");
        fs::remove_dir_all(&base).unwrap();
        fs::write(outside.path().join("x"), "keep").unwrap();
        symlink(outside.path(), &base).unwrap();
        fs::write(root.join(".agents/skills/ab-coder/SKILL.md"), "custom\n").unwrap();
        let report = install_default_skills(root, true).unwrap();
        assert_eq!(
            fs::read_to_string(root.join(".agents/skills/ab-coder/SKILL.md")).unwrap(),
            default_skill_content("coder").unwrap()
        );
        assert_eq!(
            fs::read_to_string(outside.path().join("x")).unwrap(),
            "keep"
        );
        assert_eq!(fs::read_dir(outside.path()).unwrap().count(), 1);
        assert_eq!(report.warnings.len(), 1, "{:?}", report.warnings);
        assert!(report.warnings[0].starts_with("baseline not reset for ab-coder"));
    }
}
