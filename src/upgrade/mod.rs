//! `ab upgrade`: the deterministic binary upgrade ([ADR 030] §1, runtime.md "Binary upgrade").
//!
//! Phase 1 of ADR 030: detect how the running `ab` was installed ([`detect`]), resolve the
//! target ([`target`]), then upgrade in place for global npm/bun/pnpm, Homebrew and standalone
//! GitHub Release installs (under the cross-repository [`lock`]), or prepare the repo-pinned
//! worktree plan ([`repo_pinned`]). Anything else is `manual_required` with the exact command.
//! It never invokes an LLM, never switches install methods and never writes the update cache.
//!
//! [ADR 030]: ../../docs/decisions/030-tiered-deterministic-upgrades.md

pub mod detect;
pub mod exec;
pub mod homebrew;
pub(crate) mod landing;
pub mod lock;
pub mod npm;
pub mod repo_pinned;
pub mod restart_handoff;
pub mod standalone;
pub mod target;

#[cfg(test)]
mod tests;

use std::cmp::Ordering;
use std::ffi::{OsStr, OsString};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use semver::Version;
use serde::Serialize;

use detect::{DetectInput, HomebrewEnv, HostProbe, InstallMethod, VERSION_PLACEHOLDER};
use exec::{CommandSpec, Exec};
use homebrew::HomebrewOutcome;
use restart_handoff::RestartHandoff;
use standalone::{Limits, RenameFn, StandaloneRequest, Transport};
use target::TargetSource;

use crate::restart::{LaunchContext, NPM_RESOLVE_JS, NpmLaunch, ProbeCommand, probe_command};
use crate::updates::{CachedRelease, RUNNING_VERSION};

/// Test seam for the release list URL.
pub const ENV_RELEASES_URL: &str = "AB_UPGRADE_RELEASES_URL";
/// Test seam for the release download base URL.
pub const ENV_DOWNLOAD_URL: &str = "AB_UPGRADE_DOWNLOAD_URL";

/// `ab upgrade` flags.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UpgradeOptions {
    pub version: Option<Version>,
    pub dry_run: bool,
    pub no_restart: bool,
}

/// Where `ab upgrade` runs.
pub struct UpgradeContext<'a> {
    pub launch: &'a LaunchContext,
    pub main_root: Option<&'a Path>,
    pub worktree_root: Option<&'a Path>,
}

pub type ProbeVersionFn<'a> = &'a dyn Fn(&ProbeCommand, Duration) -> Option<Version>;

/// Every side effect `ab upgrade` has, injectable for tests.
pub struct UpgradeDeps<'a> {
    pub probe: &'a dyn HostProbe,
    pub exec: &'a dyn Exec,
    pub transport: &'a dyn Transport,
    pub env: &'a dyn Fn(&str) -> Option<OsString>,
    pub probe_version: ProbeVersionFn<'a>,
    /// The platform `ab` the npm wrapper resolves (the upgraded binary of a global npm install).
    pub npm_bin: &'a dyn Fn(&NpmLaunch) -> Option<PathBuf>,
    pub fetch_releases: &'a dyn Fn() -> Option<(Vec<CachedRelease>, TargetSource)>,
    pub restart: &'a dyn Fn(Option<&Path>, bool, &str) -> RestartHandoff,
    pub rename: RenameFn<'a>,
    pub download_url: String,
    pub limits: Limits,
    pub os: &'a str,
    pub arch: &'a str,
    /// One-line progress notes (stderr in production).
    pub note: &'a dyn Fn(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    AlreadyCurrent,
    Planned,
    Upgraded,
    PrOpen,
    BranchReady,
    EscalateTier2,
    ManualRequired,
}

impl Outcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::AlreadyCurrent => "already_current",
            Self::Planned => "planned",
            Self::Upgraded => "upgraded",
            Self::PrOpen => "pr_open",
            Self::BranchReady => "branch_ready",
            Self::EscalateTier2 => "escalate_tier2",
            Self::ManualRequired => "manual_required",
        }
    }
}

/// The user-level skill refresh (`ab skills install --user` by the upgraded binary).
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct UserSkills {
    pub refreshed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ok: Option<bool>,
    /// Locally edited files kept as they are.
    pub preserved: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub report: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
}

/// The repo-pinned worktree plan.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct RepoPinnedReport {
    pub worktree: PathBuf,
    pub branch: String,
    pub base_branch: String,
    pub command: String,
    pub new_ab: PathBuf,
    pub tier: u8,
    pub tier_name: String,
    pub auto_merged_skills: Vec<String>,
    pub plan: serde_json::Value,
    pub cleaned_up: bool,
    /// The manual landing commands.
    pub next: Vec<String>,
}

