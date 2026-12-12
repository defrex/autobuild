//! Human-readable `ab doctor` output (ASCII only).

use std::fmt::Write as _;
use std::path::Path;

use super::{Category, DoctorReport, RepoState, Status};

/// Where `ab init` installs the 1.x migration checklist.
pub const MIGRATE_1X_POINTER: &str = ".agents/skills/ab-guide/references/migrate-1x.md";

/// Whether `ab init` has installed the 1.x migration checklist under `repo_root`.
pub fn migrate_1x_installed(repo_root: &Path) -> bool {
    repo_root.join(MIGRATE_1X_POINTER).is_file()
}

/// Renders `report` for a terminal. `repo_root` is the main checkout the report describes: the
/// `legacy_1x` footer points at the migration checklist only when it is actually installed there.
pub fn render_human(report: &DoctorReport, repo_root: &Path) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "Autobuild doctor: {} ({} errors, {} warnings)",
        report.state.as_str(),
        report.count(Status::Error),
        report.count(Status::Warn)
    );
    for cat in Category::ALL {
        let checks: Vec<_> = report.checks.iter().filter(|c| c.category == cat).collect();
        if checks.is_empty() {
            continue;
        }
        let _ = writeln!(out, "\n{}", cat.as_str());
        for check in checks {
            let _ = writeln!(
                out,
                "  [{}] {}  {}",
                check.status.as_str(),
                check.id,
                check.summary
            );
            if let Some(detail) = &check.detail {
                for line in detail.lines() {
                    if line.trim().is_empty() {
                        out.push('\n');
                    } else {
                        let _ = writeln!(out, "      {line}");
                    }
                }
            }
            if let Some(hint) = &check.hint {
                let _ = writeln!(out, "      hint: {hint}");
            }
            for cmd in &check.commands {
                let _ = writeln!(out, "      $ {cmd}");
            }
        }
    }
    match report.state {
        RepoState::Legacy1x if migrate_1x_installed(repo_root) => {
            let _ = writeln!(
                out,
                "\nAutobuild 1.x artifacts found: follow the migration checklist in {MIGRATE_1X_POINTER}, then re-run `ab doctor`."
            );
        }
        RepoState::Legacy1x => {
            let _ = writeln!(
                out,
                "\nAutobuild 1.x artifacts found: run `ab init` first to install the migration checklist ({MIGRATE_1X_POINTER}; it never overwrites existing skill files or rewrites your config), then follow it and re-run `ab doctor`."
            );
        }
        RepoState::Uninitialized => {
            let _ = writeln!(
                out,
                "\nRun `ab init` to set up Autobuild here, then re-run `ab doctor`."
            );
        }
        RepoState::Partial | RepoState::Healthy => {}
    }
    out
}
