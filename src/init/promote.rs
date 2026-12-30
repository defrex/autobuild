//! Promotion: `ab init --shared` on a personal setup (docs/design/setup.md §4, ADR 023).
//!
//! [`plan`] is read-only: it validates the personal setup, preflights every shared destination
//! and returns the preview. [`execute`] holds the supervisor lease, re-plans, and exports the
//! primary (verbatim), the distributed skill files and their baselines, and the shared
//! `.claude/skills/ab-*` links, after retiring any personal `ab skills install --local` discovery
//! links (and their `.git/info/exclude` lines) in the way. Its commit point retires the personal primary into
//! `.autobuild/promoted/<UTC stamp>/autobuild.toml`, next to the `promotion.json` journal. A
//! failure before that point rolls back exactly what this run wrote; anything it cannot remove
//! safely is reported, and [`unfinished`] makes every later `ab init` refuse with the recovery
//! commands until it is cleaned up.

use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::io::{self, BufRead, ErrorKind};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::{InitRefusal, SigintIgnored};
use crate::board::Board;
use crate::config::layout::{LayoutBasis, LayoutConflict, is_present, read_present};
use crate::config::{
    CONFIG_FILE, Config, ConfigSources, LOCAL_CONFIG_LABEL, LayoutKind, PERSONAL_CONFIG_LABEL,
    board_db_path, local_config_path,
};
use crate::doctor::shell_quote;
use crate::git;
use crate::skill_fs::{self, DirNode, Expect, Node, PathFault};
use crate::skills::{self, LIVE_SKILLS_DIR, PERSONAL_SKILLS_DIR, PRISTINE_DIR};
use crate::supervisor::lifecycle::{
    LeaseDecision, SupervisorHolder, acquire_supervisor_lease, decide_lease, probe_same_host,
};

/// The shared primary, repo-relative.
const SHARED_PRIMARY: &str = CONFIG_FILE;
/// Where promotion backups and journals live, repo-relative (ignored with `.autobuild/`).
pub const PROMOTED_DIR: &str = ".autobuild/promoted";
const JOURNAL_FILE: &str = "promotion.json";
const BOARD_DB: &str = ".autobuild/board.db";
const JOURNAL_VERSION: u32 = 1;
const STATE_EXPORTING: &str = "exporting";
const STATE_COMPLETE: &str = "complete";

/// Where the retired personal primary goes; the stamp is picked when the promotion runs.
pub const BACKUP_PATTERN: &str = ".autobuild/promoted/<UTC timestamp>/autobuild.toml";

/// Shown with every preview.
pub const REVIEW_NOTICE: &str = "These files will be shared with everyone who clones the repository: review runner and model choices, local paths, account names and credentials before committing.";

/// What a planned file is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FileKind {
    /// A distributed skill file (`.agents/skills/ab-<n>/<rel>`).
    Skill,
    /// Its pristine baseline (`.agents/skills/.ab-pristine/ab-<n>/<rel>`).
    Baseline,
}

/// One file promotion copies, repo-relative.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PlannedFile {
    /// The distributed skill (`ab-<n>`).
    pub skill: String,
    pub from: String,
    pub to: String,
    pub kind: FileKind,
    /// A skill file that differs from its baseline (or has none). Always `false` for baselines.
    pub customized: bool,
    #[serde(skip)]
    bytes: Vec<u8>,
}

/// A line that may hold a personal value.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Hint {
    /// The destination file, repo-relative.
    pub file: String,
    /// 1-based.
    pub line: usize,
    pub reason: String,
}

/// How the shared `.claude/skills/ab-*` discovery links apply.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ClaudeLinks {
    /// Links are planned (or already exact and kept).
    Links,
    /// `.claude` or `.claude/skills` aliases `.agents/skills`: the exported skills appear
    /// through it, so no links are needed.
    Aliased,
    /// A link that does not alias `.agents/skills`: links are not synced, as in shared init.
    Skipped { warning: String },
    /// Neither `.claude` nor a `claude` runner: no links.
    NotUsed,
}

/// The read-only promotion preview ([`plan`]); [`execute`] runs it.
#[derive(Debug, Clone, Serialize)]
pub struct PromotionPlan {
    #[serde(skip)]
    explicit_seed: bool,
    pub root: PathBuf,
    #[serde(skip)]
    primary: Vec<u8>,
    /// The personal primary, exported verbatim.
    pub primary_from: &'static str,
    pub primary_to: &'static str,
    /// Skill files (per skill), then that skill's baselines.
    pub files: Vec<PlannedFile>,
    /// `.claude/skills/ab-<n>` links to create.
    pub links: Vec<String>,
    /// `.claude/skills/ab-<n>` links that are already exact; never touched.
    pub kept_links: Vec<String>,
    pub claude: ClaudeLinks,
    /// Personal `ab skills install --local` discovery links removed before exporting (setup §5).
    pub retired_links: Vec<JournalLink>,
    /// Their managed `.git/info/exclude` lines present now, removed with them.
    pub retired_excludes: Vec<String>,
    /// Absent directories to create, shallowest first.
    pub dirs_to_create: Vec<String>,
    /// Personal paths that stay private (never exported).
    pub private: Vec<String>,
    pub hints: Vec<Hint>,
    pub warnings: Vec<String>,
    pub notice: &'static str,
    pub backup_pattern: &'static str,
}

/// What [`execute`] compares between the preview and its re-plan: never the time.
#[derive(Debug, PartialEq, Eq)]
struct PlanIdentity<'a> {
    primary: &'a [u8],
    files: Vec<(&'a str, &'a str, &'a [u8])>,
    links: &'a [String],
    dirs: &'a [String],
    retired_links: &'a [JournalLink],
    retired_excludes: &'a [String],
}

