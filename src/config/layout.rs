//! Personal versus shared layout resolution for the main checkout (docs/design/setup.md §1,
//! ADR 023).
//!
//! Exactly one primary config selects its layout: `.autobuild/autobuild.toml` (personal) or
//! `autobuild.toml` (shared). Both present is a conflict that is never merged. Without a primary,
//! existing shared Autobuild skill artifacts select a shared repair; otherwise the checkout is
//! fresh and personal. Every config consumer loads through the [`Layout`] picked here.
//!
//! Config files are probed by presence ([`is_present`], [`read_present`]): any directory entry,
//! including a directory or a dangling symlink, is present, and reading it is then an error rather
//! than "absent".

use std::fmt;
use std::fs;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};

use anyhow::Result;
use serde::Serialize;

use super::{
    CONFIG_FILE, Config, ConfigSources, config_warnings_from_sources, local_config_path,
    read_optional, state_dir,
};
use crate::skills;

/// How diagnostics name the personal primary, relative to the main checkout.
pub const PERSONAL_CONFIG_LABEL: &str = ".autobuild/autobuild.toml";
pub use crate::skills::PERSONAL_SKILLS_DIR;
/// Names "the primary" when no layout is selected (a dual-primary conflict).
pub const EITHER_PRIMARY_LABEL: &str = "autobuild.toml or .autobuild/autobuild.toml";

/// Which files the main checkout's configuration and skills live in.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LayoutKind {
    /// `.autobuild/autobuild.toml` and `.autobuild/skills/`: ignored, owned by one person.
    Personal,
    /// `autobuild.toml` and `.agents/skills/`: committed, shared with the repository.
    Shared,
}

impl LayoutKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Personal => "personal",
            Self::Shared => "shared",
        }
    }

    /// The layout that is not `self`.
    pub fn other_kind(self) -> Self {
        match self {
            Self::Personal => Self::Shared,
            Self::Shared => Self::Personal,
        }
    }
}

impl fmt::Display for LayoutKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Why [`resolve_layout`] selected what it did.
#[derive(Clone, PartialEq, Eq, Debug, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum LayoutBasis {
    /// Only `.autobuild/autobuild.toml` is present.
    PersonalPrimary,
    /// Only `autobuild.toml` is present.
    SharedPrimary,
    /// No primary, but shared Autobuild skill artifacts exist (repo-relative, sorted).
    SharedRepair { indicators: Vec<String> },
    /// No primary and no shared artifacts: personal.
    Fresh,
    /// Both primaries are present.
    Conflict,
}

/// A selected layout for one main checkout. Pinned for a session by long-running consumers.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Layout {
    repo_root: PathBuf,
    kind: LayoutKind,
}

fn primary_path_of(repo_root: &Path, kind: LayoutKind) -> PathBuf {
    match kind {
        LayoutKind::Personal => state_dir(repo_root).join(CONFIG_FILE),
        LayoutKind::Shared => repo_root.join(CONFIG_FILE),
    }
}

fn primary_label_of(kind: LayoutKind) -> &'static str {
    match kind {
        LayoutKind::Personal => PERSONAL_CONFIG_LABEL,
        LayoutKind::Shared => CONFIG_FILE,
    }
}

impl Layout {
    /// A layout for `repo_root` (the main checkout) without probing anything.
    pub fn new(repo_root: PathBuf, kind: LayoutKind) -> Self {
        Self { repo_root, kind }
    }

    pub fn repo_root(&self) -> &Path {
        &self.repo_root
    }

    pub fn kind(&self) -> LayoutKind {
        self.kind
    }

    /// The selected primary config.
    pub fn primary_path(&self) -> PathBuf {
        primary_path_of(&self.repo_root, self.kind)
    }

