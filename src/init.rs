//! `ab init` (ADR 022 §1, docs/design/runtime.md §7): a mechanical phase that never fails on an
//! invalid or 1.x config, the `ab doctor` report, and in a human terminal an interactive setup
//! agent session.
//!
//! The mechanical phase installs the skills (with `ab-guide` and its migration checklist)
//! *before* the config is loaded, so a repository whose `autobuild.toml` or
//! `.autobuild/local.toml` does not load still gets everything it needs to repair itself.

use std::ffi::{OsStr, OsString};
use std::fmt;
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use crate::config::layout::{LayoutBasis, LayoutConflict};
use crate::config::{
    Config, Layout, LayoutKind, LayoutResolution, PERSONAL_CONFIG_LABEL, ResolvedRoleRunner,
    RunnerSpec, artifacts_dir, board_db_path,
};
use crate::doctor::{DoctorEnv, DoctorReport, RepoState};
use crate::service::{AUTOBUILD_STATE_EXCLUDE, InitResponse};
use crate::{git, skills};

pub mod promote;

/// The shared layout's installed guide entry point, relative to the repository root. Use
/// [`guide_pointer`] for the selected layout's.
pub const GUIDE_POINTER: &str = ".agents/skills/ab-guide/SKILL.md";

/// Turn-identity variables that mark an Autobuild-managed agent turn. Only these count as
/// "inherited `AB_*`": humans set `AB_REPO_ROOT` / `AB_NO_UPDATE_CHECK`, and the npm wrapper
/// exports `AB_NPM_WRAPPER*`.
pub const TURN_ENV_VARS: &[&str] = &["AB_TURN_ID", "AB_ROLE", "AB_ACTOR", "AB_BUILD"];

/// The prompt's doctor report is truncated to this many bytes, keeping the single argv entry
/// well under Linux's 128 KiB `MAX_ARG_STRLEN`.
pub const SETUP_PROMPT_REPORT_MAX_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, Copy, Default)]
pub struct InitOptions {
    /// `--overwrite-skills`.
    pub overwrite_skills: bool,
    /// `--validate` (deprecated alias of `ab doctor`): also fill the legacy `ticket_validation` /
    /// `forge_validation` fields.
    pub validate: bool,
    /// `--shared`: choose the shared, committed layout on a fresh checkout (docs/design/setup.md
    /// §2). The default is personal.
    pub shared: bool,
}

/// Files a personal setup writes under `.autobuild/` that must never be tracked (setup §2). Other
/// tracked `.autobuild/` content (e.g. 1.x `tickets/`) is not threatened and is left alone.
pub const PERSONAL_TRACKED_DESTINATIONS: &[&str] = &[
    ".autobuild/autobuild.toml",
    ".autobuild/skills",
    ".autobuild/board.db",
    ".autobuild/board.db-wal",
    ".autobuild/board.db-shm",
];

/// Paths that must be ignored for a personal setup to stay out of commits: the primary, a skill
/// file and the Board.
pub const PERSONAL_IGNORE_PROBES: &[&str] = &[
    ".autobuild/autobuild.toml",
    ".autobuild/skills/ab-guide/SKILL.md",
    ".autobuild/board.db",
];

/// Directories (`true`) and files (`false`) a personal init writes into, which must be absent or
/// of that kind, never a link.
const PERSONAL_WRITE_PATHS: &[(&str, bool)] = &[
    (".autobuild", true),
    (".autobuild/skills", true),
    (".autobuild/artifacts", true),
    (".autobuild/board.db", false),
];

/// Why `ab init` refused before writing anything to the checkout (setup §2). The CLI prints
/// [`InitRefusal::message`] and [`InitRefusal::remedy`] (or `{error, remedy, layout}` in JSON).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InitRefusal {
    /// Both primaries are present; Autobuild never merges them.
    Conflict(LayoutConflict),
    /// `--shared` on a personal setup from a non-interactive caller (the library): sharing it is
    /// a promotion ([`promote`]), which needs a preview and consent.
    PromotionRequired { personal: PathBuf },
    /// Promotion on a checkout without a personal primary.
    NothingToPromote { basis: LayoutBasis },
    /// Promotion combined with `--overwrite-skills`.
    PromotionWithOverwrite,
    /// Promotion without `--yes` where nobody can be asked.
    ConfirmationRequired,
    /// A live supervisor holds the lease (the `decide_lease` reason).
    SupervisorActive { reason: String },
    /// The Board's supervisor lease could not be read (fail closed).
    BoardUnreadable { err: String },
    /// Shared destinations that exist, are tracked, or are wrong links (each with its reason).
    PromotionCollision { paths: Vec<String> },
    /// The personal primary (alone) or the effective config does not load.
    PromotionInvalidConfig { file: String, err: String },
    /// Finish or roll back the personal journal before switching layouts.
    IncompleteRoleMigration,
    /// A skill upgrade of `kind` is unresolved (or its evidence cannot be read: `err`).
    UnresolvedUpgrade {
        kind: LayoutKind,
        err: Option<String>,
    },
    /// The setup changed between the preview and the promotion; nothing was written.
    PromotionPlanChanged,
    /// An earlier promotion was interrupted; nothing runs until it is cleaned up.
    PromotionInterrupted(Box<promote::Interrupted>),
    /// A promotion journal could not be parsed (fail closed).
    PromotionJournalUnreadable { path: String, err: String },
    /// A personal setup needs Git to keep `.autobuild/` out of commits.
    NotAWorkTree { root: PathBuf },
    /// A personal destination (or an ancestor) is a link or the wrong kind of entry.
    UnsafePath {
        /// Repo-relative path of the offending entry.
        path: String,
        /// What is wrong with it.
        fault: String,
        /// Whether a regular file (rather than a directory) belongs at `path`.
        expect_file: bool,
    },
    /// Git tracks files a personal init would write.
    TrackedDestination { paths: Vec<String> },
    /// The local exclude file could not be written.
    ExcludeFailed { err: String },
    /// A read-only Git check (`ls-files`, `check-ignore`) could not run.
    GitCheckFailed { err: String },
    /// A personal destination is still not ignored (e.g. a `!` rule overrides the exclude).
    NotIgnored {
        paths: Vec<String>,
        /// The deciding rule (`<source>:<line>:<pattern>`), when Git names one.
        rule: Option<String>,
    },
}