impl PromotionPlan {
    fn identity(&self) -> PlanIdentity<'_> {
        PlanIdentity {
            primary: &self.primary,
            files: self
                .files
                .iter()
                .map(|f| (f.from.as_str(), f.to.as_str(), f.bytes.as_slice()))
                .collect(),
            links: &self.links,
            dirs: &self.dirs_to_create,
            retired_links: &self.retired_links,
            retired_excludes: &self.retired_excludes,
        }
    }

    /// The exported skills (`ab-<n>`), in distribution order.
    pub fn skills(&self) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for f in &self.files {
            if !out.contains(&f.skill) {
                out.push(f.skill.clone());
            }
        }
        out
    }

    /// The human preview `ab init --shared` prints before asking. Baselines and new
    /// directories are summarized per skill; the JSON form lists every path.
    pub fn render(&self) -> String {
        let mut out = String::from("Promotion preview: share this personal setup (setup §4)\n");
        out.push_str(&format!(
            "  {}  <-  {} (verbatim; the personal primary is retired to {})\n",
            self.primary_to, self.primary_from, self.backup_pattern
        ));
        out.push_str("  skills:\n");
        for f in self.files.iter().filter(|f| f.kind == FileKind::Skill) {
            let mark = if f.customized { " (customized)" } else { "" };
            out.push_str(&format!("    {}  <-  {}{mark}\n", f.to, f.from));
        }
        let mut baselines: Vec<(String, usize)> = Vec::new();
        for f in self.files.iter().filter(|f| f.kind == FileKind::Baseline) {
            match baselines.iter_mut().find(|(skill, ..)| *skill == f.skill) {
                Some(entry) => entry.1 += 1,
                None => baselines.push((f.skill.clone(), 1)),
            }
        }
        if !baselines.is_empty() {
            out.push_str("  baselines:\n");
            let shared = skills::pristine_root_rel();
            for (skill, n) in &baselines {
                let files = if *n == 1 { "file" } else { "files" };
                out.push_str(&format!(
                    "    {shared}/{skill}/  <-  {PERSONAL_SKILLS_DIR}/{PRISTINE_DIR}/{skill}/ ({n} {files})\n"
                ));
            }
        }
        match &self.claude {
            ClaudeLinks::Links if !self.links.is_empty() => {
                let names: Vec<&str> = self
                    .links
                    .iter()
                    .map(|l| l.rsplit('/').next().unwrap_or(l))
                    .collect();
                out.push_str(&format!(
                    "  links: .claude/skills/<skill> -> ../../.agents/skills/<skill> for {}\n",
                    names.join(", ")
                ));
            }
            ClaudeLinks::Links | ClaudeLinks::NotUsed => {}
            ClaudeLinks::Aliased => {
                out.push_str("  links: none needed (.claude/skills aliases .agents/skills)\n")
            }
            ClaudeLinks::Skipped { warning } => out.push_str(&format!("  links: {warning}\n")),
        }
        if !self.kept_links.is_empty() {
            out.push_str(&format!(
                "  kept (already exact): {}\n",
                self.kept_links.join(", ")
            ));
        }
        if !self.retired_links.is_empty() || !self.retired_excludes.is_empty() {
            let links: Vec<&str> = self.retired_links.iter().map(|l| l.path.as_str()).collect();
            out.push_str("  retire personal discovery links (`ab skills install --local`):");
            if !links.is_empty() {
                out.push_str(&format!(" {}", links.join(", ")));
            }
            if !self.retired_excludes.is_empty() {
                out.push_str(&format!(
                    "; .git/info/exclude lines {}",
                    self.retired_excludes.join(", ")
                ));
            }
            out.push('\n');
        }
        let skill_dir = |d: &str| {
            self.skills().iter().any(|s| {
                [
                    format!("{LIVE_SKILLS_DIR}/{s}"),
                    format!("{}/{s}", skills::pristine_root_rel()),
                ]
                .iter()
                .any(|p| d == p || d.starts_with(&format!("{p}/")))
            })
        };
        let parents: Vec<&str> = self
            .dirs_to_create
            .iter()
            .map(String::as_str)
            .filter(|d| !skill_dir(d))
            .collect();
        if !parents.is_empty() {
            out.push_str(&format!("  new directories: {}\n", parents.join(", ")));
        }
        out.push_str(&format!(
            "  stays private: {PERSONAL_SKILLS_DIR}/ (kept as a recovery copy) and everything else under .autobuild/\n"
        ));
        for p in &self.private {
            out.push_str(&format!("    {p}\n"));
        }
        if !self.hints.is_empty() {
            out.push_str("  personal values to review:\n");
            for h in &self.hints {
                out.push_str(&format!("    {}:{}: {}\n", h.file, h.line, h.reason));
            }
        }
        for w in &self.warnings {
            out.push_str(&format!("  warning: {w}\n"));
        }
        out.push_str(&format!("  {}\n", self.notice));
        out
    }
}

/// Whether [`plan_inner`] checks for a live supervisor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SupervisorCheck {
    Observe,
    /// The caller holds the supervisor lease.
    Skip,
}

/// An interrupted promotion found by [`unfinished`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Interrupted {
    /// `.autobuild/promoted/<stamp>/promotion.json`.
    pub journal: String,
    /// `.autobuild/promoted/<stamp>`.
    pub dir: String,
    /// Exported files and links that still hold what the promotion wrote.
    pub matching: Vec<String>,
    /// Exported paths that changed since (review before deleting).
    pub changed: Vec<String>,
    /// Whether `autobuild.toml` still holds the exported primary.
    pub primary_matches: bool,
    /// Directories the promotion created that still exist, deepest first.
    pub dirs: Vec<String>,
    /// Shell commands (run from the repository root) that undo it.
    pub recovery: Vec<String>,
    /// Prose about the last recovery command, never part of a command.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// A path rollback could not remove safely.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Leftover {
    pub path: String,
    pub reason: String,
}

/// Why [`execute`] did not promote.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PromoteError {
    /// Refused before any write (a live supervisor, a changed setup, ...).
    Refused(InitRefusal),
    /// Failed and rolled back: the personal setup is intact and active.
    RolledBack { cause: String },
    /// Failed, and rollback left paths it could not remove safely.
    Incomplete {
        cause: String,
        leftovers: Vec<Leftover>,
        recovery: Vec<String>,
    },
    /// Halted by the test fault seam ([`Faults::stop_before`]); never returned by [`execute`].
    Stopped,
}

impl fmt::Display for PromoteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Refused(r) => write!(f, "{r}"),
            Self::RolledBack { cause } => {
                write!(f, "promotion failed: {cause}; rolled back, nothing changed")
            }
            Self::Incomplete {
                cause, leftovers, ..
            } => {
                let paths: Vec<&str> = leftovers.iter().map(|l| l.path.as_str()).collect();
                write!(
                    f,
                    "promotion failed: {cause}; rollback left {}",
                    paths.join(", ")
                )
            }
            Self::Stopped => f.write_str("promotion stopped by a test fault"),
        }
    }
}

impl std::error::Error for PromoteError {}

/// What a successful promotion did.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PromotionReport {
    /// The retired personal primary.
    pub backup: String,
    pub journal: String,
    /// Every file written, repo-relative (the primary first).
    pub exported: Vec<String>,
    pub skills: Vec<String>,
    pub claude_links: Vec<String>,
    /// Personal `--local` discovery links removed before exporting.
    pub retired_links: Vec<String>,
    pub private: Vec<String>,
    /// What to review before committing.
    pub review: Vec<String>,
    /// Shell commands that restore personal use before committing.
    pub restore: Vec<String>,
    pub hints: Vec<Hint>,
    pub warnings: Vec<String>,
}

impl PromotionReport {
    /// The human report `ab init --shared` prints after promoting.
    pub fn render(&self) -> String {
        let mut out = String::from("Promoted the personal setup to shared.\n");
        out.push_str("  layout: shared\n");
        out.push_str(&format!("  backup: {}\n", self.backup));
        out.push_str(&format!("  journal: {}\n", self.journal));
        if !self.retired_links.is_empty() {
            out.push_str(&format!(
                "  retired personal discovery links: {}\n",
                self.retired_links.join(", ")
            ));
        }
        out.push_str("Review before committing:\n");
        for r in &self.review {
            out.push_str(&format!("  {r}\n"));
        }
        if !self.hints.is_empty() {
            out.push_str("  personal values to review:\n");
            for h in &self.hints {
                out.push_str(&format!("    {}:{}: {}\n", h.file, h.line, h.reason));
            }
        }
        for w in &self.warnings {
            out.push_str(&format!("  warning: {w}\n"));
        }
        out.push_str(&format!("  {REVIEW_NOTICE}\n"));
        out.push_str(
            "Autobuild did not stage, commit or push anything (see `git status` and `git diff`).\n",
        );
        out.push_str("Restore personal use (before committing), from the repository root:\n");
        for c in &self.restore {
            out.push_str(&format!("  {c}\n"));
        }
        out.push_str(&format!(
            "  ({PERSONAL_SKILLS_DIR}/ was kept, so this restores the personal setup; edits made to the shared files after promotion are lost. After committing, `git rm -r` the shared files first.)\n"
        ));
        out
    }
}

/// How `ab init --shared` gets consent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Confirm {
    /// `--yes`.
    Yes,
    /// Ask on the terminal.
    Prompt,
    /// No way to ask: refuse with the preview.
    Refuse,
}

/// `--yes` wins; otherwise ask only in an interactive human terminal without `--json`.
pub fn confirmation(yes: bool, json: bool, interactive: bool) -> Confirm {
    if yes {
        Confirm::Yes
    } else if interactive && !json {
        Confirm::Prompt
    } else {
        Confirm::Refuse
    }
}

/// Reads one answer: `y` / `yes` (any case) agrees; anything else, an empty line or EOF declines.
pub fn read_confirmation(input: &mut impl BufRead) -> io::Result<bool> {
    let mut line = String::new();
    if input.read_line(&mut line)? == 0 {
        return Ok(false);
    }
    let answer = line.trim().to_ascii_lowercase();
    Ok(answer == "y" || answer == "yes")
}

// ---------------------------------------------------------------------------------------------
// Plan
// ---------------------------------------------------------------------------------------------

fn unsafe_dir(fault: PathFault) -> InitRefusal {
    InitRefusal::UnsafePath {
        path: fault.path().to_string(),
        fault: fault.to_string(),
        expect_file: false,
    }
}