    /// The selected primary, repo-relative: `autobuild.toml` or `.autobuild/autobuild.toml`.
    pub fn primary_label(&self) -> &'static str {
        primary_label_of(self.kind)
    }

    /// The other layout's primary, which must stay absent.
    pub fn other_primary_path(&self) -> PathBuf {
        primary_path_of(&self.repo_root, self.kind.other_kind())
    }

    pub fn other_primary_label(&self) -> &'static str {
        primary_label_of(self.kind.other_kind())
    }

    /// `.autobuild/local.toml`, the same for both layouts.
    pub fn local_path(&self) -> PathBuf {
        local_config_path(&self.repo_root)
    }

    /// Where skills install and load from: `.autobuild/skills` (personal) or `.agents/skills`
    /// (shared), under the main checkout.
    pub fn skill_tree(&self) -> skills::SkillTree {
        match self.kind {
            LayoutKind::Personal => skills::SkillTree::personal(&self.repo_root),
            LayoutKind::Shared => skills::SkillTree::shared(&self.repo_root),
        }
    }

    /// The live skill tree: `.autobuild/skills` (personal) or `.agents/skills` (shared).
    pub fn skills_dir(&self) -> PathBuf {
        self.skill_tree().live_dir()
    }

    /// [`Layout::skills_dir`], repo-relative.
    pub fn skills_rel(&self) -> &'static str {
        self.skill_tree().live_rel()
    }

    /// The pristine baseline inside [`Layout::skills_dir`].
    pub fn pristine_dir(&self) -> PathBuf {
        self.repo_root.join(self.skill_tree().pristine_rel())
    }

    /// The installed guide's entry point inside [`Layout::skills_dir`].
    pub fn guide_path(&self) -> PathBuf {
        self.skills_dir().join("ab-guide").join("SKILL.md")
    }

    /// The installed guide's entry point, repo-relative.
    pub fn guide_rel(&self) -> String {
        format!("{}/ab-guide/SKILL.md", self.skills_rel())
    }

    /// The installed `ab-tickets` skill's entry point inside [`Layout::skills_dir`].
    pub fn tickets_path(&self) -> PathBuf {
        self.skills_dir().join("ab-tickets").join("SKILL.md")
    }

    /// The installed `ab-tickets` skill's entry point, repo-relative.
    pub fn tickets_rel(&self) -> String {
        format!("{}/ab-tickets/SKILL.md", self.skills_rel())
    }

    /// The installed 1.x migration checklist, repo-relative.
    pub fn migrate_1x_rel(&self) -> String {
        format!("{}/ab-guide/references/migrate-1x.md", self.skills_rel())
    }

    /// Whether `.claude/skills/ab-*` discovery links apply (shared only).
    pub fn claude_links(&self) -> bool {
        self.skill_tree().claude_links()
    }

    /// Reads the selected primary and `.autobuild/local.toml`. Errors when the other primary is
    /// present ([`LayoutConflict`] if the selected one is too, else [`LayoutChanged`]) or when a
    /// present file cannot be read (naming its path).
    pub fn read_sources(&self) -> Result<ConfigSources> {
        let primary = self.primary_path();
        let other = self.other_primary_path();
        if is_present(&other) {
            if is_present(&primary) {
                return Err(LayoutConflict::for_root(&self.repo_root).into());
            }
            return Err(LayoutChanged {
                pinned: self.kind,
                now: self.kind.other_kind(),
                path: other,
            }
            .into());
        }
        Ok(ConfigSources {
            base: read_optional(&primary)?,
            local: read_optional(&self.local_path())?,
            primary_label: self.primary_label(),
        })
    }

    /// The effective config: [`Layout::read_sources`], then the layered load.
    pub fn load(&self) -> Result<Config> {
        let src = self.read_sources()?;
        let mut config = Config::from_sources_at(&src, &self.primary_path())?;
        config.tickets.resolve_checkout(&self.repo_root);
        Ok(config)
    }

    /// Unknown-key, inert-key and 1.x warnings from both layers; empty when
    /// [`Layout::read_sources`] fails (loading reports that).
    pub fn warnings(&self) -> Vec<String> {
        self.read_sources()
            .map(|src| config_warnings_from_sources(&src))
            .unwrap_or_default()
    }
}