impl InitRefusal {
    pub fn message(&self) -> String {
        match self {
            Self::Conflict(conflict) => conflict.to_string(),
            Self::PromotionRequired { personal } => format!(
                "this checkout has a personal setup ({}); sharing it is a promotion, which needs a preview and confirmation",
                personal.display()
            ),
            Self::NothingToPromote { basis } => format!(
                "there is no personal setup to promote (the layout basis is {})",
                basis_name(basis)
            ),
            Self::PromotionWithOverwrite => {
                "promoting a personal setup (`ab init --shared`) cannot be combined with `--overwrite-skills`".to_string()
            }
            Self::ConfirmationRequired => {
                "promoting the personal setup to shared needs confirmation".to_string()
            }
            Self::SupervisorActive { reason } => {
                format!("cannot promote while the supervisor runs: {reason}")
            }
            Self::BoardUnreadable { err } => {
                format!("could not read the supervisor lease from .autobuild/board.db: {err}")
            }
            Self::PromotionCollision { paths } => format!(
                "promotion would collide with shared files: {}",
                paths.join(", ")
            ),
            Self::PromotionInvalidConfig { file, err } => {
                format!("cannot promote: {file} does not load: {err}")
            }
            Self::IncompleteRoleMigration => "cannot promote during an incomplete personal role migration".into(),
            Self::UnresolvedUpgrade { kind, err } => match err {
                Some(err) => format!(
                    "cannot promote: could not check for unresolved {kind} skill upgrades: {err}"
                ),
                None => format!("cannot promote: a {kind} skill upgrade is unresolved"),
            },
            Self::PromotionPlanChanged => {
                "the setup changed between the preview and the promotion; nothing was written"
                    .to_string()
            }
            Self::PromotionInterrupted(i) => {
                let mut msg = format!(
                    "an earlier promotion did not finish (journal {}); Autobuild refuses to run `ab init` until it is cleaned up",
                    i.journal
                );
                if !i.changed.is_empty() {
                    msg.push_str(&format!(
                        "; changed since the promotion wrote them: {}",
                        i.changed.join(", ")
                    ));
                }
                msg
            }
            Self::PromotionJournalUnreadable { path, err } => {
                format!("cannot read the promotion journal {path}: {err}")
            }
            Self::NotAWorkTree { root } => format!(
                "a personal setup needs a Git work tree, and {} is not inside one",
                root.display()
            ),
            Self::UnsafePath { fault, .. } => {
                format!("refusing to use an unsafe path: {fault}")
            }
            Self::TrackedDestination { paths } => format!(
                "Git tracks files a personal setup would write: {}",
                paths.join(", ")
            ),
            Self::ExcludeFailed { err } => format!(
                "could not add `{AUTOBUILD_STATE_EXCLUDE}` to the local Git exclude file: {err}"
            ),
            Self::GitCheckFailed { err } => {
                format!("could not check what Git tracks or ignores under .autobuild/: {err}")
            }
            Self::NotIgnored { paths, rule } => {
                let mut msg = format!(
                    "Git does not ignore {}, so personal files would show up as committable",
                    paths.join(", ")
                );
                if let Some(rule) = rule {
                    msg.push_str(&format!(" (decided by `{rule}`)"));
                }
                msg
            }
        }
    }

