//! Durable self-restart for `ab up` ([ADR 021] §4, runtime.md §1 item 7): launch capture, the
//! on-disk version probe command, the restart loop guard and the in-place re-exec.
//!
//! [ADR 021]: ../../docs/decisions/021-update-alerts-and-restart.md

pub mod foreground;
pub mod probe;

use std::ffi::{OsStr, OsString};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Exit code `ab up` uses to ask the npm wrapper (`ab.js`) for a respawn.
pub const AB_EXIT_RESTART: i32 = 75;

/// Set by `ab.js` in the child environment: the wrapper handles exit [`AB_EXIT_RESTART`].
pub const ENV_NPM_WRAPPER: &str = "AB_NPM_WRAPPER";
/// The wrapper's `node` (`process.execPath`).
pub const ENV_NPM_WRAPPER_NODE: &str = "AB_NPM_WRAPPER_NODE";
/// The wrapper's install anchor (where `@defrex/autobuild` is re-resolved from).
pub const ENV_NPM_WRAPPER_ANCHOR: &str = "AB_NPM_WRAPPER_ANCHOR";
/// The platform package name (`@defrex/autobuild-<platform>`).
pub const ENV_NPM_WRAPPER_PKG: &str = "AB_NPM_WRAPPER_PKG";
/// Consecutive rapid restarts so far (loop guard).
pub const ENV_RESTART_COUNT: &str = "AB_RESTART_COUNT";

/// Launch-only variables that must never leak into agent turns.
pub const LAUNCH_ENV_VARS: &[&str] = &[
    ENV_NPM_WRAPPER,
    ENV_NPM_WRAPPER_NODE,
    ENV_NPM_WRAPPER_ANCHOR,
    ENV_NPM_WRAPPER_PKG,
    ENV_RESTART_COUNT,
    RECORD,
];

/// The npm resolver, run as `node -e <src> <anchor> <pkg>`. It resolves the wrapper package fresh
/// from the install anchor, then the platform package from that wrapper's real directory, and
/// prints `{"entry":…,"bin":…}`. `npm/autobuild/bin/ab.js` embeds it verbatim.
pub const NPM_RESOLVE_JS: &str = include_str!("npm_resolve.js");

/// A restart within this much uptime counts as rapid.
pub const RAPID_RESTART_WINDOW: Duration = Duration::from_secs(30);
/// Rapid restarts allowed in a row before the loop guard stops.
pub const MAX_RAPID_RESTARTS: u32 = 3;

/// How `ab.js` launched this process (all three wrapper variables set).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NpmLaunch {
    pub node: PathBuf,
    pub anchor: PathBuf,
    pub pkg: String,
}

/// Everything a restart needs, captured before any upgrade can replace the binary.
#[derive(Debug, Clone)]
pub struct LaunchContext {
    binding: Option<RestartBinding>,
    pub argv: Vec<OsString>,
    pub cwd: PathBuf,
    /// `argv[0]` resolved lexically (never `/proc/self/exe`).
    pub exe: Option<PathBuf>,
    pub npm: Option<NpmLaunch>,
    /// `AB_NPM_WRAPPER=1`: restart by exiting [`AB_EXIT_RESTART`].
    pub npm_wrapper: bool,
    /// Inherited `AB_RESTART_COUNT` (0 when unset or invalid).
    pub restart_count: u32,
    pub started: Instant,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct RestartBinding {
    identity: crate::context::Identity,
    primary: Option<PathBuf>,
}
impl RestartBinding {
    pub(crate) fn check(&self, identity: &crate::context::Identity) -> anyhow::Result<()> {
        anyhow::ensure!(
            *self == Self::capture(identity)? && !identity.id.is_empty(),
            "Board identity or bindings changed during restart"
        );
        Ok(())
    }