/// `ab upgrade --json`.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct UpgradeReport {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mechanical: Option<crate::board::mechanical_upgrade::MechanicalUpgradePr>,
    pub ok: bool,
    pub outcome: Outcome,
    pub dry_run: bool,
    pub install: InstallMethod,
    pub running_version: String,
    pub installed_version: String,
    pub target_version: Option<String>,
    pub target_source: Option<TargetSource>,
    pub actions: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub manual_command: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub restart: Option<RestartHandoff>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user_skills: Option<UserSkills>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repo_pinned: Option<RepoPinnedReport>,
    pub warnings: Vec<String>,
}

impl UpgradeReport {
    fn finish(mut self, outcome: Outcome) -> Self {
        self.outcome = outcome;
        // Only a real (non-dry) run that could not upgrade is a failure.
        self.ok = !(matches!(
            outcome,
            Outcome::ManualRequired | Outcome::BranchReady | Outcome::EscalateTier2
        ) && !self.dry_run);
        self
    }

    fn manual(mut self, reason: String, command: String) -> Self {
        self.reason = Some(reason);
        self.manual_command = Some(command);
        self.finish(Outcome::ManualRequired)
    }
}

fn beats(a: &Version, b: &Version) -> bool {
    a.cmp_precedence(b) == Ordering::Greater
}

/// The UI owns locked ticket filing. CLI and supervisor escalations wake the Director.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum EscalationRoute {
    Intake,
    MissionControlTicket,
}

/// Runs `ab upgrade`.
pub fn run(
    uctx: &UpgradeContext<'_>,
    opts: &UpgradeOptions,
    deps: &UpgradeDeps<'_>,
) -> Result<UpgradeReport> {
    run_routed(uctx, opts, deps, EscalationRoute::Intake)
}