fn unsafe_file(rel: &str) -> impl Fn(PathFault) -> InitRefusal + '_ {
    move |fault| InitRefusal::UnsafePath {
        expect_file: fault.path() == rel,
        path: fault.path().to_string(),
        fault: fault.to_string(),
    }
}

fn link_target(link: &str) -> String {
    let name = link.rsplit('/').next().unwrap_or(link);
    skills::claude_skill_link_target(name)
        .to_string_lossy()
        .replace('\\', "/")
}

/// The exact `--local` link target (`../../.autobuild/skills/<name>`), `/`-separated.
fn local_target(name: &str) -> String {
    skills::local_link_target(name)
        .to_string_lossy()
        .replace('\\', "/")
}

fn depth(rel: &str) -> usize {
    rel.split('/').count()
}

fn parent_rel(rel: &str) -> &str {
    rel.rsplit_once('/').map_or("", |(p, _)| p)
}

/// The read-only preview of promoting `root` (the main checkout). Every refusal leaves the
/// checkout byte-identical, the Board included.
pub fn plan(root: &Path) -> Result<PromotionPlan, InitRefusal> {
    plan_inner(root, SupervisorCheck::Observe)
}

fn check_supervisor(root: &Path) -> Result<(), InitRefusal> {
    if !skill_fs::probe_file(root, BOARD_DB).map_err(unsafe_file(BOARD_DB))? {
        return Ok(());
    }
    let lease = crate::board::read_supervisor_lease(&board_db_path(root)).map_err(|err| {
        InitRefusal::BoardUnreadable {
            err: format!("{err:#}"),
        }
    })?;
    if let Some(lease) = lease
        && let LeaseDecision::Refuse { reason } = decide_lease(
            &SupervisorHolder::current(),
            &lease.holder,
            &lease.expires_at,
            probe_same_host,
        )
    {
        return Err(InitRefusal::SupervisorActive { reason });
    }
    Ok(())
}

fn invalid_config(file: &str) -> impl Fn(anyhow::Error) -> InitRefusal + '_ {
    move |err| InitRefusal::PromotionInvalidConfig {
        file: file.to_string(),
        err: format!("{err:#}"),
    }
}