    pub fn remedy(&self) -> String {
        match self {
            Self::Conflict(_) => {
                "run `ab doctor` to inspect both primaries, then move the unwanted one aside"
                    .to_string()
            }
            Self::PromotionRequired { .. } => "run `ab init --shared` to preview the promotion and confirm it (`--yes` skips the question); library callers use `init::promote::plan` and `init::promote::execute`".to_string(),
            Self::NothingToPromote { .. } => {
                "run `ab init --shared` to set up or repair the shared layout".to_string()
            }
            Self::PromotionWithOverwrite => "run `ab init --shared` without `--overwrite-skills`; reset skills afterwards with `ab init --shared --overwrite-skills` if you need to".to_string(),
            Self::ConfirmationRequired => "review the preview, then run `ab init --shared --yes` (or run `ab init --shared` in a terminal to be asked)".to_string(),
            Self::SupervisorActive { .. } => {
                "stop `ab up` (or let its lease expire), then re-run `ab init --shared`".to_string()
            }
            Self::BoardUnreadable { .. } => "stop `ab up` and retry; if the Board is corrupt, move `.autobuild/board.db*` aside (it is disposable runtime state) and re-run `ab init --shared`".to_string(),
            Self::PromotionCollision { .. } => format!(
                "promotion never overwrites a shared setup: if the team already shares one, keep theirs (`ab doctor` explains the conflict), otherwise move these paths aside (or `git rm` them), then re-run `ab init --shared`; your personal setup is unchanged ({PERSONAL_CONFIG_LABEL})"
            ),
            Self::PromotionInvalidConfig { file, .. } => format!(
                "fix {file} (`ab doctor` explains the error), then re-run `ab init --shared`"
            ),
            Self::IncompleteRoleMigration => "finish `ab skills upgrade --migrate-roles` or run `ab skills upgrade --rollback-roles` first".into(),
            Self::UnresolvedUpgrade { .. } => "finish the skill upgrade with `ab skills upgrade` until `ab skills upgrade --check` passes, then re-run `ab init --shared`".to_string(),
            Self::PromotionPlanChanged => {
                "re-run `ab init --shared` to preview the current setup".to_string()
            }
            Self::PromotionInterrupted(i) => {
                let review = if i.changed.is_empty() {
                    String::new()
                } else {
                    format!(
                        "review (and keep or delete) {} first, then ",
                        i.changed.join(", ")
                    )
                };
                let note = i
                    .note
                    .as_deref()
                    .map(|n| format!(" ({n})"))
                    .unwrap_or_default();
                format!(
                    "{review}from the repository root run `{}`{note}, then re-run `ab init --shared` to promote again (or `ab init` to stay personal)",
                    i.recovery.join(" && ")
                )
            }
            Self::PromotionJournalUnreadable { path, .. } => format!(
                "inspect {path}; if no promotion is in progress, remove its directory and re-run `ab init`"
            ),
            Self::NotAWorkTree { .. } => "a personal setup needs Git to keep `.autobuild/` out of commits: run `git init` first, or use `ab init --shared` for a non-Git scratch board".to_string(),
            Self::UnsafePath {
                path, expect_file, ..
            } => {
                if *expect_file {
                    format!(
                        "remove {path} (or replace it with a regular file), then re-run `ab init`"
                    )
                } else {
                    format!(
                        "replace {path} with a real directory (or remove it), then re-run `ab init`"
                    )
                }
            }
            Self::TrackedDestination { paths } => {
                let quoted: Vec<String> = paths
                    .iter()
                    .map(|p| crate::doctor::shell_quote(p))
                    .collect();
                format!(
                    "`git rm --cached -r {}` yourself (this changes the index), or use `ab init --shared`",
                    quoted.join(" ")
                )
            }
            Self::ExcludeFailed { .. } => format!(
                "add `{AUTOBUILD_STATE_EXCLUDE}` to `.git/info/exclude` or a global excludes file yourself, then re-run `ab init`"
            ),
            Self::GitCheckFailed { .. } => {
                "make sure `git status` works in this checkout, then re-run `ab init`".to_string()
            }
            Self::NotIgnored { rule, .. } => match rule {
                Some(rule) => format!(
                    "remove the overriding rule `{rule}` (or add `{AUTOBUILD_STATE_EXCLUDE}` after it), then re-run `ab init`"
                ),
                None => format!(
                    "find the `!` rule that un-ignores `.autobuild/` (in a `.gitignore`, `.git/info/exclude` or `core.excludesFile`) and remove it (or add `{AUTOBUILD_STATE_EXCLUDE}` after it), then re-run `ab init`"
                ),
            },
        }
    }
}

fn basis_name(basis: &LayoutBasis) -> &'static str {
    match basis {
        LayoutBasis::PersonalPrimary => "a personal primary",
        LayoutBasis::SharedPrimary => "a shared primary",
        LayoutBasis::SharedRepair { .. } => "a shared repair",
        LayoutBasis::Fresh => "a fresh checkout",
        LayoutBasis::Conflict => "a conflict",
    }
}

/// The message and the remedy, for library callers that only see the error text.
impl fmt::Display for InitRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}; {}", self.message(), self.remedy())
    }
}

impl std::error::Error for InitRefusal {}

/// The layout `ab init` (bare, or `--shared`) writes for a checkout resolved as `res`:
///
/// | basis | bare | `--shared` |
/// |---|---|---|
/// | conflict | refuse | refuse |
/// | personal primary | personal | refuse: promotion ([`promote`]) needs a preview and consent |
/// | shared primary / shared repair | shared | shared |
/// | fresh | personal | shared |
pub fn target_layout(res: &LayoutResolution, shared: bool) -> Result<Layout, InitRefusal> {
    let root = res.repo_root.clone();
    let kind = match (&res.basis, shared) {
        (LayoutBasis::Conflict, _) => {
            return Err(InitRefusal::Conflict(LayoutConflict::for_root(&root)));
        }
        (LayoutBasis::PersonalPrimary, true) => {
            return Err(InitRefusal::PromotionRequired {
                personal: Layout::new(root, LayoutKind::Personal).primary_path(),
            });
        }
        (LayoutBasis::PersonalPrimary, false) => LayoutKind::Personal,
        (LayoutBasis::SharedPrimary | LayoutBasis::SharedRepair { .. }, _) => LayoutKind::Shared,
        (LayoutBasis::Fresh, false) => LayoutKind::Personal,
        (LayoutBasis::Fresh, true) => LayoutKind::Shared,
    };
    Ok(Layout::new(root, kind))
}

