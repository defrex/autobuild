//! `ab init` (ADR 022 §1, docs/design/runtime.md §7): a mechanical phase that never fails on an
//! invalid or 1.x config, the `ab doctor` report, and in a human terminal an interactive setup
//! agent session.
//!
//! The mechanical phase installs the skills (with `ab-guide` and its migration checklist)
//! *before* the config is loaded, so a repository whose `autobuild.toml` or
//! `.autobuild/local.toml` does not load still gets everything it needs to repair itself.

use std::ffi::{OsStr, OsString};
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

use crate::config::layout::LayoutBasis;
use crate::config::{
    CONFIG_FILE, Config, Layout, LayoutKind, ResolvedRoleRunner, RunnerSpec, artifacts_dir,
    board_db_path,
};
use crate::doctor::{DoctorEnv, DoctorReport, RepoState};
use crate::service::{AUTOBUILD_STATE_EXCLUDE, InitResponse};
use crate::{git, skills};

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
}

/// The mechanical phase only (no doctor, no network).
///
/// Order: the layout (a dual-primary conflict refuses before any write), state directories and
/// the Board, the starter `autobuild.toml` when no primary exists, the skills and their
/// baselines (into `.autobuild/skills` when a personal primary exists, else `.agents/skills`),
/// *then* the config (an error is captured in `config_error`, never returned), the
/// `.claude/skills/ab-*` links (shared only), the Git exclude, and the 1.x skill scan. Only I/O
/// failures (Board, starter config, skill install, `.claude` sync, 1.x skill scan) are fatal; a
/// failed Git exclude write is a warning.
pub fn run_mechanical(repo_root: &Path, opts: &InitOptions) -> Result<InitResponse> {
    // Presence-based (docs/design/setup.md §1): a dangling symlink or unreadable entry at either
    // primary counts as present and is never written through.
    let resolution = crate::config::resolve_layout(repo_root);
    if let Err(conflict) = resolution.layout() {
        bail!("{conflict}; run `ab doctor` to inspect");
    }

    let db_path = board_db_path(repo_root);
    fs::create_dir_all(artifacts_dir(repo_root))?;
    let _board = crate::board::Board::open_and_init(&db_path)?;

    // A personal primary is never shadowed by a shared starter. Fresh and shared-repair
    // checkouts still get the shared starter until personal scaffolding lands (setup §2).
    let cfg_path = repo_root.join(CONFIG_FILE);
    let config_created = if resolution.primary_present {
        false
    } else {
        let branch = git::current_branch(repo_root).unwrap_or_else(|_| "main".to_string());
        let verify_cmds: Vec<&str> = if repo_root.join("Cargo.toml").exists() {
            vec![
                "cargo fmt --check",
                "cargo clippy --all-targets -- -D warnings",
                "cargo test",
            ]
        } else {
            vec![]
        };
        fs::write(&cfg_path, Config::default_toml(&branch, &verify_cmds))
            .with_context(|| format!("failed to write {}", cfg_path.display()))?;
        true
    };

    let layout = install_layout(repo_root, &resolution.basis);
    let install = skills::install_skills(
        &layout.skill_tree(),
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

    // Keep reserved local state (`.autobuild/`) out of `git add -A` and `git status`. Skill
    // artifacts are deliberately *not* excluded: ignored files are silently overwritten by
    // merges, so the merge guard matches them by exact content instead (ADR 014). When Git
    // already ignores it (e.g. a committed `.gitignore`), nothing is added; if that check
    // cannot run, the exclude is added as before.
    let mut git_excludes_added = Vec::new();
    if git::is_inside_work_tree(repo_root)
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

    let legacy_skills_detected = skills::detect_legacy_1x_skills(repo_root)?;
    if let Some(warning) = skills::format_legacy_1x_skills_warning(&legacy_skills_detected) {
        warnings.push(warning);
    }

    Ok(InitResponse {
        repo_root: repo_root.display().to_string(),
        db_path: db_path.display().to_string(),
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
    })
}

/// The layout `ab init` installs skills into: personal only when the personal primary exists.
/// Fresh and shared-repair checkouts get the shared starter, so they install shared until the
/// personal default lands (setup §2).
fn install_layout(repo_root: &Path, basis: &LayoutBasis) -> Layout {
    let kind = if *basis == LayoutBasis::PersonalPrimary {
        LayoutKind::Personal
    } else {
        LayoutKind::Shared
    };
    Layout::new(repo_root.to_path_buf(), kind)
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
    lines.push(format!(
        "Next: read {}, fix what `ab doctor` reports, and re-run `ab doctor` until it is healthy (re-run `ab init` after config changes).",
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
    /// A coding-agent harness variable (ADR 018 detectors), with the harness name.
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
    } else if let Some(name) = crate::service::detect_external_agent(&get) {
        Some(AgentReason::Harness(name))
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

/// The CLI to launch and its resolved executable: `preferred` (the configured `[director].runner`)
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
/// selected (shared when it selected none).
pub fn setup_prompt(repo_root: &Path, report: &DoctorReport) -> String {
    let layout = report_layout(repo_root, report);
    let guide = layout.guide_rel();
    let migrate = layout.migrate_1x_rel();
    let legacy = report.state == RepoState::Legacy1x;
    let guide_1x = report
        .checks
        .iter()
        .any(|c| c.id == "skills.ab_guide_1x" && c.status == crate::doctor::Status::Error);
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
        out.push_str("\n\n");
    } else {
        out.push_str(&format!(
            "Read `{guide}` (and the references it points to) first.\n\n"
        ));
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
         {rerun}\
         - Ask before deleting files, tickets, branches or worktrees.\n\n\
         Current `ab doctor` report:\n\n",
        layout.primary_label()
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
/// child's exit code (`0` when killed by a signal).
pub fn launch_setup_agent(
    repo_root: &Path,
    cli: SetupCli,
    exe: &Path,
    prompt: &str,
    path_override: Option<OsString>,
) -> Result<i32> {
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
    Ok(status.code().unwrap_or(0))
}

/// Ignores `SIGINT` in this process until dropped, then restores the previous disposition.
struct SigintIgnored {
    #[cfg(unix)]
    previous: libc::sighandler_t,
}

impl SigintIgnored {
    fn install() -> Self {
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