fn plan_inner(root: &Path, sup: SupervisorCheck) -> Result<PromotionPlan, InitRefusal> {
    // An interrupted promotion first: it leaves both primaries (a conflict) at Retire.
    if let Some(interrupted) = unfinished(root)? {
        return Err(InitRefusal::PromotionInterrupted(Box::new(interrupted)));
    }
    match crate::config::resolve_layout(root).basis {
        LayoutBasis::PersonalPrimary => {}
        LayoutBasis::Conflict => {
            return Err(InitRefusal::Conflict(LayoutConflict::for_root(root)));
        }
        basis => return Err(InitRefusal::NothingToPromote { basis }),
    }
    if sup == SupervisorCheck::Observe {
        check_supervisor(root)?;
    }

    // Source: the primary alone (what the team gets) and the effective config must load.
    let primary = match skill_fs::probe(root, PERSONAL_CONFIG_LABEL)
        .map_err(unsafe_file(PERSONAL_CONFIG_LABEL))?
    {
        Node::File(bytes) => bytes,
        Node::Absent => {
            return Err(InitRefusal::NothingToPromote {
                basis: crate::config::resolve_layout(root).basis,
            });
        }
    };
    let primary_path = root.join(PERSONAL_CONFIG_LABEL);
    let primary_cfg = Config::from_sources_at(
        &ConfigSources {
            base: Some(primary.clone()),
            local: None,
            primary_label: PERSONAL_CONFIG_LABEL,
        },
        &primary_path,
    )
    .map_err(invalid_config(PERSONAL_CONFIG_LABEL))?;
    let local = read_present(&local_config_path(root)).map_err(|err| {
        InitRefusal::PromotionInvalidConfig {
            file: LOCAL_CONFIG_LABEL.to_string(),
            err: err.to_string(),
        }
    })?;
    let effective_cfg = Config::from_sources_at(
        &ConfigSources {
            base: Some(primary.clone()),
            local,
            primary_label: PERSONAL_CONFIG_LABEL,
        },
        &primary_path,
    )
    .map_err(invalid_config(LOCAL_CONFIG_LABEL))?;
    if crate::skill_upgrade::migration::incomplete(root).map_err(|err| {
        InitRefusal::UnresolvedUpgrade {
            kind: LayoutKind::Personal,
            err: Some(format!("{err:#}")),
        }
    })? {
        return Err(InitRefusal::IncompleteRoleMigration);
    }
    for kind in [LayoutKind::Personal, LayoutKind::Shared] {
        match crate::skill_upgrade::unresolved_evidence(root, kind) {
            Ok(false) => {}
            Ok(true) => return Err(InitRefusal::UnresolvedUpgrade { kind, err: None }),
            Err(err) => {
                return Err(InitRefusal::UnresolvedUpgrade {
                    kind,
                    err: Some(format!("{err:#}")),
                });
            }
        }
    }

    // Select: only the distributed files, with their baselines.
    let personal_pristine = format!("{PERSONAL_SKILLS_DIR}/{PRISTINE_DIR}");
    let shared_pristine = skills::pristine_root_rel();
    for dir in [PERSONAL_SKILLS_DIR, personal_pristine.as_str()] {
        skill_fs::probe_dir(root, dir).map_err(unsafe_dir)?;
    }
    let dist = skills::SkillDistribution::embedded();
    let mut files = Vec::new();
    let mut exported: Vec<String> = Vec::new();
    let mut private = Vec::new();
    let mut warnings = Vec::new();
    for skill in dist.skills() {
        let shipped = dist.files(skill).expect("distributed skill has files");
        let live_dir = format!("{PERSONAL_SKILLS_DIR}/{skill}");
        let base_dir = format!("{personal_pristine}/{skill}");
        let live: BTreeMap<String, Vec<u8>> = skill_fs::walk_files(root, &live_dir)
            .map_err(unsafe_dir)?
            .into_iter()
            .collect();
        let base: BTreeMap<String, Vec<u8>> = skill_fs::walk_files(root, &base_dir)
            .map_err(unsafe_dir)?
            .into_iter()
            .collect();
        let mut skill_files = Vec::new();
        let mut base_files = Vec::new();
        for rel in shipped.keys() {
            let Some(bytes) = live.get(rel) else { continue };
            let baseline = base.get(rel);
            if baseline.is_none() {
                warnings.push(format!(
                    "{live_dir}/{rel} has no baseline, so later `ab skills upgrade` runs merge it two-way"
                ));
            }
            skill_files.push(PlannedFile {
                skill: skill.to_string(),
                from: format!("{live_dir}/{rel}"),
                to: format!("{LIVE_SKILLS_DIR}/{skill}/{rel}"),
                kind: FileKind::Skill,
                customized: baseline != Some(bytes),
                bytes: bytes.clone(),
            });
            if let Some(b) = baseline {
                base_files.push(PlannedFile {
                    skill: skill.to_string(),
                    from: format!("{base_dir}/{rel}"),
                    to: format!("{shared_pristine}/{skill}/{rel}"),
                    kind: FileKind::Baseline,
                    customized: false,
                    bytes: b.clone(),
                });
            }
        }
        private.extend(
            live.keys()
                .filter(|rel| !shipped.contains_key(*rel))
                .map(|rel| format!("{live_dir}/{rel}")),
        );
        private.extend(
            base.keys()
                .filter(|rel| !shipped.contains_key(*rel))
                .map(|rel| format!("{base_dir}/{rel}")),
        );
        if skill_files.is_empty() {
            warnings.push(format!(
                "{skill} is not in the personal setup; a later shared `ab init` installs the default"
            ));
            continue;
        }
        exported.push(skill.to_string());
        files.extend(skill_files);
        files.extend(base_files);
    }
    private.extend(private_entries(root, &personal_pristine));

    // Personal `--local` discovery links (setup §5): retired, never collisions. Every
    // non-role skill and both locations, so a dangling link for an unexported skill goes too.
    let mut retired_links = Vec::new();
    for dir in skills::LOCAL_LINK_DIRS {
        for name in skills::non_role_skill_names() {
            let rel = format!("{dir}/{name}");
            if skills::is_local_discovery_link(root, &rel) {
                retired_links.push(JournalLink {
                    target: local_target(&name),
                    path: rel,
                });
            }
        }
    }
    let managed = crate::external_skills::local::managed_exclude_lines();
    let managed: Vec<&str> = managed.iter().map(String::as_str).collect();
    let retired_excludes = git::info_exclude_lines_present(root, &managed).map_err(|err| {
        InitRefusal::GitCheckFailed {
            err: format!("{err:#}"),
        }
    })?;
    let retired_paths: Vec<&str> = retired_links.iter().map(|l| l.path.as_str()).collect();
    let under_retired = |p: &str| {
        retired_paths
            .iter()
            .any(|r| p == *r || p.starts_with(&format!("{r}/")))
    };

    // Destinations: real directories or absent; nothing present at any exported path.
    for dir in [".agents", LIVE_SKILLS_DIR, shared_pristine.as_str()] {
        skill_fs::probe_dir(root, dir).map_err(unsafe_dir)?;
    }
    let mut collisions = Vec::new();
    if is_present(&root.join(SHARED_PRIMARY)) {
        collisions.push(format!("{SHARED_PRIMARY} (already exists)"));
    }
    for skill in &exported {
        for dir in [
            format!("{LIVE_SKILLS_DIR}/{skill}"),
            format!("{shared_pristine}/{skill}"),
        ] {
            if is_present(&root.join(&dir)) && !under_retired(&dir) {
                collisions.push(format!("{dir} (already exists)"));
            }
        }
    }

    // Claude links: wanted for the team's primary or the local effective config.
    let mut links = Vec::new();
    let mut kept_links = Vec::new();
    let mut claude_dirs = Vec::new();
    let claude = if skills::should_sync_claude_skills(root, Some(&primary_cfg))
        || skills::should_sync_claude_skills(root, Some(&effective_cfg))
    {
        classify_claude(
            root,
            &exported,
            &mut ClaudePlan {
                links: &mut links,
                kept: &mut kept_links,
                collisions: &mut collisions,
                dirs: &mut claude_dirs,
                retired: &retired_paths,
            },
        )?
    } else {
        ClaudeLinks::NotUsed
    };
    if let ClaudeLinks::Skipped { warning } = &claude {
        warnings.push(warning.clone());
    }

    // Anything Git tracks at a destination (including tracked-but-deleted paths).
    let mut specs: Vec<String> = vec![SHARED_PRIMARY.to_string()];
    for skill in &exported {
        specs.push(format!("{LIVE_SKILLS_DIR}/{skill}"));
        specs.push(format!("{shared_pristine}/{skill}"));
    }
    specs.extend(links.iter().cloned());
    specs.extend(retired_paths.iter().map(|p| p.to_string()));
    let spec_refs: Vec<&str> = specs.iter().map(String::as_str).collect();
    let tracked =
        git::tracked_paths(root, &spec_refs).map_err(|err| InitRefusal::GitCheckFailed {
            err: format!("{err:#}"),
        })?;
    collisions.extend(tracked.into_iter().map(|p| format!("{p} (tracked by Git)")));
    if !collisions.is_empty() {
        collisions.sort();
        collisions.dedup();
        return Err(InitRefusal::PromotionCollision { paths: collisions });
    }

    let mut dirs_to_create: Vec<String> = Vec::new();
    for f in &files {
        let parts: Vec<&str> = f.to.split('/').collect();
        for n in 1..parts.len() {
            let dir = parts[..n].join("/");
            // Under a retired link the path only exists through it: created after it goes.
            let absent = !is_present(&root.join(&dir)) || under_retired(&dir);
            if !dirs_to_create.contains(&dir) && absent {
                dirs_to_create.push(dir);
            }
        }
    }
    dirs_to_create.extend(claude_dirs);
    dirs_to_create.sort_by(|a, b| depth(a).cmp(&depth(b)).then_with(|| a.cmp(b)));
    dirs_to_create.dedup();

    // Git refuses to look beyond a symbolic link, so a path at or under a retired link is checked
    // as the link itself; an ignore decided by a retired exclude line goes away with it.
    let mut check: Vec<&str> = vec![SHARED_PRIMARY];
    for p in files
        .iter()
        .map(|f| f.to.as_str())
        .chain(links.iter().map(String::as_str))
    {
        let p = retired_paths
            .iter()
            .copied()
            .find(|r| p == *r || p.starts_with(&format!("{r}/")))
            .unwrap_or(p);
        if !check.contains(&p) {
            check.push(p);
        }
    }
    match git::ignored_paths(root, &check) {
        Ok(ignored) => {
            let ignored: Vec<String> = ignored
                .into_iter()
                .filter(|p| {
                    !(under_retired(p) && git::info_exclude_decides(root, p, &retired_excludes))
                })
                .collect();
            if !ignored.is_empty() {
                warnings.push(format!(
                    "Git ignores {}, so it will not show up in `git status`; un-ignore it before committing",
                    ignored.join(", ")
                ));
            }
        }
        Err(err) => warnings.push(format!(
            "could not check whether Git ignores the shared files: {err:#}"
        )),
    }

    let home = home_for_hints(std::env::var("HOME").ok());
    let mut hints = scan_hints(SHARED_PRIMARY, &primary, home.as_deref());
    for f in files
        .iter()
        .filter(|f| f.kind == FileKind::Skill && f.customized)
    {
        hints.extend(scan_hints(&f.to, &f.bytes, home.as_deref()));
    }

    Ok(PromotionPlan {
        explicit_seed: effective_cfg.explicit_seed(),
        root: root.to_path_buf(),
        primary,
        primary_from: PERSONAL_CONFIG_LABEL,
        primary_to: SHARED_PRIMARY,
        files,
        links,
        kept_links,
        claude,
        retired_links,
        retired_excludes,
        dirs_to_create,
        private,
        hints,
        warnings,
        notice: REVIEW_NOTICE,
        backup_pattern: BACKUP_PATTERN,
    })
}

/// Non-distributed skills and the other `.autobuild/` entries: they stay private.
fn private_entries(root: &Path, personal_pristine: &str) -> Vec<String> {
    let names = |rel: &str| -> Vec<String> {
        let Ok(rd) = fs::read_dir(root.join(rel)) else {
            return Vec::new();
        };
        let mut names: Vec<String> = rd
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    };
    let mut out = Vec::new();
    for dir in [PERSONAL_SKILLS_DIR, personal_pristine] {
        if skill_fs::probe_dir(root, dir) != Ok(DirNode::Dir) {
            continue;
        }
        out.extend(
            names(dir)
                .into_iter()
                .filter(|n| n != PRISTINE_DIR && !skills::is_distributed_skill(n))
                .map(|n| format!("{dir}/{n}")),
        );
    }
    out.extend(
        names(".autobuild")
            .into_iter()
            .filter(|n| !matches!(n.as_str(), "autobuild.toml" | "skills" | "promoted"))
            .map(|n| format!(".autobuild/{n}")),
    );
    out
}

struct ClaudePlan<'a> {
    links: &'a mut Vec<String>,
    kept: &'a mut Vec<String>,
    collisions: &'a mut Vec<String>,
    dirs: &'a mut Vec<String>,
    /// Retired `--local` links: replaced by the shared link, never collisions.
    retired: &'a [&'a str],
}