pub(crate) fn run_routed(
    uctx: &UpgradeContext<'_>,
    opts: &UpgradeOptions,
    deps: &UpgradeDeps<'_>,
    route: EscalationRoute,
) -> Result<UpgradeReport> {
    let env_path = |k: &str| {
        (deps.env)(k)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
    };
    let cargo_home = env_path("CARGO_HOME").or_else(|| env_path("HOME").map(|h| h.join(".cargo")));
    let input = DetectInput {
        exe: uctx.launch.exe.as_deref(),
        npm: uctx.launch.npm.as_ref(),
        main_root: uctx.main_root,
        worktree_root: uctx.worktree_root,
        cargo_home,
        homebrew: HomebrewEnv {
            prefix: env_path("HOMEBREW_PREFIX"),
            cellar: env_path("HOMEBREW_CELLAR"),
            repository: env_path("HOMEBREW_REPOSITORY"),
        },
        os: deps.os,
        arch: deps.arch,
    };
    let method = detect::detect(&input, deps.probe);

    let running = Version::parse(RUNNING_VERSION)?;
    let probe_cmd = probe_command(uctx.launch);
    let probe_installed = || {
        probe_cmd
            .as_ref()
            .and_then(|c| (deps.probe_version)(c, Duration::from_secs(10)))
    };
    let installed = probe_installed().unwrap_or_else(|| running.clone());

    let mut report = UpgradeReport {
        ok: true,
        outcome: Outcome::Planned,
        dry_run: opts.dry_run,
        install: method.clone(),
        running_version: running.to_string(),
        installed_version: installed.to_string(),
        target_version: None,
        target_source: None,
        actions: Vec::new(),
        manual_command: None,
        reason: None,
        restart: None,
        user_skills: None,
        repo_pinned: None,
        mechanical: None,
        warnings: Vec::new(),
    };

    let choice = match target::resolve_target(&installed, opts.version.as_ref(), || {
        (deps.fetch_releases)()
    }) {
        Ok(c) => Some(c),
        Err(e) if matches!(method, InstallMethod::Manual { .. }) => {
            report.warnings.push(format!("{e:#}"));
            None
        }
        Err(e) => return Err(e),
    };
    if let Some(c) = &choice {
        report.target_version = Some(c.target.to_string());
        report.target_source = Some(c.source);
        // A previous install can have succeeded just before the process died
        // recording its sync. Reconcile that row even when the binary is current.
        let reconcile_pin = !opts.dry_run
            && c.target == installed
            && matches!(method, InstallMethod::RepoPinnedNpm(_))
            && uctx
                .main_root
                .is_some_and(|r| crate::config::board_db_path(r).exists());
        if c.already_current && !reconcile_pin {
            return Ok(report.finish(Outcome::AlreadyCurrent));
        }
    }
    let shown_version = choice
        .as_ref()
        .map_or_else(|| VERSION_PLACEHOLDER.to_string(), |c| c.target.to_string());
    let Some(target) = choice.map(|c| c.target) else {
        if let InstallMethod::Manual {
            reason,
            command_hint,
            ..
        } = method
        {
            return Ok(report.manual(reason, command_hint));
        }
        unreachable!("only a manual install tolerates an unknown target");
    };

    match method {
        InstallMethod::Manual {
            reason,
            command_hint,
            ..
        } => Ok(report.manual(
            reason,
            command_hint.replace(VERSION_PLACEHOLDER, &shown_version),
        )),
        InstallMethod::RepoPinnedNpm(pinned) => {
            repo_pinned_flow(uctx, opts, deps, &pinned, &target, report, route)
        }
        InstallMethod::GlobalNpm {
            pm,
            ref anchor,
            ref pm_program,
        } => {
            let (_, args) = npm::global_install_args(pm, &target.to_string());
            let command = npm::display(pm_program, &args);
            if opts.dry_run {
                report.actions.push(command);
                return Ok(report.finish(Outcome::Planned));
            }
            let Some(_lock) = take_lock(deps, &target, &probe_installed, &mut report)? else {
                return Ok(report.finish(Outcome::AlreadyCurrent));
            };
            let done = npm::upgrade_global(
                deps.exec,
                deps.probe_version,
                pm,
                pm_program,
                uctx.launch.npm.as_ref(),
                anchor,
                &target,
            )?;
            report.actions.push(done);
            report.installed_version = target.to_string();
            let new_ab = uctx.launch.npm.as_ref().and_then(|n| (deps.npm_bin)(n));
            Ok(after_upgrade(uctx, opts, deps, &target, new_ab, report))
        }
        InstallMethod::Homebrew { ref exe, .. } => {
            if opts.dry_run {
                if let Some(HomebrewOutcome::Manual { reason, command }) =
                    homebrew::precheck(None, &target)?
                {
                    return Ok(report.manual(reason, command));
                }
                report.actions.push("brew upgrade autobuild".to_string());
                return Ok(report.finish(Outcome::Planned));
            }
            let Some(_lock) = take_lock(deps, &target, &probe_installed, &mut report)? else {
                return Ok(report.finish(Outcome::AlreadyCurrent));
            };
            match homebrew::upgrade_homebrew(deps.exec, deps.probe_version, exe, &target)? {
                HomebrewOutcome::Manual { reason, command } => Ok(report.manual(reason, command)),
                HomebrewOutcome::Upgraded { command } => {
                    report.actions.push(command);
                    report.installed_version = target.to_string();
                    let exe = exe.clone();
                    Ok(after_upgrade(uctx, opts, deps, &target, Some(exe), report))
                }
            }
        }
        InstallMethod::Standalone {
            ref exe,
            ref install_dir,
            target: ref triple,
        } => {
            let v = target.to_string();
            let tarball = detect::tarball_url(&deps.download_url, &v, triple);
            let sums = detect::sums_url(&deps.download_url, &v);
            if opts.dry_run {
                report.actions = vec![
                    format!("download {tarball}"),
                    format!("verify its SHA-256 against {sums}"),
                    format!(
                        "install ab, {} into {}",
                        detect::COMPANIONS.join(", "),
                        install_dir.display()
                    ),
                ];
                return Ok(report.finish(Outcome::Planned));
            }
            let Some(_lock) = take_lock(deps, &target, &probe_installed, &mut report)? else {
                return Ok(report.finish(Outcome::AlreadyCurrent));
            };
            let verify = |p: &Path| {
                (deps.probe_version)(
                    &ProbeCommand::Native {
                        exe: p.to_path_buf(),
                    },
                    Duration::from_secs(10),
                )
            };
            let done = standalone::upgrade_standalone(
                deps.transport,
                &StandaloneRequest {
                    base_url: &deps.download_url,
                    version: &target,
                    target: triple,
                    install_dir,
                    limits: deps.limits,
                },
                &verify,
                deps.rename,
            )?;
            report.actions = vec![
                format!("downloaded {}", done.tarball_url),
                format!("verified its SHA-256 against {}", done.sums_url),
                format!(
                    "installed ab, {} into {}",
                    detect::COMPANIONS.join(", "),
                    install_dir.display()
                ),
            ];
            report.warnings.extend(done.warnings);
            report.installed_version = target.to_string();
            let exe = exe.clone();
            Ok(after_upgrade(uctx, opts, deps, &target, Some(exe), report))
        }
    }
}