    fn capture(identity: &crate::context::Identity) -> anyhow::Result<Self> {
        let primary = identity
            .legacy
            .as_ref()
            .map(|root| {
                crate::config::resolve_layout(root)
                    .layout()
                    .map(|l| l.primary_path())
            })
            .transpose()?;
        Ok(Self {
            identity: identity.clone(),
            primary,
        })
    }
}
impl LaunchContext {
    pub fn bind(&mut self, identity: &crate::context::Identity) -> anyhow::Result<()> {
        self.binding = Some(RestartBinding::capture(identity)?);
        Ok(())
    }
    /// Captures this process's launch (call first thing in `ab up`).
    pub fn capture() -> Self {
        let argv: Vec<OsString> = std::env::args_os().collect();
        let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/"));
        let path = std::env::var_os("PATH");
        Self::from_parts(argv, cwd, path.as_deref(), &|k| std::env::var_os(k))
    }

    /// [`Self::capture`] over explicit inputs (tests).
    pub fn from_parts(
        argv: Vec<OsString>,
        cwd: PathBuf,
        path: Option<&OsStr>,
        env: &dyn Fn(&str) -> Option<OsString>,
    ) -> Self {
        let non_empty = |k: &str| env(k).filter(|v| !v.is_empty());
        let exe = argv.first().and_then(|a0| resolve_exe(a0, &cwd, path));
        let npm = match (
            non_empty(ENV_NPM_WRAPPER_NODE),
            non_empty(ENV_NPM_WRAPPER_ANCHOR),
            non_empty(ENV_NPM_WRAPPER_PKG),
        ) {
            (Some(node), Some(anchor), Some(pkg)) => Some(NpmLaunch {
                node: PathBuf::from(node),
                anchor: PathBuf::from(anchor),
                pkg: pkg.to_string_lossy().into_owned(),
            }),
            _ => None,
        };
        Self {
            binding: None,
            npm_wrapper: non_empty(ENV_NPM_WRAPPER).is_some_and(|v| v == "1"),
            restart_count: non_empty(ENV_RESTART_COUNT)
                .and_then(|v| v.to_str().and_then(|s| s.parse().ok()))
                .unwrap_or(0),
            argv,
            cwd,
            exe,
            npm,
            started: Instant::now(),
        }
    }
}

#[cfg(unix)]
fn is_executable_file(p: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn is_executable_file(p: &Path) -> bool {
    p.is_file()
}

/// Resolves `argv[0]` without following symlinks: a path with `/` is made absolute against `cwd`
/// lexically; a bare name takes the first executable regular file on `path` (relative entries
/// against `cwd`). A Homebrew or `.bin` symlink therefore keeps pointing at whatever is installed
/// next, and Linux's `/proc/self/exe (deleted)` never appears.
pub fn resolve_exe(argv0: &OsStr, cwd: &Path, path: Option<&OsStr>) -> Option<PathBuf> {
    if argv0.is_empty() {
        return None;
    }
    let a0 = Path::new(argv0);
    if argv0.as_encoded_bytes().contains(&b'/') {
        return Some(if a0.is_absolute() {
            a0.to_path_buf()
        } else {
            cwd.join(a0)
        });
    }
    for dir in std::env::split_paths(path?) {
        let dir = if dir.as_os_str().is_empty() {
            cwd.to_path_buf()
        } else if dir.is_absolute() {
            dir
        } else {
            cwd.join(dir)
        };
        let candidate = dir.join(a0);
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
    }
    None
}

/// How the on-disk version is probed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProbeCommand {
    /// `<exe> --version`.
    Native { exe: PathBuf },
    /// `node -e <NPM_RESOLVE_JS> <anchor> <pkg>`, then `<bin> --version`, in one budget.
    Npm {
        node: PathBuf,
        anchor: PathBuf,
        pkg: String,
    },
}

/// The probe for this launch: the npm resolver when `ab.js` passed its anchor, otherwise the
/// captured executable. An older `ab.js` sets no anchor, so `ab up` probes its own launch path;
/// under a pnpm layout that only ever reports the old version (never a false "ready").
pub fn probe_command(ctx: &LaunchContext) -> Option<ProbeCommand> {
    if let Some(npm) = &ctx.npm {
        return Some(ProbeCommand::Npm {
            node: npm.node.clone(),
            anchor: npm.anchor.clone(),
            pkg: npm.pkg.clone(),
        });
    }
    ctx.exe
        .as_ref()
        .map(|exe| ProbeCommand::Native { exe: exe.clone() })
}

/// Loop guard: the next `AB_RESTART_COUNT`, or a diagnostic when this would be the
/// [`MAX_RAPID_RESTARTS`]+1-th restart in a row each within [`RAPID_RESTART_WINDOW`] of start.
/// A healthy run (uptime at or past the window) resets the count.
pub fn next_restart_count(inherited: u32, uptime: Duration) -> Result<u32, String> {
    let rapid = uptime < RAPID_RESTART_WINDOW;
    if rapid && inherited >= MAX_RAPID_RESTARTS {
        return Err(format!(
            "[ab up] restart loop detected: {inherited} restarts in a row, each within {}s of starting; not restarting again. Fix the problem and run `ab up` again.",
            RAPID_RESTART_WINDOW.as_secs()
        ));
    }
    Ok(if rapid { inherited } else { 0 } + 1)
}

/// What [`restart_process`] decides, before any process-level side effect.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RestartPlan {
    /// The loop guard refused.
    Refuse(String),
    /// Exit [`AB_EXIT_RESTART`] for the npm wrapper.
    ExitForWrapper,
    /// `exec` the captured executable with this `AB_RESTART_COUNT`.
    Exec { exe: PathBuf, count: u32 },
    /// Nothing to re-exec.
    Manual,
}

