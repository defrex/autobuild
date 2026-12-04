use std::fs;
use std::path::Path;

use anyhow::{Context, Result, bail};

pub const ALL_ROLES: &[&str] = &[
    "director",
    "lead",
    "planner",
    "plan-reviewer",
    "coder",
    "code-reviewer",
    "tester",
    "reconciler",
];

pub const SPECIALIST_ROLES: &[&str] = &[
    "planner",
    "plan-reviewer",
    "coder",
    "code-reviewer",
    "tester",
    "reconciler",
];

pub fn is_valid_specialist(role: &str) -> bool {
    SPECIALIST_ROLES.contains(&role)
}

pub fn specialist_requires_write_access(role: &str) -> bool {
    matches!(role, "coder" | "reconciler")
}

pub fn default_skill_content(role: &str) -> Option<&'static str> {
    match role {
        "director" => Some(include_str!("../skills/director/SKILL.md")),
        "lead" => Some(include_str!("../skills/lead/SKILL.md")),
        "planner" => Some(include_str!("../skills/planner/SKILL.md")),
        "plan-reviewer" => Some(include_str!("../skills/plan-reviewer/SKILL.md")),
        "coder" => Some(include_str!("../skills/coder/SKILL.md")),
        "code-reviewer" => Some(include_str!("../skills/code-reviewer/SKILL.md")),
        "tester" => Some(include_str!("../skills/tester/SKILL.md")),
        "reconciler" => Some(include_str!("../skills/reconciler/SKILL.md")),
        _ => None,
    }
}

/// Loads a role's skill from `.agents/skills/ab-<role>/SKILL.md` if present in the repo,
/// falling back to the embedded canonical default.
pub fn load_skill(repo_root: &Path, role: &str) -> Result<String> {
    let vendored = repo_root
        .join(".agents")
        .join("skills")
        .join(format!("ab-{role}"))
        .join("SKILL.md");
    if vendored.exists() {
        return fs::read_to_string(&vendored)
            .with_context(|| format!("failed to read vendored skill {}", vendored.display()));
    }
    match default_skill_content(role) {
        Some(content) => Ok(content.to_string()),
        None => bail!("unknown Autobuild role: `{role}`"),
    }
}

/// Vendors default skills into `.agents/skills/ab-<role>/SKILL.md` if they do not already exist.
pub fn install_default_skills(repo_root: &Path, overwrite: bool) -> Result<Vec<String>> {
    let mut installed = Vec::new();
    for &role in ALL_ROLES {
        let Some(content) = default_skill_content(role) else {
            continue;
        };
        let dir = repo_root
            .join(".agents")
            .join("skills")
            .join(format!("ab-{role}"));
        let target = dir.join("SKILL.md");
        if target.exists() && !overwrite {
            continue;
        }
        fs::create_dir_all(&dir)?;
        fs::write(&target, content)
            .with_context(|| format!("failed to write skill {}", target.display()))?;
        installed.push(format!("ab-{role}"));
    }
    Ok(installed)
}

#[cfg(test)]
mod tests {
    #[test]
    fn director_skill_copies_match_and_document_briefing_repo_agnostically() {
        let canonical = include_str!("../skills/director/SKILL.md");
        let vendored = include_str!("../.agents/skills/ab-director/SKILL.md");
        assert_eq!(
            canonical, vendored,
            "skills/director/SKILL.md and .agents/skills/ab-director/SKILL.md must stay byte-for-byte identical"
        );

        assert!(canonical.contains("NEEDS YOUR INPUT"));
        assert!(canonical.contains("FYI"));
        assert!(canonical.contains("ab briefing show"));
        assert!(canonical.contains("ab briefing set"));
        assert!(canonical.contains("ab briefing set --clear"));
        assert!(
            canonical
                .contains("Only call `ab briefing set` when the Briefing content actually changes")
        );
        assert!(canonical.contains("Do NOT use `FYI` to repeat basic ongoing build status"));
        assert!(canonical.contains("strictly for non-obvious, high-signal information"));
        assert!(canonical.contains("Default to empty / omit `FYI` entirely"));
        assert!(!canonical.contains("<notable landed merge, bottleneck, or milestone shift>"));

        for repo_specific in ["main-v2", "autobuild-v2", "cargo test", "cargo clippy"] {
            assert!(
                !canonical.contains(repo_specific),
                "director skill must remain repo-agnostic; found `{repo_specific}`"
            );
        }
    }
}