/// Both primaries are present. Autobuild never merges them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LayoutConflict {
    pub personal: PathBuf,
    pub shared: PathBuf,
}

impl LayoutConflict {
    /// The conflict between `repo_root`'s two primary paths.
    pub fn for_root(repo_root: &Path) -> Self {
        Self {
            personal: primary_path_of(repo_root, LayoutKind::Personal),
            shared: primary_path_of(repo_root, LayoutKind::Shared),
        }
    }
}

impl fmt::Display for LayoutConflict {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "both {} and {} exist; Autobuild never merges them. Review the differences and move the unwanted primary aside",
            self.shared.display(),
            self.personal.display()
        )
    }
}

impl std::error::Error for LayoutConflict {}

/// The pinned layout's primary is gone and the other layout's primary appeared.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LayoutChanged {
    pub pinned: LayoutKind,
    pub now: LayoutKind,
    pub path: PathBuf,
}

impl fmt::Display for LayoutChanged {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "configuration now resolves to the {} layout ({}); this session keeps the {} layout; restart to switch",
            self.now,
            self.path.display(),
            self.pinned
        )
    }
}

impl std::error::Error for LayoutChanged {}

/// One primary location and whether an entry exists there.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Candidate {
    pub layout: LayoutKind,
    pub path: PathBuf,
    pub present: bool,
}

/// `.autobuild/local.toml` and whether an entry exists there.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct LocalCandidate {
    pub path: PathBuf,
    pub present: bool,
}

/// The diagnostic resolution reported by `ab init` and `ab doctor`; never fails. On conflict
/// `kind`, `primary` and the skill paths are `None`, and both candidates are present.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct LayoutResolution {
    pub repo_root: PathBuf,
    pub kind: Option<LayoutKind>,
    pub basis: LayoutBasis,
    pub primary: Option<PathBuf>,
    /// Whether the selected primary exists (false for fresh and shared-repair checkouts).
    pub primary_present: bool,
    /// Personal, then shared.
    pub candidates: Vec<Candidate>,
    pub local: LocalCandidate,
    pub skills_dir: Option<PathBuf>,
    pub pristine_dir: Option<PathBuf>,
    pub guide: Option<PathBuf>,
    pub tickets: Option<PathBuf>,
    pub claude_links: Option<bool>,
}

impl LayoutResolution {
    /// The selected layout, or the conflict.
    pub fn layout(&self) -> Result<Layout, LayoutConflict> {
        match self.kind {
            Some(kind) => Ok(Layout::new(self.repo_root.clone(), kind)),
            None => Err(LayoutConflict::for_root(&self.repo_root)),
        }
    }

    pub fn is_conflict(&self) -> bool {
        self.basis == LayoutBasis::Conflict
    }
}

/// Selects the layout of `main_root` (already resolved by `git::resolve_main_repo_root`, so the
/// inherited `AB_REPO_ROOT` guard has run). See the module docs for the rules.
pub fn resolve_layout(main_root: &Path) -> LayoutResolution {
    let personal = primary_path_of(main_root, LayoutKind::Personal);
    let shared = primary_path_of(main_root, LayoutKind::Shared);
    let personal_present = is_present(&personal);
    let shared_present = is_present(&shared);
    let local_path = local_config_path(main_root);
    let local = LocalCandidate {
        present: is_present(&local_path),
        path: local_path,
    };
    let candidates = vec![
        Candidate {
            layout: LayoutKind::Personal,
            path: personal,
            present: personal_present,
        },
        Candidate {
            layout: LayoutKind::Shared,
            path: shared,
            present: shared_present,
        },
    ];
    let (kind, basis) = match (personal_present, shared_present) {
        (true, true) => (None, LayoutBasis::Conflict),
        (true, false) => (Some(LayoutKind::Personal), LayoutBasis::PersonalPrimary),
        (false, true) => (Some(LayoutKind::Shared), LayoutBasis::SharedPrimary),
        (false, false) => {
            let indicators = shared_indicators(main_root);
            if indicators.is_empty() {
                (Some(LayoutKind::Personal), LayoutBasis::Fresh)
            } else {
                (
                    Some(LayoutKind::Shared),
                    LayoutBasis::SharedRepair { indicators },
                )
            }
        }
    };
    let layout = kind.map(|kind| Layout::new(main_root.to_path_buf(), kind));
    LayoutResolution {
        repo_root: main_root.to_path_buf(),
        kind,
        primary_present: matches!(
            basis,
            LayoutBasis::PersonalPrimary | LayoutBasis::SharedPrimary
        ),
        basis,
        primary: layout.as_ref().map(Layout::primary_path),
        candidates,
        local,
        skills_dir: layout.as_ref().map(Layout::skills_dir),
        pristine_dir: layout.as_ref().map(Layout::pristine_dir),
        guide: layout.as_ref().map(Layout::guide_path),
        tickets: layout.as_ref().map(Layout::tickets_path),
        claude_links: layout.as_ref().map(Layout::claude_links),
    }
}