/// What Git says about the personal destinations (read-only: `ls-files` and `check-ignore`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PersonalExclusion {
    /// Tracked files among [`PERSONAL_TRACKED_DESTINATIONS`].
    pub tracked: Vec<String>,
    /// [`PERSONAL_IGNORE_PROBES`] Git does not ignore.
    pub not_ignored: Vec<String>,
    /// The rule deciding the first not-ignored path, when Git names one.
    pub rule: Option<String>,
}

/// The read-only checks behind the personal preflight (steps c and e), shared with `ab doctor`.
/// `root` must be inside a Git work tree.
pub fn personal_exclusion_status(root: &Path) -> Result<PersonalExclusion> {
    let tracked = git::tracked_paths(root, PERSONAL_TRACKED_DESTINATIONS)?;
    let not_ignored: Vec<String> = PERSONAL_IGNORE_PROBES
        .iter()
        .filter(|rel| git::is_ignored(root, rel) != Some(true))
        .map(|rel| rel.to_string())
        .collect();
    let rule = not_ignored
        .first()
        .and_then(|rel| git::ignore_rule(root, rel));
    Ok(PersonalExclusion {
        tracked,
        not_ignored,
        rule,
    })
}

/// Validate path types before Board admission can access the state directory.
pub fn check_destinations(root: &Path) -> Result<(), InitRefusal> {
    for (rel, is_dir) in PERSONAL_WRITE_PATHS {
        let probed = if *is_dir {
            crate::skill_fs::probe_dir(root, rel).map(|_| ())
        } else {
            crate::skill_fs::probe_file(root, rel).map(|_| ())
        };
        if let Err(fault) = probed {
            return Err(InitRefusal::UnsafePath {
                path: fault.path().to_string(),
                expect_file: !is_dir && fault.path() == *rel,
                fault: fault.to_string(),
            });
        }
    }
    Ok(())
}

/// Check Git tracking before opening a file that may be a tracked fixture.
pub fn check_untracked(root: &Path) -> Result<(), InitRefusal> {
    let tracked = git::tracked_paths(root, PERSONAL_TRACKED_DESTINATIONS).map_err(|err| {
        InitRefusal::GitCheckFailed {
            err: format!("{err:#}"),
        }
    })?;
    if !tracked.is_empty() {
        return Err(InitRefusal::TrackedDestination { paths: tracked });
    }
    Ok(())
}

/// Establishes and verifies Git exclusion before any personal write (setup §2). Every step but
/// the exclude append is read-only; a refusal leaves the checkout untouched (the exclude line, which
/// never shows in `git status`, may remain). Returns the exclude patterns added.
fn personal_preflight(root: &Path) -> Result<Vec<String>, InitRefusal> {
    // a. Git work tree.
    if !git::is_inside_work_tree(root) {
        return Err(InitRefusal::NotAWorkTree {
            root: root.to_path_buf(),
        });
    }
    // b. Destinations are absent or the right kind of entry, never links.
    check_destinations(root)?;
    // c. Nothing a personal init writes is tracked.
    check_untracked(root)?;
    // d. The only write: the local exclude, unless Git already ignores `.autobuild/`.
    let mut added = Vec::new();
    if git::is_ignored(root, ".autobuild/") != Some(true) {
        match git::ensure_info_exclude(root, AUTOBUILD_STATE_EXCLUDE) {
            Ok(true) => added.push(AUTOBUILD_STATE_EXCLUDE.to_string()),
            Ok(false) => {}
            Err(err) => {
                return Err(InitRefusal::ExcludeFailed {
                    err: format!("{err:#}"),
                });
            }
        }
    }
    // e. Verify, whatever already ignored it.
    let status = personal_exclusion_status(root).map_err(|err| InitRefusal::GitCheckFailed {
        err: format!("{err:#}"),
    })?;
    if !status.tracked.is_empty() {
        return Err(InitRefusal::TrackedDestination {
            paths: status.tracked,
        });
    }
    if !status.not_ignored.is_empty() {
        return Err(InitRefusal::NotIgnored {
            paths: status.not_ignored,
            rule: status.rule,
        });
    }
    Ok(added)
}

/// The verify commands a starter config gets: the Cargo trio for a Rust checkout, else none.
fn starter_verify_commands(repo_root: &Path) -> Vec<&'static str> {
    if repo_root.join("Cargo.toml").exists() {
        vec![
            "cargo fmt --check",
            "cargo clippy --all-targets -- -D warnings",
            "cargo test",
        ]
    } else {
        vec![]
    }
}