/// Takes the cross-repository lock (fail closed without a lock path) and re-probes. `None`:
/// another repository already reached the target.
fn take_lock(
    deps: &UpgradeDeps<'_>,
    target: &Version,
    probe_installed: &dyn Fn() -> Option<Version>,
    report: &mut UpgradeReport,
) -> Result<Option<crate::worktree_lock::WorktreeLock>> {
    let path = lock::binary_upgrade_lock_path(deps.env).ok_or_else(lock::no_lock_path_error)?;
    let held = lock::acquire(&path, lock::LOCK_WAIT, &mut |n| (deps.note)(n))?;
    if let Some(now) = probe_installed()
        && !beats(target, &now)
    {
        report.installed_version = now.to_string();
        report
            .warnings
            .push(format!("another upgrade already installed {now}"));
        return Ok(None);
    }
    Ok(Some(held))
}

/// Restart handoff and user-level skill refresh after an in-place upgrade.
fn after_upgrade(
    uctx: &UpgradeContext<'_>,
    opts: &UpgradeOptions,
    deps: &UpgradeDeps<'_>,
    target: &Version,
    new_ab: Option<PathBuf>,
    mut report: UpgradeReport,
) -> UpgradeReport {
    let restart = (deps.restart)(uctx.main_root, opts.no_restart, &target.to_string());
    if let Some(w) = &restart.warning {
        report.warnings.push(format!("restart: {w}"));
    }
    report.restart = Some(restart);
    let skills = refresh_user_skills(deps, new_ab.as_deref());
    if let Some(w) = &skills.warning {
        report.warnings.push(format!("user skills: {w}"));
    }
    report.user_skills = Some(skills);
    report.finish(Outcome::Upgraded)
}

/// Refreshes unmodified `ab skills install --user` files with the upgraded binary, only when
/// they are already installed (never uninvited, never `--force`).
pub fn refresh_user_skills(deps: &UpgradeDeps<'_>, new_ab: Option<&Path>) -> UserSkills {
    let Ok(home) = crate::external_skills::home_dir((deps.env)("HOME")) else {
        return UserSkills::default();
    };
    if !crate::external_skills::user::is_installed(&home) {
        return UserSkills::default();
    }
    let warn = |w: String| UserSkills {
        warning: Some(w),
        ..UserSkills::default()
    };
    let Some(new_ab) = new_ab else {
        return warn(
            "could not resolve the upgraded `ab`; run `ab skills install --user` yourself".into(),
        );
    };
    let spec = CommandSpec::new(new_ab, &["--json", "skills", "install", "--user"]);
    let shown = spec.display();
    let (status, out) = match deps.exec.output(&spec) {
        Ok(r) => r,
        Err(e) => return warn(format!("`{shown}` failed: {e:#}")),
    };
    if !matches!(status.code, Some(0 | 1)) {
        return warn(format!("`{shown}` failed ({status})"));
    }
    let Ok(report) = serde_json::from_slice::<serde_json::Value>(&out) else {
        return warn(format!("`{shown}` ({status}) did not print a JSON report"));
    };
    let preserved = report
        .get("files")
        .and_then(|f| f.as_array())
        .map(|files| {
            files
                .iter()
                .filter(|f| f.get("outcome").and_then(|o| o.as_str()) == Some("preserved"))
                .filter_map(|f| {
                    Some(format!(
                        "~/.agents/skills/{}/{}",
                        f.get("skill")?.as_str()?,
                        f.get("file")?.as_str()?
                    ))
                })
                .collect()
        })
        .unwrap_or_default();
    UserSkills {
        refreshed: true,
        ok: report.get("ok").and_then(|v| v.as_bool()),
        preserved,
        report: Some(report),
        warning: None,
    }
}