enum EntryKind {
    Absent,
    Dir,
    Symlink,
    Other(&'static str),
}

fn entry_kind(root: &Path, rel: &str) -> Result<EntryKind, InitRefusal> {
    match fs::symlink_metadata(root.join(rel)) {
        Ok(meta) if meta.file_type().is_symlink() => Ok(EntryKind::Symlink),
        Ok(meta) if meta.is_dir() => Ok(EntryKind::Dir),
        Ok(meta) if meta.is_file() => Ok(EntryKind::Other("a file, not a directory")),
        Ok(_) => Ok(EntryKind::Other("not a directory")),
        Err(err) if matches!(err.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
            Ok(EntryKind::Absent)
        }
        Err(err) => Err(InitRefusal::UnsafePath {
            path: rel.to_string(),
            fault: format!("{rel}: {err}"),
            expect_file: false,
        }),
    }
}

/// Classifies `.claude` and `.claude/skills` with `symlink_metadata` (never traversing a link).
fn classify_claude(
    root: &Path,
    exported: &[String],
    plan: &mut ClaudePlan<'_>,
) -> Result<ClaudeLinks, InitRefusal> {
    let want: Vec<String> = exported
        .iter()
        .map(|s| format!(".claude/skills/{s}"))
        .collect();
    let other = |rel: &str, kind: &str| InitRefusal::UnsafePath {
        path: rel.to_string(),
        fault: format!("{rel} is {kind}"),
        expect_file: false,
    };
    match entry_kind(root, ".claude")? {
        EntryKind::Absent => {
            if !want.is_empty() {
                plan.dirs.push(".claude".into());
                plan.dirs.push(".claude/skills".into());
                plan.links.extend(want);
            }
            Ok(ClaudeLinks::Links)
        }
        EntryKind::Symlink => Ok(alias_check(root, ".claude")),
        EntryKind::Other(kind) => Err(other(".claude", kind)),
        EntryKind::Dir => match entry_kind(root, ".claude/skills")? {
            EntryKind::Absent => {
                if !want.is_empty() {
                    plan.dirs.push(".claude/skills".into());
                    plan.links.extend(want);
                }
                Ok(ClaudeLinks::Links)
            }
            EntryKind::Symlink => Ok(alias_check(root, ".claude/skills")),
            EntryKind::Other(kind) => Err(other(".claude/skills", kind)),
            EntryKind::Dir => {
                for link in want {
                    let full = root.join(&link);
                    let target = link_target(&link);
                    if plan.retired.contains(&link.as_str()) {
                        plan.links.push(link);
                        continue;
                    }
                    match fs::symlink_metadata(&full) {
                        Err(err) if err.kind() == ErrorKind::NotFound => plan.links.push(link),
                        Err(err) => {
                            return Err(InitRefusal::UnsafePath {
                                fault: format!("{link}: {err}"),
                                path: link,
                                expect_file: false,
                            });
                        }
                        Ok(meta)
                            if meta.file_type().is_symlink()
                                && fs::read_link(&full).is_ok_and(|t| {
                                    t.to_string_lossy().replace('\\', "/") == target
                                }) =>
                        {
                            plan.kept.push(link)
                        }
                        Ok(_) => plan
                            .collisions
                            .push(format!("{link} (present and not a link to {target})")),
                    }
                }
                Ok(ClaudeLinks::Links)
            }
        },
    }
}

/// A symlinked `.claude` or `.claude/skills`: aliased (no links needed) or skipped. Decided once,
/// at plan time ([`skills::claude_alias_of_agents_skills`]).
fn alias_check(root: &Path, link_rel: &str) -> ClaudeLinks {
    if skills::claude_alias_of_agents_skills(root, link_rel) {
        ClaudeLinks::Aliased
    } else {
        ClaudeLinks::Skipped {
            warning: format!(
                "skipped syncing .claude/skills/ab-* because {link_rel} is a symlink not aliasing .agents/skills"
            ),
        }
    }
}

const SECRET_WORDS: &[&str] = &[
    "token",
    "secret",
    "password",
    "passwd",
    "api_key",
    "apikey",
    "credential",
];

/// `key = "value"` where the key names a credential (an `*_env` key names a variable instead).
fn secret_assignment(line: &str) -> bool {
    let t = line.trim_start();
    if t.starts_with('#') {
        return false;
    }
    let Some((key, value)) = t.split_once('=') else {
        return false;
    };
    let value = value.trim_start();
    if !(value.starts_with('"') || value.starts_with('\'')) {
        return false;
    }
    let key = key
        .trim()
        .trim_matches(|c| c == '"' || c == '\'')
        .to_ascii_lowercase();
    if key.is_empty() || key.contains(char::is_whitespace) || key.ends_with("_env") {
        return false;
    }
    SECRET_WORDS.iter().any(|w| key.contains(w))
}

/// `$HOME` for the home-path hint, unless it is unset, empty or `/` (every path would match).
pub(crate) fn home_for_hints(home: Option<String>) -> Option<String> {
    home.filter(|h| !h.is_empty() && h != "/")
}

/// Lines in `bytes` (shared as `file`) that may hold personal values: `home`'s absolute path,
/// `~/` paths and credential-like keys with a string value.
pub(crate) fn scan_hints(file: &str, bytes: &[u8], home: Option<&str>) -> Vec<Hint> {
    let text = String::from_utf8_lossy(bytes);
    let mut out = Vec::new();
    for (i, line) in text.lines().enumerate() {
        let mut push = |reason: &str| {
            out.push(Hint {
                file: file.to_string(),
                line: i + 1,
                reason: reason.to_string(),
            })
        };
        if let Some(home) = home
            && line.contains(home)
        {
            push("contains your home directory path");
        }
        if line.contains("~/") {
            push("contains a home-relative path (`~/`)");
        }
        if secret_assignment(line) {
            push("assigns a credential-like key");
        }
    }
    out
}

// ---------------------------------------------------------------------------------------------
// Journal and interruption
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
struct JournalFile {
    path: String,
    sha256: String,
}

/// A link a promotion created or retired: repo-relative path and its exact target.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JournalLink {
    pub path: String,
    pub target: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Journal {
    version: u32,
    ab_version: String,
    started_at: String,
    state: String,
    /// The backup's name inside the journal directory.
    backup: String,
    primary: JournalFile,
    files: Vec<JournalFile>,
    links: Vec<JournalLink>,
    dirs: Vec<String>,
    /// Personal `--local` links retired before exporting (absent in older journals).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    retired_links: Vec<JournalLink>,
    /// Their `.git/info/exclude` lines removed with them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    retired_excludes: Vec<String>,
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

impl Journal {
    fn new(plan: &PromotionPlan) -> Self {
        Self {
            version: JOURNAL_VERSION,
            ab_version: env!("CARGO_PKG_VERSION").to_string(),
            started_at: chrono::Utc::now().to_rfc3339(),
            state: STATE_EXPORTING.to_string(),
            backup: CONFIG_FILE.to_string(),
            primary: JournalFile {
                path: SHARED_PRIMARY.to_string(),
                sha256: sha256_hex(&plan.primary),
            },
            files: plan
                .files
                .iter()
                .map(|f| JournalFile {
                    path: f.to.clone(),
                    sha256: sha256_hex(&f.bytes),
                })
                .collect(),
            links: plan
                .links
                .iter()
                .map(|l| JournalLink {
                    path: l.clone(),
                    target: link_target(l),
                })
                .collect(),
            dirs: plan.dirs_to_create.clone(),
            retired_links: plan.retired_links.clone(),
            retired_excludes: plan.retired_excludes.clone(),
        }
    }

    fn to_bytes(&self) -> Vec<u8> {
        let mut out = serde_json::to_vec_pretty(self).expect("journal serializes");
        out.push(b'\n');
        out
    }
}

fn valid_rel(rel: &str) -> bool {
    !rel.is_empty()
        && !rel.starts_with('/')
        && rel
            .split('/')
            .all(|p| !p.is_empty() && p != "." && p != ".." && !p.contains('\\'))
}

/// Parses and validates a journal, failing closed on anything unexpected.
fn parse_journal(bytes: &[u8]) -> Result<Journal, String> {
    let j: Journal = serde_json::from_slice(bytes).map_err(|e| e.to_string())?;
    if j.version != JOURNAL_VERSION {
        return Err(format!("unsupported journal version {}", j.version));
    }
    if j.state != STATE_EXPORTING && j.state != STATE_COMPLETE {
        return Err(format!("unknown state `{}`", j.state));
    }
    if j.backup.contains('/') || !valid_rel(&j.backup) {
        return Err(format!("invalid backup name `{}`", j.backup));
    }
    let sha_ok = |s: &str| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit());
    let paths = std::iter::once(&j.primary)
        .chain(&j.files)
        .map(|f| (f.path.as_str(), sha_ok(&f.sha256)))
        .chain(
            j.links
                .iter()
                .map(|l| (l.path.as_str(), !l.target.is_empty())),
        )
        .chain(j.dirs.iter().map(|d| (d.as_str(), true)))
        .chain(
            j.retired_links
                .iter()
                .map(|l| (l.path.as_str(), !l.target.is_empty())),
        );
    for (path, ok) in paths {
        if !valid_rel(path) || !ok {
            return Err(format!("invalid entry `{path}`"));
        }
    }
    for line in &j.retired_excludes {
        if !line.starts_with('/') || line.contains('\n') {
            return Err(format!("invalid exclude line `{line}`"));
        }
    }
    Ok(j)
}

#[derive(PartialEq, Eq)]
enum Found {
    Absent,
    Matches,
    Changed,
}

fn classify_file(root: &Path, rel: &str, sha: &str) -> Found {
    match skill_fs::probe(root, rel) {
        Ok(Node::Absent) => Found::Absent,
        Ok(Node::File(bytes)) if sha256_hex(&bytes) == sha => Found::Matches,
        _ => Found::Changed,
    }
}

fn classify_link(root: &Path, rel: &str, target: &str) -> Found {
    match skill_fs::probe_dir(root, parent_rel(rel)) {
        Ok(DirNode::Absent) => return Found::Absent,
        Err(_) => return Found::Changed,
        Ok(DirNode::Dir) => {}
    }
    let full = root.join(rel);
    match fs::symlink_metadata(&full) {
        Err(err) if matches!(err.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
            Found::Absent
        }
        Ok(meta)
            if meta.file_type().is_symlink()
                && fs::read_link(&full)
                    .is_ok_and(|t| t.to_string_lossy().replace('\\', "/") == target) =>
        {
            Found::Matches
        }
        _ => Found::Changed,
    }
}

fn quoted(paths: &[String]) -> String {
    paths
        .iter()
        .map(|p| shell_quote(p))
        .collect::<Vec<_>>()
        .join(" ")
}

fn interrupted(root: &Path, dir: &str, journal: &Journal) -> Interrupted {
    // Retired links still in place (a crash mid-retirement): everything at or under one is seen
    // through it, so it is neither the promotion's output nor a change.
    let still_retired: Vec<&str> = journal
        .retired_links
        .iter()
        .filter(|l| classify_link(root, &l.path, &l.target) == Found::Matches)
        .map(|l| l.path.as_str())
        .collect();
    let masked = |p: &str| {
        still_retired
            .iter()
            .any(|r| p == *r || p.starts_with(&format!("{r}/")))
    };
    let mut matching = Vec::new();
    let mut changed = Vec::new();
    for f in journal.files.iter().filter(|f| !masked(&f.path)) {
        match classify_file(root, &f.path, &f.sha256) {
            Found::Matches => matching.push(f.path.clone()),
            Found::Changed => changed.push(f.path.clone()),
            Found::Absent => {}
        }
    }
    for l in journal.links.iter().filter(|l| !masked(&l.path)) {
        match classify_link(root, &l.path, &l.target) {
            Found::Matches => matching.push(l.path.clone()),
            Found::Changed => changed.push(l.path.clone()),
            Found::Absent => {}
        }
    }
    let primary = classify_file(root, &journal.primary.path, &journal.primary.sha256);
    if primary == Found::Changed {
        changed.push(journal.primary.path.clone());
    }
    let mut dirs: Vec<String> = journal
        .dirs
        .iter()
        .filter(|d| !masked(d) && skill_fs::probe_dir(root, d) == Ok(DirNode::Dir))
        .cloned()
        .collect();
    dirs.sort_by(|a, b| depth(b).cmp(&depth(a)).then_with(|| b.cmp(a)));

    let mut recovery = Vec::new();
    if !matching.is_empty() {
        recovery.push(format!("rm -- {}", quoted(&matching)));
    }
    if primary == Found::Matches {
        recovery.push(format!("rm -- {}", shell_quote(&journal.primary.path)));
    }
    if !dirs.is_empty() {
        recovery.push(format!("rmdir -- {}", quoted(&dirs)));
    }
    recovery.push(format!("rm -r -- {}", shell_quote(dir)));
    let note = if journal.retired_links.is_empty() {
        None
    } else {
        recovery.push("ab skills install --local".to_string());
        Some(
            "the last command recreates the retired personal discovery links and their exclude lines"
                .to_string(),
        )
    };
    Interrupted {
        journal: format!("{dir}/{JOURNAL_FILE}"),
        dir: dir.to_string(),
        matching,
        changed,
        primary_matches: primary == Found::Matches,
        dirs,
        recovery,
        note,
    }
}

/// An interrupted promotion under `root`, if any (read-only, fails closed). A journal in
/// `exporting` state whose backup is present committed and only lost its final update, so it is
/// complete.
pub fn unfinished(root: &Path) -> Result<Option<Interrupted>, InitRefusal> {
    if skill_fs::probe_dir(root, PROMOTED_DIR).map_err(unsafe_dir)? == DirNode::Absent {
        return Ok(None);
    }
    let unreadable = |path: &str, err: String| InitRefusal::PromotionJournalUnreadable {
        path: path.to_string(),
        err,
    };
    let rd = fs::read_dir(root.join(PROMOTED_DIR))
        .map_err(|e| unreadable(PROMOTED_DIR, e.to_string()))?;
    let mut names = Vec::new();
    for entry in rd {
        let entry = entry.map_err(|e| unreadable(PROMOTED_DIR, e.to_string()))?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            return Err(unreadable(PROMOTED_DIR, "non-UTF-8 entry name".to_string()));
        };
        names.push(name.to_string());
    }
    names.sort();
    for name in names {
        let rel = format!("{PROMOTED_DIR}/{name}");
        let meta =
            fs::symlink_metadata(root.join(&rel)).map_err(|e| unreadable(&rel, e.to_string()))?;
        if meta.file_type().is_symlink() {
            return Err(InitRefusal::UnsafePath {
                fault: format!("{rel} is a symlink"),
                path: rel,
                expect_file: false,
            });
        }
        if !meta.is_dir() {
            continue;
        }
        let journal_rel = format!("{rel}/{JOURNAL_FILE}");
        let bytes = match skill_fs::probe(root, &journal_rel) {
            Ok(Node::File(bytes)) => bytes,
            Ok(Node::Absent) => continue,
            Err(fault) => return Err(unsafe_file(&journal_rel)(fault)),
        };
        let journal = parse_journal(&bytes).map_err(|err| unreadable(&journal_rel, err))?;
        if journal.state == STATE_COMPLETE || is_present(&root.join(&rel).join(&journal.backup)) {
            continue;
        }
        return Ok(Some(interrupted(root, &rel, &journal)));
    }
    Ok(None)
}