/// The mechanical phase only (no doctor, no network).
///
/// Order (docs/design/runtime.md §7):
/// 0. Refuse while an interrupted promotion is unresolved ([`promote::unfinished`]), then resolve
///    the layout and pick the target ([`target_layout`]); every refusal happens here or in step 1,
///    before any write.
/// 1. Personal only: the preflight (Git work tree, safe destinations, nothing tracked, the local
///    exclude, then verified exclusion).
/// 2. State directories and the Board.
/// 3. The starter primary when none is present (never written through an existing entry).
/// 4. The selected layout's skills and their baselines.
/// 5. The config: an error is captured in `config_error`, never returned.
/// 6. Shared only: the `.claude/skills/ab-*` links and a warning-only Git exclude.
/// 7. The 1.x skill scan of the selected tree.
/// 8. The post-write layout resolution.
///
/// Only refusals ([`InitRefusal`]) and I/O failures are fatal.
pub fn run_mechanical(repo_root: &Path, opts: &InitOptions) -> Result<InitResponse> {
    // An interrupted promotion (setup §4) blocks every init until it is cleaned up.
    if let Some(interrupted) = promote::unfinished(repo_root)? {
        return Err(InitRefusal::PromotionInterrupted(Box::new(interrupted)).into());
    }
    // Presence-based (docs/design/setup.md §1): a dangling symlink or unreadable entry at either
    // primary counts as present and is never written through.
    let pre = crate::config::resolve_layout(repo_root);
    let layout = target_layout(&pre, opts.shared)?;
    let personal = layout.kind() == LayoutKind::Personal;

    let mut git_excludes_added = if personal {
        personal_preflight(repo_root)?
    } else {
        Vec::new()
    };

    let db_path = board_db_path(repo_root);
    fs::create_dir_all(artifacts_dir(repo_root))?;
    let cfg_path = layout.primary_path();
    let starter = (!pre.primary_present).then(|| {
        let branch = git::current_branch(repo_root).unwrap_or_else(|_| "main".to_string());
        Config::default_toml_for(layout.kind(), &branch, &starter_verify_commands(repo_root))
    });
    // Leave a broken installation repairable without inventing an implicit agent.
    let candidate = match &starter {
        Some(text) => Config::from_sources_at(
            &crate::config::ConfigSources {
                base: Some(text.as_bytes().to_vec()),
                ..Default::default()
            },
            &cfg_path,
        ),
        None => Config::load(repo_root),
    };
    let _board = match candidate {
        Ok(config) => {
            crate::board::Board::open_for_root(&db_path, config.explicit_seed(), repo_root)?
        }
        Err(_) => crate::board::Board::open(&db_path)?,
    };

    let config_created = starter.is_some();
    if let Some(starter) = starter {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&cfg_path)
            .with_context(|| format!("failed to write {}", cfg_path.display()))?;
        file.write_all(starter.as_bytes())
            .with_context(|| format!("failed to write {}", cfg_path.display()))?;
    }

    let tree = layout.skill_tree();
    let install = skills::install_skills(
        &tree,
        &skills::SkillDistribution::embedded(),
        opts.overwrite_skills,
    )?;
    let skills_installed = install.installed;
    // Install warnings (skipped unsafe paths, unrecorded baselines) come first.
    let mut warnings = install.warnings;

    let (config, config_error) = match Config::load(repo_root) {
        Ok(config) => (Some(config), None),
        Err(err) => (None, Some(format!("{err:#}"))),
    };

    // Personal setup never creates, syncs or removes discovery links (setup §1).
    let mut claude_skills_synced = Vec::new();
    if layout.claude_links() && skills::should_sync_claude_skills(repo_root, config.as_ref()) {
        let sync = skills::sync_claude_skills(repo_root, opts.overwrite_skills)?;
        claude_skills_synced = sync.synced;
        warnings.extend(sync.warnings);
    }

    // Shared: keep reserved local state (`.autobuild/`) out of `git add -A` and `git status`.
    // Skill artifacts are deliberately *not* excluded: ignored files are silently overwritten by
    // merges, so the merge guard matches them by exact content instead (ADR 014). When Git
    // already ignores it (e.g. a committed `.gitignore`), nothing is added; if that check cannot
    // run, the exclude is added as before. A failure is only a warning. (Personal did this in
    // the preflight, where it is fatal.)
    if !personal
        && git::is_inside_work_tree(repo_root)
        && git::is_ignored(repo_root, ".autobuild/") != Some(true)
    {
        match git::ensure_info_exclude(repo_root, AUTOBUILD_STATE_EXCLUDE) {
            Ok(true) => git_excludes_added.push(AUTOBUILD_STATE_EXCLUDE.to_string()),
            Ok(false) => {}
            Err(err) => warnings.push(format!(
                "could not add `{AUTOBUILD_STATE_EXCLUDE}` to the local git exclude file: {err:#}"
            )),
        }
    }

    let legacy_skills_detected = skills::detect_legacy_1x_skills_in(&tree)?;
    if let Some(warning) = skills::format_legacy_1x_skills_warning(&legacy_skills_detected) {
        warnings.push(warning);
    }

    Ok(InitResponse {
        repo_root: repo_root.display().to_string(),
        db_path: db_path.display().to_string(),
        layout: crate::config::resolve_layout(repo_root),
        repair: pre.basis != LayoutBasis::Fresh,
        config_created,
        skills_installed,
        claude_skills_synced,
        legacy_skills_detected,
        git_excludes_added,
        warnings,
        config_error,
        guide: Vec::new(),
        ticket_validation: None,
        forge_validation: None,
        doctor: None,
        promotion: None,
    })
}