pub fn plan_restart(ctx: &LaunchContext, uptime: Duration) -> RestartPlan {
    let count = match next_restart_count(ctx.restart_count, uptime) {
        Ok(n) => n,
        Err(msg) => return RestartPlan::Refuse(msg),
    };
    if ctx.npm_wrapper {
        return RestartPlan::ExitForWrapper;
    }
    if cfg!(unix)
        && let Some(exe) = &ctx.exe
    {
        return RestartPlan::Exec {
            exe: exe.clone(),
            count,
        };
    }
    RestartPlan::Manual
}

/// Replaces this process with a fresh `ab up` (same argv and cwd), or exits for the npm
/// wrapper. Call only after the supervisor drained and released its lease, with the terminal
/// restored. Never returns.
pub fn restart_process(ctx: &LaunchContext) -> ! {
    let _ = std::io::stdout().flush();
    let _ = std::io::stderr().flush();
    match plan_restart(ctx, ctx.started.elapsed()) {
        RestartPlan::Refuse(msg) => {
            eprintln!("{msg}");
            std::process::exit(1);
        }
        RestartPlan::ExitForWrapper => {
            if let Some(path) = std::env::var_os(RECORD) {
                if let Err(e) = write_record(ctx, Path::new(&path)) {
                    eprintln!("restart record failed: {e:#}");
                    std::process::exit(1)
                }
            } else if ctx
                .binding
                .as_ref()
                .is_some_and(|b| b.identity.profile.is_some())
                || restart_args(&ctx.argv) != ctx.argv
            {
                eprintln!("restart requires a newer npm wrapper");
                std::process::exit(1);
            }
            eprintln!("[ab up] restarting through the npm wrapper");
            std::process::exit(AB_EXIT_RESTART);
        }
        #[cfg(unix)]
        RestartPlan::Exec { exe, count } => {
            use std::os::unix::process::CommandExt;
            eprintln!("[ab up] restarting: exec {}", exe.display());
            let mut cmd = std::process::Command::new(&exe);
            if let Some(a0) = ctx.argv.first() {
                cmd.arg0(a0);
            }
            let dir = tempfile::Builder::new()
                .prefix("ab-restart-")
                .permissions(std::os::unix::fs::PermissionsExt::from_mode(0o700))
                .tempdir()
                .unwrap_or_else(|e| {
                    eprintln!("restart directory failed: {e}");
                    std::process::exit(1)
                });
            let path = dir.path().join("record");
            if let Err(e) = write_record(ctx, &path) {
                drop(dir);
                eprintln!("restart record failed: {e:#}");
                std::process::exit(1)
            }
            let err = cmd
                .env(RECORD, path)
                .args(restart_args(&ctx.argv[1..]))
                .current_dir(&ctx.cwd)
                .env(ENV_RESTART_COUNT, count.to_string())
                .exec();
            drop(dir);
            eprintln!(
                "[ab up] restart failed: could not exec {}: {err}; run `ab up` again",
                exe.display()
            );
            std::process::exit(1);
        }
        #[cfg(not(unix))]
        RestartPlan::Exec { .. } => unreachable!("exec plans are unix-only"),
        RestartPlan::Manual => {
            eprintln!(
                "[ab up] restart requested, but this platform or launch cannot re-exec `ab`; run `ab up` again"
            );
            std::process::exit(1);
        }
    }
}

