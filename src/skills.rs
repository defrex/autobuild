use std::collections::BTreeMap;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

use crate::skill_fs::{self, Expect, Node, PathFault};

pub const LEGACY_1X_SKILL_NAMES: &[&str] = &[
    "ab-code-review",
    "ab-finalize",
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

/// Distributed skills that are not roles: vendored to `.agents/skills/ab-<name>/`, baselined,
/// upgraded and linked from `.claude/skills/` exactly like role skills, but never actors. They are
/// absent from [`ALL_ROLES`], [`SPECIALIST_ROLES`], `[roles.*]` and runner-override scopes, so
/// `ab spawn <name>`, `[roles.<name>]` and `ab runner override <name>` stay rejected.
pub const NON_ROLE_SKILLS: &[&str] = &["guide", "tickets"];

/// Every file of a non-role skill (`/`-separated path relative to the skill dir, bytes).
fn non_role_skill_files(name: &str) -> &'static [(&'static str, &'static str)] {
    match name {
        "guide" => &[
            ("SKILL.md", include_str!("../skills/guide/SKILL.md")),
            (
                "references/cli.md",
                include_str!("../skills/guide/references/cli.md"),
            ),
            (
                "references/config.md",
                include_str!("../skills/guide/references/config.md"),
            ),
            (
                "references/cookbook.md",
                include_str!("../skills/guide/references/cookbook.md"),
            ),
            (
                "references/custom-runners.md",
                include_str!("../skills/guide/references/custom-runners.md"),
            ),
            (
                "references/migrate-1x.md",
                include_str!("../skills/guide/references/migrate-1x.md"),
            ),
            (
                "references/system.md",
                include_str!("../skills/guide/references/system.md"),
            ),
        ],
        "tickets" => &[("SKILL.md", include_str!("../skills/tickets/SKILL.md"))],
        _ => &[],
    }
}

/// Every distributed skill directory name (`ab-<role>` for [`ALL_ROLES`], then `ab-<name>` for
/// [`NON_ROLE_SKILLS`]), in distribution order.
pub fn distributed_skill_names() -> Vec<String> {
    ALL_ROLES
        .iter()
        .chain(NON_ROLE_SKILLS)
        .map(|name| format!("ab-{name}"))
        .collect()
}

/// Whether `skill` (an `ab-<name>` directory name) is distributed by Autobuild.
pub fn is_distributed_skill(skill: &str) -> bool {
    skill
        .strip_prefix("ab-")
        .is_some_and(|name| ALL_ROLES.contains(&name) || NON_ROLE_SKILLS.contains(&name))
}

/// Whether `skill` (an `ab-<name>` directory name) is a [`NON_ROLE_SKILLS`] entry.
pub fn is_non_role_skill(skill: &str) -> bool {
    skill
        .strip_prefix("ab-")
        .is_some_and(|name| NON_ROLE_SKILLS.contains(&name))
}

/// `ab-<name>` for every [`NON_ROLE_SKILLS`] entry, in distribution order.
pub fn non_role_skill_names() -> Vec<String> {
    NON_ROLE_SKILLS
        .iter()
        .map(|name| format!("ab-{name}"))
        .collect()
}

/// The two directories `ab skills install --local` links from (ADR 026 §2), repo-relative.
pub const LOCAL_LINK_DIRS: [&str; 2] = [LIVE_SKILLS_DIR, ".claude/skills"];

/// Relative target of a personal `--local` discovery link
/// (`.agents/skills/<skill_name>` or `.claude/skills/<skill_name>` →
/// `../../.autobuild/skills/<skill_name>`).
pub fn local_link_target(skill_name: &str) -> PathBuf {
    PathBuf::from("..")
        .join("..")
        .join(".autobuild")
        .join("skills")
        .join(skill_name)
}

/// Whether `rel` is an exact personal `--local` discovery link: exactly
/// `.agents/skills/ab-<n>` or `.claude/skills/ab-<n>` for a [`NON_ROLE_SKILLS`] entry, every
/// parent a real directory (never reached through a link), the leaf a symlink whose target is
/// byte-for-byte [`local_link_target`] (as the merge guard compares, ADR 014). Layout resolution,
/// promotion, `ab doctor` and `ab skills uninstall --local` all use this one definition.
pub fn is_local_discovery_link(root: &Path, rel: &str) -> bool {
    let Some((parent, name)) = rel.rsplit_once('/') else {
        return false;
    };
    if !LOCAL_LINK_DIRS.contains(&parent) || !is_non_role_skill(name) {
        return false;
    }
    if skill_fs::probe_dir(root, parent) != Ok(skill_fs::DirNode::Dir) {
        return false;
    }
    let full = root.join(rel);
    fs::symlink_metadata(&full).is_ok_and(|m| m.file_type().is_symlink())
        && fs::read_link(&full)
            .is_ok_and(|target| target.as_os_str() == local_link_target(name).as_os_str())
}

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

/// Loads a role's skill from the selected layout's tree (`<skills>/ab-<role>/SKILL.md`, personal
/// `.autobuild/skills` or shared `.agents/skills` under the main checkout), falling back to the
/// embedded canonical default when that file is absent (a dangling link counts as absent). A
/// personal layout never reads `.agents/skills`. A present but unreadable entry is an error.
pub fn load_skill(layout: &crate::config::Layout, role: &str) -> Result<String> {
    let vendored = layout
        .skills_dir()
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
/// last installed or adopted for every distributed file of `ab-<name>` (ADR 017 §1). It is
/// repository content, never loaded as a skill and never linked from `.claude/skills/`.
pub const PRISTINE_DIR: &str = ".ab-pristine";

/// `.agents/skills/.ab-pristine`, relative to a root.
pub fn pristine_root_rel() -> String {
    format!("{LIVE_SKILLS_DIR}/{PRISTINE_DIR}")
}

/// The personal skill tree, relative to the main checkout (docs/design/setup.md §1).
pub const PERSONAL_SKILLS_DIR: &str = ".autobuild/skills";

/// Where [`install_skills`] vendors skills and records their baseline: the shared
/// `.agents/skills` under a checkout or worktree root, or the personal `.autobuild/skills` under
/// the main checkout. Paths inside it are repo-relative to [`SkillTree::root`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SkillTree {
    root: PathBuf,
    kind: crate::config::LayoutKind,
}

impl SkillTree {
    /// `.agents/skills` under `root` (the main checkout or a build worktree).
    pub fn shared(root: &Path) -> Self {
        Self {
            root: root.to_path_buf(),
            kind: crate::config::LayoutKind::Shared,
        }
    }

    /// `.autobuild/skills` under the main checkout `main_root`.
    pub fn personal(main_root: &Path) -> Self {
        Self {
            root: main_root.to_path_buf(),
            kind: crate::config::LayoutKind::Personal,
        }
    }

    /// The anchor every relative path below is resolved (and probed for links) from.
    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn kind(&self) -> crate::config::LayoutKind {
        self.kind
    }

    /// The live tree, relative to [`SkillTree::root`].
    pub fn live_rel(&self) -> &'static str {
        match self.kind {
            crate::config::LayoutKind::Personal => PERSONAL_SKILLS_DIR,
            crate::config::LayoutKind::Shared => LIVE_SKILLS_DIR,
        }
    }

    /// The live tree's parent and the live tree itself: both must be real directories (never
    /// links) before anything is written.
    pub fn parent_rels(&self) -> [&'static str; 2] {
        match self.kind {
            crate::config::LayoutKind::Personal => [".autobuild", PERSONAL_SKILLS_DIR],
            crate::config::LayoutKind::Shared => [".agents", LIVE_SKILLS_DIR],
        }
    }

    /// `<live>/.ab-pristine`, relative to [`SkillTree::root`].
    pub fn pristine_rel(&self) -> String {
        format!("{}/{PRISTINE_DIR}", self.live_rel())
    }

    /// The live tree, absolute.
    pub fn live_dir(&self) -> PathBuf {
        self.root.join(self.live_rel())
    }

    /// Whether `.claude/skills/ab-*` discovery links apply (shared only).
    pub fn claude_links(&self) -> bool {
        self.kind == crate::config::LayoutKind::Shared
    }
}

/// The set of skill files Autobuild distributes: `ab-<name>` → (`/`-separated path) → bytes.
///
/// [`SkillDistribution::embedded`] is the product default. [`SkillDistribution::from_files`] is a
/// test seam (not reachable from the CLI or environment) used to simulate an upgraded default.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillDistribution {
    skills: Vec<(String, BTreeMap<String, Vec<u8>>)>,
}

impl SkillDistribution {
    /// The embedded canonical skills: one `SKILL.md` per role in [`ALL_ROLES`] order, then every
    /// file of each [`NON_ROLE_SKILLS`] entry.
    pub fn embedded() -> Self {
        let roles = ALL_ROLES.iter().filter_map(|role| {
            default_skill_content(role).map(|content| {
                let mut files = BTreeMap::new();
                files.insert("SKILL.md".to_string(), content.as_bytes().to_vec());
                (format!("ab-{role}"), files)
            })
        });
        let non_roles = NON_ROLE_SKILLS.iter().map(|name| {
            let files = non_role_skill_files(name)
                .iter()
                .map(|(rel, content)| (rel.to_string(), content.as_bytes().to_vec()))
                .collect();
            (format!("ab-{name}"), files)
        });
        Self {
            skills: roles.chain(non_roles).collect(),
        }
    }