/// The layout a doctor report selected for `repo_root`, or shared when it has none (or a
/// conflict).
fn report_layout(repo_root: &Path, report: &DoctorReport) -> Layout {
    let kind = report
        .layout
        .as_ref()
        .and_then(|r| r.kind)
        .unwrap_or(LayoutKind::Shared);
    Layout::new(repo_root.to_path_buf(), kind)
}

/// The installed guide's entry point for the layout `report` selected, repo-relative.
pub fn guide_pointer(report: &DoctorReport) -> String {
    report_layout(Path::new("."), report).guide_rel()
}

/// The installed 1.x migration checklist for the layout `report` selected, repo-relative.
fn migrate_pointer(report: &DoctorReport) -> String {
    report_layout(Path::new("."), report).migrate_1x_rel()
}

/// [`run_mechanical`], then `ab doctor` and the guide pointers: what the CLI prints.
pub fn run_with_doctor(
    repo_root: &Path,
    opts: &InitOptions,
    env: &DoctorEnv,
) -> Result<InitResponse> {
    let mut res = run_mechanical(repo_root, opts)?;
    let run = crate::doctor::run(repo_root, env);
    res.guide = guide_pointers(repo_root, &run.report);
    if opts.validate {
        // The deprecated alias keeps the old fields for existing scripts.
        res.ticket_validation = run.ticket_validation.map(|mut v| {
            let mut warnings = crate::config::config_warnings(repo_root);
            warnings.append(&mut v.warnings);
            v.warnings = warnings;
            v
        });
        res.forge_validation = run.forge_validation;
    }
    res.doctor = Some(run.report);
    Ok(res)
}

/// Repo-relative guide paths that exist: the guide's `SKILL.md`, plus the 1.x migration
/// checklist when the repository is `legacy_1x`.
pub fn guide_pointers(repo_root: &Path, report: &DoctorReport) -> Vec<String> {
    let mut wanted = vec![guide_pointer(report)];
    if report.state == RepoState::Legacy1x {
        wanted.push(migrate_pointer(report));
    }
    wanted
        .into_iter()
        .filter(|rel| repo_root.join(rel).is_file())
        .collect()
}

/// The `Next:` lines `ab init` prints after the doctor report when it does not launch an agent.
pub fn next_steps(report: &DoctorReport) -> Vec<String> {
    next_steps_for(report, SetupCommand::Init)
}

/// The command whose setup should be resumed after repairs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SetupCommand {
    Init,
    Up,
}

/// Context-sensitive setup hints, preserving the layout and migration guide ordering.
pub fn next_steps_for(report: &DoctorReport, command: SetupCommand) -> Vec<String> {
    if report.state == RepoState::Healthy {
        return vec!["Autobuild is healthy; nothing to set up.".to_string()];
    }
    let mut lines = Vec::new();
    if report.state == RepoState::Legacy1x {
        lines.push(format!(
            "Next: follow the 1.x migration checklist in {} first.",
            migrate_pointer(report)
        ));
    }
    let retry = match command {
        SetupCommand::Init => "re-run `ab init` after config changes",
        SetupCommand::Up => {
            "re-run `ab up` after fixes or config changes to resume setup and start Autobuild once healthy"
        }
    };
    lines.push(format!(
        "Next: read {}, fix what `ab doctor` reports, and re-run `ab doctor` until it is healthy ({retry}).",
        guide_pointer(report)
    ));
    lines
}

/// Why `ab init` runs in agent mode (mechanical phase plus report, no setup agent). Variants are
/// in precedence order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentReason {
    NoAgentFlag,
    Json,
    Validate,
    /// A coding-agent harness variable (ADR 018 detectors), with the harness name (`AI_AGENT` for the generic fallback).
    Harness(&'static str),
    /// An inherited Autobuild turn-identity variable ([`TURN_ENV_VARS`]).
    TurnEnv(&'static str),
    /// stdin or stdout is not a terminal.
    NotATty,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InitMode {
    Agent(AgentReason),
    Interactive,
}

pub struct ModeInputs<'a> {
    pub no_agent: bool,
    pub json: bool,
    pub validate: bool,
    pub stdin_tty: bool,
    pub stdout_tty: bool,
    /// Environment lookup; empty values count as unset.
    pub env: &'a dyn Fn(&str) -> Option<String>,
}

/// Picks the invocation mode (ADR 022 §1). Pure; precedence follows [`AgentReason`].
pub fn resolve_mode(i: &ModeInputs<'_>) -> InitMode {
    let get = |name: &str| (i.env)(name).filter(|v| !v.is_empty());
    let reason = if i.no_agent {
        Some(AgentReason::NoAgentFlag)
    } else if i.json {
        Some(AgentReason::Json)
    } else if i.validate {
        Some(AgentReason::Validate)
    } else if let Some(detection) = crate::service::detect_external_agent(&get) {
        Some(AgentReason::Harness(detection.harness))
    } else if let Some(var) = TURN_ENV_VARS.iter().find(|v| get(v).is_some()) {
        Some(AgentReason::TurnEnv(var))
    } else if !i.stdin_tty || !i.stdout_tty {
        Some(AgentReason::NotATty)
    } else {
        None
    };
    reason.map_or(InitMode::Interactive, InitMode::Agent)
}

/// A coding CLI that can host the interactive setup session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SetupCli {
    Claude,
    Codex,
    Agy,
}