fn repo_pinned_flow(
    uctx: &UpgradeContext<'_>,
    opts: &UpgradeOptions,
    deps: &UpgradeDeps<'_>,
    pinned: &detect::RepoPinnedNpm,
    target: &Version,
    mut report: UpgradeReport,
    route: EscalationRoute,
) -> Result<UpgradeReport> {
    let v = target.to_string();
    let args = npm::repo_add_args(pinned.pm, pinned.dep_section, pinned.exact, &v);
    let command = npm::display(pinned.pm.program(), &args);
    let base_branch = uctx.main_root.and_then(|root| {
        crate::config::resolve_layout(root)
            .layout()
            .ok()
            .and_then(|l| l.load().ok())
            .map(|c| c.base_branch)
    });
    let branch = repo_pinned::upgrade_branch(target);
    if opts.dry_run {
        report.actions = vec![
            format!(
                "create a temporary worktree on {branch} off {}",
                base_branch.as_deref().unwrap_or("the base branch")
            ),
            format!(
                "run `{command}` in {}",
                display_rel(&pinned.package_dir_rel)
            ),
            "verify node_modules/.bin/ab --version, then run its `ab skills upgrade --plan --json`"
                .to_string(),
        ];
        return Ok(report.finish(Outcome::Planned));
    }
    let main_root = uctx
        .main_root
        .ok_or_else(|| anyhow!("a repo-pinned upgrade needs the repository's main checkout"))?;
    let lock =
        landing::lock(main_root, lock::LOCK_WAIT)?.context("repository upgrade lock busy")?;
    let layout = crate::config::resolve_layout(main_root).layout()?;
    let config = layout.load()?;
    let base_branch = config.base_branch.clone();
    let shared = layout.kind() == crate::config::LayoutKind::Shared;
    let db = crate::config::board_db_path(main_root);
    let mut board = if db.try_exists()? {
        anyhow::ensure!(
            db.symlink_metadata()?.is_file()
                && db.canonicalize()?.starts_with(main_root.canonicalize()?),
            "unsafe Board path"
        );
        Some(crate::board::Board::open_and_init(&db)?)
    } else {
        anyhow::ensure!(!db.is_symlink(), "unsafe Board path");
        report.warnings.push("No Board. Durable tracking, notifications and automatic PR landing unavailable. Review and merge any PR manually, then install dependencies and restart.".into());
        None
    };
    let mut ctx = landing::Landing {
        route,
        escalation_reason: None,
        shared,
        root: main_root,
        config: &config,
        board: board.as_mut(),
        holder: None,
        stop: Default::default(),
        lock: &lock,
    };
    if let Some(b) = ctx.board.as_deref()
        && let Some(mut row) = b
            .pending_upgrades()?
            .into_iter()
            .find(|r| r.branch == branch)
    {
        let mut outcome = match row.status.as_str() {
            "opening" => ctx.resume(&mut row)?,
            "open" => Outcome::PrOpen,
            "merged" => Outcome::Upgraded,
            other => anyhow::bail!("unexpected pending upgrade state {other}"),
        };
        if outcome == Outcome::Upgraded {
            let sync = ctx.sync(&mut row);
            if row.sync_status.as_deref() == Some("done") && sync.is_ok() {
                report.restart = Some((deps.restart)(Some(main_root), opts.no_restart, &v));
            } else {
                let why = sync
                    .err()
                    .map(|e| format!("{e:#}"))
                    .unwrap_or_else(|| "dependencies are not synced".into());
                report.reason = Some(format!(
                    "Merged {} but {why}. Update a clean {} checkout to {} and run {} install in {}, then restart Autobuild.",
                    row.head_sha,
                    row.target_branch,
                    v,
                    row.pm.as_deref().unwrap_or("package manager"),
                    main_root
                        .join(row.package_dir_rel.as_deref().unwrap_or(Path::new("")))
                        .display()
                ));
                outcome = Outcome::ManualRequired;
            }
        }
        report.actions.push(format!(
            "{} {} {}",
            row.branch,
            row.head_sha,
            row.pr_url.as_deref().unwrap_or("")
        ));
        report.reason = report.reason.or(ctx.escalation_reason);
        report.mechanical = Some(row);
        return Ok(report.finish(outcome));
    }
    if report.installed_version == v {
        return Ok(report.finish(Outcome::AlreadyCurrent));
    }
    let base_sha = ctx.git(
        main_root,
        &["rev-parse", &format!("refs/heads/{base_branch}")],
    )?;
    let state_home = crate::config::state_home_from(deps.env).ok_or_else(|| {
        anyhow!("cannot place the upgrade worktree: set XDG_STATE_HOME to an absolute directory (or HOME)")
    })?;
    let worktrees_root = crate::config::isolated_worktrees_root(main_root, &state_home);
    let prepared = repo_pinned::prepare(
        &repo_pinned::PrepareRequest {
            main_root,
            base_branch: &base_branch,
            pinned,
            version: target,
            worktrees_root: &worktrees_root,
        },
        deps.exec,
        deps.probe_version,
    )?;
    report.actions = vec![
        format!(
            "created {} on {} off {base_branch}",
            prepared.worktree.display(),
            prepared.branch
        ),
        format!("ran `{}`", prepared.command),
        format!(
            "ran `{} skills upgrade --plan --json`: tier {} ({})",
            prepared.new_ab.display(),
            prepared.summary.tier,
            prepared.summary.tier_name
        ),
    ];
    let package_dir = main_root.join(&pinned.package_dir_rel);
    let mut rp = RepoPinnedReport {
        worktree: prepared.worktree.clone(),
        branch: prepared.branch.clone(),
        base_branch,
        command: prepared.command.clone(),
        new_ab: prepared.new_ab.clone(),
        tier: prepared.summary.tier,
        tier_name: prepared.summary.tier_name.clone(),
        auto_merged_skills: prepared.summary.auto_merged_skills.clone(),
        plan: prepared.plan.clone(),
        cleaned_up: false,
        next: vec![
            format!("cd {}", package_dir.display()),
            command,
            "ab skills upgrade".to_string(),
            "ab skills upgrade --check".to_string(),
        ],
    };
    use crate::board::mechanical_upgrade::MechanicalUpgradePr;
    let mut p = MechanicalUpgradePr {
        branch,
        base_sha,
        version: v.clone(),
        target_branch: config.base_branch.clone(),
        kind: "binary_and_skills".into(),
        status: "opening".into(),
        pm: Some(pinned.pm.program().into()),
        package_dir_rel: Some(pinned.package_dir_rel.clone()),
        ..Default::default()
    };
    if !shared {
        rp.auto_merged_skills.clear();
        rp.next.truncate(2);
    }
    let result = (|| -> Result<()> {
        if shared {
            p.fingerprint = prepared
                .summary
                .fingerprint
                .clone()
                .filter(|s| s.len() == 32 && s.bytes().all(|b| b.is_ascii_hexdigit()))
                .context("unverified skill distribution")?;
            p.auto_merged_skills = prepared.summary.auto_merged_skills.clone();
            anyhow::ensure!(
                prepared.plan["ok"] == true
                    && prepared.plan["layout"] == "shared"
                    && prepared.summary.tier <= 1,
                "shared skills require agent review"
            );
            if prepared.summary.tier == 1 {
                let status = deps.exec.run(
                    &CommandSpec::new(&prepared.new_ab, &["skills", "upgrade"])
                        .cwd(&prepared.worktree),
                )?;
                anyhow::ensure!(status.success(), "skills upgrade failed");
            }
            let status = deps.exec.run(
                &CommandSpec::new(&prepared.new_ab, &["skills", "upgrade", "--check"])
                    .cwd(&prepared.worktree),
            )?;
            anyhow::ensure!(status.success(), "skill check failed");
        }
        anyhow::ensure!(
            landing::target_manifest(&prepared.worktree.join(&pinned.package_dir_rel), &v)?,
            "package manifest did not reach target"
        );
        ctx.commit(&mut p, &prepared.worktree, &prepared.plan)
    })();
    let cleanup = if p.head_sha.is_empty() {
        prepared.cleanup()
    } else {
        prepared.keep_branch()
    };
    match cleanup {
        Ok(()) => rp.cleaned_up = true,
        Err(e) => report
            .warnings
            .push(format!("could not remove the upgrade worktree: {e:#}")),
    }
    let mut outcome = match result.and_then(|_| ctx.land(&mut p)) {
        Ok(o) => o,
        Err(e) if p.id == 0 && e.is::<landing::Deferred>() => {
            ctx.cleanup_git(&[
                "update-ref",
                "-d",
                &format!("refs/heads/{}", p.branch),
                &p.head_sha,
            ])?;
            report.reason = Some(format!("{e:#}. Retry ab upgrade."));
            rp.next = vec![format!("ab upgrade --version {v}")];
            Outcome::ManualRequired
        }
        Err(e) if p.id == 0 => {
            if route == EscalationRoute::Intake {
                ctx.record(&p, Some(landing::escalation(&p, &e.to_string(), shared)))?;
            }
            report.reason = Some(format!("{e:#}"));
            Outcome::EscalateTier2
        }
        Err(e) => {
            report.reason = Some(format!("Publication pending recovery: {e:#}"));
            Outcome::BranchReady
        }
    };
    if !p.head_sha.is_empty() {
        report.actions.push(format!(
            "{} {} {}",
            p.branch,
            p.head_sha,
            p.pr_url.as_deref().unwrap_or("")
        ));
    }
    let pm = pinned.pm.program();
    if outcome == Outcome::Upgraded && !config.forge.is_enabled() {
        let sync = (|| -> Result<()> {
            let status = deps.exec.run(
                &CommandSpec::new(pm, &["install"])
                    .cwd(&package_dir)
                    .timeout(exec::PM_TIMEOUT),
            )?;
            anyhow::ensure!(status.success(), "{pm} install failed");
            let exe = repo_pinned::find_new_ab(&package_dir, main_root)
                .context("missing installed ab")?;
            anyhow::ensure!(
                (deps.probe_version)(&ProbeCommand::Native { exe }, Duration::from_secs(30))
                    .as_ref()
                    == Some(target),
                "installed version mismatch"
            );
            Ok(())
        })();
        if let Err(e) = sync {
            report.reason = Some(format!(
                "Landed {} but {e:#}. Retry {pm} install in {}",
                p.head_sha,
                package_dir.display()
            ));
            outcome = Outcome::ManualRequired;
        } else {
            report.restart = Some((deps.restart)(Some(main_root), opts.no_restart, &v));
        }
        if let Err(e) = ctx.git(
            main_root,
            &[
                "update-ref",
                "-d",
                &format!("refs/heads/{}", p.branch),
                &p.head_sha,
            ],
        ) {
            report.warnings.push(e.to_string())
        }
    }
    rp.next = match outcome {
        Outcome::BranchReady if !config.forge.is_enabled() => vec![
            format!(
                "On clean {} run git merge --ff-only {}",
                p.target_branch, p.head_sha
            ),
            format!("cd {} && {pm} install", package_dir.display()),
        ],
        Outcome::BranchReady => {
            vec!["Check the remote branch and retry ab upgrade or start ab up for recovery.".into()]
        }
        Outcome::EscalateTier2 => rp.next,
        Outcome::ManualRequired if p.status != "landed" => rp.next,
        Outcome::PrOpen => vec![format!(
            "Follow {} and sync the checkout after merge.",
            p.pr_url.as_deref().unwrap_or("")
        )],
        _ => vec![],
    };
    report.reason = report.reason.or(ctx.escalation_reason);
    report.repo_pinned = Some(rp);
    report.mechanical = Some(p);
    Ok(report.finish(outcome))
}

