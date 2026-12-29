//! Text that drives a skill upgrade (ADR 017 §4): for shared skills, the `#intake` notice
//! `ab up` posts and the ticket body `ab skills upgrade --ticket-body` prints; for personal skills
//! (ADR 023, docs/design/setup.md §3), the local `#general` notice and the local procedure that
//! `--ticket-body` explains before exiting unsuccessfully.
//!
//! All of it ships in the binary rather than only in the role skills because the live skills are,
//! by definition, the pre-upgrade ones: the first upgrade must work for a Director, Lead,
//! `reconciler` and `code-reviewer` whose vendored skills say nothing about skill upgrades.

use std::path::Path;

use anyhow::Result;
use serde::Serialize;

use super::{RoleDrift, pending_upgrade};
use crate::skills::{SkillDistribution, SkillTree};

/// The ticket-body template; `{{VERSION}}`, `{{FINGERPRINT}}` and `{{ROLES}}` are filled in by
/// [`render_upgrade_ticket_body`]. The canonical skill sections summarize it.
pub const UPGRADE_PROCEDURE_TEMPLATE: &str = include_str!("upgrade_procedure.md");

/// Opening line of every notice (the Director skill names it).
pub const NOTICE_HEADLINE: &str = "Autobuild skill upgrade available";

/// The local procedure for personal skills; `{{VERSION}}`, `{{FINGERPRINT}}`, `{{ROLES}}` and
/// `{{SKILLS_DIR}}` are filled in by [`render_personal_procedure`].
pub const PERSONAL_PROCEDURE_TEMPLATE: &str = include_str!("personal_procedure.md");

/// Opening line of the personal (local) notice. It deliberately does not start with
/// [`NOTICE_HEADLINE`]: a pre-upgrade Director skill maps that prefix to "file the upgrade
/// ticket", which personal skills must never get.
pub const LOCAL_NOTICE_HEADLINE: &str = "Local skill upgrade available";

/// First line of the error `ab skills upgrade --ticket-body` exits with in a personal layout.
pub const PERSONAL_TICKET_BODY_REFUSAL: &str =
    "`ab skills upgrade --ticket-body` is for shared setups; personal skills upgrade locally:";

/// `Upgrade Autobuild skills to <version>`.
pub fn upgrade_ticket_title(version: &str) -> String {
    format!("Upgrade Autobuild skills to {version}")
}

/// "`director` (baseline differs), `tester` (no baseline)", or "none" when current.
pub fn format_roles(drift: &[RoleDrift]) -> String {
    if drift.is_empty() {
        return "none (the baseline already matches these defaults)".to_string();
    }
    drift
        .iter()
        .map(|d| format!("`{}` ({})", d.role(), d.kind.label()))
        .collect::<Vec<_>>()
        .join(", ")
}

/// The version-matched upgrade ticket body (`ab skills upgrade --ticket-body`).
pub fn render_upgrade_ticket_body(version: &str, fingerprint: &str, drift: &[RoleDrift]) -> String {
    UPGRADE_PROCEDURE_TEMPLATE
        .replace("{{VERSION}}", version)
        .replace("{{FINGERPRINT}}", fingerprint)
        .replace("{{ROLES}}", &format_roles(drift))
}

/// `ab skills upgrade --ticket-body --json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct UpgradeTicketBody {
    pub version: String,
    pub fingerprint: String,
    pub roles: Vec<RoleDrift>,
    pub body: String,
}

/// Detects drift in `tree` (read-only, fails closed on path faults) and renders the ticket
/// body for upgrading it to `dist`.
pub fn upgrade_ticket_body(
    tree: &SkillTree,
    dist: &SkillDistribution,
    version: &str,
) -> Result<UpgradeTicketBody> {
    let roles = pending_upgrade(tree, dist)?;
    let fingerprint = dist.fingerprint();
    let body = render_upgrade_ticket_body(version, &fingerprint, &roles);
    Ok(UpgradeTicketBody {
        version: version.to_string(),
        fingerprint,
        roles,
        body,
    })
}

/// The self-contained `#intake` notice `ab up` posts when the embedded defaults differ from the
/// baseline. It names no ticket id (none exists yet) and carries the Director's whole procedure.
pub fn skill_upgrade_notice_body(version: &str, fingerprint: &str, drift: &[RoleDrift]) -> String {
    let title = upgrade_ticket_title(version);
    let short = &fingerprint[..fingerprint.len().min(12)];
    let roles = format_roles(drift);
    format!(
        "{NOTICE_HEADLINE}: `ab` {version} ships default skills (fingerprint `{fingerprint}`) that differ from the baseline in `.agents/skills/.ab-pristine/`.
This is a system notice, not a ticket; there is no ticket id to show yet.
Affected skills: {roles}.
Live skills keep loading unchanged until the upgrade lands.

Director, do this (no user approval needed; merge gates and review still apply):
1. Look for an open ticket titled `Upgrade Autobuild skills to …` (`ab ticket list`).
   - If it already has a build, post to `@lead:<slug>` in the build's channel: \"Embedded skill defaults moved to {version} (fingerprint {short}); rerun `ab skills upgrade` and follow the refreshed procedure in `ab skills upgrade --ticket-body`.\"
   - If it has no build, refresh it: `ab ticket update <id> --title \"{title}\" --body \"$(ab skills upgrade --ticket-body)\"`.
2. Otherwise file it: `ab ticket create \"{title}\" --body \"$(ab skills upgrade --ticket-body)\" --status ready`. The body carries the full procedure for the Lead, `reconciler` and `code-reviewer`.
3. Start its build under your normal queue judgment (`normal` priority).
   You may park it with `--status icebox`; this notice is not reposted for the same embedded defaults.
4. Briefing: add an `FYI` only if the Lead's merge request says `reconciler` resolved conflicts (name the roles, link the build)."
    )
}

