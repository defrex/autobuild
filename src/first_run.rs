//! The first-run gate of `ab up` (docs/design/setup.md §2, runtime.md §7, ADR 023).
//!
//! Before `ab up` opens the Board, takes the supervisor lease or starts the TUI, it classifies
//! the checkout ([`classify`]). A fresh checkout (or one whose first-run setup is unfinished) is
//! prepared and set up first; a shared setup without a primary, and a dual-primary conflict, are
//! refused without writing. Everything else starts normally.
//!
//! Unfinished first-run setup is remembered in an ignored marker file ([`pending_path`]) so a
//! later `ab up` resumes it (as a repair, which never overwrites edits) instead of starting on an
//! incomplete personal setup.

use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use crate::config::LayoutResolution;
use crate::config::layout::LayoutBasis;

/// The pending first-run marker, relative to the main checkout.
pub const PENDING_REL: &str = ".autobuild/first-run.json";

/// The pending first-run marker for `repo_root` (the main checkout).
pub fn pending_path(repo_root: &Path) -> PathBuf {
    repo_root.join(PENDING_REL)
}

/// Whether a first-run setup is unfinished. Presence only: an unreadable or unparsable marker
/// still counts, so a damaged marker never skips setup.
pub fn is_pending(repo_root: &Path) -> bool {
    fs::symlink_metadata(pending_path(repo_root)).is_ok()
}

/// Records that a first-run setup started (idempotent). Written atomically through a
/// PID-suffixed temp file in `.autobuild/`, which must already exist (the personal init created
/// it and made Git ignore it).
pub fn mark_pending(repo_root: &Path) -> Result<()> {
    let path = pending_path(repo_root);
    let dir = path
        .parent()
        .expect("the marker path always has a parent directory");
    let body = serde_json::json!({
        "version": 1,
        "started_at": chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        "layout": "personal",
    });
    let tmp = dir.join(format!("first-run.json.{}.tmp", std::process::id()));
    fs::write(&tmp, format!("{body:#}\n"))
        .with_context(|| format!("failed to write {}", tmp.display()))?;
    if let Err(err) = fs::rename(&tmp, &path) {
        let _ = fs::remove_file(&tmp);
        return Err(err).with_context(|| format!("failed to write {}", path.display()));
    }
    Ok(())
}

/// Forgets the pending first-run setup. A missing marker is fine.
pub fn clear_pending(repo_root: &Path) -> Result<()> {
    let path = pending_path(repo_root);
    match fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err).with_context(|| format!("failed to remove {}", path.display())),
    }
}

/// What `ab up` does before normal startup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpGate {
    /// A configured checkout: start normally.
    Proceed,
    /// Prepare the personal setup and run first-run setup. `resume` when an earlier first run
    /// did not finish.
    FirstRun { resume: bool },
    /// Shared Autobuild artifacts but no primary: direct the user to `ab init`.
    SharedRepair { indicators: Vec<String> },
    /// Both primaries are present: print doctor diagnostics and refuse.
    Conflict,
}

/// Classifies a checkout for `ab up` (pure):
///
/// | basis | pending | gate |
/// |---|---|---|
/// | conflict | any | `Conflict` |
/// | shared repair | any | `SharedRepair` |
/// | fresh | any | `FirstRun { resume: pending }` |
/// | personal primary | yes | `FirstRun { resume: true }` |
/// | personal primary | no | `Proceed` |
/// | shared primary | any | `Proceed` (a stale marker is ignored) |
pub fn classify(res: &LayoutResolution, pending: bool) -> UpGate {
    match &res.basis {
        LayoutBasis::Conflict => UpGate::Conflict,
        LayoutBasis::SharedRepair { indicators } => UpGate::SharedRepair {
            indicators: indicators.clone(),
        },
        LayoutBasis::Fresh => UpGate::FirstRun { resume: pending },
        LayoutBasis::PersonalPrimary if pending => UpGate::FirstRun { resume: true },
        LayoutBasis::PersonalPrimary | LayoutBasis::SharedPrimary => UpGate::Proceed,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::resolve_layout;
    use tempfile::TempDir;

    fn basis_resolution(basis: LayoutBasis) -> LayoutResolution {
        let mut res = resolve_layout(Path::new("/nonexistent-autobuild-first-run"));
        res.basis = basis;
        res
    }

    #[test]
    fn classify_table() {
        let cases = [
            (LayoutBasis::Conflict, false, UpGate::Conflict),
            (LayoutBasis::Conflict, true, UpGate::Conflict),
            (
                LayoutBasis::SharedRepair {
                    indicators: vec![".agents/skills/ab-guide".into()],
                },
                false,
                UpGate::SharedRepair {
                    indicators: vec![".agents/skills/ab-guide".into()],
                },
            ),
            (
                LayoutBasis::SharedRepair {
                    indicators: vec![".agents/skills/ab-guide".into()],
                },
                true,
                UpGate::SharedRepair {
                    indicators: vec![".agents/skills/ab-guide".into()],
                },
            ),
            (
                LayoutBasis::Fresh,
                false,
                UpGate::FirstRun { resume: false },
            ),
            (LayoutBasis::Fresh, true, UpGate::FirstRun { resume: true }),
            (
                LayoutBasis::PersonalPrimary,
                true,
                UpGate::FirstRun { resume: true },
            ),
            (LayoutBasis::PersonalPrimary, false, UpGate::Proceed),
            (LayoutBasis::SharedPrimary, false, UpGate::Proceed),
            // A stale marker under a shared primary is ignored.
            (LayoutBasis::SharedPrimary, true, UpGate::Proceed),
        ];
        for (basis, pending, want) in cases {
            let res = basis_resolution(basis.clone());
            assert_eq!(classify(&res, pending), want, "{basis:?} pending={pending}");
        }
    }

    #[test]
    fn mark_and_clear_are_idempotent() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        fs::create_dir(root.join(".autobuild")).unwrap();
        assert!(!is_pending(root));
        clear_pending(root).unwrap();
        mark_pending(root).unwrap();
        mark_pending(root).unwrap();
        assert!(is_pending(root));
        let body: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(pending_path(root)).unwrap()).unwrap();
        assert_eq!(body["version"], 1);
        assert_eq!(body["layout"], "personal");
        assert!(body["started_at"].is_string());
        // No temp files are left behind.
        let leftovers: Vec<_> = fs::read_dir(root.join(".autobuild"))
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .filter(|n| n.to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
        clear_pending(root).unwrap();
        assert!(!is_pending(root));
        clear_pending(root).unwrap();
    }

    #[test]
    fn unparsable_marker_still_counts_as_pending() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        fs::create_dir(root.join(".autobuild")).unwrap();
        fs::write(pending_path(root), "not json").unwrap();
        assert!(is_pending(root));
    }
}
