//! `ab doctor [--json]` (ADR 022 §2, docs/design/runtime.md §7): a read-only, non-aborting health
//! report for agents and humans.
//!
//! Every check runs in one pass. A check whose prerequisite failed is still emitted, with status
//! `skipped` and the reason as its summary. Nothing here writes to the repository: the Board is
//! never opened read-write or migrated, skills are never installed or linked, and adapters only
//! receive `initialize` + `validate`.

mod adapters;
mod config;
mod git;
pub mod profile;
pub mod render;
pub(crate) mod runners;
mod skills;

use std::ffi::OsString;
use std::path::Path;

use serde::Serialize;

use crate::config::{Config, LayoutResolution};
use crate::service::{ForgeValidateResponse, TicketValidateResponse};

pub use render::render_human;

const NON_GIT_INIT_HINT: &str = "run `git init`, then `ab init` for a personal setup; or use `ab init --shared` for a non-Git scratch board";

fn fresh_non_git(root: &Path, layout: &LayoutResolution) -> bool {
    layout.basis == crate::config::layout::LayoutBasis::Fresh
        && !crate::git::is_inside_work_tree(root)
}

/// Severity of one check.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Ok,
    Skipped,
    Info,
    Warn,
    Error,
}

impl Status {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Info => "info",
            Self::Warn => "warn",
            Self::Error => "error",
            Self::Skipped => "skipped",
        }
    }
}

/// Overall repository state (ADR 022 §2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum RepoState {
    #[serde(rename = "uninitialized")]
    Uninitialized,
    #[serde(rename = "legacy_1x")]
    Legacy1x,
    #[serde(rename = "partial")]
    Partial,
    #[serde(rename = "healthy")]
    Healthy,
}

impl RepoState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Uninitialized => "uninitialized",
            Self::Legacy1x => "legacy_1x",
            Self::Partial => "partial",
            Self::Healthy => "healthy",
        }
    }
}

/// Check categories, in report order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Category {
    Setup,
    Config,
    Skills,
    Runners,
    Tickets,
    Forge,
    Git,
}

impl Category {
    pub const ALL: [Category; 7] = [
        Self::Setup,
        Self::Config,
        Self::Skills,
        Self::Runners,
        Self::Tickets,
        Self::Forge,
        Self::Git,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Setup => "setup",
            Self::Config => "config",
            Self::Skills => "skills",
            Self::Runners => "runners",
            Self::Tickets => "tickets",
            Self::Forge => "forge",
            Self::Git => "git",
        }
    }
}

/// One diagnostic. `id` is `<category>.<check>` with an optional `:<subject>` suffix.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Check {
    pub id: String,
    pub category: Category,
    pub status: Status,
    pub summary: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub commands: Vec<String>,
    /// An unambiguous Autobuild 1.x artifact: drives the `legacy_1x` state. Not serialized (the
    /// ADR fixes the JSON shape); the ids (`*.legacy_1x*`, `skills.ab_guide_1x`,
    /// `skills.ab_tickets_1x`) show it.
    #[serde(skip)]
    pub legacy_1x: bool,
    /// A missing-initialization finding: drives the `uninitialized` state.
    #[serde(skip)]
    pub uninitialized: bool,
}

impl Check {
    pub fn new(
        category: Category,
        id: impl Into<String>,
        status: Status,
        summary: impl Into<String>,
    ) -> Self {
        Self {
            id: id.into(),
            category,
            status,
            summary: summary.into(),
            detail: None,
            hint: None,
            commands: Vec::new(),
            legacy_1x: false,
            uninitialized: false,
        }
    }

    pub fn detail(mut self, detail: impl Into<String>) -> Self {
        let detail = detail.into();
        if !detail.is_empty() {
            self.detail = Some(detail);
        }
        self
    }

    pub fn hint(mut self, hint: impl Into<String>) -> Self {
        self.hint = Some(hint.into());
        self
    }

    pub fn commands(mut self, commands: Vec<String>) -> Self {
        self.commands = commands;
        self
    }

    pub fn legacy(mut self) -> Self {
        self.legacy_1x = true;
        self
    }

    fn uninitialized(mut self) -> Self {
        self.uninitialized = true;
        self
    }
}

/// The `ab doctor` report (`--json` shape).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DoctorReport {
    pub state: RepoState,
    /// Zero `error` checks.
    pub ok: bool,
    pub checks: Vec<Check>,
    /// The resolved personal/shared layout (docs/design/setup.md §1), with both candidates on a
    /// conflict. Absent when the main checkout could not be resolved.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub layout: Option<LayoutResolution>,
}

impl DoctorReport {
    pub fn from_checks(mut checks: Vec<Check>) -> Self {
        // Stable sort: category order, emission order within a category.
        checks.sort_by_key(|c| c.category);
        let state = classify(&checks);
        let ok = !checks.iter().any(|c| c.status == Status::Error);
        Self {
            state,
            ok,
            checks,
            layout: None,
        }
    }