// ---------------------------------------------------------------------------------------------
// Execute
// ---------------------------------------------------------------------------------------------

/// The steps of [`execute`], for the fault seam. `Write(i)` indexes [`PromotionPlan::files`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Step {
    Journal,
    RetireLocal,
    Dirs,
    Write(usize),
    Links,
    Primary,
    Retire,
    Finalize,
}

pub(crate) type StepHook<'a> = Box<dyn FnMut(Step, &Path) + 'a>;

/// Crate-only fault injection (tests), after `skill_upgrade::Faults`.
#[derive(Default)]
pub(crate) struct Faults<'a> {
    /// Injects an I/O failure before that step: the normal rollback runs.
    pub fail_before: Option<Step>,
    /// Stops before that step with no rollback, like a crash ([`PromoteError::Stopped`]).
    pub stop_before: Option<Step>,
    /// Called with the step and the root before each step.
    pub before: Option<StepHook<'a>>,
}

enum Abort {
    Fail(String),
    Stop,
}

fn checkpoint(faults: &mut Faults<'_>, step: Step, root: &Path) -> Result<(), Abort> {
    if let Some(hook) = faults.before.as_mut() {
        hook(step, root);
    }
    if faults.stop_before == Some(step) {
        return Err(Abort::Stop);
    }
    if faults.fail_before == Some(step) {
        return Err(Abort::Fail(format!("injected I/O failure before {step:?}")));
    }
    Ok(())
}