fn display_rel(rel: &Path) -> String {
    if rel.as_os_str().is_empty() {
        "the repository root".to_string()
    } else {
        rel.display().to_string()
    }
}

// ---- Text output ------------------------------------------------------------------------------

fn install_line(m: &InstallMethod) -> String {
    match m {
        InstallMethod::RepoPinnedNpm(p) => format!(
            "repo-pinned {} ({} in {})",
            p.pm.program(),
            p.dep_section.key(),
            p.package_json.display()
        ),
        InstallMethod::GlobalNpm { pm, anchor, .. } => {
            format!("global {} ({})", pm.program(), anchor.display())
        }
        InstallMethod::Homebrew { resolved, .. } => format!("Homebrew ({})", resolved.display()),
        InstallMethod::Standalone { install_dir, .. } => {
            format!("standalone release binary ({})", install_dir.display())
        }
        InstallMethod::Manual { exe, .. } => match exe {
            Some(e) => format!("manual ({})", e.display()),
            None => "manual".to_string(),
        },
    }
}

/// Human output.
pub fn render_text(r: &UpgradeReport) -> String {
    let mut out = String::new();
    let headline = match r.outcome {
        Outcome::AlreadyCurrent => "already current".to_string(),
        Outcome::Planned => "dry run: nothing was changed".to_string(),
        Outcome::Upgraded => format!("upgraded to {}", r.target_version.as_deref().unwrap_or("?")),
        Outcome::PrOpen | Outcome::BranchReady | Outcome::EscalateTier2 => {
            r.outcome.as_str().into()
        }
        Outcome::ManualRequired => "manual upgrade required".to_string(),
    };
    let _ = writeln!(out, "ab upgrade: {headline}");
    let _ = writeln!(out, "install: {}", install_line(&r.install));
    let _ = write!(
        out,
        "running {}, installed {}",
        r.running_version, r.installed_version
    );
    if let Some(t) = &r.target_version {
        let source = match r.target_source {
            Some(TargetSource::Flag) => "--version",
            Some(TargetSource::ReleaseCheck) => "latest release",
            Some(TargetSource::ReleaseCache) => "cached release list",
            None => "?",
        };
        let _ = write!(out, ", target {t} ({source})");
    }
    out.push('\n');
    if !r.actions.is_empty() {
        let _ = writeln!(out, "{}", if r.dry_run { "would:" } else { "actions:" });
        for a in &r.actions {
            let _ = writeln!(out, "  - {a}");
        }
    }
    if let Some(reason) = &r.reason {
        let _ = writeln!(out, "reason: {reason}");
    }
    if let Some(cmd) = &r.manual_command {
        let _ = writeln!(out, "run: {cmd}");
    }
    if let Some(rp) = &r.repo_pinned {
        let _ = writeln!(out, "skills plan: tier {} ({})", rp.tier, rp.tier_name);
        if !rp.auto_merged_skills.is_empty() {
            let _ = writeln!(
                out,
                "auto-merged skills: {}",
                rp.auto_merged_skills.join(", ")
            );
        }
        if !rp.next.is_empty() {
            let _ = writeln!(out, "Next steps:");
        }
        for c in &rp.next {
            let _ = writeln!(out, "  {c}");
        }
    }
    if let Some(rs) = &r.restart {
        let status = match rs.status {
            restart_handoff::RestartStatus::Skipped => "skipped (--no-restart)",
            restart_handoff::RestartStatus::NotSupervised => "no `ab up` supervisor running",
            restart_handoff::RestartStatus::Ready => "ready",
            restart_handoff::RestartStatus::Requested => "requested (when idle)",
        };
        let _ = write!(out, "restart: {status}");
        if let Some(n) = &rs.note {
            let _ = write!(out, " ({n})");
        }
        out.push('\n');
    }
    if let Some(us) = &r.user_skills
        && us.refreshed
    {
        let _ = writeln!(out, "user-level skills refreshed (~/.agents/skills)");
        for p in &us.preserved {
            let _ = writeln!(out, "  kept your local edits: {p}");
        }
    }
    for w in &r.warnings {
        let _ = writeln!(out, "warning: {w}");
    }
    out
}