    /// Attaches the layout resolution the checks ran against.
    pub fn with_layout(mut self, layout: LayoutResolution) -> Self {
        self.layout = Some(layout);
        self
    }

    pub fn count(&self, status: Status) -> usize {
        self.checks.iter().filter(|c| c.status == status).count()
    }
}

/// A doctor run: the report plus the raw adapter responses (reused by the deprecated
/// `ab init --validate` alias).
#[derive(Debug, Clone)]
pub struct DoctorRun {
    pub report: DoctorReport,
    pub ticket_validation: Option<TicketValidateResponse>,
    pub forge_validation: Option<ForgeValidateResponse>,
}

/// An environment-variable lookup.
pub type VarLookup = Box<dyn Fn(&str) -> Option<String>>;

/// Process-environment seam: `PATH` and environment-variable lookups.
pub struct DoctorEnv {
    pub path: Option<OsString>,
    pub var: VarLookup,
}

impl DoctorEnv {
    pub fn from_process() -> Self {
        Self {
            path: std::env::var_os("PATH"),
            var: Box::new(|key| std::env::var(key).ok()),
        }
    }

    /// A non-empty environment variable.
    fn var_set(&self, key: &str) -> bool {
        (self.var)(key).is_some_and(|v| !v.trim().is_empty())
    }
}

/// State classification, in precedence order: any 1.x artifact → `legacy_1x`; a missing Board or
/// no vendored skills at all → `uninitialized`; any `error` → `partial`; else `healthy`.
pub fn classify(checks: &[Check]) -> RepoState {
    if checks.iter().any(|c| c.legacy_1x) {
        RepoState::Legacy1x
    } else if checks.iter().any(|c| c.uninitialized) {
        RepoState::Uninitialized
    } else if checks.iter().any(|c| c.status == Status::Error) {
        RepoState::Partial
    } else {
        RepoState::Healthy
    }
}

/// Facts later categories depend on.
pub(crate) struct Ctx<'a> {
    pub root: &'a Path,
    pub env: &'a DoctorEnv,
    /// The effective config, when both layers loaded cleanly.
    pub config: Option<Config>,
    pub board_present: bool,
    /// The layout resolution every check runs against (docs/design/setup.md §1).
    pub layout: &'a LayoutResolution,
}

/// Runs every check against `root` (the main checkout). Never fails and never writes.
pub fn run(root: &Path, env: &DoctorEnv) -> DoctorRun {
    let mut checks = Vec::new();
    let board_present = crate::config::board_db_path(root).is_file();

    let cfg = config::checks(root);
    let layout = cfg.layout;
    let config_has_other_1x = cfg.checks.iter().any(|c| c.legacy_1x);
    let ctx = Ctx {
        root,
        env,
        config: cfg.config,
        board_present,
        layout: &layout,
    };
    checks.extend(git::setup_checks(&ctx, config_has_other_1x));
    checks.extend(cfg.checks);
    if crate::skill_upgrade::migration::incomplete(root).unwrap_or(true) {
        checks.push(
            Check::new(
                Category::Config,
                "config.role_migration",
                Status::Error,
                "Incomplete personal role migration",
            )
            .hint("Retry ab skills upgrade --migrate-roles or --rollback-roles"),
        );
    }
    checks.extend(config::channel_conflict_checks(&ctx));
    checks.extend(skills::checks(&ctx));
    checks.extend(runners::checks(&ctx));
    let adapters = adapters::checks(&ctx);
    checks.extend(adapters.checks);
    checks.extend(git::checks(&ctx));

    DoctorRun {
        report: DoctorReport::from_checks(checks).with_layout(layout),
        ticket_validation: adapters.ticket_validation,
        forge_validation: adapters.forge_validation,
    }
}

/// The `--json` report when the main checkout cannot be resolved (not inside Git, or an inherited
/// `AB_REPO_ROOT` that does not match the current directory): one `setup.repo` `error` check, so
/// the state is `uninitialized` and `ok` is `false`. `err` is the resolution error.
pub fn unresolved_repo_report(err: &anyhow::Error) -> DoctorReport {
    let (summary, hint) = if err
        .downcast_ref::<crate::git::RepoRootMismatchError>()
        .is_some()
    {
        (
            "the inherited AB_REPO_ROOT does not match the current directory",
            "run `ab doctor` from inside AB_REPO_ROOT, or unset AB_REPO_ROOT",
        )
    } else {
        (
            "not inside a Git repository",
            "run `ab doctor` from inside the Git repository to set up (`git init` creates one), then `ab init`",
        )
    };
    let check = Check::new(Category::Setup, "setup.repo", Status::Error, summary)
        .detail(format!("{err:#}"))
        .hint(hint)
        .uninitialized();
    DoctorReport::from_checks(vec![check])
}

/// Wraps `s` in single quotes for a copy-pasteable shell command when it is not a plain word.
pub(crate) fn shell_quote(s: &str) -> String {
    let plain = !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_./:@%+=,".contains(c));
    if plain {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', "'\\''"))
    }
}

#[cfg(test)]
mod tests;