fn fault(f: PathFault) -> Abort {
    Abort::Fail(f.to_string())
}

fn io_err(rel: &str) -> impl Fn(io::Error) -> Abort + '_ {
    move |err| Abort::Fail(format!("{rel}: {err}"))
}

/// Exactly what this run wrote, so rollback undoes only that.
#[derive(Default)]
struct Done {
    created_promoted_parent: bool,
    journal_dir: Option<String>,
    journal: Option<(Journal, Vec<u8>)>,
    created_dirs: Vec<String>,
    written_files: Vec<usize>,
    created_links: Vec<String>,
    wrote_primary: bool,
    retired_links: Vec<JournalLink>,
    removed_excludes: Vec<String>,
}

/// Releases the supervisor lease when dropped.
struct LeaseGuard {
    board: Board,
    holder: String,
}

impl Drop for LeaseGuard {
    fn drop(&mut self) {
        let _ = self.board.release_supervisor_lease(&self.holder);
    }
}

/// Runs a promotion previewed by [`plan`] (the caller got consent). Holds the supervisor lease
/// throughout and ignores Ctrl-C.
pub fn execute(plan: &PromotionPlan) -> Result<PromotionReport, PromoteError> {
    execute_with(plan, &mut Faults::default())
}

pub(crate) fn execute_with(
    plan: &PromotionPlan,
    faults: &mut Faults<'_>,
) -> Result<PromotionReport, PromoteError> {
    let root = plan.root.as_path();
    let _sigint = SigintIgnored::install();

    // 0. Guard: take the supervisor lease, then re-plan under it.
    let board_existed = skill_fs::probe_file(root, BOARD_DB)
        .map_err(|f| PromoteError::Refused(unsafe_file(BOARD_DB)(f)))?;
    let mut board =
        Board::open_for_root(&board_db_path(root), plan.explicit_seed, root).map_err(|err| {
            PromoteError::Refused(InitRefusal::BoardUnreadable {
                err: format!("{err:#}"),
            })
        })?;
    let holder = SupervisorHolder::current();
    acquire_supervisor_lease(&mut board, &holder).map_err(|err| {
        PromoteError::Refused(InitRefusal::SupervisorActive {
            reason: format!("{err:#}"),
        })
    })?;
    let _lease = LeaseGuard {
        board,
        holder: holder.encode(),
    };
    let now = plan_inner(root, SupervisorCheck::Skip).map_err(PromoteError::Refused)?;
    if now.identity() != plan.identity() {
        return Err(PromoteError::Refused(InitRefusal::PromotionPlanChanged));
    }

    let mut done = Done::default();
    match export(plan, faults, &mut done) {
        Ok(()) => {}
        Err(Abort::Stop) => return Err(PromoteError::Stopped),
        Err(Abort::Fail(cause)) => return Err(rollback(plan, &done, cause)),
    }

    // Committed: the checkout resolves shared.
    let mut warnings = plan.warnings.clone();
    if !board_existed {
        warnings.push(format!(
            "created {BOARD_DB} (private runtime state, never shared)"
        ));
    }
    match finalize(plan, faults, &done) {
        Ok(()) => {}
        Err(Abort::Stop) => return Err(PromoteError::Stopped),
        Err(Abort::Fail(err)) => warnings.push(format!(
            "the promotion completed, but its journal was not marked complete ({err}); the backup next to it marks it complete"
        )),
    }
    Ok(report(plan, &done, warnings))
}

/// Steps 1-6; step 6 (Retire) is the commit point.
fn export(plan: &PromotionPlan, faults: &mut Faults<'_>, done: &mut Done) -> Result<(), Abort> {
    let root = plan.root.as_path();

    // 1. Journal.
    checkpoint(faults, Step::Journal, root)?;
    if skill_fs::probe_dir(root, PROMOTED_DIR).map_err(fault)? == DirNode::Absent {
        fs::create_dir(root.join(PROMOTED_DIR)).map_err(io_err(PROMOTED_DIR))?;
        done.created_promoted_parent = true;
    }
    let stamp = chrono::Utc::now().format("%Y%m%dT%H%M%SZ").to_string();
    for n in 1..=100 {
        let name = if n == 1 {
            stamp.clone()
        } else {
            format!("{stamp}-{n}")
        };
        let rel = format!("{PROMOTED_DIR}/{name}");
        match fs::create_dir(root.join(&rel)) {
            Ok(()) => {
                done.journal_dir = Some(rel);
                break;
            }
            Err(err) if err.kind() == ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(io_err(&rel)(err)),
        }
    }
    let dir = done
        .journal_dir
        .clone()
        .ok_or_else(|| Abort::Fail("no free backup directory name".to_string()))?;
    let journal = Journal::new(plan);
    let bytes = journal.to_bytes();
    skill_fs::create_file(root, &format!("{dir}/{JOURNAL_FILE}"), &bytes).map_err(fault)?;
    done.journal = Some((journal, bytes));

    // 1b. Retire personal `--local` discovery links and their exclude lines: every link is
    // verified before any is removed.
    checkpoint(faults, Step::RetireLocal, root)?;
    for l in &plan.retired_links {
        if classify_link(root, &l.path, &l.target) != Found::Matches {
            return Err(Abort::Fail(format!(
                "{} changed during the promotion",
                l.path
            )));
        }
    }
    for l in &plan.retired_links {
        skills::remove_symlink(&root.join(&l.path))
            .map_err(|err| Abort::Fail(format!("{err:#}")))?;
        done.retired_links.push(l.clone());
    }
    if !plan.retired_excludes.is_empty() {
        let lines: Vec<&str> = plan.retired_excludes.iter().map(String::as_str).collect();
        done.removed_excludes = git::remove_info_exclude_lines(root, &lines)
            .map_err(|err| Abort::Fail(format!("{err:#}")))?;
    }

    // 2. Directories, shallowest first; each must not exist yet.
    checkpoint(faults, Step::Dirs, root)?;
    for d in &plan.dirs_to_create {
        let parent = parent_rel(d);
        if !parent.is_empty() && skill_fs::probe_dir(root, parent).map_err(fault)? != DirNode::Dir {
            return Err(Abort::Fail(format!("{parent} is missing")));
        }
        fs::create_dir(root.join(d)).map_err(io_err(d))?;
        done.created_dirs.push(d.clone());
    }

    // 3. Files, never replacing anything.
    for (i, f) in plan.files.iter().enumerate() {
        checkpoint(faults, Step::Write(i), root)?;
        skill_fs::create_file(root, &f.to, &f.bytes).map_err(fault)?;
        done.written_files.push(i);
    }

    // 4. Claude links.
    checkpoint(faults, Step::Links, root)?;
    if !plan.links.is_empty() {
        if skill_fs::probe_dir(root, ".claude/skills").map_err(fault)? != DirNode::Dir {
            return Err(Abort::Fail(".claude/skills is missing".to_string()));
        }
        for link in &plan.links {
            let target = PathBuf::from(link_target(link));
            skills::create_dir_symlink(&target, &root.join(link))
                .map_err(|err| Abort::Fail(format!("{err:#}")))?;
            done.created_links.push(link.clone());
        }
    }

    // 5. The shared primary: briefly a §1 conflict (loud if interrupted, never silent).
    checkpoint(faults, Step::Primary, root)?;
    skill_fs::create_file(root, SHARED_PRIMARY, &plan.primary).map_err(fault)?;
    done.wrote_primary = true;

    // 6. Retire the personal primary into the backup (the commit point).
    checkpoint(faults, Step::Retire, root)?;
    match skill_fs::probe(root, PERSONAL_CONFIG_LABEL).map_err(fault)? {
        Node::File(bytes) if bytes == plan.primary => {}
        _ => {
            return Err(Abort::Fail(format!(
                "{PERSONAL_CONFIG_LABEL} changed during the promotion"
            )));
        }
    }
    let backup = format!("{dir}/{CONFIG_FILE}");
    if skill_fs::probe_file(root, &backup).map_err(fault)? {
        return Err(Abort::Fail(format!("{backup} already exists")));
    }
    fs::rename(root.join(PERSONAL_CONFIG_LABEL), root.join(&backup))
        .map_err(io_err(PERSONAL_CONFIG_LABEL))?;
    Ok(())
}