// ---- Production wiring ------------------------------------------------------------------------

/// The platform `ab` the wrapper resolves from `npm.anchor` (`node -e <resolver>`).
fn real_npm_bin(npm: &NpmLaunch) -> Option<PathBuf> {
    let stop = crate::hooks::StopToken::new();
    let out = crate::restart::probe::run_bounded(
        &npm.node,
        &[
            OsStr::new("-e"),
            OsStr::new(NPM_RESOLVE_JS),
            npm.anchor.as_os_str(),
            OsStr::new(&npm.pkg),
        ],
        Instant::now() + Duration::from_secs(30),
        &stop,
    )?;
    let v: serde_json::Value = serde_json::from_slice(&out).ok()?;
    Some(PathBuf::from(v.get("bin")?.as_str()?))
}

/// `ab upgrade` from the CLI, over the real host.
pub fn run_from_cli(cwd: &Path, opts: &UpgradeOptions) -> Result<UpgradeReport> {
    let launch = LaunchContext::capture();
    let main_root = crate::git::resolve_main_repo_root(cwd).ok();
    let worktree_root = crate::git::worktree_toplevel(cwd).ok();
    run_real(
        &UpgradeContext {
            launch: &launch,
            main_root: main_root.as_deref(),
            worktree_root: worktree_root.as_deref(),
        },
        opts,
        EscalationRoute::Intake,
    )
}