impl SetupCli {
    /// Probe order when no preference applies (ADR 022 §1).
    pub const ORDER: [SetupCli; 3] = [Self::Claude, Self::Codex, Self::Agy];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Agy => "agy",
        }
    }

    fn from_runner(runner: &str) -> Option<Self> {
        match RunnerSpec::parse(runner).ok()? {
            RunnerSpec::Claude => Some(Self::Claude),
            RunnerSpec::Codex => Some(Self::Codex),
            RunnerSpec::Agy => Some(Self::Agy),
            RunnerSpec::Shell { .. } | RunnerSpec::Exec { .. } => None,
        }
    }
}

/// The CLI to launch and its resolved executable: `preferred` (the configured intake or Project Lead runner)
/// when it is `claude` / `codex` / `agy` and on `path`, else the first of [`SetupCli::ORDER`] on
/// `path`.
pub fn select_setup_cli(
    preferred: Option<&str>,
    path: Option<&OsStr>,
) -> Option<(SetupCli, PathBuf)> {
    let probe = |cli: SetupCli| {
        crate::doctor::runners::find_on_path(cli.as_str(), path).map(|exe| (cli, exe))
    };
    preferred
        .and_then(SetupCli::from_runner)
        .and_then(probe)
        .or_else(|| SetupCli::ORDER.into_iter().find_map(probe))
}

/// The setup session's initial prompt. The procedure lives in the `ab-guide` skill; this only
/// points at it and carries the current doctor report (truncated to
/// [`SETUP_PROMPT_REPORT_MAX_BYTES`]) and the `## Autobuild Setup` paths of the layout the report
/// selected (shared when it selected none). `repair` is [`InitResponse::repair`]: init found an
/// existing setup, so the prompt asks to preserve its settings and customizations.
pub fn setup_prompt(repo_root: &Path, report: &DoctorReport, repair: bool) -> String {
    let layout = report_layout(repo_root, report);
    let guide = layout.guide_rel();
    let migrate = layout.migrate_1x_rel();
    let legacy = report.state == RepoState::Legacy1x;
    let guide_1x = report
        .checks
        .iter()
        .any(|c| c.id == "skills.ab_guide_1x" && c.status == crate::doctor::Status::Error);
    let tickets_1x = report
        .checks
        .iter()
        .any(|c| c.id == "skills.ab_tickets_1x" && c.status == crate::doctor::Status::Error);
    let mut out = format!(
        "You are helping the user set up Autobuild 2.0 in `{}`.\n\n{}\n\n",
        repo_root.display(),
        crate::runner::format_setup_section(&layout)
    );
    if legacy {
        out.push_str(&format!(
            "This repository has Autobuild 1.x artifacts. Read `{migrate}` first and work through its checklist in order with the user."
        ));
        if guide_1x {
            out.push_str(&format!(
                " `ab doctor` reports that `{guide}` is still the 1.x guide: rely on the migration checklist instead, and replace that guide as the checklist describes."
            ));
        } else {
            out.push_str(&format!(" Then read `{guide}`."));
        }
        if tickets_1x {
            let tickets = layout.tickets_rel();
            out.push_str(&format!(
                " `ab doctor` reports that `{tickets}` is still the 1.x `ab-tickets` skill: replace it as the checklist describes (\"Replace a 1.x `ab-tickets`\")."
            ));
        }
        out.push_str("\n\n");
    } else {
        out.push_str(&format!(
            "Read `{guide}` (and the references it points to) first.\n\n"
        ));
        if layout.kind() == LayoutKind::Shared && !repair {
            out.push_str("Before first use, suggest a stable team address such as shop-lead for the generated project-lead role.\n\n");
        }
    }
    let rerun = if layout.claude_links() {
        "- Re-run `ab doctor` after each fix; re-run `ab init` after config changes so `.claude/skills` links sync.\n"
    } else {
        "- Re-run `ab doctor` after each fix.\n"
    };
    out.push_str(&format!(
        "Goal: `ab doctor` reports `healthy`.\n\
         - Inspect the repository before proposing anything.\n\
         - Propose and explain each `{}` change (for example `[verify].commands`, runners, ticket and forge adapters) and get the user's agreement before applying it.\n\
         - Set `[verify].commands` from the project's existing build, lint and test commands (package scripts, Makefile, CI config); don't add tooling.\n\
         - Keep the local ticket source and local forge unless the user explicitly chooses GitHub or Linear.\n",
        layout.primary_label()
    ));
    if layout.kind() == LayoutKind::Personal {
        out.push_str(&format!(
            "- Personal setup: edit only `{PERSONAL_CONFIG_LABEL}`, `.autobuild/local.toml` and `{}/`. Never edit tracked files, `.gitignore`, `AGENTS.md`/`CLAUDE.md`, `.agents/` or `.claude/`, except by running the discovery command the user chooses. Never stage, commit or change the Git index.\n",
            layout.skills_rel()
        ));
        // `info` is emitted only when external discovery is unconfigured (ADR 026 §3).
        let unconfigured = report
            .checks
            .iter()
            .any(|c| c.id == "skills.user_skills" && c.status == crate::doctor::Status::Info);
        if unconfigured {
            out.push_str(
                "- Ask the user how outside coding agents should discover the `ab-guide` and `ab-tickets` skills, then run only the command they choose:\n  1. `ab skills install --user` (recommended): a user-level copy in `~/.agents/skills/` that works in every repository.\n  2. `ab init --shared`: commit the whole setup for the team (it previews and asks first).\n  3. `ab skills install --local`: Git-ignored links in this repository only.\n  4. Skip for now (they can run one of these later).\n",
            );
        }
    }
    if repair {
        out.push_str(
            "- This is a repair of an existing setup: preserve its settings and skill customizations (`## Repository Customizations`).\n",
        );
    }
    out.push_str(&format!(
        "{rerun}\
         - Ask before deleting files, tickets, branches or worktrees.\n\n\
         Current `ab doctor` report:\n\n"
    ));
    let rendered = crate::doctor::render_human(report, repo_root);
    out.push_str(&crate::runner::truncate_utf8_with_notice(
        &rendered,
        SETUP_PROMPT_REPORT_MAX_BYTES,
        "\n[... report truncated; run `ab doctor` for the full report ...]\n",
    ));
    out
}

