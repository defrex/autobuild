//! Human-readable `ab doctor` output (ASCII only).

use std::fmt::Write as _;
use std::path::Path;

use super::{Category, DoctorReport, RepoState, Status};
use crate::config::layout::LayoutBasis;
use crate::config::{Layout, LayoutKind, LayoutResolution};

/// Where `ab init` installs the 1.x migration checklist in a shared layout.
pub const MIGRATE_1X_POINTER: &str = ".agents/skills/ab-guide/references/migrate-1x.md";

/// The selected layout's migration checklist, repo-relative (shared when none is selected).
fn migrate_1x_pointer(report: &DoctorReport) -> String {
    let kind = report
        .layout
        .as_ref()
        .and_then(|l| l.kind)
        .unwrap_or(LayoutKind::Shared);
    Layout::new(Path::new(".").to_path_buf(), kind).migrate_1x_rel()
}

fn basis_label(basis: &LayoutBasis) -> &'static str {
    match basis {
        LayoutBasis::Fresh => "fresh",
        LayoutBasis::PersonalPrimary => "personal primary",
        LayoutBasis::SharedPrimary => "shared primary",
        LayoutBasis::SharedRepair { .. } => "shared repair",
        LayoutBasis::Conflict => "never merged",
    }
}

/// The `layout:` block: the selected layout and the paths it uses, or both primaries on a
/// conflict.
fn render_layout(out: &mut String, res: &LayoutResolution) {
    let Some(kind) = res.kind else {
        let _ = writeln!(out, "layout: conflict ({})", basis_label(&res.basis));
        for c in &res.candidates {
            let state = if c.present { "present" } else { "absent" };
            let _ = writeln!(
                out,
                "  {:<10}{} ({state})",
                format!("{}:", c.layout),
                c.path.display()
            );
        }
        return;
    };
    let _ = writeln!(out, "layout: {kind} ({})", basis_label(&res.basis));
    if let Some(primary) = &res.primary {
        let missing = if res.primary_present {
            ""
        } else {
            " (missing)"
        };
        let _ = writeln!(out, "  primary: {}{missing}", primary.display());
    }
    let local = if res.local.present {
        ""
    } else {
        " (not present)"
    };
    let _ = writeln!(out, "  local:   {}{local}", res.local.path.display());
    if let Some(skills) = &res.skills_dir {
        let _ = writeln!(out, "  skills:  {}", skills.display());
    }
    if let Some(guide) = &res.guide {
        let _ = writeln!(out, "  guide:   {}", guide.display());
    }
    if let Some(tickets) = &res.tickets {
        let _ = writeln!(out, "  tickets: {}", tickets.display());
    }
}

/// Renders `report` for a terminal. `repo_root` is the main checkout the report describes: the
/// `legacy_1x` footer points at the selected layout's migration checklist only when it is actually
/// installed there.
pub fn render_human(report: &DoctorReport, repo_root: &Path) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "Autobuild doctor: {} ({} errors, {} warnings)",
        report.state.as_str(),
        report.count(Status::Error),
        report.count(Status::Warn)
    );
    if let Some(layout) = &report.layout {
        render_layout(&mut out, layout);
    }
    let migrate = migrate_1x_pointer(report);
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
        RepoState::Legacy1x if repo_root.join(&migrate).is_file() => {
            let _ = writeln!(
                out,
                "\nAutobuild 1.x artifacts found: follow the migration checklist in {migrate}, then re-run `ab doctor`."
            );
        }
        RepoState::Legacy1x => {
            let _ = writeln!(
                out,
                "\nAutobuild 1.x artifacts found: run `ab init` first to install the migration checklist ({migrate}; it never overwrites existing skill files or rewrites your config), then follow it and re-run `ab doctor`."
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