/// 7. Marks the journal complete (best effort).
fn finalize(plan: &PromotionPlan, faults: &mut Faults<'_>, done: &Done) -> Result<(), Abort> {
    checkpoint(faults, Step::Finalize, &plan.root)?;
    let (Some(dir), Some((journal, prev))) = (&done.journal_dir, &done.journal) else {
        return Err(Abort::Fail("no journal".to_string()));
    };
    let mut journal = journal.clone();
    journal.state = STATE_COMPLETE.to_string();
    skill_fs::write_file(
        &plan.root,
        &format!("{dir}/{JOURNAL_FILE}"),
        &journal.to_bytes(),
        Expect::Bytes(prev),
    )
    .map_err(fault)
}

/// Undoes exactly what `done` records, in reverse. Nothing changed or unexpected is deleted.
fn rollback(plan: &PromotionPlan, done: &Done, cause: String) -> PromoteError {
    let root = plan.root.as_path();
    let mut left: Vec<Leftover> = Vec::new();
    fn leftover(left: &mut Vec<Leftover>, path: &str, reason: String) {
        left.push(Leftover {
            path: path.to_string(),
            reason,
        });
    }

    if done.wrote_primary
        && let Err(f) =
            skill_fs::remove_file(root, SHARED_PRIMARY, Expect::Bytes(&plan.primary), "")
    {
        leftover(&mut left, SHARED_PRIMARY, f.to_string());
    }
    for link in done.created_links.iter().rev() {
        if classify_link(root, link, &link_target(link)) != Found::Matches {
            leftover(&mut left, link, "changed during the promotion".to_string());
            continue;
        }
        if let Err(err) = skills::remove_symlink(&root.join(link)) {
            leftover(&mut left, link, format!("{err:#}"));
        }
    }
    for &i in done.written_files.iter().rev() {
        let f = &plan.files[i];
        // `prune_until` = the immediate parent: never prunes; directories are undone below.
        if let Err(fl) =
            skill_fs::remove_file(root, &f.to, Expect::Bytes(&f.bytes), parent_rel(&f.to))
        {
            leftover(&mut left, &f.to, fl.to_string());
        }
    }
    for d in done.created_dirs.iter().rev() {
        match skill_fs::probe_dir(root, d) {
            Ok(DirNode::Dir) => {
                if let Err(err) = fs::remove_dir(root.join(d)) {
                    leftover(&mut left, d, format!("not removed: {err}"));
                }
            }
            Ok(DirNode::Absent) => {}
            Err(f) => leftover(&mut left, d, f.to_string()),
        }
    }
    // Restore the retired `--local` links and their exclude lines (ignored again; a line that was
    // not the file's last LF-terminated line comes back at the end).
    for l in done.retired_links.iter().rev() {
        let full = root.join(&l.path);
        let parent_ok = skill_fs::probe_dir(root, parent_rel(&l.path)) == Ok(DirNode::Dir);
        if !parent_ok || is_present(&full) {
            leftover(
                &mut left,
                &l.path,
                "could not restore the personal discovery link".to_string(),
            );
            continue;
        }
        if let Err(err) = skills::create_dir_symlink(Path::new(&l.target), &full) {
            leftover(&mut left, &l.path, format!("{err:#}"));
        }
    }
    for line in &done.removed_excludes {
        if let Err(err) = git::ensure_info_exclude(root, line) {
            leftover(
                &mut left,
                ".git/info/exclude",
                format!("could not restore `{line}`: {err:#}"),
            );
        }
    }
    // The journal goes last, and only when everything above was undone.
    if left.is_empty()
        && let Some(dir) = &done.journal_dir
    {
        if let Some((_, bytes)) = &done.journal
            && let Err(f) = skill_fs::remove_file(
                root,
                &format!("{dir}/{JOURNAL_FILE}"),
                Expect::Bytes(bytes),
                dir,
            )
        {
            leftover(&mut left, &format!("{dir}/{JOURNAL_FILE}"), f.to_string());
        }
        if left.is_empty()
            && let Err(err) = fs::remove_dir(root.join(dir))
        {
            leftover(&mut left, dir, format!("not removed: {err}"));
        }
    }
    if left.is_empty()
        && done.created_promoted_parent
        && let Err(err) = fs::remove_dir(root.join(PROMOTED_DIR))
    {
        leftover(&mut left, PROMOTED_DIR, format!("not removed: {err}"));
    }
    if left.is_empty() {
        return PromoteError::RolledBack { cause };
    }
    let recovery = match unfinished(root) {
        Ok(Some(i)) => i.recovery,
        _ => Vec::new(),
    };
    PromoteError::Incomplete {
        cause,
        leftovers: left,
        recovery,
    }
}

fn report(plan: &PromotionPlan, done: &Done, warnings: Vec<String>) -> PromotionReport {
    let dir = done.journal_dir.clone().unwrap_or_default();
    let backup = format!("{dir}/{CONFIG_FILE}");
    let skills = plan.skills();
    let shared_pristine = skills::pristine_root_rel();
    let mut skill_dirs: Vec<String> = Vec::new();
    for f in &plan.files {
        let d = match f.kind {
            FileKind::Skill => format!("{LIVE_SKILLS_DIR}/{}", f.skill),
            FileKind::Baseline => format!("{shared_pristine}/{}", f.skill),
        };
        if !skill_dirs.contains(&d) {
            skill_dirs.push(d);
        }
    }
    let mut review = vec![SHARED_PRIMARY.to_string()];
    review.extend(skill_dirs.iter().map(|d| format!("{d}/")));
    review.extend(done.created_links.iter().cloned());

    let mut exported = vec![SHARED_PRIMARY.to_string()];
    exported.extend(plan.files.iter().map(|f| f.to.clone()));

    // Directories outside the removed skill dirs, deepest first.
    let inside = |d: &str| {
        skill_dirs
            .iter()
            .any(|s| d == s || d.starts_with(&format!("{s}/")))
    };
    let mut parents: Vec<String> = done
        .created_dirs
        .iter()
        .filter(|d| !inside(d))
        .cloned()
        .collect();
    parents.sort_by(|a, b| depth(b).cmp(&depth(a)).then_with(|| b.cmp(a)));
    let mut restore = Vec::new();
    if !skill_dirs.is_empty() {
        restore.push(format!("rm -r -- {}", quoted(&skill_dirs)));
    }
    let mut files: Vec<String> = done.created_links.clone();
    files.push(SHARED_PRIMARY.to_string());
    restore.push(format!("rm -- {}", quoted(&files)));
    if !parents.is_empty() {
        restore.push(format!("rmdir -- {}", quoted(&parents)));
    }
    restore.push(format!(
        "mv -- {} {}",
        shell_quote(&backup),
        shell_quote(PERSONAL_CONFIG_LABEL)
    ));
    restore.push(format!("rm -r -- {}", shell_quote(&dir)));
    let retired_links: Vec<String> = done.retired_links.iter().map(|l| l.path.clone()).collect();
    if !retired_links.is_empty() {
        restore.push("ab skills install --local".to_string());
    }

    PromotionReport {
        backup,
        journal: format!("{dir}/{JOURNAL_FILE}"),
        exported,
        skills,
        claude_links: done.created_links.clone(),
        retired_links,
        private: plan.private.clone(),
        review,
        restore,
        hints: plan.hints.clone(),
        warnings,
    }
}

#[cfg(test)]
mod tests;