/// Shared Autobuild installation artifacts, repo-relative and sorted. A closed list: distributed
/// 2.0 skills and 1.x skill names in `.agents/skills/` or `.claude/skills/`, and the
/// `.agents/skills/.ab-pristine` baseline. Unrelated skills never count, and neither do exact
/// `ab skills install --local` links ([`skills::is_local_discovery_link`]).
fn shared_indicators(main_root: &Path) -> Vec<String> {
    let mut names = skills::distributed_skill_names();
    names.extend(skills::LEGACY_1X_SKILL_NAMES.iter().map(|n| n.to_string()));
    let mut dirs = vec![skills::LIVE_SKILLS_DIR];
    // An aliased `.claude/skills` would list every entry twice.
    if !skills::claude_skills_aliases_agents_skills(main_root) {
        dirs.push(".claude/skills");
    }
    let mut found = Vec::new();
    for dir in dirs {
        for name in &names {
            let rel = format!("{dir}/{name}");
            // A personal `--local` discovery link is not a shared artifact (setup §5).
            if is_present(&main_root.join(&rel))
                && !skills::is_local_discovery_link(main_root, &rel)
            {
                found.push(rel);
            }
        }
    }
    let pristine = skills::pristine_root_rel();
    if is_present(&main_root.join(&pristine)) {
        found.push(pristine);
    }
    found.sort();
    found.dedup();
    found
}

fn is_absent(kind: ErrorKind) -> bool {
    matches!(kind, ErrorKind::NotFound | ErrorKind::NotADirectory)
}

/// Whether a directory entry of any type (file, directory, dangling symlink) exists at `path`.
/// A missing entry or a non-directory parent is absent; any other inspection error counts as
/// present, so the later read reports it.
pub fn is_present(path: &Path) -> bool {
    match fs::symlink_metadata(path) {
        Ok(_) => true,
        Err(err) => !is_absent(err.kind()),
    }
}

/// Reads a config file by presence: `Ok(None)` when [`is_present`] says absent, the bytes when it
/// reads, and an error for anything present but unreadable (a directory, a dangling symlink, a
/// permission error). A file deleted between the probe and the read is absent.
pub fn read_present(path: &Path) -> io::Result<Option<Vec<u8>>> {
    if let Err(err) = fs::symlink_metadata(path)
        && is_absent(err.kind())
    {
        return Ok(None);
    }
    match fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(err) if err.kind() == ErrorKind::NotFound => match fs::symlink_metadata(path) {
            Err(probe) if is_absent(probe.kind()) => Ok(None),
            Err(probe) => Err(probe),
            Ok(meta) if meta.file_type().is_symlink() => Err(io::Error::new(
                ErrorKind::NotFound,
                "symlink target does not exist",
            )),
            Ok(_) => Err(err),
        },
        Err(err) => Err(err),
    }
}

#[cfg(test)]
mod tests;