    /// [`SkillDistribution::embedded`] restricted to the [`NON_ROLE_SKILLS`] (`ab-guide`,
    /// `ab-tickets`): what `ab skills install` exposes to outside agents (ADR 026 §2).
    pub fn non_role() -> Self {
        let mut dist = Self::embedded();
        dist.skills.retain(|(skill, _)| is_non_role_skill(skill));
        dist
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

    /// Distributed skill names (`ab-<name>`), in distribution order.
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
pub fn install_default_skills(tree: &SkillTree, overwrite: bool) -> Result<InstallReport> {
    install_skills(tree, &SkillDistribution::embedded(), overwrite)
}

/// Vendors `dist` into `<tree>/ab-<name>/` and records the pristine baseline under
/// `<tree>/.ab-pristine/ab-<name>/` (ADR 017 §1), where `<tree>` is the selected layout's skill
/// tree (`.agents/skills` shared, `.autobuild/skills` personal).
///
/// - A missing live file is written; an existing one is replaced only with `overwrite`.
/// - Every live path is probed before any write in that role. A symlinked (or dangling-symlink)
///   leaf, role directory or nested directory, or a non-file leaf, skips the whole role with a
///   warning; a symlinked tree parent (`.agents` / `.autobuild`) or tree skips every role with
///   one warning.
///   Nothing is ever written through a link.
/// - The baseline is recorded only for files actually written. Any fault on the baseline side
///   skips the baseline with a warning while the live install stands. `overwrite` resets the
///   role's baseline (removing extra files) before recording it.
/// - Live-side I/O errors abort with `Err`.
pub fn install_skills(
    tree: &SkillTree,
    dist: &SkillDistribution,
    overwrite: bool,
) -> Result<InstallReport> {
    let mut report = InstallReport::default();
    let repo_root = tree.root();

    for parent in tree.parent_rels() {
        match skill_fs::probe_dir(repo_root, parent) {
            Ok(_) => {}
            Err(fault @ (PathFault::Redirected { .. } | PathFault::NotAFile { .. })) => {
                report.warnings.push(format!(
                    "skipped installing Autobuild skills: {fault}; {NEVER_THROUGH_LINKS}"
                ));
                return Ok(report);
            }
            Err(fault) => bail!("failed to inspect {parent}: {fault}"),
        }
    }

    let live_root = tree.live_rel();
    let pristine_root = tree.pristine_rel();
    // Probed once, lazily; a fault skips every baseline with a single warning.
    let mut pristine_root_ok: Option<bool> = None;

    'roles: for skill in dist.skills() {
        let files = dist.files(skill).expect("distributed skill has files");
        let live_dir = format!("{live_root}/{skill}");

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
/// `config` is `None` when the effective config did not load (`ab init` on a broken or 1.x
/// config): only an existing `.claude` then triggers the sync.
pub fn should_sync_claude_skills(repo_root: &Path, config: Option<&crate::config::Config>) -> bool {
    let claude_present = match fs::symlink_metadata(repo_root.join(".claude")) {
        Ok(_) => true,
        Err(err) if err.kind() == ErrorKind::NotFound => false,
        Err(_) => true, // surface unexpected I/O errors in sync_claude_skills
    };
    claude_present || config.is_some_and(|c| c.uses_claude_runner())
}

pub(crate) fn claude_skills_aliases_agents_skills(repo_root: &Path) -> bool {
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

/// Whether the symlink at `link_rel` (`.claude` or `.claude/skills`) aliases `.agents/skills`:
/// canonically when `.agents/skills` exists, otherwise lexically from the link's own target (so a
/// first install, before `.agents/skills` exists, still sees the alias).
pub fn claude_alias_of_agents_skills(root: &Path, link_rel: &str) -> bool {
    if crate::config::layout::is_present(&root.join(LIVE_SKILLS_DIR)) {
        claude_skills_aliases_agents_skills(root)
    } else {
        lexical_alias(root, link_rel)
    }
}

fn lexical_alias(root: &Path, link_rel: &str) -> bool {
    let link = root.join(link_rel);
    let (Ok(target), Ok(canon_root)) = (fs::read_link(&link), fs::canonicalize(root)) else {
        return false;
    };
    let Some(Ok(base)) = link.parent().map(fs::canonicalize) else {
        return false;
    };
    let want = if link_rel == ".claude" {
        canon_root.join(".agents")
    } else {
        canon_root.join(".agents").join("skills")
    };
    normalize(&base.join(target)) == want
}

fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in path.components() {
        match c {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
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

pub(crate) fn create_dir_symlink(target: &Path, link: &Path) -> Result<()> {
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

pub(crate) fn remove_symlink(link: &Path) -> Result<()> {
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

/// Ensures `.claude/skills/ab-<name>` symlinks point to `../../.agents/skills/ab-<name>` for every
/// distributed skill ([`distributed_skill_names`]: the roles in `ALL_ROLES` plus the non-role
/// skills), safely handling symlinked `.claude` / `.claude/skills`.
pub fn sync_claude_skills(repo_root: &Path, overwrite: bool) -> Result<ClaudeSkillSyncResult> {
    sync_claude_skill_links(
        repo_root,
        &distributed_skill_names(),
        overwrite,
        "re-run `ab init`; or run `ab init --overwrite-skills`, which also discards local edits to every vendored skill",
    )
}

/// [`sync_claude_skills`] for `names` under `repo_root` (a checkout, or `$HOME` for
/// `ab skills install --user`). A preserved non-symlink entry's warning ends with
/// `(to replace it with a symlink, save any Claude-only content you need, delete it, and
/// <rerun_hint>)`; `overwrite` replaces such entries instead.
pub fn sync_claude_skill_links(
    repo_root: &Path,
    names: &[String],
    overwrite: bool,
    rerun_hint: &str,
) -> Result<ClaudeSkillSyncResult> {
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
    for skill_name in names.iter().cloned() {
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
                        "preserved existing non-symlink .claude/skills/{skill_name} (to replace it with a symlink, save any Claude-only content you need, delete it, and {rerun_hint})"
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
    detect_legacy_1x_skills_in(&SkillTree::shared(repo_root))
}

/// [`detect_legacy_1x_skills`] for the selected layout's tree only: its live directory, and
/// `.claude/skills/` only when the tree uses discovery links (shared). A personal tree never
/// reports shared or `.claude` entries.
pub fn detect_legacy_1x_skills_in(tree: &SkillTree) -> Result<Vec<String>> {
    let repo_root = tree.root();
    let live_rel = tree.live_rel();
    let mut found = Vec::new();
    let live = repo_root.join(live_rel);

    // `.ab-pristine/` is the 2.0 baseline (ADR 017 §1): only entries that are not distributed 2.0
    // skills are 1.x leftovers. A non-directory `.ab-pristine` is flagged whole.
    let pristine_path = live.join(PRISTINE_DIR);
    match fs::symlink_metadata(&pristine_path) {
        Ok(meta) if meta.file_type().is_dir() => {
            let mut extras = Vec::new();
            let entries = fs::read_dir(&pristine_path)
                .with_context(|| format!("failed to read {}", pristine_path.display()))?;
            for entry in entries {
                let entry =
                    entry.with_context(|| format!("failed to read {}", pristine_path.display()))?;
                let name = entry.file_name().to_string_lossy().into_owned();
                if !is_distributed_skill(&name) {
                    extras.push(format!("{live_rel}/{PRISTINE_DIR}/{name}"));
                }
            }
            extras.sort();
            found.extend(extras);
        }
        Ok(_) => found.push(format!("{live_rel}/{PRISTINE_DIR}")),
        Err(err) if matches!(err.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {}
        Err(err) => {
            return Err(err)
                .with_context(|| format!("failed to inspect {}", pristine_path.display()));
        }
    }

    for &name in LEGACY_1X_SKILL_NAMES {
        if path_entry_exists(&live.join(name))? {
            found.push(format!("{live_rel}/{name}"));
        }
    }

    if tree.claude_links() && !claude_skills_aliases_agents_skills(repo_root) {
        let claude_skills = repo_root.join(".claude").join("skills");
        for &name in LEGACY_1X_SKILL_NAMES {
            if path_entry_exists(&claude_skills.join(name))? {
                found.push(format!(".claude/skills/{name}"));
            }
        }
    }

    Ok(found)
}

/// Reference files only the Autobuild 1.x `ab-guide` shipped (every 1.x revision on `main-v1`);
/// the 2.0 guide never ships any of them.
pub const LEGACY_1X_GUIDE_REFERENCES: &[&str] = &[
    "accounts.md",
    "integration-tree.md",
    "merge-policy.md",
    "migration-1.0.md",
    "operator-api.md",
    "optimization-nodes.md",
    "plugin-authoring.md",
    "process-ownership.md",
    "remote-store-protocol.md",
    "remote-ticket-protocol.md",
    "restacking.md",
    "setup.md",
    "spec-standard.md",
    "ticket-dependencies.md",
    "ticket-migration.md",
];

/// Why an `ab-guide` directory's content is the Autobuild 1.x guide (`None` for 2.0 content,
/// including a 2.0 guide with `## Repository Customizations`).
///
/// 1.x content is recognized by any of: the first H1 of `SKILL.md` is `# Autobuild system guide`
/// (or `# Auto-build system guide`, any case); the frontmatter `description:` mentions
/// `` `ab upgrade` `` (a 1.x-only command); or a 1.x-only reference file is present
/// ([`LEGACY_1X_GUIDE_REFERENCES`]).
fn legacy_1x_guide_reason(dir: &Path) -> Result<Option<String>> {
    let skill_md = dir.join("SKILL.md");
    match fs::read(&skill_md) {
        Ok(bytes) => {
            let text = String::from_utf8_lossy(&bytes);
            if let Some(original) = text.lines().find_map(|l| l.strip_prefix("# ")) {
                let original = original.trim();
                let h1 = original.to_ascii_lowercase();
                if h1 == "autobuild system guide" || h1 == "auto-build system guide" {
                    return Ok(Some(format!("SKILL.md heading `# {original}`")));
                }
            }
            if let Some(desc) = frontmatter_description(&text)
                && desc.contains("`ab upgrade`")
            {
                return Ok(Some(
                    "SKILL.md description mentions the 1.x `ab upgrade` command".to_string(),
                ));
            }
        }
        Err(err) if matches!(err.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {}
        Err(err) => {
            return Err(err).with_context(|| format!("failed to read {}", skill_md.display()));
        }
    }
    for name in LEGACY_1X_GUIDE_REFERENCES {
        if path_entry_exists(&dir.join("references").join(name))? {
            return Ok(Some(format!("1.x-only reference `references/{name}`")));
        }
    }
    Ok(None)
}

/// The `description:` value of a SKILL.md YAML frontmatter block (single line), if any.
fn frontmatter_description(text: &str) -> Option<&str> {
    let mut lines = text.lines();
    if lines.next()?.trim_end() != "---" {
        return None;
    }
    for line in lines {
        if line.trim_end() == "---" {
            return None;
        }
        if let Some(desc) = line.strip_prefix("description:") {
            return Some(desc.trim());
        }
    }
    None
}

/// Commands and paths only the Autobuild 1.x `ab-tickets` skill used; the 2.0 skill never
/// mentions them above its `## Repository Customizations` section.
pub const LEGACY_1X_TICKETS_MARKERS: &[&str] = &[
    "ab ticket move",
    "ab ticket states",
    "ab answer",
    ".autobuild/tickets/",
];

/// Why an `ab-tickets` directory's content is the Autobuild 1.x tickets skill (`None` for 2.0
/// content, including a 2.0 skill whose `## Repository Customizations` mention 1.x paths).
///
/// 1.x content is recognized by either: the first H1 of `SKILL.md` is `# /tickets` (any case),
/// which every 1.x revision on `main-v1` opens with; or the text before the first
/// `## Repository Customizations` line (the whole file when there is none, as in every 1.x copy)
/// mentions a 1.x-only command or path ([`LEGACY_1X_TICKETS_MARKERS`]).
fn legacy_1x_tickets_reason(dir: &Path) -> Result<Option<String>> {
    let skill_md = dir.join("SKILL.md");
    let text = match fs::read(&skill_md) {
        Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
        Err(err) if matches!(err.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
            return Ok(None);
        }
        Err(err) => {
            return Err(err).with_context(|| format!("failed to read {}", skill_md.display()));
        }
    };
    if let Some(original) = text.lines().find_map(|l| l.strip_prefix("# ")) {
        let original = original.trim();
        if original.eq_ignore_ascii_case("/tickets") {
            return Ok(Some(format!("SKILL.md heading `# {original}`")));
        }
    }
    // Whole-line match: the merge note on line 1 of every 2.0 skill quotes the heading.
    let defaults: Vec<&str> = text
        .lines()
        .take_while(|line| line.trim_end() != "## Repository Customizations")
        .collect();
    for marker in LEGACY_1X_TICKETS_MARKERS {
        if defaults.iter().any(|line| line.contains(marker)) {
            return Ok(Some(format!("SKILL.md mentions 1.x-only `{marker}`")));
        }
    }
    Ok(None)
}

/// Detects Autobuild 1.x `ab-guide` content, which shares its name with the 2.0 guide (so it is
/// invisible to [`detect_legacy_1x_skills`]) and would misguide agents. Checks
/// `.agents/skills/ab-guide/`, its pristine baseline `.agents/skills/.ab-pristine/ab-guide/`, and
/// `.claude/skills/ab-guide/` when that is neither the managed symlink nor reached through a
/// `.claude/skills` that aliases `.agents/skills`. Returns `<repo-relative path> (<reason>)`
/// entries in a fixed order. Read-only.
pub fn detect_legacy_1x_guide(repo_root: &Path) -> Result<Vec<String>> {
    detect_legacy_1x_guide_in(&SkillTree::shared(repo_root))
}

/// [`detect_legacy_1x_guide`] for the selected layout's tree: its live and pristine `ab-guide`,
/// plus `.claude/skills/ab-guide/` only when the tree uses discovery links (shared).
pub fn detect_legacy_1x_guide_in(tree: &SkillTree) -> Result<Vec<String>> {
    detect_legacy_1x_content_in(tree, "ab-guide", legacy_1x_guide_reason)
}

/// Detects Autobuild 1.x `ab-tickets` content, which shares its name with the 2.0 tickets skill,
/// exactly as [`detect_legacy_1x_guide`] does for `ab-guide`. Read-only.
pub fn detect_legacy_1x_tickets(repo_root: &Path) -> Result<Vec<String>> {
    detect_legacy_1x_tickets_in(&SkillTree::shared(repo_root))
}

/// [`detect_legacy_1x_tickets`] for the selected layout's tree: its live and pristine
/// `ab-tickets`, plus `.claude/skills/ab-tickets/` only when the tree uses discovery links.
pub fn detect_legacy_1x_tickets_in(tree: &SkillTree) -> Result<Vec<String>> {
    detect_legacy_1x_content_in(tree, "ab-tickets", legacy_1x_tickets_reason)
}

/// Runs `reason` over the selected tree's live and pristine `skill` directories, plus a
/// non-managed `.claude/skills/<skill>` when the tree uses discovery links. Returns
/// `<repo-relative path> (<reason>)` entries in that order.
fn detect_legacy_1x_content_in(
    tree: &SkillTree,
    skill: &str,
    reason: fn(&Path) -> Result<Option<String>>,
) -> Result<Vec<String>> {
    let repo_root = tree.root();
    let live_rel = tree.live_rel();
    let mut found = Vec::new();
    let mut candidates = vec![
        format!("{live_rel}/{skill}"),
        format!("{live_rel}/{PRISTINE_DIR}/{skill}"),
    ];
    if tree.claude_links() {
        push_claude_skill_candidate(repo_root, skill, &mut candidates);
    }
    for rel in candidates {
        let dir = repo_root.join(&rel);
        match fs::metadata(&dir) {
            Ok(meta) if meta.is_dir() => {}
            Ok(_) => continue,
            Err(err) if matches!(err.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
                continue;
            }
            Err(err) => {
                return Err(err).with_context(|| format!("failed to inspect {}", dir.display()));
            }
        }
        if let Some(reason) = reason(&dir)? {
            found.push(format!("{rel} ({reason})"));
        }
    }
    Ok(found)
}

/// Adds `.claude/skills/<skill>` unless it is the managed link or resolves to the `.agents` copy.
fn push_claude_skill_candidate(repo_root: &Path, skill: &str, candidates: &mut Vec<String>) {
    let claude_skill = repo_root.join(".claude").join("skills").join(skill);
    let claude_is_managed_link = fs::symlink_metadata(&claude_skill)
        .map(|m| m.file_type().is_symlink())
        .unwrap_or(false)
        && fs::read_link(&claude_skill).ok() == Some(claude_skill_link_target(skill));
    // A link (or aliased directory) that resolves to the `.agents` copy is already covered.
    let resolves_to_agents_skill = matches!(
        (
            fs::canonicalize(&claude_skill),
            fs::canonicalize(repo_root.join(LIVE_SKILLS_DIR).join(skill)),
        ),
        (Ok(a), Ok(b)) if a == b
    );
    if !claude_is_managed_link
        && !resolves_to_agents_skill
        && !claude_skills_aliases_agents_skills(repo_root)
    {
        candidates.push(format!(".claude/skills/{skill}"));
    }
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

/// Validate syntax before accessing disk, including on disabled definitions.
pub fn validate_custom_skill(skill: &str) -> Result<()> {
    let normalized = skill.replace('\\', "/");
    let path = Path::new(&normalized);
    if skill.is_empty()
        || path.is_absolute()
        || normalized.contains(':')
        || path
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
        || (!normalized.contains('/') && (normalized.starts_with("ab-") || normalized == "."))
    {
        bail!("unsafe custom skill source `{skill}`");
    }
    Ok(())
}

pub fn custom_skill_path(
    layout: &crate::config::Layout,
    name: &str,
    role: &crate::config::RoleConfig,
) -> Result<Option<PathBuf>> {
    match &role.skill {
        Some(skill) => {
            validate_custom_skill(skill)?;
            let normalized = skill.replace('\\', "/");
            Ok(Some(if normalized.contains('/') {
                layout.repo_root().join(normalized)
            } else {
                layout.skills_dir().join(normalized).join("SKILL.md")
            }))
        }
        None if role.prompt.is_none() => Ok(Some(layout.skills_dir().join(name).join("SKILL.md"))),
        None => Ok(None),
    }
}

pub fn load_custom_skill(
    layout: &crate::config::Layout,
    name: &str,
    role: &crate::config::RoleConfig,
) -> Result<String> {
    let mut parts = Vec::new();
    if let Some(skill) = role.skill.as_deref().filter(|s| ALL_ROLES.contains(s)) {
        parts.push(load_skill(layout, skill)?);
    } else if let Some(path) = custom_skill_path(layout, name, role)?
        && let Ok(canonical) = path.canonicalize()
    {
        if !canonical.starts_with(layout.repo_root().canonicalize()?) {
            bail!("custom skill escapes repository: {}", path.display());
        }
        if let Ok(content) = fs::read_to_string(canonical) {
            parts.push(content);
        }
    }
    if let Some(prompt) = role.prompt.as_ref().filter(|p| !p.trim().is_empty()) {
        parts.push(prompt.clone());
    }
    if parts.is_empty() {
        bail!("custom role {name} needs a readable skill or nonblank prompt");
    }
    Ok(parts.join("\n\n---\n\n"))
}

/// Read from the selected source, never from the assignment's working directory.
pub fn profile_skill(
    profile: &crate::config::profile::ResolvedProfile,
    name: &str,
) -> Result<String> {
    let mut parts = Vec::new();
    if let Some(path) = profile.skills.get(name) {
        let source = &profile.origins[&format!("roles.{name}.skill")].base;
        if let Ok(file) = path.canonicalize() {
            if !file.starts_with(source.canonicalize()?) {
                bail!("skill escapes source: {}", path.display());
            }
            if let Ok(body) = fs::read_to_string(file) {
                parts.push(format!("Skill source: {}\n{body}", path.display()));
            }
        } else if let Some(body) = default_skill_content(&profile.skill_keys[name]) {
            parts.push(body.to_owned());
        }
    }
    let role = profile.roster.get(name).context("missing reactive role")?;
    if let Some(prompt) = role.prompt.as_ref().filter(|p| !p.trim().is_empty()) {
        parts.push(prompt.clone());
    }
    if parts.is_empty() {
        bail!("role {name} needs a readable skill or nonblank prompt")
    }
    Ok(parts.join("\n\n---\n\n"))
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
        assert!(canonical.contains("RECENTLY SHIPPED"));
        assert!(canonical.contains(
            "RECENTLY SHIPPED\n- [MM-DD HH:MMZ](time:YYYY-MM-DDTHH:MMZ) [<id>: <short title>](ticket:<id>)"
        ));
        assert!(canonical.contains("within the last 24 hours"));
        assert!(canonical.contains("newest-first"));
        assert!(canonical.contains("ab/<parent>"));
        assert!(canonical.contains("Omit the `RECENTLY SHIPPED` section entirely"));
        assert!(
            canonical.contains(
                "only when `NEEDS YOUR INPUT`, `FYI`, and `RECENTLY SHIPPED` are all empty"
            )
        );
        assert!(canonical.contains("routine landed changes go in `RECENTLY SHIPPED`, not `FYI`"));
        assert!(
            !canonical
                .contains("neither open `NEEDS YOUR INPUT` items nor non-obvious `FYI` items")
        );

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
                restart: None,
                upgrades: None,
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
        let posted = crate::board::lifecycle::review_notice_body("x", "x", 7, 9);
        assert!(posted.contains(&quoted.replace("N/B", "7/9")), "{posted}");
    }

    #[test]
    fn lead_skill_documents_midturn_check() {
        let canonical = include_str!("../skills/lead/SKILL.md");

        assert_midturn_check_documented(canonical, "lead");
        assert!(canonical.contains("before posting your merge request to `#merges`"));
        assert!(canonical.contains("#merges"));
        assert!(canonical.contains("ab msg read <build-channel> --since"));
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
        "Never put closing keywords",
        "Refs #N",
        "ab build update --change <name> --pr <url>",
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
                "primary config named in your prompt's `## Autobuild Setup`",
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
                canonical.contains("in build-channel reports"),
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

    /// ADR 017 §3: the customization slot a non-role distributed skill (`ab-guide`) ends with.
    const NON_ROLE_CUSTOMIZATIONS_SECTION: &str = "## Repository Customizations\n\nThis section holds this repository's policy for this skill.\nWhere it conflicts with the defaults above, this section takes precedence.\n";

    /// ADR 017 §3: the first line of every distributed `references/*.md` file. References have
    /// no customization slot of their own; repository policy goes in the skill's `SKILL.md`.
    const REFERENCE_MERGE_NOTE: &str = "<!-- Vendored from Autobuild and three-way merged on upgrade. Put repository policy in \"## Repository Customizations\" at the end of ../SKILL.md; change this file only to deliberately change a default. -->";

    /// Headings outside fenced code blocks; panics on an unclosed fence.
    fn headings_outside_fences<'a>(what: &str, text: &'a str) -> Vec<&'a str> {
        let mut in_fence = false;
        let mut headings = Vec::new();
        for line in text.lines() {
            if line.trim_start().starts_with("```") {
                in_fence = !in_fence;
            } else if !in_fence && line.starts_with('#') {
                headings.push(line);
            }
        }
        assert!(!in_fence, "{what} has an unclosed code fence");
        headings
    }

    /// ADR 017 §3: every shipped skill keeps the merge-friendly contract (merge note right after
    /// the frontmatter, `## Repository Customizations` placeholder as the last section) so
    /// three-way skill upgrades rarely conflict. Every distributed reference file opens with the
    /// reference merge note and has no slot of its own. See `skills/README.md`.
    #[test]
    fn canonical_skills_are_merge_friendly() {
        let dist = SkillDistribution::embedded();
        let mut checked = 0;
        for skill_name in distributed_skill_names() {
            let name = skill_name.strip_prefix("ab-").unwrap();
            let files = dist.files(&skill_name).expect("distributed");
            let skill = std::str::from_utf8(&files["SKILL.md"]).unwrap();
            if ALL_ROLES.contains(&name) {
                assert_eq!(Some(skill), default_skill_content(name));
            }
            let after_open = skill
                .strip_prefix("---\n")
                .unwrap_or_else(|| panic!("{name} skill must open with frontmatter"));
            let close = after_open
                .find("\n---\n")
                .unwrap_or_else(|| panic!("{name} skill frontmatter must close"));
            let frontmatter = &after_open[..close];
            assert!(
                frontmatter
                    .lines()
                    .any(|line| line == format!("name: {skill_name}")),
                "{name} skill frontmatter must name `{skill_name}`"
            );
            let body = &after_open[close + "\n---\n".len()..];
            assert!(
                body.starts_with(&format!("{SKILL_MERGE_NOTE}\n")),
                "{name} skill must carry the merge note on the line right after its frontmatter"
            );
            let slot = if ALL_ROLES.contains(&name) {
                SKILL_CUSTOMIZATIONS_SECTION
            } else {
                NON_ROLE_CUSTOMIZATIONS_SECTION
            };
            assert!(
                skill.ends_with(&format!("\n\n{slot}")),
                "{name} skill must end with the unedited `## Repository Customizations` placeholder"
            );
            let headings = headings_outside_fences(&skill_name, body);
            assert_eq!(
                headings.last(),
                Some(&"## Repository Customizations"),
                "{name} skill: `## Repository Customizations` must be the last section"
            );
            assert_eq!(
                headings
                    .iter()
                    .filter(|h| **h == "## Repository Customizations")
                    .count(),
                1,
                "{name} skill must have exactly one `## Repository Customizations` heading"
            );
            checked += 1;

            for (rel, bytes) in files.iter().filter(|(rel, _)| *rel != "SKILL.md") {
                let what = format!("{skill_name}/{rel}");
                assert!(
                    rel.starts_with("references/") && rel.ends_with(".md"),
                    "{what}: extra distributed files live in `references/*.md`"
                );
                let text = std::str::from_utf8(bytes).unwrap();
                assert_eq!(
                    text.lines().next(),
                    Some(REFERENCE_MERGE_NOTE),
                    "{what} must open with the reference merge note"
                );
                assert!(
                    !headings_outside_fences(&what, text).contains(&"## Repository Customizations"),
                    "{what} must not carry its own customization slot"
                );
            }
        }
        assert_eq!(checked, ALL_ROLES.len() + NON_ROLE_SKILLS.len());
        assert_eq!(checked, 10);
    }

    /// ADR 017 §4 and ADR 021 §3–4: the Director, Lead, reconciler and code-reviewer document
    /// skill-upgrade and Autobuild-upgrade builds.
    #[test]
    fn skills_document_skill_upgrade_builds() {
        let cases: &[(&str, &[&str])] = &[
            (
                "director",
                &[
                    "## Skill Upgrades",
                    "`ab skills upgrade --plan`",
                    "ticketless mechanical PR",
                    "`auto_merged_skills`",
                    "`NEEDS YOUR INPUT`",
                    "Tier 2 fallback ticket",
                    "`Autobuild skill upgrade available`",
                    "it is not a ticket, so follow Skill Upgrades instead",
                    "wake reason `skill_upgrade`",
                    "no user approval is needed",
                    "ab ticket create \"Upgrade Autobuild skills to <version>\" --body \"$(ab skills upgrade --ticket-body)\" --status ready",
                    "ab ticket update <id> --title \"Upgrade Autobuild skills to <version>\" --body \"$(ab skills upgrade --ticket-body)\"",
                    "Add a Briefing `FYI` only if the merge request says `reconciler` resolved conflicts",
                    // ADR 021 §3–4: agent-led upgrade builds, post-merge sync and auto-restart.
                    "## Autobuild Upgrades",
                    "## Restarting `ab up`",
                    "ab restart --reason \"upgraded to <version>\"",
                    "./node_modules/.bin/ab --version",
                    "Never run `ab restart --now` on your own",
                    "Close the ticket first, because `ab build abort` resets an `in_progress` ticket to `ready`",
                    // #1667: personal skills upgrade locally, never through a ticket or build.
                    "`Local skill upgrade available`",
                    "Never file `Upgrade Autobuild skills to …`",
                    "In a personal setup, `Upgrade Autobuild to <version>` upgrades only `ab`",
                ],
            ),
            (
                "lead",
                &[
                    "## Autobuild Upgrade Builds",
                    "escalated mechanical upgrades",
                    "reuse that work and PR",
                    "### `Upgrade Autobuild to <version>`",
                    "### `Upgrade Autobuild skills to <version>`",
                    "<new-ab> skills upgrade --json",
                    "<new-ab> verify",
                    "without opening an empty PR",
                    "**Workflow exception:**",
                    "## Lead procedure",
                    "ab skills upgrade --ticket-body",
                    "## Reconciler handoff` section pasted verbatim",
                    "## Code review` section pasted verbatim",
                    // #1667: personal layouts never touch skills in an upgrade build.
                    "In a personal layout the build never touches skills",
                    "skips `<new-ab> skills upgrade --json`",
                    "or skills were skipped because the layout is personal",
                    "do not run `--ticket-body`",
                    "ask `code-reviewer` only to check the dependency diff",
                    "omit outcome counts and `reconciler` notes",
                    "If the layout is `personal`, run no `ab skills upgrade` command",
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

        // The personal escalation comes before the skills build runs anything.
        let lead = default_skill_content("lead").unwrap();
        let section = &lead[lead
            .find("### `Upgrade Autobuild skills to <version>`")
            .unwrap()..];
        let escalate = section
            .find("If the layout is `personal`, run no `ab skills upgrade` command")
            .unwrap();
        let step1 = section.find("1. **Workflow exception:**").unwrap();
        assert!(escalate < step1, "personal escalation must precede step 1");
        // And the full upgrade's personal carve-out precedes its step 1.
        let full = &lead[lead.find("### `Upgrade Autobuild to <version>`").unwrap()..];
        assert!(
            full.find("In a personal layout the build never touches skills")
                .unwrap()
                < full
                    .find("1. Run `ab build update --stage coding`")
                    .unwrap()
        );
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
        install_default_skills(&SkillTree::shared(tmp.path()), false).unwrap();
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
        assert_eq!(LEGACY_1X_SKILL_NAMES.len(), 12);
        let canonical_2x = distributed_skill_names();
        for &legacy in LEGACY_1X_SKILL_NAMES {
            assert!(
                !canonical_2x.iter().any(|c| c == legacy),
                "legacy 1.x skill `{legacy}` must not overlap distributed 2.0 skills"
            );
        }
        // `ab-guide` and `ab-tickets` exist in both versions; they are distributed 2.0 skills,
        // never leftovers (content detection flags their 1.x copies instead).
        assert!(!LEGACY_1X_SKILL_NAMES.contains(&"ab-guide"));
        assert!(!LEGACY_1X_SKILL_NAMES.contains(&"ab-tickets"));
    }

    #[test]
    fn non_role_distribution_is_guide_and_tickets_only() {
        let dist = SkillDistribution::non_role();
        assert_eq!(
            dist.skills().collect::<Vec<_>>(),
            vec!["ab-guide", "ab-tickets"]
        );
        assert_eq!(non_role_skill_names(), vec!["ab-guide", "ab-tickets"]);
        assert_eq!(
            dist.files("ab-guide"),
            SkillDistribution::embedded().files("ab-guide")
        );
        assert!(is_non_role_skill("ab-tickets"));
        assert!(!is_non_role_skill("ab-coder"));
        assert!(!is_non_role_skill("guide"));
    }

    #[cfg(unix)]
    #[test]
    fn is_local_discovery_link_is_exact() {
        use std::os::unix::fs::symlink;
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        fs::create_dir_all(root.join(".autobuild/skills/ab-guide")).unwrap();
        fs::create_dir_all(root.join(".autobuild/skills/ab-coder")).unwrap();
        fs::create_dir_all(root.join(".agents/skills")).unwrap();
        fs::create_dir_all(root.join(".claude/skills")).unwrap();
        symlink(
            "../../.autobuild/skills/ab-guide",
            root.join(".agents/skills/ab-guide"),
        )
        .unwrap();
        assert!(is_local_discovery_link(root, ".agents/skills/ab-guide"));
        // A dangling exact link still counts (the skill may be missing).
        symlink(
            "../../.autobuild/skills/ab-tickets",
            root.join(".claude/skills/ab-tickets"),
        )
        .unwrap();
        assert!(is_local_discovery_link(root, ".claude/skills/ab-tickets"));
        // Lexically equivalent spellings are not exact.
        symlink(
            "./../../.autobuild/skills/ab-tickets",
            root.join(".agents/skills/ab-tickets"),
        )
        .unwrap();
        assert!(!is_local_discovery_link(root, ".agents/skills/ab-tickets"));
        symlink(
            "../../.autobuild/skills/ab-guide/",
            root.join(".claude/skills/ab-guide"),
        )
        .unwrap();
        assert!(!is_local_discovery_link(root, ".claude/skills/ab-guide"));
        // Role skills and other locations never count.
        symlink(
            "../../.autobuild/skills/ab-coder",
            root.join(".agents/skills/ab-coder"),
        )
        .unwrap();
        assert!(!is_local_discovery_link(root, ".agents/skills/ab-coder"));
        assert!(!is_local_discovery_link(root, "ab-guide"));
        assert!(!is_local_discovery_link(root, ".agents/ab-guide"));
        // A real directory is not a link.
        fs::remove_file(root.join(".agents/skills/ab-tickets")).unwrap();
        fs::create_dir(root.join(".agents/skills/ab-tickets")).unwrap();
        assert!(!is_local_discovery_link(root, ".agents/skills/ab-tickets"));

        // Reached through a symlinked `.agents`: never.
        let other = TempDir::new().unwrap();
        let o = other.path();
        fs::create_dir_all(o.join("real/skills")).unwrap();
        symlink(
            "../../.autobuild/skills/ab-guide",
            o.join("real/skills/ab-guide"),
        )
        .unwrap();
        symlink("real", o.join(".agents")).unwrap();
        assert!(fs::symlink_metadata(o.join(".agents/skills/ab-guide")).is_ok());
        assert!(!is_local_discovery_link(o, ".agents/skills/ab-guide"));
    }

    #[cfg(unix)]
    #[test]
    fn claude_alias_of_agents_skills_canonical_and_lexical() {
        use std::os::unix::fs::symlink;
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        // Lexical: `.agents/skills` does not exist yet.
        fs::create_dir(root.join(".claude")).unwrap();
        symlink("../.agents/skills", root.join(".claude/skills")).unwrap();
        assert!(claude_alias_of_agents_skills(root, ".claude/skills"));
        // Canonical once it exists.
        fs::create_dir_all(root.join(".agents/skills")).unwrap();
        assert!(claude_alias_of_agents_skills(root, ".claude/skills"));
        // A link elsewhere is not an alias, either way.
        fs::remove_file(root.join(".claude/skills")).unwrap();
        fs::create_dir(root.join("elsewhere")).unwrap();
        symlink("../elsewhere", root.join(".claude/skills")).unwrap();
        assert!(!claude_alias_of_agents_skills(root, ".claude/skills"));
        fs::remove_dir_all(root.join(".agents")).unwrap();
        assert!(!claude_alias_of_agents_skills(root, ".claude/skills"));
        // A whole `.claude -> .agents` alias, lexically.
        fs::remove_dir_all(root.join(".claude")).unwrap();
        symlink(".agents", root.join(".claude")).unwrap();
        assert!(claude_alias_of_agents_skills(root, ".claude"));
    }

    #[cfg(unix)]
    #[test]
    fn sync_claude_skill_links_limits_names_and_uses_the_hint() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        fs::create_dir_all(root.join(".claude/skills/ab-tickets")).unwrap();
        let res = sync_claude_skill_links(
            root,
            &non_role_skill_names(),
            false,
            "re-run `ab skills install --user`",
        )
        .unwrap();
        assert_eq!(res.synced, vec!["ab-guide"]);
        assert_eq!(res.warnings.len(), 1);
        assert!(
            res.warnings[0].ends_with("delete it, and re-run `ab skills install --user`)"),
            "{:?}",
            res.warnings
        );
        let entries: Vec<String> = fs::read_dir(root.join(".claude/skills"))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries.len(), 2, "{entries:?}");
    }

    #[test]
    fn sync_claude_skills_creates_relative_symlinks_and_is_idempotent() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        install_default_skills(&SkillTree::shared(root), false).unwrap();

        let first = sync_claude_skills(root, false).unwrap();
        assert_eq!(first.synced.len(), distributed_skill_names().len());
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
        install_default_skills(&SkillTree::shared(root), false).unwrap();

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
        install_default_skills(&SkillTree::shared(root), false).unwrap();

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
        assert_eq!(res.synced.len(), distributed_skill_names().len() - 2);
        assert!(!res.synced.contains(&"ab-director".to_string()));
        assert!(!res.synced.contains(&"ab-tester".to_string()));
        assert_eq!(res.warnings.len(), 2);
        assert!(res.warnings.iter().any(|w| w.contains("ab-director")));
        assert!(res.warnings.iter().any(|w| w.contains("ab-tester")));
        // #1572: the hint names a command that accepts the flag, for every caller.
        for w in &res.warnings {
            assert!(w.contains("re-run `ab init`"), "{w}");
            assert!(w.contains("`ab init --overwrite-skills`"), "{w}");
            assert!(!w.contains("re-run with --overwrite-skills"), "{w}");
        }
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
            install_default_skills(&SkillTree::shared(root), false).unwrap();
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
            install_default_skills(&SkillTree::shared(root), false).unwrap();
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
            let report = install_default_skills(&SkillTree::shared(root), false).unwrap();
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
            install_default_skills(&SkillTree::shared(root), false).unwrap();
            create_dir_symlink(ext.path(), &root.join(".claude")).unwrap();

            assert!(should_sync_claude_skills(root, Some(&non_claude_cfg)));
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
            install_default_skills(&SkillTree::shared(root), false).unwrap();
            create_dir_symlink(Path::new("does-not-exist"), &root.join(".claude")).unwrap();

            assert!(should_sync_claude_skills(root, Some(&non_claude_cfg)));
            let res = sync_claude_skills(root, false).unwrap();
            assert!(res.synced.is_empty());
            assert_eq!(res.warnings.len(), 1);
            assert!(res.warnings[0].contains(".claude"));
        }

        // Case C: `.claude` is a real dir and `.claude/skills` is a dangling symlink.
        {
            let tmp = TempDir::new().unwrap();
            let root = tmp.path();
            install_default_skills(&SkillTree::shared(root), false).unwrap();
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

        let report = install_default_skills(&SkillTree::shared(root), false).unwrap();
        assert!(!report.installed.contains(&"ab-director".to_string()));
        assert_eq!(report.installed.len(), distributed_skill_names().len() - 1);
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
        assert_eq!(res.synced.len(), distributed_skill_names().len() - 1);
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
        install_default_skills(&SkillTree::shared(root), false).unwrap();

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
            Path::new("../../.agents/skills/ab-spec"),
            &claude_skills.join("ab-spec"),
        )
        .unwrap();

        let detected = detect_legacy_1x_skills(root).unwrap();
        assert_eq!(
            detected,
            vec![
                ".agents/skills/.ab-pristine/ab-plan",
                ".agents/skills/.ab-pristine/notes.txt",
                ".agents/skills/ab-plan",
                ".claude/skills/ab-spec",
            ]
        );

        let warning = format_legacy_1x_skills_warning(&detected).unwrap();
        assert!(warning.contains(".agents/skills/.ab-pristine/ab-plan"));
        assert!(warning.contains(".agents/skills/ab-plan"));
        assert!(warning.contains(".claude/skills/ab-spec"));
        assert!(warning.contains("not deleted automatically"));

        // Verify nothing was deleted.
        assert!(agents_skills.join(".ab-pristine").exists());
        assert!(agents_skills.join("ab-plan").exists());
        assert!(fs::symlink_metadata(claude_skills.join("ab-spec")).is_ok());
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
        install_default_skills(&SkillTree::shared(tmp.path()), false).unwrap();
        assert!(detect_legacy_1x_skills(tmp.path()).unwrap().is_empty());
    }

    #[test]
    fn install_records_pristine_baseline_equal_to_embedded() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        let report = install_default_skills(&SkillTree::shared(root), false).unwrap();
        assert_eq!(report.installed.len(), distributed_skill_names().len());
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
        let report = install_default_skills(&SkillTree::shared(root), false).unwrap();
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
        let report = install_default_skills(&SkillTree::shared(root), true).unwrap();
        assert_eq!(report.installed.len(), distributed_skill_names().len());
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
        install_default_skills(&SkillTree::shared(root), false).unwrap();
        let coder = root.join(".agents/skills/ab-coder/SKILL.md");
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&coder), 0o644);
        assert_eq!(
            mode(&root.join(".agents/skills/.ab-pristine/ab-coder/SKILL.md")),
            0o644
        );
        fs::set_permissions(&coder, fs::Permissions::from_mode(0o600)).unwrap();
        install_default_skills(&SkillTree::shared(root), true).unwrap();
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
            let report = install_default_skills(&SkillTree::shared(root), overwrite).unwrap();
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
            let report = install_default_skills(&SkillTree::shared(root), overwrite).unwrap();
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
            let report = install_default_skills(&SkillTree::shared(root), overwrite).unwrap();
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
                let report = install_default_skills(&SkillTree::shared(root), overwrite).unwrap();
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
            let report = install_default_skills(&SkillTree::shared(root), overwrite).unwrap();
            assert_eq!(report.installed.len(), distributed_skill_names().len());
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
        install_default_skills(&SkillTree::shared(root), false).unwrap();
        let base = root.join(".agents/skills/.ab-pristine/ab-coder");
        fs::remove_dir_all(&base).unwrap();
        fs::write(outside.path().join("x"), "keep").unwrap();
        symlink(outside.path(), &base).unwrap();
        fs::write(root.join(".agents/skills/ab-coder/SKILL.md"), "custom\n").unwrap();
        let report = install_default_skills(&SkillTree::shared(root), true).unwrap();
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

    // -----------------------------------------------------------------------------------------
    // `ab-guide`: a non-role distributed skill (#1563)
    // -----------------------------------------------------------------------------------------

    fn guide_files() -> BTreeMap<String, Vec<u8>> {
        SkillDistribution::embedded()
            .files("ab-guide")
            .expect("ab-guide is distributed")
            .clone()
    }

    fn guide_text(rel: &str) -> String {
        String::from_utf8(guide_files()[rel].clone()).unwrap()
    }

    /// Every file of every non-role skill, keyed `ab-<name>/<rel>`.
    fn non_role_files() -> BTreeMap<String, Vec<u8>> {
        let dist = SkillDistribution::embedded();
        let mut out = BTreeMap::new();
        for name in NON_ROLE_SKILLS {
            let skill = format!("ab-{name}");
            for (rel, bytes) in dist.files(&skill).expect("distributed") {
                out.insert(format!("{skill}/{rel}"), bytes.clone());
            }
        }
        out
    }

    fn walk_disk(dir: &Path, prefix: &str, out: &mut BTreeMap<String, Vec<u8>>) {
        for entry in fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let name = entry.file_name().into_string().unwrap();
            let rel = if prefix.is_empty() {
                name
            } else {
                format!("{prefix}/{name}")
            };
            if entry.file_type().unwrap().is_dir() {
                walk_disk(&entry.path(), &rel, out);
            } else {
                out.insert(rel, fs::read(entry.path()).unwrap());
            }
        }
    }

    #[test]
    fn embedded_distribution_includes_guide_with_references() {
        let dist = SkillDistribution::embedded();
        let names: Vec<String> = dist.skills().map(str::to_string).collect();
        assert_eq!(names, distributed_skill_names());
        let roles: Vec<String> = ALL_ROLES.iter().map(|r| format!("ab-{r}")).collect();
        assert_eq!(&names[..ALL_ROLES.len()], roles.as_slice(), "roles first");
        assert_eq!(&names[ALL_ROLES.len()..], ["ab-guide", "ab-tickets"]);

        // The include_str! list is complete: the embedded file set equals the on-disk tree.
        let skills_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("skills");
        for name in NON_ROLE_SKILLS {
            let mut on_disk = BTreeMap::new();
            walk_disk(&skills_root.join(name), "", &mut on_disk);
            assert_eq!(
                &on_disk,
                dist.files(&format!("ab-{name}")).unwrap(),
                "skills/{name}/"
            );
            assert!(on_disk.contains_key("SKILL.md"), "skills/{name}/");
        }
        let mut tickets = BTreeMap::new();
        walk_disk(&skills_root.join("tickets"), "", &mut tickets);
        assert_eq!(tickets.keys().collect::<Vec<_>>(), ["SKILL.md"]);
        let mut on_disk = BTreeMap::new();
        walk_disk(&skills_root.join("guide"), "", &mut on_disk);
        assert!(
            on_disk
                .keys()
                .filter(|k| k.starts_with("references/"))
                .count()
                >= 5
        );

        // Every `skills/<name>/` directory is distributed, and role skills ship only SKILL.md.
        let mut dirs: Vec<String> = fs::read_dir(&skills_root)
            .unwrap()
            .map(|e| e.unwrap())
            .filter(|e| e.file_type().unwrap().is_dir())
            .map(|e| e.file_name().into_string().unwrap())
            .collect();
        dirs.sort();
        let mut expected: Vec<String> = ALL_ROLES
            .iter()
            .chain(NON_ROLE_SKILLS)
            .map(|n| n.to_string())
            .collect();
        expected.sort();
        assert_eq!(dirs, expected);
        for role in ALL_ROLES {
            let mut files = BTreeMap::new();
            walk_disk(&skills_root.join(role), "", &mut files);
            assert_eq!(
                files.keys().collect::<Vec<_>>(),
                ["SKILL.md"],
                "role skill `{role}` may only ship SKILL.md"
            );
        }
    }

    #[test]
    fn guide_is_not_an_actor() {
        assert_eq!(NON_ROLE_SKILLS, ["guide", "tickets"]);
        for &name in NON_ROLE_SKILLS {
            assert!(!ALL_ROLES.contains(&name), "{name}");
            assert!(!SPECIALIST_ROLES.contains(&name), "{name}");
            assert!(!is_valid_specialist(name), "{name}");
            assert!(!specialist_requires_write_access(name), "{name}");
            assert!(
                !crate::runner_overrides::valid_override_scope(name),
                "{name}"
            );
            assert!(default_skill_content(name).is_none(), "{name}");
            // Unknown-role failure of the loader, in an empty root only: once installed, the
            // loader reads any vendored SKILL.md (actor eligibility is enforced elsewhere).
            let empty = TempDir::new().unwrap();
            let err = load_skill(
                &crate::config::Layout::new(
                    empty.path().to_path_buf(),
                    crate::config::LayoutKind::Shared,
                ),
                name,
            )
            .unwrap_err();
            assert!(err.to_string().contains("unknown Autobuild role"), "{err}");
            let warnings = crate::config::config_warnings_from_bytes(
                format!("[roles.{name}]\nrunner = \"claude\"\n").as_bytes(),
            );
            assert!(
                warnings
                    .iter()
                    .any(|w| w.contains(&format!("unknown role `roles.{name}`"))),
                "{warnings:?}"
            );
            // Nor can it be declared as a custom role.
            let err = Config::from_toml_bytes(
                format!("[roles.{name}]\nkind = \"reactive\"\n").as_bytes(),
                Path::new("autobuild.toml"),
            )
            .unwrap_err();
            assert!(
                format!("{err:#}").contains("invalid or reserved role name"),
                "{name}: {err:#}"
            );
            assert!(is_distributed_skill(&format!("ab-{name}")), "{name}");
        }

        for not in [
            "guide",
            "tickets",
            "ab-",
            "ab-guidex",
            "ab-guide/",
            "ab-ticketsx",
            "ab-plan",
            "ab-.ab-pristine",
        ] {
            assert!(!is_distributed_skill(not), "{not}");
        }
        for role in ALL_ROLES {
            assert!(is_distributed_skill(&format!("ab-{role}")));
        }
    }

    #[test]
    fn guide_skill_is_repo_agnostic_and_covers_the_ticket() {
        for (rel, bytes) in non_role_files() {
            let text = std::str::from_utf8(&bytes).unwrap();
            for needle in [
                "main-v2",
                "autobuild-v2",
                "cargo ",
                "/home/",
                "docs/",
                "Wren",
                "Flint",
                "AGENTS.md\" (this",
            ] {
                assert!(
                    !text.contains(needle),
                    "{rel} must stay repo-agnostic; found `{needle}`"
                );
            }
            // `ab skills upgrade --check` would read these as conflict markers.
            for line in text.lines() {
                for marker in ["<<<<<<<", "=======", ">>>>>>>", "|||||||"] {
                    assert!(!line.starts_with(marker), "{rel}: `{line}`");
                }
            }
        }

        let skill = guide_text("SKILL.md");
        for rel in guide_files().keys().filter(|r| *r != "SKILL.md") {
            assert!(
                skill.contains(&format!("`{rel}`")),
                "SKILL.md must route to `{rel}`"
            );
        }
        for phrase in [
            "is never spawned",
            "`ab spawn guide`",
            "## Repository Customizations",
            ".ab-pristine/",
            "unset every inherited `AB_*` variable",
            "Replace a 1.x `ab-guide`",
        ] {
            assert!(skill.contains(phrase), "SKILL.md lacks `{phrase}`");
        }

        let system = guide_text("references/system.md");
        for phrase in [
            "#general",
            "#intake",
            "#merges",
            "#escalations",
            "| `#<slug>` |",
            "#build-<slug>",
            ".autobuild/board.db",
            "Verify Receipt",
            "AB_TARGET_BRANCH",
            "--kind node",
            "--target ab/<parent>",
            "`local` (default)",
            "`github`",
            "`command`",
            "merge_policy",
            "ab skills upgrade --check",
            "--overwrite-skills",
            "## Repository Customizations",
            "`ab-guide` is distributed",
            "ab build budget",
            "## Updates, Upgrade Builds and Restart",
            "`ab skills upgrade --plan`",
            "`↑ PR #<n>`",
            "Tier 2",
            "`Upgrade Autobuild to <version>`",
            "`↻ Restart <version>`",
            "exits with code 75",
        ] {
            assert!(system.contains(phrase), "system.md lacks `{phrase}`");
        }

        let cookbook = guide_text("references/cookbook.md");
        let headings = headings_outside_fences("cookbook.md", &cookbook);
        for heading in [
            "## Conditional Merge Consent, Protected Paths and Holds",
            "## Generated File Regeneration",
            "## Path-Scoped and Parallel Verification",
            "## Out-of-Scope Observations and Follow-Up Harvesting",
            "## Open-PR Backpressure",
            "## PR Templates, Issue-Closing Links and Post-PR Checks",
            "## Ticket Standard Enforcement and Grooming",
            "## Tighter Review and Stall Caps",
            "## Mid-Build Waits and Steering",
            "## Soft Optimization Loops",
        ] {
            assert!(headings.contains(&heading), "cookbook lacks `{heading}`");
        }
        for phrase in [
            "**1.x feature:**",
            "**2.0 approach:**",
            "**Where:**",
            "[forge].merge_policy",
            "`ab-director`",
            "`ab-reconciler`",
            "AB_TARGET_BRANCH",
            "wait \"$check_pid\"",
            "--status triage",
            "maxOpenPrs",
            "gh pr create",
            "default_turns_budget",
            "review_turns_interval",
            "--kind node",
            "--parent <id>",
            "ab build abort",
        ] {
            assert!(cookbook.contains(phrase), "cookbook lacks `{phrase}`");
        }

        let custom = guide_text("references/custom-runners.md");
        for phrase in [
            "ab_event",
            "`AB_MODEL`",
            "`AB_RUNNER`",
            "`AB_RESUME_SESSION_ID`",
            "cmd+resume:",
            "sh -lc <cmd> sh <args...>",
            "`init`",
            "`text`",
            "`tool_use`",
            "`tool_result`",
            "`usage`",
            "`\"final\": true`",
            "ab-session-id: <id>",
            "stopReason",
            "## Reference Adapter: Pi",
            "$AB_REPO_ROOT/scripts/ab-pi-runner",
        ] {
            assert!(
                custom.contains(phrase),
                "custom-runners.md lacks `{phrase}`"
            );
        }

        let migrate = guide_text("references/migrate-1x.md");
        for phrase in [
            "Export tickets before upgrading the package.",
            "export hosted tickets before upgrading the package",
            "Drain 1.x before upgrading.",
            "ab pause --all",
            "ab abort <build>",
            "ab ticket import .autobuild/tickets",
            "ab init --no-agent",
            "does not load `.env`",
            "$XDG_STATE_HOME/autobuild/worktrees/",
            "git worktree prune",
            "never `rm -rf` that directory",
            "~/.config/autobuild/credentials",
            ".autobuild/accounts/",
            ".agents/skills/ab-guide",
            ".claude/skills/ab-guide",
            "preserved existing non-symlink .claude/skills/ab-guide",
            "Never wipe `.ab/` blindly",
            "`source = \"file\"`",
            "`\"rejected\"`",
            "--status closed",
            "autobuild:in-progress",
            "ab ticket list --status <s>",
            "`tickets` array",
            "AB_CONTEXT_DIR",
            "`removed`",
            "`released`",
            "`conflicted`",
            "ab ticket export",
            "ab ticket import",
        ] {
            assert!(migrate.contains(phrase), "migrate-1x.md lacks `{phrase}`");
        }

        let cli = guide_text("references/cli.md");
        for phrase in [
            "ab ticket export",
            "ab ticket import",
            "id-map.json",
            "--map-file",
            "Imported from <origin>:<old id>",
            "#intake",
            "ab init --no-agent",
            "**Agent mode**",
            "**Interactive mode**",
            "`config_error`",
        ] {
            assert!(cli.contains(phrase), "cli.md lacks `{phrase}`");
        }
        // The thirteen checklist steps, in order, and no fourteenth.
        let mut from = 0;
        for step in 1..=13 {
            let needle = format!("\n{step}. **");
            let at = migrate[from..]
                .find(&needle)
                .unwrap_or_else(|| panic!("checklist step {step} missing or out of order"));
            from += at + needle.len();
        }
        assert!(
            !migrate.contains("\n14. **"),
            "unexpected checklist step 14"
        );
    }

    #[test]
    fn guide_live_profile_commands_include_inspection_and_ui() {
        let cli = guide_text("references/cli.md");
        let (_, live) = cli.split_once("## Live profile commands").unwrap();
        let live = live.split("\n## ").next().unwrap();
        let (supported, rest) = live.split_once("Profiles exclude").unwrap();
        let exclusions = rest.split('.').next().unwrap();
        for command in ["build list", "build show", "agent list", "agent show"] {
            assert!(supported.contains(command), "missing {command}");
            assert!(!exclusions.contains(command), "{command} excluded");
        }
        assert!(supported.contains("ab --profile PATH ui"));
        assert!(!exclusions.contains("`ui`"));
    }

    /// Fenced code blocks in `text` as `(info string, body)`.
    fn fenced_blocks(text: &str) -> Vec<(String, String)> {
        let mut blocks = Vec::new();
        let mut open: Option<(String, String)> = None;
        for line in text.lines() {
            let trimmed = line.trim_start();
            match &mut open {
                None => {
                    if let Some(info) = trimmed.strip_prefix("```") {
                        open = Some((info.trim().to_string(), String::new()));
                    }
                }
                Some((_, body)) => {
                    if trimmed.starts_with("```") {
                        blocks.push(open.take().unwrap());
                    } else {
                        body.push_str(line);
                        body.push('\n');
                    }
                }
            }
        }
        assert!(open.is_none(), "unclosed code fence");
        blocks
    }

    /// Every fence language the guide may use. Anything else fails, so a new example cannot
    /// silently dodge the grounding tests below. The one ```python block (the reference Pi
    /// adapter in `custom-runners.md`) is grounded by `tests/custom_runner_pi.rs`, which checks
    /// it byte for byte against the tested `examples/runners/pi-runner`.
    const GUIDE_FENCES: &[&str] = &[
        "toml",
        "toml-roster",
        "toml-checkout",
        "toml-profile",
        "toml-live",
        "toml-assignments",
        "sh-assignments",
        "sh-inspection",
        "sh-agents",
        "toml-trackers",
        "toml-shop",
        "toml-shop-binding",
        "toml-private",
        "toml-local",
        "toml-1x",
        "sh",
        "sh-1x",
        "markdown",
        "python",
    ];

    fn guide_blocks(lang: &str) -> Vec<(String, String)> {
        let mut out = Vec::new();
        for (rel, bytes) in non_role_files() {
            for (info, body) in fenced_blocks(std::str::from_utf8(&bytes).unwrap()) {
                assert!(
                    GUIDE_FENCES.contains(&info.as_str()),
                    "{rel}: unsupported fence language `{info}`"
                );
                if info == lang {
                    out.push((rel.clone(), body));
                }
            }
        }
        out
    }

    /// Every ```toml example is a complete, valid, warning-free 2.0 `autobuild.toml` (real
    /// deserializer, `validate()` and the unknown-key warnings); every ```toml-1x example is
    /// rejected or warned about.
    #[test]
    fn guide_toml_examples_are_valid() {
        let path = Path::new("./autobuild.toml");
        let source = |body: &str| crate::config::ConfigSources {
            base: Some(body.as_bytes().to_vec()),
            ..Default::default()
        };
        let valid = guide_blocks("toml");
        for (rel, body) in &valid {
            if let Err(err) = Config::from_sources_at(&source(body), path) {
                panic!("{rel}: invalid 2.0 example: {err:#}\n{body}");
            }
            let warnings = crate::config::config_warnings_from_sources(&source(body));
            assert!(
                warnings.is_empty(),
                "{rel}: example warns {warnings:?}\n{body}"
            );
        }
        assert!(valid.len() >= 15, "only {} toml examples", valid.len());

        let legacy = guide_blocks("toml-1x");
        for (rel, body) in &legacy {
            let rejected = Config::from_sources_at(&source(body), path).is_err();
            let warned = !crate::config::config_warnings_from_sources(&source(body)).is_empty();
            assert!(
                rejected || warned,
                "{rel}: a toml-1x example must be rejected or warned by 2.0\n{body}"
            );
        }
        assert!(!legacy.is_empty());
    }

    #[test]
    fn multi_directory_instructions_keep_ownership_and_change_selection_explicit() {
        for role in ALL_ROLES {
            let text = default_skill_content(role).unwrap();
            for phrase in [
                "AB_TURN_ID",
                "AB_ACTOR",
                "@lead:<slug>",
                "ticket:<ticket_ref>",
                "worktree list",
            ] {
                assert!(text.contains(phrase), "{role} missing {phrase}");
            }
        }
        let director = default_skill_content("director").unwrap();
        let lead = default_skill_content("lead").unwrap();
        for text in [director, lead] {
            for phrase in [
                "--project-lead",
                "channel_id",
                "joint acceptance",
                "automatic single-change",
                "--change",
                "--plan-first",
            ] {
                assert!(text.contains(phrase), "missing {phrase}");
            }
            assert!(!text.contains("finalizes the build automatically"));
        }
        assert!(!director.contains("Start each child build with"));
        assert!(lead.contains("--take-ownership"));
        let guide = guide_text("SKILL.md");
        let cookbook = guide_text("references/cookbook.md");
        for heading in [
            "One checkout",
            "Shared Shop",
            "Private multi-team Board",
            "Singleton sysadmin",
            "Delegate work in plain folders",
        ] {
            assert!(cookbook.contains(&format!("## {heading}")));
            assert!(guide.contains(&format!(
                "cookbook.md#{}",
                heading.to_lowercase().replace(' ', "-")
            )));
        }
    }

    /// tests/doctor_profile.rs exercises the offline preview and both live bindings.
    #[test]
    fn guide_profile_examples_are_covered_by_the_cookbook_fixture() {
        for tag in ["toml-shop", "toml-shop-binding", "toml-private"] {
            let blocks = guide_blocks(tag);
            assert_eq!(blocks.len(), 1, "{tag}");
            assert_eq!(blocks[0].0, "ab-guide/references/cookbook.md");
            toml::from_str::<toml::Table>(&blocks[0].1).unwrap();
        }
        let assignments = guide_blocks("toml-assignments");
        assert_eq!(assignments.len(), 1);
        assert_eq!(assignments[0].0, "ab-guide/references/cookbook.md");
        toml::from_str::<toml::Table>(&assignments[0].1).unwrap();
        let trackers = guide_blocks("toml-trackers");
        assert_eq!(trackers.len(), 1);
        toml::from_str::<toml::Table>(&trackers[0].1).unwrap();
        let live = guide_blocks("toml-live");
        assert_eq!(live.len(), 1);
        assert_eq!(live[0].0, "ab-guide/references/cookbook.md");
        toml::from_str::<toml::Table>(&live[0].1).unwrap();
        let blocks = guide_blocks("toml-profile");
        assert_eq!(blocks.len(), 4);
        for (rel, body) in blocks {
            assert_eq!(rel, "ab-guide/references/cookbook.md");
            toml::from_str::<toml::Table>(&body).unwrap();
        }
    }

    #[test]
    fn guide_live_checkout_examples_load() {
        let blocks = guide_blocks("toml-checkout");
        assert!(!blocks.is_empty());
        for (_, body) in blocks {
            let sources = crate::config::ConfigSources {
                base: Some(body.as_bytes().to_vec()),
                ..Default::default()
            };
            let cfg = Config::from_sources_at(&sources, Path::new("/shop/autobuild.toml")).unwrap();
            assert_eq!(cfg.intake_responder.as_deref(), Some("intake"));
            cfg.roster
                .as_ref()
                .unwrap()
                .validate_for_build("shop-lead")
                .unwrap();
            assert!(crate::config::config_warnings_from_sources(&sources).is_empty());
        }
    }

    #[test]
    fn guide_roster_examples_resolve_offline() {
        use crate::config::roster::RosterDocument;
        let blocks = guide_blocks("toml-roster");
        assert!(!blocks.is_empty());
        for (rel, body) in blocks {
            let doc: RosterDocument = toml::from_str(&body).unwrap();
            let checkout = Path::new("/shop");
            let roster = doc
                .resolve(checkout)
                .unwrap_or_else(|e| panic!("{rel}: {e:#}"));
            roster.validate_for_build("shop-lead").unwrap();
            let owner = roster.get("shop-lead").unwrap();
            assert_eq!(owner.launch.runner, "codex");
            assert!(owner.launch.args.is_empty());
            assert_eq!(owner.home.as_deref(), Some(checkout));
            let lead = roster.get("lead").unwrap();
            assert_eq!(lead.launch.args, ["--verbose"]);
            assert!(lead.assignment_only && lead.home.is_none());
            assert_eq!(roster.iter().count(), 2);
        }
    }

    /// Every ```toml-local example is a valid, warning-free `.autobuild/local.toml` on its own.
    #[test]
    fn guide_toml_local_examples_are_valid() {
        let local = guide_blocks("toml-local");
        for (rel, body) in &local {
            let sources = crate::config::ConfigSources {
                base: None,
                local: Some(body.as_bytes().to_vec()),
                ..Default::default()
            };
            if let Err(err) = Config::from_sources(&sources) {
                panic!("{rel}: invalid local.toml example: {err:#}\n{body}");
            }
            let warnings = crate::config::config_warnings_from_sources(&sources);
            assert!(
                warnings.is_empty(),
                "{rel}: local.toml example warns {warnings:?}\n{body}"
            );
        }
        assert!(!local.is_empty());
    }

    /// Fills `<placeholder>`s with sample values that parse.
    fn fill_placeholders(line: &str) -> String {
        let mut out = String::new();
        let mut rest = line;
        while let Some(start) = rest.find('<') {
            let Some(len) = rest[start + 1..].find('>') else {
                break;
            };
            let name = &rest[start + 1..start + 1 + len];
            if name.is_empty()
                || !name
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
            {
                break;
            }
            out.push_str(&rest[..start]);
            out.push_str(match name {
                "id" => "42",
                "n" => "5",
                "slug" | "node-slug" | "parent" => "my-build",
                "url" => "https://example.com/acme/widgets/pull/7",
                "channel" => "general",
                _ => "sample",
            });
            rest = &rest[start + 2 + len..];
        }
        out.push_str(rest);
        out
    }

    /// Minimal POSIX-ish word splitter for one simple command: single and double quotes,
    /// backslash escapes, and a trailing ` # comment`. Panics on unquoted shell operators, so
    /// every example must be a single `ab` invocation.
    fn split_words(line: &str) -> Vec<String> {
        let mut words = Vec::new();
        let mut word: Option<String> = None;
        let mut chars = line.chars().peekable();
        while let Some(c) = chars.next() {
            match c {
                ' ' | '\t' => {
                    if let Some(w) = word.take() {
                        words.push(w);
                    }
                }
                '#' if word.is_none() => break,
                '\'' => {
                    let w = word.get_or_insert_with(String::new);
                    for c in chars.by_ref() {
                        if c == '\'' {
                            break;
                        }
                        w.push(c);
                    }
                }
                '"' => {
                    let w = word.get_or_insert_with(String::new);
                    while let Some(c) = chars.next() {
                        match c {
                            '"' => break,
                            '\\' => w.push(chars.next().unwrap()),
                            c => w.push(c),
                        }
                    }
                }
                '\\' => word
                    .get_or_insert_with(String::new)
                    .push(chars.next().unwrap()),
                '|' | '&' | ';' | '<' | '>' | '`' | '(' | ')' => {
                    panic!("shell operator `{c}` in example `{line}`")
                }
                c => word.get_or_insert_with(String::new).push(c),
            }
        }
        if let Some(w) = word {
            words.push(w);
        }
        words
    }

    /// `ab …` lines from ```sh (or ```sh-1x) blocks, filled and split.
    fn guide_ab_invocations(lang: &str) -> Vec<(String, String, Vec<String>)> {
        let mut out = Vec::new();
        for (rel, body) in guide_blocks(lang) {
            for line in body.lines() {
                if !line.starts_with("ab ") {
                    continue;
                }
                let words = split_words(&fill_placeholders(line));
                out.push((rel.clone(), line.to_string(), words));
            }
        }
        out
    }

    /// Every `ab …` line in a ```sh example parses with the real CLI (full subcommand path and
    /// flags); every `ab …` line in a ```sh-1x example is a 1.x command 2.0 rejects.
    #[test]
    fn guide_cli_examples_parse() {
        use clap::Parser;
        use clap::error::ErrorKind as ClapErrorKind;

        let valid = guide_ab_invocations("sh");
        let assignment_commands = guide_ab_invocations("sh-assignments");
        assert_eq!(assignment_commands.len(), 8);
        let inspection = guide_ab_invocations("sh-inspection");
        let agents = guide_ab_invocations("sh-agents");
        assert_eq!(inspection.len(), 3);
        assert_eq!(agents.len(), 2);
        for (rel, line, words) in valid
            .iter()
            .chain(&assignment_commands)
            .chain(&inspection)
            .chain(&agents)
        {
            if let Err(err) = crate::cli::Cli::try_parse_from(words) {
                panic!("{rel}: `{line}` does not parse ({words:?}):\n{err}");
            }
        }
        assert!(valid.len() >= 80, "only {} ab examples", valid.len());
        for file in [
            "ab-guide/SKILL.md",
            "ab-guide/references/cli.md",
            "ab-guide/references/cookbook.md",
            "ab-guide/references/migrate-1x.md",
            "ab-tickets/SKILL.md",
        ] {
            assert!(
                valid.iter().any(|(rel, _, _)| rel == file),
                "no parsed ab example in {file}"
            );
        }

        let legacy = guide_ab_invocations("sh-1x");
        for (rel, line, words) in &legacy {
            let err = crate::cli::Cli::try_parse_from(words)
                .err()
                .unwrap_or_else(|| panic!("{rel}: 1.x example `{line}` parses in 2.0"));
            assert!(
                !matches!(
                    err.kind(),
                    ClapErrorKind::DisplayHelp | ClapErrorKind::DisplayVersion
                ),
                "{rel}: `{line}`"
            );
        }
        assert!(legacy.len() >= 6, "only {} 1.x examples", legacy.len());
    }

    #[test]
    fn example_helpers_split_quote_and_fill() {
        assert_eq!(
            split_words(&fill_placeholders(
                r#"ab msg post build-<slug> "@lead:<slug> hi" --thread <id>  # note"#
            )),
            [
                "ab",
                "msg",
                "post",
                "build-my-build",
                "@lead:my-build hi",
                "--thread",
                "42"
            ]
        );
        assert_eq!(
            split_words(r#"ab ticket create 'a "b"' --body "$(cat x)""#),
            ["ab", "ticket", "create", "a \"b\"", "--body", "$(cat x)"]
        );
    }

    #[test]
    #[should_panic(expected = "shell operator")]
    fn example_helpers_reject_pipelines() {
        split_words("ab --json ticket list | jq .");
    }

    #[test]
    fn init_installs_guide_with_references_baseline_and_claude_link() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        let report = install_default_skills(&SkillTree::shared(root), false).unwrap();
        assert!(report.installed.contains(&"ab-guide".to_string()));
        assert!(report.warnings.is_empty(), "{:?}", report.warnings);
        let files = guide_files();
        assert!(files.len() > 1);
        for (rel, bytes) in &files {
            assert_eq!(
                &fs::read(root.join(".agents/skills/ab-guide").join(rel)).unwrap(),
                bytes,
                "{rel}"
            );
            assert_eq!(
                &fs::read(root.join(".agents/skills/.ab-pristine/ab-guide").join(rel)).unwrap(),
                bytes,
                "baseline {rel}"
            );
        }
        let sync = sync_claude_skills(root, false).unwrap();
        assert!(sync.synced.contains(&"ab-guide".to_string()));
        assert!(sync.warnings.is_empty(), "{:?}", sync.warnings);
        let link = root.join(".claude/skills/ab-guide");
        assert_eq!(
            fs::read_link(&link).unwrap(),
            PathBuf::from("../../.agents/skills/ab-guide")
        );
        assert_eq!(
            fs::read(link.join("references/cookbook.md")).unwrap(),
            files["references/cookbook.md"]
        );
        assert!(detect_legacy_1x_skills(root).unwrap().is_empty());
        assert!(
            crate::skill_upgrade::pending_upgrade(
                &SkillTree::shared(root),
                &SkillDistribution::embedded()
            )
            .unwrap()
            .is_empty()
        );
    }

    #[test]
    fn preexisting_guide_is_preserved_and_never_flagged_legacy() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        // A 1.x guide in both discovery roots plus a 1.x baseline with an extra reference.
        let live = root.join(".agents/skills/ab-guide");
        fs::create_dir_all(live.join("references")).unwrap();
        fs::write(
            live.join("SKILL.md"),
            "---\nname: ab-guide\n---\n1.x guide\n",
        )
        .unwrap();
        fs::write(live.join("references/accounts.md"), "1.x accounts\n").unwrap();
        let base = root.join(".agents/skills/.ab-pristine/ab-guide");
        fs::create_dir_all(base.join("references")).unwrap();
        fs::write(base.join("references/accounts.md"), "1.x accounts\n").unwrap();
        let claude = root.join(".claude/skills/ab-guide");
        fs::create_dir_all(&claude).unwrap();
        fs::write(claude.join("SKILL.md"), "claude-only 1.x guide\n").unwrap();

        let report = install_default_skills(&SkillTree::shared(root), false).unwrap();
        assert!(report.installed.contains(&"ab-guide".to_string()));
        // The live SKILL.md is kept and gets no baseline; the new references are installed.
        assert_eq!(
            fs::read_to_string(live.join("SKILL.md")).unwrap(),
            "---\nname: ab-guide\n---\n1.x guide\n"
        );
        assert!(!base.join("SKILL.md").exists());
        let files = guide_files();
        for (rel, bytes) in files.iter().filter(|(r, _)| *r != "SKILL.md") {
            assert_eq!(&fs::read(live.join(rel)).unwrap(), bytes, "{rel}");
            assert_eq!(&fs::read(base.join(rel)).unwrap(), bytes, "baseline {rel}");
        }
        assert!(live.join("references/accounts.md").exists());

        let sync = sync_claude_skills(root, false).unwrap();
        assert!(!sync.synced.contains(&"ab-guide".to_string()));
        assert!(
            sync.warnings.contains(&"preserved existing non-symlink .claude/skills/ab-guide (to replace it with a symlink, save any Claude-only content you need, delete it, and re-run `ab init`; or run `ab init --overwrite-skills`, which also discards local edits to every vendored skill)".to_string()),
            "{:?}",
            sync.warnings
        );
        assert_eq!(
            fs::read_to_string(claude.join("SKILL.md")).unwrap(),
            "claude-only 1.x guide\n"
        );

        // Neither root nor the baseline is reported as a 1.x leftover.
        assert!(
            detect_legacy_1x_skills(root).unwrap().is_empty(),
            "{:?}",
            detect_legacy_1x_skills(root).unwrap()
        );
        // The existing detection signal surfaces the stale guide instead.
        let drift = crate::skill_upgrade::pending_upgrade(
            &SkillTree::shared(root),
            &SkillDistribution::embedded(),
        )
        .unwrap();
        assert_eq!(
            drift,
            vec![crate::skill_upgrade::RoleDrift {
                skill: "ab-guide".into(),
                kind: crate::skill_upgrade::DriftKind::Differs,
            }]
        );
    }

    #[test]
    fn detect_legacy_1x_guide_flags_1x_content_only() {
        let guide_1x = "---\nname: ab-guide\ndescription: Authoritative reference.\n---\n\n# Autobuild system guide\n";
        let write = |root: &Path, rel: &str, body: &str| {
            let p = root.join(rel);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, body).unwrap();
        };

        // The embedded 2.0 guide (installed by `ab init`) is never flagged, also with
        // customizations, and the managed `.claude` symlink does not double-report.
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        install_skills(
            &SkillTree::shared(root),
            &SkillDistribution::embedded(),
            false,
        )
        .unwrap();
        fs::create_dir_all(root.join(".claude")).unwrap();
        sync_claude_skills(root, false).unwrap();
        assert!(detect_legacy_1x_guide(root).unwrap().is_empty());
        let live = root.join(".agents/skills/ab-guide/SKILL.md");
        let mut text = fs::read_to_string(&live).unwrap();
        text.push_str("\n## Repository Customizations\n\nWe used `ab upgrade` in 1.x.\n");
        fs::write(&live, text).unwrap();
        assert!(detect_legacy_1x_guide(root).unwrap().is_empty());

        // Each 1.x signal, in the live guide.
        for (rel, body, reason) in [
            ("SKILL.md", guide_1x, "heading `# Autobuild system guide`"),
            (
                "SKILL.md",
                "---\nname: ab-guide\n---\n\n# Auto-Build System Guide\n",
                "heading `# Auto-Build System Guide`",
            ),
            (
                "SKILL.md",
                "---\nname: ab-guide\ndescription: how `ab init` and `ab upgrade` treat skills\n---\n\n# Guide\n",
                "`ab upgrade`",
            ),
            (
                "references/operator-api.md",
                "x",
                "references/operator-api.md",
            ),
        ] {
            let tmp = TempDir::new().unwrap();
            write(tmp.path(), &format!(".agents/skills/ab-guide/{rel}"), body);
            let found = detect_legacy_1x_guide(tmp.path()).unwrap();
            assert_eq!(found.len(), 1, "{rel}: {found:?}");
            assert!(
                found[0].starts_with(".agents/skills/ab-guide ("),
                "{found:?}"
            );
            assert!(found[0].contains(reason), "{found:?}");
        }

        // A 1.x pristine baseline and a non-symlink 1.x `.claude/skills/ab-guide`.
        let tmp = TempDir::new().unwrap();
        write(
            tmp.path(),
            ".agents/skills/.ab-pristine/ab-guide/SKILL.md",
            guide_1x,
        );
        write(tmp.path(), ".claude/skills/ab-guide/SKILL.md", guide_1x);
        assert_eq!(
            detect_legacy_1x_guide(tmp.path())
                .unwrap()
                .iter()
                .map(|f| f.split(' ').next().unwrap())
                .collect::<Vec<_>>(),
            [
                ".agents/skills/.ab-pristine/ab-guide",
                ".claude/skills/ab-guide"
            ]
        );

        // A 1.x live guide reached through the managed symlink is reported once.
        let tmp = TempDir::new().unwrap();
        write(tmp.path(), ".agents/skills/ab-guide/SKILL.md", guide_1x);
        fs::create_dir_all(tmp.path().join(".claude")).unwrap();
        sync_claude_skills(tmp.path(), false).unwrap();
        assert_eq!(detect_legacy_1x_guide(tmp.path()).unwrap().len(), 1);
    }

    // -----------------------------------------------------------------------------------------
    // `ab-tickets`: a non-role distributed skill (ADR 026 §1)
    // -----------------------------------------------------------------------------------------

    #[test]
    fn ab_tickets_skill_is_domain_neutral_and_never_trips_1x_detection() {
        let dist = SkillDistribution::embedded();
        let files = dist.files("ab-tickets").expect("ab-tickets is distributed");
        assert_eq!(files.keys().collect::<Vec<_>>(), ["SKILL.md"]);
        let skill = std::str::from_utf8(&files["SKILL.md"]).unwrap();
        assert!(skill.contains("\n# Tickets (`ab-tickets`)\n"));
        for marker in ["# /tickets"].iter().chain(LEGACY_1X_TICKETS_MARKERS) {
            assert!(
                !skill.contains(marker),
                "ab-tickets mentions 1.x `{marker}`"
            );
        }
        for phrase in [
            "`~/.agents/skills/ab-tickets/`",
            "`.autobuild/skills/ab-tickets/SKILL.md`",
            "`ab spawn tickets`",
            "## What a Ticket Needs",
            "## Metadata and Linking",
            "## Software Specifications",
            "non-goals",
            "acceptance criteria",
            "--blocked-by",
            "ab ticket block <id> --by <id>",
            "ab ticket search",
            "--kind node",
            "--parent <id>",
            "(ticket:<id>)",
            "`triage`",
            "`icebox`",
            "`ready`",
            "scope_label",
            "create_labels",
            "--body-file <path>",
            "--body -",
        ] {
            assert!(skill.contains(phrase), "ab-tickets lacks `{phrase}`");
        }
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path().join("ab-tickets");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("SKILL.md"), skill).unwrap();
        assert_eq!(legacy_1x_tickets_reason(&dir).unwrap(), None);

        let guide = guide_text("SKILL.md");
        for phrase in [
            "`~/.agents/skills/ab-guide/`",
            "`.autobuild/skills/ab-guide/SKILL.md`",
            "sibling `ab-tickets` skill",
        ] {
            assert!(guide.contains(phrase), "ab-guide lacks `{phrase}`");
        }
    }

    #[test]
    fn detect_legacy_1x_tickets_flags_1x_content_only() {
        let tickets_1x = "---\nname: tickets\ndescription: Work this repo's local ticket tracker.\n---\n\n# /tickets\n\nUse `ab ticket move` and `.autobuild/tickets/`.\n";
        let write = |root: &Path, rel: &str, body: &str| {
            let p = root.join(rel);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, body).unwrap();
        };

        // The embedded 2.0 skill is never flagged, also with customizations that mention 1.x
        // paths and commands, and the managed `.claude` symlink does not double-report.
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        install_skills(
            &SkillTree::shared(root),
            &SkillDistribution::embedded(),
            false,
        )
        .unwrap();
        fs::create_dir_all(root.join(".claude")).unwrap();
        sync_claude_skills(root, false).unwrap();
        assert!(detect_legacy_1x_tickets(root).unwrap().is_empty());
        let live = root.join(".agents/skills/ab-tickets/SKILL.md");
        let mut text = fs::read_to_string(&live).unwrap();
        text.push_str(
            "\nWe imported with `ab ticket import .autobuild/tickets/` and used `ab answer`, `ab ticket move` and `ab ticket states` in 1.x.\n",
        );
        fs::write(&live, text).unwrap();
        assert!(detect_legacy_1x_tickets(root).unwrap().is_empty());

        // Each 1.x signal, in the live dir, the baseline and a non-managed `.claude` copy.
        let skill_2x = std::str::from_utf8(
            &SkillDistribution::embedded().files("ab-tickets").unwrap()["SKILL.md"],
        )
        .unwrap()
        .to_string();
        let above_slot = |line: &str| {
            skill_2x.replacen(
                "\n## Repository Customizations\n",
                &format!("\n{line}\n\n## Repository Customizations\n"),
                1,
            )
        };
        let cases: Vec<(String, &str)> = vec![
            (tickets_1x.to_string(), "heading `# /tickets`"),
            (
                "---\nname: tickets\n---\n\n# /Tickets\n".to_string(),
                "heading `# /Tickets`",
            ),
            (
                "---\nname: tickets\n---\n\n# Tickets\n\nFiles live in `.autobuild/tickets/ready/`.\n"
                    .to_string(),
                "`.autobuild/tickets/`",
            ),
            (above_slot("Run `ab ticket move 7 ready`."), "`ab ticket move`"),
            (above_slot("Run `ab ticket states`."), "`ab ticket states`"),
            (above_slot("Run `ab answer <node>`."), "`ab answer`"),
        ];
        for (body, reason) in &cases {
            for rel in [
                ".agents/skills/ab-tickets",
                ".agents/skills/.ab-pristine/ab-tickets",
                ".claude/skills/ab-tickets",
            ] {
                let tmp = TempDir::new().unwrap();
                write(tmp.path(), &format!("{rel}/SKILL.md"), body);
                let found = detect_legacy_1x_tickets(tmp.path()).unwrap();
                assert_eq!(found.len(), 1, "{rel} {reason}: {found:?}");
                assert!(found[0].starts_with(&format!("{rel} (")), "{found:?}");
                assert!(found[0].contains(reason), "{found:?}");
            }
        }

        // A 1.x live skill reached through the managed symlink is reported once.
        let tmp = TempDir::new().unwrap();
        write(tmp.path(), ".agents/skills/ab-tickets/SKILL.md", tickets_1x);
        fs::create_dir_all(tmp.path().join(".claude")).unwrap();
        sync_claude_skills(tmp.path(), false).unwrap();
        assert!(
            fs::symlink_metadata(tmp.path().join(".claude/skills/ab-tickets"))
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(detect_legacy_1x_tickets(tmp.path()).unwrap().len(), 1);

        // A personal tree checks its own live and baseline dirs, never `.claude/skills`.
        let tmp = TempDir::new().unwrap();
        write(
            tmp.path(),
            ".autobuild/skills/ab-tickets/SKILL.md",
            tickets_1x,
        );
        write(
            tmp.path(),
            ".autobuild/skills/.ab-pristine/ab-tickets/SKILL.md",
            tickets_1x,
        );
        write(tmp.path(), ".claude/skills/ab-tickets/SKILL.md", tickets_1x);
        write(tmp.path(), ".agents/skills/ab-tickets/SKILL.md", tickets_1x);
        assert_eq!(
            detect_legacy_1x_tickets_in(&SkillTree::personal(tmp.path()))
                .unwrap()
                .iter()
                .map(|f| f.split(' ').next().unwrap())
                .collect::<Vec<_>>(),
            [
                ".autobuild/skills/ab-tickets",
                ".autobuild/skills/.ab-pristine/ab-tickets"
            ]
        );

        // A missing or non-directory entry is not 1.x content.
        let tmp = TempDir::new().unwrap();
        write(tmp.path(), ".agents/skills/ab-tickets", "a file");
        assert!(detect_legacy_1x_tickets(tmp.path()).unwrap().is_empty());
        assert_eq!(
            legacy_1x_tickets_reason(&tmp.path().join("nowhere")).unwrap(),
            None
        );
    }

    // -----------------------------------------------------------------------------------------
    // Personal and shared skill trees (#1666, docs/design/setup.md §1–3)
    // -----------------------------------------------------------------------------------------

    use crate::config::{Layout, LayoutKind};

    fn tree(kind: LayoutKind, root: &Path) -> SkillTree {
        match kind {
            LayoutKind::Personal => SkillTree::personal(root),
            LayoutKind::Shared => SkillTree::shared(root),
        }
    }

    #[test]
    fn skill_tree_paths_by_layout() {
        let root = Path::new("/r");
        let personal = SkillTree::personal(root);
        assert_eq!(personal.live_rel(), ".autobuild/skills");
        assert_eq!(personal.parent_rels(), [".autobuild", ".autobuild/skills"]);
        assert_eq!(personal.pristine_rel(), ".autobuild/skills/.ab-pristine");
        assert_eq!(personal.live_dir(), root.join(".autobuild/skills"));
        assert!(!personal.claude_links());
        let shared = SkillTree::shared(root);
        assert_eq!(shared.live_rel(), LIVE_SKILLS_DIR);
        assert_eq!(shared.parent_rels(), [".agents", ".agents/skills"]);
        assert_eq!(shared.pristine_rel(), pristine_root_rel());
        assert!(shared.claude_links());
        for kind in [LayoutKind::Personal, LayoutKind::Shared] {
            let layout = Layout::new(root.to_path_buf(), kind);
            assert_eq!(layout.skill_tree(), tree(kind, root));
            assert_eq!(layout.skills_dir(), layout.skill_tree().live_dir());
            assert_eq!(
                layout.pristine_dir(),
                root.join(layout.skill_tree().pristine_rel())
            );
            assert_eq!(layout.claude_links(), kind == LayoutKind::Shared);
        }
    }

    #[test]
    fn install_writes_every_distributed_file_and_baseline_in_both_layouts() {
        let dist = SkillDistribution::embedded();
        for kind in [LayoutKind::Personal, LayoutKind::Shared] {
            let tmp = TempDir::new().unwrap();
            let root = tmp.path();
            let t = tree(kind, root);
            let report = install_default_skills(&t, false).unwrap();
            assert!(report.warnings.is_empty(), "{kind}: {:?}", report.warnings);
            assert_eq!(report.installed, distributed_skill_names(), "{kind}");
            let mut files = 0;
            for skill in dist.skills() {
                for (rel, bytes) in dist.files(skill).unwrap() {
                    let live = root.join(t.live_rel()).join(skill).join(rel);
                    let base = root.join(t.pristine_rel()).join(skill).join(rel);
                    assert_eq!(&fs::read(&live).unwrap(), bytes, "{kind} {skill}/{rel}");
                    assert_eq!(&fs::read(&base).unwrap(), bytes, "{kind} {skill}/{rel}");
                    files += 1;
                }
            }
            // Every role plus the guide and each of its references.
            assert!(files > ALL_ROLES.len() + 1, "{files}");
            let other = tree(kind.other_kind(), root);
            assert!(!root.join(other.live_rel()).exists(), "{kind}");
            assert!(!root.join(".claude").exists(), "{kind}");
            match kind {
                LayoutKind::Personal => assert!(!root.join(".agents").exists()),
                LayoutKind::Shared => assert!(!root.join(".autobuild").exists()),
            }
        }
    }

    #[test]
    fn customized_skill_preserved_and_overwrite_resets_only_selected_tree() {
        for kind in [LayoutKind::Personal, LayoutKind::Shared] {
            let tmp = TempDir::new().unwrap();
            let root = tmp.path();
            let t = tree(kind, root);
            let other = tree(kind.other_kind(), root);
            install_default_skills(&other, false).unwrap();
            let other_coder = root.join(other.live_rel()).join("ab-coder/SKILL.md");
            fs::write(&other_coder, "OTHER CUSTOM\n").unwrap();

            install_default_skills(&t, false).unwrap();
            let coder = root.join(t.live_rel()).join("ab-coder/SKILL.md");
            let guide_ref = root
                .join(t.live_rel())
                .join("ab-guide/references/cookbook.md");
            fs::write(&coder, "MY CODER\n").unwrap();
            fs::write(&guide_ref, "MY COOKBOOK\n").unwrap();

            // A repeat install preserves customizations.
            let report = install_default_skills(&t, false).unwrap();
            assert!(
                report.installed.is_empty(),
                "{kind}: {:?}",
                report.installed
            );
            assert_eq!(fs::read_to_string(&coder).unwrap(), "MY CODER\n");
            assert_eq!(fs::read_to_string(&guide_ref).unwrap(), "MY COOKBOOK\n");

            // Overwrite resets the selected tree only.
            install_default_skills(&t, true).unwrap();
            assert_eq!(
                fs::read_to_string(&coder).unwrap(),
                default_skill_content("coder").unwrap()
            );
            assert_eq!(
                fs::read_to_string(&guide_ref).unwrap(),
                guide_text("references/cookbook.md")
            );
            assert_eq!(fs::read_to_string(&other_coder).unwrap(), "OTHER CUSTOM\n");
        }
    }

    #[cfg(unix)]
    #[test]
    fn personal_install_never_writes_through_links() {
        use std::os::unix::fs::symlink;
        let empty = |dir: &Path| fs::read_dir(dir).unwrap().next().is_none();
        for overwrite in [false, true] {
            // `.autobuild` and `.autobuild/skills` symlinked outside: every role skipped.
            for parent in [".autobuild", ".autobuild/skills"] {
                let tmp = TempDir::new().unwrap();
                let outside = TempDir::new().unwrap();
                let root = tmp.path();
                fs::create_dir_all(root.join(".autobuild")).unwrap();
                if parent == ".autobuild" {
                    fs::remove_dir(root.join(".autobuild")).unwrap();
                }
                symlink(outside.path(), root.join(parent)).unwrap();
                let report = install_default_skills(&SkillTree::personal(root), overwrite).unwrap();
                assert!(report.installed.is_empty(), "{parent}");
                assert_eq!(report.warnings.len(), 1, "{parent}: {:?}", report.warnings);
                assert!(
                    report.warnings[0].contains(&format!("{parent} is a symlink")),
                    "{:?}",
                    report.warnings
                );
                assert!(empty(outside.path()), "{parent}");
            }

            // Role dir, leaf and nested `references` dir symlinked outside: that role skipped.
            for (link, skill) in [
                ("ab-coder", "ab-coder"),
                ("ab-coder/SKILL.md", "ab-coder"),
                ("ab-guide/references", "ab-guide"),
            ] {
                let tmp = TempDir::new().unwrap();
                let outside = TempDir::new().unwrap();
                let root = tmp.path();
                let target = if link.ends_with(".md") {
                    let f = outside.path().join("f.md");
                    fs::write(&f, "OUTSIDE").unwrap();
                    f
                } else {
                    outside.path().to_path_buf()
                };
                let at = root.join(".autobuild/skills").join(link);
                fs::create_dir_all(at.parent().unwrap()).unwrap();
                symlink(&target, &at).unwrap();
                let report = install_default_skills(&SkillTree::personal(root), overwrite).unwrap();
                assert_eq!(report.warnings.len(), 1, "{link}: {:?}", report.warnings);
                assert!(
                    report.warnings[0].starts_with(&format!(
                        "skipped installing {skill}: .autobuild/skills/{link} is a symlink"
                    )),
                    "{:?}",
                    report.warnings
                );
                assert!(!report.installed.contains(&skill.to_string()));
                assert!(
                    !root
                        .join(".autobuild/skills/.ab-pristine")
                        .join(skill)
                        .exists()
                );
                if link.ends_with(".md") {
                    assert_eq!(fs::read_to_string(&target).unwrap(), "OUTSIDE");
                } else {
                    assert!(empty(outside.path()), "{link}");
                }
                assert!(root.join(".autobuild/skills/ab-lead/SKILL.md").is_file());
                assert!(!root.join(".agents").exists());
            }

            // `.ab-pristine` symlinked outside: baseline warning, live still installs.
            let tmp = TempDir::new().unwrap();
            let outside = TempDir::new().unwrap();
            let root = tmp.path();
            fs::create_dir_all(root.join(".autobuild/skills")).unwrap();
            symlink(outside.path(), root.join(".autobuild/skills/.ab-pristine")).unwrap();
            let report = install_default_skills(&SkillTree::personal(root), overwrite).unwrap();
            assert_eq!(report.installed.len(), distributed_skill_names().len());
            assert_eq!(report.warnings.len(), 1, "{:?}", report.warnings);
            assert!(
                report.warnings[0].starts_with(
                    "baseline not recorded: .autobuild/skills/.ab-pristine is a symlink"
                )
            );
            assert!(empty(outside.path()));
            assert!(root.join(".autobuild/skills/ab-coder/SKILL.md").is_file());
        }
    }

    #[test]
    fn load_skill_reads_only_the_selected_tree_for_every_role() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        for kind in [LayoutKind::Personal, LayoutKind::Shared] {
            for &role in ALL_ROLES {
                let rel = format!("{}/ab-{role}/SKILL.md", tree(kind, root).live_rel());
                fs::create_dir_all(root.join(&rel).parent().unwrap()).unwrap();
                fs::write(root.join(&rel), format!("{kind} {role} SENTINEL")).unwrap();
            }
        }
        for kind in [LayoutKind::Personal, LayoutKind::Shared] {
            let layout = Layout::new(root.to_path_buf(), kind);
            for &role in ALL_ROLES {
                let text = load_skill(&layout, role).unwrap();
                assert_eq!(text, format!("{kind} {role} SENTINEL"));
                assert!(!text.contains(kind.other_kind().as_str()), "{text}");
            }
        }
    }

    #[test]
    fn load_skill_falls_back_to_the_default_never_the_other_tree() {
        for kind in [LayoutKind::Personal, LayoutKind::Shared] {
            let tmp = TempDir::new().unwrap();
            let root = tmp.path();
            let layout = Layout::new(root.to_path_buf(), kind);
            // The other tree is customized; the selected one is missing the role.
            install_default_skills(&tree(kind.other_kind(), root), false).unwrap();
            install_default_skills(&tree(kind, root), false).unwrap();
            for &role in ALL_ROLES {
                let other = root
                    .join(tree(kind.other_kind(), root).live_rel())
                    .join(format!("ab-{role}/SKILL.md"));
                fs::write(&other, "OTHER TREE SENTINEL").unwrap();
                fs::remove_file(layout.skills_dir().join(format!("ab-{role}/SKILL.md"))).unwrap();
                assert_eq!(
                    load_skill(&layout, role).unwrap(),
                    default_skill_content(role).unwrap(),
                    "{kind} {role}"
                );
            }
            // Unknown roles error; `guide` errors only while its SKILL.md is absent.
            assert!(load_skill(&layout, "nope").is_err());
            fs::remove_file(layout.guide_path()).unwrap();
            let err = load_skill(&layout, "guide").unwrap_err();
            assert!(err.to_string().contains("unknown Autobuild role"), "{err}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn load_skill_dangling_link_falls_back_and_unreadable_entry_errors() {
        use std::os::unix::fs::symlink;
        for kind in [LayoutKind::Personal, LayoutKind::Shared] {
            let tmp = TempDir::new().unwrap();
            let root = tmp.path();
            let layout = Layout::new(root.to_path_buf(), kind);
            let dir = layout.skills_dir();
            fs::create_dir_all(dir.join("ab-lead")).unwrap();
            symlink(root.join("missing.md"), dir.join("ab-lead/SKILL.md")).unwrap();
            assert_eq!(
                load_skill(&layout, "lead").unwrap(),
                default_skill_content("lead").unwrap()
            );
            fs::create_dir_all(dir.join("ab-coder/SKILL.md")).unwrap();
            let err = load_skill(&layout, "coder").unwrap_err();
            let msg = format!("{err:#}");
            assert!(msg.contains("failed to read vendored skill"), "{msg}");
            assert!(msg.contains(&dir.join("ab-coder/SKILL.md").display().to_string()));
        }
    }
}