const RECORD: &str = "AB_RESTART_RECORD";
fn restart_args(args: &[OsString]) -> Vec<OsString> {
    let mut iter = args.iter();
    let mut result = vec![];
    while let Some(arg) = iter.next() {
        if arg == "--handoff-from" {
            iter.next();
            continue;
        }
        if !arg.as_encoded_bytes().starts_with(b"--handoff-from=") {
            result.push(arg.clone())
        }
    }
    result
}

fn private_record(path: &Path) -> anyhow::Result<()> {
    use anyhow::{Context, ensure};
    let dir = path.parent().context("missing restart directory")?;
    ensure!(
        path.is_absolute()
            && path.file_name().is_some_and(|n| n == "record")
            && dir
                .file_name()
                .is_some_and(|n| n.to_string_lossy().starts_with("ab-restart-"))
            && dir.symlink_metadata()?.is_dir(),
        "invalid restart record location"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let meta = dir.metadata()?;
        // SAFETY: geteuid has no preconditions.
        ensure!(
            meta.mode() & 0o077 == 0 && meta.uid() == unsafe { libc::geteuid() },
            "restart directory must be private"
        );
        if path.try_exists()? {
            let file = path.symlink_metadata()?;
            ensure!(
                file.is_file()
                    && file.mode() & 0o077 == 0
                    && file.uid() == meta.uid()
                    && file.nlink() == 1,
                "unsafe restart record"
            );
        }
    }
    Ok(())
}
pub fn validate_record(
    ctx: &mut crate::context::RuntimeContext,
    grant: bool,
) -> anyhow::Result<()> {
    use anyhow::{Context, ensure};
    let identity = &ctx.identity;
    let count = std::env::var_os(ENV_RESTART_COUNT)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string_lossy().parse::<u32>())
        .transpose()
        .context("invalid AB_RESTART_COUNT")?
        .unwrap_or_default();
    let path = std::env::var_os(RECORD).map(PathBuf::from);
    let present = match &path {
        Some(p) => p.try_exists()? || p.is_symlink(),
        None => false,
    };
    ensure!(
        !grant || (!present && count == 0),
        "cannot replay --handoff-from during restart"
    );
    if !present {
        ensure!(
            count == 0 || (identity.profile.is_none() && path.is_none()),
            "missing required restart record"
        );
        return Ok(());
    }
    let path = path.unwrap();
    ensure!(
        path.is_absolute() && path.symlink_metadata()?.is_file() && count > 0,
        "unexpected restart record"
    );
    private_record(&path)?;
    let bytes = std::fs::read(&path)?;
    std::fs::remove_file(&path)?;
    if std::env::var_os(ENV_NPM_WRAPPER).is_none()
        && let Some(dir) = path.parent()
        && dir
            .file_name()
            .is_some_and(|n| n.to_string_lossy().starts_with("ab-restart-"))
    {
        let _ = std::fs::remove_dir(dir);
    }
    let expected: RestartBinding = serde_json::from_slice(&bytes)?;
    expected.check(identity)?;
    ctx.restart_binding = Some(expected);
    Ok(())
}
fn write_record(ctx: &LaunchContext, path: &Path) -> anyhow::Result<()> {
    use anyhow::Context;
    private_record(path)?;
    let mut tmp =
        tempfile::NamedTempFile::new_in(path.parent().context("missing restart directory")?)?;
    serde_json::to_writer(
        &mut tmp,
        ctx.binding.as_ref().context("missing launch identity")?,
    )?;
    tmp.as_file().sync_all()?;
    tmp.persist_noclobber(path)?;
    Ok(())
}

#[cfg(test)]
mod tests;