/// Variables the setup session must not inherit: turn identity and build context (the setup
/// agent is not a role; its posts auto-detect as `external:<cli>`, ADR 018), resume and custom
/// runner context, and `ab up` launch details.
const SETUP_REMOVED_ENV: &[&str] = &[
    "AB_ACTOR",
    "AB_ROLE",
    "AB_TURN_ID",
    "AB_BUILD",
    "AB_BUILD_BRANCH",
    "AB_TARGET_BRANCH",
    "AB_RESUME_SESSION_ID",
    "AB_RESUME_FROM_TURN_ID",
    "AB_MODEL",
    "AB_RUNNER",
];

/// Runs `cli` (at `exe`) interactively in `repo_root` with `prompt`, inheriting stdio, and waits
/// for it. While it runs, `SIGINT` (Ctrl-C) goes to the agent only: this process ignores it and
/// the child gets the default disposition back. `SIGTERM` / `SIGHUP` are left alone. Returns the
/// child's exit status: a signal kill is not success, so callers can treat Ctrl-C as cancellation.
pub fn launch_setup_agent(
    repo_root: &Path,
    cli: SetupCli,
    exe: &Path,
    prompt: &str,
    path_override: Option<OsString>,
) -> Result<std::process::ExitStatus> {
    let base = crate::runner::interactive_director_command(
        &ResolvedRoleRunner {
            runner: cli.as_str().to_string(),
            model: None,
            args: Vec::new(),
        },
        prompt,
    )?;
    // Same argv, but the probed executable rather than a second `PATH` lookup.
    let mut cmd = std::process::Command::new(exe);
    cmd.args(base.get_args());
    cmd.current_dir(repo_root)
        .env("AB_REPO_ROOT", repo_root)
        .env("PATH", crate::runner::prepend_self_to_path());
    if let Some(path) = path_override {
        cmd.env("PATH", path);
    }
    for var in SETUP_REMOVED_ENV
        .iter()
        .chain(crate::restart::LAUNCH_ENV_VARS)
        .chain(crate::context::MANAGED)
    {
        cmd.env_remove(var);
    }

    let _sigint = SigintIgnored::install();
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // SAFETY: `signal` is async-signal-safe; nothing else runs between fork and exec.
        unsafe {
            cmd.pre_exec(|| {
                libc::signal(libc::SIGINT, libc::SIG_DFL);
                Ok(())
            });
        }
    }
    let status = cmd
        .spawn()
        .with_context(|| format!("failed to launch `{}`", exe.display()))?
        .wait()
        .with_context(|| format!("failed to wait for `{}`", cli.as_str()))?;
    Ok(status)
}

/// Ignores `SIGINT` in this process until dropped, then restores the previous disposition.
pub(crate) struct SigintIgnored {
    #[cfg(unix)]
    previous: libc::sighandler_t,
}

impl SigintIgnored {
    pub(crate) fn install() -> Self {
        #[cfg(unix)]
        {
            // SAFETY: replacing a signal disposition; restored on drop.
            let previous = unsafe { libc::signal(libc::SIGINT, libc::SIG_IGN) };
            Self { previous }
        }
        #[cfg(not(unix))]
        {
            Self {}
        }
    }
}

impl Drop for SigintIgnored {
    fn drop(&mut self) {
        #[cfg(unix)]
        if self.previous != libc::SIG_ERR {
            // SAFETY: restores the disposition captured in `install`.
            unsafe {
                libc::signal(libc::SIGINT, self.previous);
            }
        }
    }
}

#[cfg(test)]
mod tests;
