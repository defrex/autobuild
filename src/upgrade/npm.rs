//! Package-manager command builders and the global npm/bun/pnpm upgrade ([ADR 030] §1).
//!
//! [ADR 030]: ../../docs/decisions/030-tiered-deterministic-upgrades.md

use std::path::Path;
use std::time::Duration;

use anyhow::{Result, bail};
use semver::Version;

use super::detect::{DepSection, NPM_PACKAGE, PackageManager};
use super::exec::{CommandSpec, Exec, PM_TIMEOUT};
use crate::restart::{NpmLaunch, ProbeCommand};

/// `<program> <args…>` for display, quoting arguments with spaces.
pub fn display(program: impl AsRef<Path>, args: &[String]) -> String {
    let mut out = program.as_ref().display().to_string();
    for a in args {
        out.push(' ');
        if a.contains(char::is_whitespace) {
            out.push_str(&format!("'{a}'"));
        } else {
            out.push_str(a);
        }
    }
    out
}

/// The global install: `bun add -g` / `pnpm add -g` / `npm install -g` (`yarn global add`).
pub fn global_install_args(pm: PackageManager, version: &str) -> (&'static str, Vec<String>) {
    let spec = format!("{NPM_PACKAGE}@{version}");
    let args: Vec<&str> = match pm {
        PackageManager::Bun => vec!["add", "-g"],
        PackageManager::Pnpm => vec!["add", "-g"],
        PackageManager::Npm => vec!["install", "-g"],
        PackageManager::Yarn => vec!["global", "add"],
    };
    let mut args: Vec<String> = args.into_iter().map(String::from).collect();
    args.push(spec);
    (pm.program(), args)
}

/// The repo-pinned update, preserving the dependency section and pin style.
pub fn repo_add_args(
    pm: PackageManager,
    section: DepSection,
    exact: bool,
    version: &str,
) -> Vec<String> {
    let (base, dev, optional, exact_flag): (&[&str], &str, &str, &str) = match pm {
        PackageManager::Bun => (&["add"], "--dev", "--optional", "--exact"),
        PackageManager::Npm => (
            &["install"],
            "--save-dev",
            "--save-optional",
            "--save-exact",
        ),
        PackageManager::Pnpm => (&["add"], "-D", "-O", "--save-exact"),
        PackageManager::Yarn => (&["add"], "-D", "--optional", "--exact"),
    };
    let mut args: Vec<String> = base.iter().map(|s| s.to_string()).collect();
    match section {
        DepSection::Dependencies => {}
        DepSection::DevDependencies => args.push(dev.to_string()),
        DepSection::OptionalDependencies => args.push(optional.to_string()),
    }
    if exact {
        args.push(exact_flag.to_string());
    }
    args.push(format!("{NPM_PACKAGE}@{version}"));
    args
}

/// Runs the global install, then confirms the wrapper's anchor resolves `version`.
pub fn upgrade_global(
    exec: &dyn Exec,
    probe_version: &dyn Fn(&ProbeCommand, Duration) -> Option<Version>,
    pm: PackageManager,
    pm_program: &Path,
    launch: Option<&NpmLaunch>,
    anchor: &Path,
    version: &Version,
) -> Result<String> {
    let (_, args) = global_install_args(pm, &version.to_string());
    let shown = display(pm_program, &args);
    let status = exec.run(&CommandSpec::new(pm_program, &args).timeout(PM_TIMEOUT))?;
    if !status.success() {
        bail!("`{shown}` failed ({status})");
    }
    let got = launch.and_then(|l| {
        probe_version(
            &ProbeCommand::Npm {
                node: l.node.clone(),
                anchor: l.anchor.clone(),
                pkg: l.pkg.clone(),
            },
            Duration::from_secs(30),
        )
    });
    if got.as_ref() != Some(version) {
        let got = got.map_or_else(|| "nothing".to_string(), |v| v.to_string());
        bail!(
            "`{shown}` finished but {} still resolves {got}; your {} may manage a different global prefix; run: {shown}",
            anchor.display(),
            pm.program()
        );
    }
    Ok(shown)
}