/// The local upgrade procedure for a personal skills directory (`skills_dir`, absolute).
pub fn render_personal_procedure(
    version: &str,
    fingerprint: &str,
    drift: &[RoleDrift],
    skills_dir: &Path,
) -> String {
    PERSONAL_PROCEDURE_TEMPLATE
        .replace("{{VERSION}}", version)
        .replace("{{FINGERPRINT}}", fingerprint)
        .replace("{{ROLES}}", &format_roles(drift))
        .replace("{{SKILLS_DIR}}", &skills_dir.display().to_string())
}

/// The `ab skills upgrade --ticket-body` error message in a personal layout: the refusal line,
/// then the whole local procedure.
pub fn personal_ticket_body_refusal(
    version: &str,
    fingerprint: &str,
    drift: &[RoleDrift],
    skills_dir: &Path,
) -> String {
    format!(
        "{PERSONAL_TICKET_BODY_REFUSAL}\n\n{}",
        render_personal_procedure(version, fingerprint, drift, skills_dir)
    )
}

/// The short local notice `ab up` posts to `#general` when personal skills drift. It wakes no one
/// and asks for no ticket; the full procedure is behind `ab skills upgrade --ticket-body`.
pub fn personal_notice_body(
    version: &str,
    fingerprint: &str,
    drift: &[RoleDrift],
    skills_dir: &Path,
) -> String {
    let roles = format_roles(drift);
    let dir = skills_dir.display();
    format!(
        "{LOCAL_NOTICE_HEADLINE}: `ab` {version} ships default skills (fingerprint `{fingerprint}`) that differ from the baseline of your personal skills in `{dir}`.
Affected skills: {roles}.
Startup applied clean changes and preserved unresolved files.

If anything remains unresolved, run these commands locally from the main checkout or any build worktree.
1. `ab skills upgrade` (merges the new defaults; resolve any `conflicted` file and rerun it)
2. `ab skills upgrade --check`

Personal skills are Git-ignored, so no ticket, build, commit or PR is needed or possible.
Director: take no action unless the user asks; then help in the main checkout.
For the full local procedure, including how to resolve conflicts, run `ab skills upgrade --ticket-body` (it prints the steps and exits unsuccessfully in a personal setup)."
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::skill_upgrade::DriftKind;

    fn drift() -> Vec<RoleDrift> {
        vec![
            RoleDrift {
                skill: "ab-director".into(),
                kind: DriftKind::Differs,
            },
            RoleDrift {
                skill: "ab-tester".into(),
                kind: DriftKind::NoBaseline,
            },
        ]
    }

    const FP: &str = "0123456789abcdef0123456789abcdef";

    /// The shipped procedure text is product text: no tracker, labels, verify commands, branch
    /// names or other repository specifics (AGENTS.md "Product versus this repository").
    fn assert_repo_agnostic(text: &str) {
        for needle in [
            "main-v2",
            "autobuild-v2",
            "cargo ",
            "GitHub Issues",
            "gh issue",
            "linear",
            "Linear",
            "#15",
            "/home/",
        ] {
            assert!(
                !text.contains(needle),
                "repo-specific `{needle}` in:\n{text}"
            );
        }
    }

    #[test]
    fn notice_is_self_contained_for_a_pre_upgrade_director() {
        let body = skill_upgrade_notice_body("2.1.0", FP, &drift());
        assert!(body.starts_with(NOTICE_HEADLINE));
        for needle in [
            "not a ticket",
            "ab skills upgrade --ticket-body",
            "ab ticket create \"Upgrade Autobuild skills to 2.1.0\"",
            "--status ready",
            "ab ticket update <id> --title \"Upgrade Autobuild skills to 2.1.0\"",
            "`director` (baseline differs), `tester` (no baseline)",
            FP,
            "fingerprint 0123456789ab)",
            "--status icebox",
            "FYI",
            "reconciler",
        ] {
            assert!(body.contains(needle), "notice lacks `{needle}`:\n{body}");
        }
        assert!(
            body.contains("post to `@lead:<slug>` in the build's channel"),
            "{body}"
        );
        assert_repo_agnostic(&body);
    }

    #[test]
    fn ticket_body_carries_the_whole_procedure() {
        let body = render_upgrade_ticket_body("2.1.0", FP, &drift());
        assert!(!body.contains("{{"), "unfilled placeholder:\n{body}");
        for needle in [
            "`ab` 2.1.0",
            FP,
            "`director` (baseline differs), `tester` (no baseline)",
            "## Lead procedure",
            "**Workflow exception:**",
            "you run the deterministic `ab skills upgrade` and commit its outcomes yourself",
            "ab skills upgrade --json",
            "exits non-zero when any file is `conflicted` or `blocked`",
            "capture its JSON",
            "Note `report_path`, `counts`, and each file's `outcome`",
            "its `conflict` paths",
            "Stage only the skill paths that exist and changed",
            "Commit only when the index has staged changes (`git diff --cached --quiet` exits non-zero)",
            "skip the commit and go straight to step 3",
            "Upgrade Autobuild skills to 2.1.0: <outcome counts>",
            "ab skills upgrade --check",
            "ab verify",
            "## Reconciler handoff",
            "## Repository Customizations",
            "clean (non-conflicted) segment",
            "only inside a conflict hunk gives no such exemption",
            "advances the baseline",
            "git log -p",
            "Never hand-edit or delete records under `.autobuild/skills-upgrade/`",
            "## Code review",
            "#escalations",
        ] {
            assert!(
                body.contains(needle),
                "ticket body lacks `{needle}`:\n{body}"
            );
        }
        // Never a literal `git add` of a path that may not exist.
        assert!(!body.contains("git add -A .agents/skills .claude/skills"));
        // The `--json` report has no `artifacts_dir` key; name only real fields.
        assert!(!body.contains("artifacts_dir"));
        assert_repo_agnostic(&body);
    }

    #[test]
    fn personal_procedure_is_local_and_complete() {
        let dir = std::path::Path::new("/repo/.autobuild/skills");
        let body = render_personal_procedure("2.1.0", FP, &drift(), dir);
        assert!(!body.contains("{{"), "unfilled placeholder:\n{body}");
        for needle in [
            "`ab` 2.1.0",
            FP,
            "`director` (baseline differs), `tester` (no baseline)",
            "`/repo/.autobuild/skills`",
            "Ignored files cannot ship through a build",
            "no automatic edit and files no ticket, build, commit or PR",
            "from the main checkout or any build worktree",
            "Run `ab skills upgrade`",
            "Run `ab skills upgrade --check`",
            "change text only inside its conflict hunks",
            "only inside a conflict hunk gives no such exemption",
            "compare `local` with `incoming` directly",
            "copy `incoming` to `pristine_path`",
            "advances the baseline",
            "Ask the Director (or any agent) for help with conflicts",
            "Never hand-edit or delete records under `.autobuild/skills-upgrade/`",
            "before deleting `.autobuild/`",
        ] {
            assert!(body.contains(needle), "procedure lacks `{needle}`:\n{body}");
        }
        // `.autobuild/skills/` is ignored: it has no history to consult.
        assert!(!body.contains("git log"), "{body}");
        // No shared-build vocabulary.
        for shared in ["## Lead procedure", "ab verify", "reconciler", "ab ticket"] {
            assert!(!body.contains(shared), "`{shared}` in:\n{body}");
        }
        let refusal = personal_ticket_body_refusal("2.1.0", FP, &drift(), dir);
        assert!(refusal.starts_with(PERSONAL_TICKET_BODY_REFUSAL));
        assert!(refusal.ends_with(&body));
        assert_repo_agnostic(&body.replace("/repo/", ""));
    }

    #[test]
    fn personal_notice_is_short_and_never_asks_for_a_ticket() {
        let dir = std::path::Path::new("/repo/.autobuild/skills");
        let body = personal_notice_body("2.1.0", FP, &drift(), dir);
        assert!(body.starts_with(LOCAL_NOTICE_HEADLINE), "{body}");
        assert!(!body.starts_with(NOTICE_HEADLINE), "{body}");
        for needle in [
            "`ab` 2.1.0",
            FP,
            "`/repo/.autobuild/skills`",
            "`director` (baseline differs), `tester` (no baseline)",
            "`ab skills upgrade`",
            "`ab skills upgrade --check`",
            "no ticket, build, commit or PR",
            "Director: take no action unless the user asks",
            "ab skills upgrade --ticket-body",
        ] {
            assert!(body.contains(needle), "notice lacks `{needle}`:\n{body}");
        }
        for never in [
            "ab ticket create",
            "ab ticket update",
            "--status ready",
            "@lead",
        ] {
            assert!(!body.contains(never), "`{never}` in:\n{body}");
        }
    }

    #[test]
    fn current_tree_renders_a_none_role_list() {
        let body = render_upgrade_ticket_body("2.1.0", FP, &[]);
        assert!(body.contains("Affected skills: none"), "{body}");
    }
}