pub(crate) fn run_real(
    ctx: &UpgradeContext<'_>,
    opts: &UpgradeOptions,
    route: EscalationRoute,
) -> Result<UpgradeReport> {
    let quiet = route == EscalationRoute::MissionControlTicket;
    let env = |k: &str| std::env::var_os(k);
    let get = |k: &str| {
        std::env::var(k)
            .ok()
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
    };
    let releases_url = get(ENV_RELEASES_URL).unwrap_or_else(|| crate::updates::RELEASES_URL.into());
    let download_url =
        get(ENV_DOWNLOAD_URL).unwrap_or_else(|| detect::DEFAULT_DOWNLOAD_URL.to_string());
    let probe_version = |cmd: &ProbeCommand, timeout: Duration| {
        crate::restart::probe::probe_once(cmd, timeout, &crate::hooks::StopToken::new())
    };
    let fetch = || target::fetch_releases(&releases_url);
    let restart = |root: Option<&Path>, no_restart: bool, v: &str| {
        restart_handoff::handoff(root, no_restart, v, &env)
    };
    let rename = |a: &Path, b: &Path| std::fs::rename(a, b);
    let note = |n: String| {
        if !quiet {
            eprintln!("{n}");
        }
    };
    let transport = standalone::HttpTransport::default();
    let deps = UpgradeDeps {
        probe: &detect::RealProbe,
        exec: if quiet {
            &exec::QuietExec
        } else {
            &exec::RealExec
        },
        transport: &transport,
        env: &env,
        probe_version: &probe_version,
        npm_bin: &real_npm_bin,
        fetch_releases: &fetch,
        restart: &restart,
        rename: &rename,
        download_url,
        limits: Limits::default(),
        os: std::env::consts::OS,
        arch: std::env::consts::ARCH,
        note: &note,
    };
    run_routed(ctx, opts, &deps, route)
}
