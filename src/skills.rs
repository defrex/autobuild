use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

pub const LEGACY_1X_PRISTINE_DIR: &str = ".ab-pristine";

pub const LEGACY_1X_SKILL_NAMES: &[&str] = &[
    "ab-code-review",
    "ab-finalize",
    "ab-guide",
    "ab-harvest",
    "ab-harvest-review",
    "ab-implement",
    "ab-judge",
    "ab-operate",
    "ab-plan",
    "ab-plan-review",
    "ab-propose",
    "ab-reconcile",
    "ab-spec",
    "ab-tickets",
];

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ClaudeSkillSyncResult {
    pub synced: Vec<String>,
    pub warnings: Vec<String>,
}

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

/// Returns `true` if `.claude` exists in `repo_root` (detected via `symlink_metadata`,
/// including dangling symlinks) or if any canonical role in `config` uses `runner = "claude"`.
pub fn should_sync_claude_skills(repo_root: &Path, config: &crate::config::Config) -> bool {
    let claude_present = match fs::symlink_metadata(repo_root.join(".claude")) {
        Ok(_) => true,
        Err(err) if err.kind() == ErrorKind::NotFound => false,
        Err(_) => true, // surface unexpected I/O errors in sync_claude_skills
    };
    claude_present || config.uses_claude_runner()
}

fn claude_skills_aliases_agents_skills(repo_root: &Path) -> bool {
    let agents_skills = repo_root.join(".agents").join("skills");
    let claude_skills = repo_root.join(".claude").join("skills");
    match (
        fs::canonicalize(&agents_skills),
        fs::canonicalize(&claude_skills),
    ) {
        (Ok(a), Ok(c)) => a == c,
        _ => false,
    }
}

fn removal_guard_warning(
    link_path: &Path,
    skill_name: &str,
    link_is_symlink: bool,
    agents_skills_dir: &Path,
    canon_agents_skills: Option<&Path>,
) -> Option<String> {
    if let (Some(agents_canon), Some(parent)) = (canon_agents_skills, link_path.parent())
        && let Ok(parent_canon) = fs::canonicalize(parent)
        && parent_canon == agents_canon
    {
        return Some(format!(
            "skipped .claude/skills/{skill_name} because its canonical parent resolves to .agents/skills"
        ));
    }

    let agents_entry = agents_skills_dir.join(skill_name);
    let agents_entry_is_symlink = fs::symlink_metadata(&agents_entry)
        .map(|m| m.file_type().is_symlink())
        .unwrap_or(false);

    if (!link_is_symlink || agents_entry_is_symlink)
        && let (Ok(link_canon), Ok(agents_entry_canon)) =
            (fs::canonicalize(link_path), fs::canonicalize(&agents_entry))
        && link_canon == agents_entry_canon
    {
        return Some(format!(
            "skipped .claude/skills/{skill_name} because it resolves to the same target as .agents/skills/{skill_name}"
        ));
    }

    None
}

fn create_dir_symlink(target: &Path, link: &Path) -> Result<()> {
    #[cfg(unix)]
    let res = std::os::unix::fs::symlink(target, link);
    #[cfg(windows)]
    let res = std::os::windows::fs::symlink_dir(target, link);
    #[cfg(not(any(unix, windows)))]
    let res: std::io::Result<()> = Err(std::io::Error::new(
        ErrorKind::Unsupported,
        "symlinks are unsupported on this platform",
    ));

    res.with_context(|| {
        format!(
            "failed to create symlink {} -> {}",
            link.display(),
            target.display()
        )
    })
}

fn remove_symlink(link: &Path) -> Result<()> {
    #[cfg(unix)]
    let res = fs::remove_file(link);
    #[cfg(windows)]
    let res = fs::remove_dir(link).or_else(|_| fs::remove_file(link));
    #[cfg(not(any(unix, windows)))]
    let res = fs::remove_file(link);

    res.with_context(|| format!("failed to remove symlink {}", link.display()))
}

/// Relative target of the `.claude/skills/<skill_name>` symlink that [`sync_claude_skills`]
/// installs (`../../.agents/skills/<skill_name>`). Shared with the merge guard's
/// managed-artifact check so the two definitions cannot drift.
pub fn claude_skill_link_target(skill_name: &str) -> PathBuf {
    PathBuf::from("..")
        .join("..")
        .join(".agents")
        .join("skills")
        .join(skill_name)
}

/// Ensures `.claude/skills/ab-<role>` symlinks point to `../../.agents/skills/ab-<role>`
/// for all 8 canonical roles in `ALL_ROLES`, safely handling symlinked `.claude` / `.claude/skills`.
pub fn sync_claude_skills(repo_root: &Path, overwrite: bool) -> Result<ClaudeSkillSyncResult> {
    let claude_dir = repo_root.join(".claude");
    let claude_skills_dir = claude_dir.join("skills");

    match fs::symlink_metadata(&claude_dir) {
        Ok(meta) if meta.file_type().is_symlink() => {
            if claude_skills_aliases_agents_skills(repo_root) {
                return Ok(ClaudeSkillSyncResult::default());
            }
            return Ok(ClaudeSkillSyncResult {
                synced: Vec::new(),
                warnings: vec![
                    "skipped syncing .claude/skills/ab-* because .claude is a symlink not aliasing .agents/skills"
                        .to_string(),
                ],
            });
        }
        Ok(meta) if meta.is_dir() => match fs::symlink_metadata(&claude_skills_dir) {
            Ok(smeta) if smeta.file_type().is_symlink() => {
                if claude_skills_aliases_agents_skills(repo_root) {
                    return Ok(ClaudeSkillSyncResult::default());
                }
                return Ok(ClaudeSkillSyncResult {
                    synced: Vec::new(),
                    warnings: vec![
                        "skipped syncing .claude/skills/ab-* because .claude/skills is a symlink not aliasing .agents/skills"
                            .to_string(),
                    ],
                });
            }
            Ok(_) => {}
            Err(err) if err.kind() == ErrorKind::NotFound => {}
            Err(err) => {
                return Err(err)
                    .with_context(|| format!("failed to inspect {}", claude_skills_dir.display()));
            }
        },
        Ok(_) => {}
        Err(err) if err.kind() == ErrorKind::NotFound => {}
        Err(err) => {
            return Err(err).with_context(|| format!("failed to inspect {}", claude_dir.display()));
        }
    }

    // Handle reverse directory-level alias (e.g., `.agents/skills -> ../.claude/skills`).
    if claude_skills_aliases_agents_skills(repo_root) {
        return Ok(ClaudeSkillSyncResult::default());
    }

    fs::create_dir_all(&claude_skills_dir)
        .with_context(|| format!("failed to create {}", claude_skills_dir.display()))?;

    let agents_skills_dir = repo_root.join(".agents").join("skills");
    let canon_agents_skills = fs::canonicalize(&agents_skills_dir).ok();

    let mut result = ClaudeSkillSyncResult::default();
    for &role in ALL_ROLES {
        let skill_name = format!("ab-{role}");
        let link_path = claude_skills_dir.join(&skill_name);
        let expected_target = claude_skill_link_target(&skill_name);

        match fs::symlink_metadata(&link_path) {
            Err(err) if err.kind() == ErrorKind::NotFound => {
                create_dir_symlink(&expected_target, &link_path)?;
                result.synced.push(skill_name);
            }
            Err(err) => {
                return Err(err)
                    .with_context(|| format!("failed to inspect {}", link_path.display()));
            }
            Ok(meta) if meta.file_type().is_symlink() => {
                let current_target = fs::read_link(&link_path)
                    .with_context(|| format!("failed to read symlink {}", link_path.display()))?;
                if current_target == expected_target {
                    continue;
                }
                if let Some(warning) = removal_guard_warning(
                    &link_path,
                    &skill_name,
                    true,
                    &agents_skills_dir,
                    canon_agents_skills.as_deref(),
                ) {
                    result.warnings.push(warning);
                    continue;
                }
                remove_symlink(&link_path)?;
                create_dir_symlink(&expected_target, &link_path)?;
                result.synced.push(skill_name);
            }
            Ok(meta) => {
                if let Some(warning) = removal_guard_warning(
                    &link_path,
                    &skill_name,
                    false,
                    &agents_skills_dir,
                    canon_agents_skills.as_deref(),
                ) {
                    result.warnings.push(warning);
                    continue;
                }
                if !overwrite {
                    result.warnings.push(format!(
                        "preserved existing non-symlink .claude/skills/{skill_name} (re-run with --overwrite-skills to replace with symlink)"
                    ));
                    continue;
                }
                if meta.is_dir() {
                    fs::remove_dir_all(&link_path).with_context(|| {
                        format!("failed to remove directory {}", link_path.display())
                    })?;
                } else {
                    fs::remove_file(&link_path).with_context(|| {
                        format!("failed to remove file {}", link_path.display())
                    })?;
                }
                create_dir_symlink(&expected_target, &link_path)?;
                result.synced.push(skill_name);
            }
        }
    }

    Ok(result)
}

fn path_entry_exists(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(err) if matches!(err.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
            Ok(false)
        }
        Err(err) => Err(err).with_context(|| format!("failed to inspect {}", path.display())),
    }
}

/// Detects leftover Autobuild 1.x skill artifacts in `.agents/skills/` and `.claude/skills/`
/// (skipping `.claude/skills/` when it aliases `.agents/skills/`).
/// Returns deterministic repo-relative forward-slash paths (e.g. `.agents/skills/.ab-pristine`).
pub fn detect_legacy_1x_skills(repo_root: &Path) -> Result<Vec<String>> {
    let mut found = Vec::new();
    let agents_skills = repo_root.join(".agents").join("skills");

    let pristine_path = agents_skills.join(LEGACY_1X_PRISTINE_DIR);
    if path_entry_exists(&pristine_path)? {
        found.push(format!(".agents/skills/{LEGACY_1X_PRISTINE_DIR}"));
    }

    for &name in LEGACY_1X_SKILL_NAMES {
        if path_entry_exists(&agents_skills.join(name))? {
            found.push(format!(".agents/skills/{name}"));
        }
    }

    if !claude_skills_aliases_agents_skills(repo_root) {
        let claude_skills = repo_root.join(".claude").join("skills");
        for &name in LEGACY_1X_SKILL_NAMES {
            if path_entry_exists(&claude_skills.join(name))? {
                found.push(format!(".claude/skills/{name}"));
            }
        }
    }

    Ok(found)
}

/// Formats a human-readable non-fatal warning when legacy 1.x artifacts are present.
pub fn format_legacy_1x_skills_warning(legacy_entries: &[String]) -> Option<String> {
    if legacy_entries.is_empty() {
        return None;
    }
    Some(format!(
        "detected leftover Autobuild 1.x skill artifact(s) (not deleted automatically; inspect for local customizations and remove manually): {}",
        legacy_entries.join(", ")
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use tempfile::TempDir;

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

        assert_midturn_check_documented(canonical, "director");
        for trigger in ["ab merge approve", "ab build abort", "--waive-verify"] {
            assert!(canonical.contains(trigger));
        }
        assert!(canonical.contains("`--ack` is for interactive sessions only"));
        assert!(canonical.contains("ab msg read <channel> --since <id> --limit <n>"));
    }

    const MIDTURN_HEADING: &str = "## Check for Newer Messages Before Irreversible Actions";

    /// Phrases every coordinator skill's read-only newer-messages check must contain (ADR 011).
    fn assert_midturn_check_documented(skill: &str, role: &str) {
        for phrase in [
            MIDTURN_HEADING,
            "ab --json inbox",
            "pending_wakes",
            "--since <message_id minus 1> --limit 1",
            "`[#<message_id>]`",
            "--limit 50",
            "not as clearance",
            "read-only — never pass `--ack` here",
            "Never run `ab inbox --ack` mid-turn: it retires the wake, so the follow-up turn would never see the message.",
            "Stop signal only.",
        ] {
            assert!(
                skill.contains(phrase),
                "{role} skill must document the mid-turn check; missing `{phrase}`"
            );
        }
    }

    #[test]
    fn lead_skill_documents_turn_budget_churn_escalation() {
        let canonical = include_str!("../skills/lead/SKILL.md");
        assert!(canonical.contains("**Watch your turn budget for churn:**"));
        // Must match the Lead prompt's budget line.
        assert!(canonical.contains("`Turns used: N/B`"));
        assert!(canonical.contains("churning without progress"));
        assert!(canonical.contains("Escalate to `@director` in `#escalations`"));
    }

    #[test]
    fn director_skill_documents_queue_promotion_health_check_and_blocker_guard() {
        let canonical = include_str!("../skills/director/SKILL.md");
        for phrase in [
            "## Queue Promotion",
            "## Health Check",
            "**ORPHANED**",
            "`urgent` > `high` > `normal` > `low`",
            "`max_concurrent_turns`",
            "--ignore-blockers",
            "ab ticket block <id> --by <blocker_id>",
            "never replaces the metadata",
            "no post, and no `ab briefing set`",
            "A `health_check` wake carries no message by design and is never a stop signal",
            "## Intake",
            "ab build start <id> --target ab/<parent>",
            "ab ticket update <id> --status icebox",
            "`ab ticket validate`",
        ] {
            assert!(
                canonical.contains(phrase),
                "director skill missing `{phrase}`"
            );
        }
        // The section heading the skill references must match the prompt section.
        let section = crate::supervisor::health_check::format_health_check_section(
            &crate::supervisor::health_check::HealthCheckSnapshot {
                capacity_used: 0,
                capacity_total: 1,
                queue: vec![],
                builds: vec![],
                only_trigger: true,
            },
            chrono::Utc::now(),
        );
        assert!(section.starts_with("## Health Check\n"));
    }

    #[test]
    fn director_skill_documents_turn_review_notices() {
        let canonical = include_str!("../skills/director/SKILL.md");
        assert!(canonical.contains("**Turn review notices:**"));
        assert!(canonical.contains("let it run"));
        assert!(canonical.contains("nudge `@lead:<slug>`"));
        assert!(canonical.contains("`ab build abort`"));
        // The quoted notice text must track the body the daemon actually posts (ADR 013).
        let quoted = "has used N/B turns. Review whether it is making progress; it keeps running.";
        assert!(canonical.contains(quoted));
        let posted = crate::board::lifecycle::review_notice_body("x", 7, 9);
        assert!(posted.contains(&quoted.replace("N/B", "7/9")), "{posted}");
    }

    #[test]
    fn lead_skill_copies_match_and_document_midturn_check() {
        let canonical = include_str!("../skills/lead/SKILL.md");
        let vendored = include_str!("../.agents/skills/ab-lead/SKILL.md");
        assert_eq!(
            canonical, vendored,
            "skills/lead/SKILL.md and .agents/skills/ab-lead/SKILL.md must stay byte-for-byte identical"
        );

        assert_midturn_check_documented(canonical, "lead");
        assert!(canonical.contains("before posting your merge request to `#merges`"));
        assert!(canonical.contains("#merges"));
        assert!(canonical.contains("ab msg read build-<slug> --since"));
        assert!(canonical.contains(
            "Run the newer-messages check (below) first; if it stops you, end the turn without posting."
        ));
        // The check section sits before Reactive Habits.
        let heading = canonical.find(MIDTURN_HEADING).unwrap();
        assert!(heading < canonical.find("## Reactive Habits").unwrap());

        for repo_specific in ["main-v2", "autobuild-v2", "cargo", "src/", "T-4"] {
            assert!(
                !canonical.contains(repo_specific),
                "lead skill must remain repo-agnostic; found `{repo_specific}`"
            );
        }
    }

    #[test]
    fn specialist_skill_copies_match_and_document_scratch_root_guidance() {
        let pairs = [
            (
                "planner",
                include_str!("../skills/planner/SKILL.md"),
                include_str!("../.agents/skills/ab-planner/SKILL.md"),
            ),
            (
                "coder",
                include_str!("../skills/coder/SKILL.md"),
                include_str!("../.agents/skills/ab-coder/SKILL.md"),
            ),
            (
                "tester",
                include_str!("../skills/tester/SKILL.md"),
                include_str!("../.agents/skills/ab-tester/SKILL.md"),
            ),
        ];
        for (role, canonical, vendored) in pairs {
            assert_eq!(
                canonical, vendored,
                "skills/{role}/SKILL.md and its vendored copy must stay byte-for-byte identical"
            );
            assert_eq!(Some(canonical), default_skill_content(role));
            for phrase in [
                "AB_REPO_ROOT=\"$PWD\" ab init",
                "mktemp -d",
                "inherited `AB_REPO_ROOT` doesn't match",
                "`git init` the scratch directory",
            ] {
                assert!(
                    canonical.contains(phrase),
                    "{role} skill must document scratch AB_REPO_ROOT usage; missing `{phrase}`"
                );
            }
            for repo_specific in ["main-v2", "autobuild-v2", "cargo", "src/"] {
                assert!(
                    !canonical.contains(repo_specific),
                    "{role} skill must remain repo-agnostic; found `{repo_specific}`"
                );
            }
        }
    }

    /// Phrases that must survive verbatim in forge SOPs; each matches an actual CLI example in
    /// the skill text (command and placeholder together, so a reworded example fails loudly).
    const LEAD_CODER_FORGE_PHRASES: &[&str] = &[
        "gh pr create --base <target> --head ab/<slug>",
        "ab build update --pr <url>",
        "git push --force-with-lease origin ab/<slug>",
        "gh run view <run-id> --log-failed",
        "gh pr view <url> --comments",
        "verification evidence",
        "Closes #N",
    ];

    /// Words that would tie a shipped SOP to this repository (or to one forge layout).
    const FORGE_SOP_REPO_SPECIFIC: &[&str] = &[
        "main-v2",
        "autobuild-v2",
        "cargo",
        "src/",
        "origin/main",
        "defrex",
        "T-6",
    ];

    fn assert_forge_sop_repo_agnostic(role: &str, skill: &str) {
        for repo_specific in FORGE_SOP_REPO_SPECIFIC {
            assert!(
                !skill.contains(repo_specific),
                "{role} skill must remain repo-agnostic; found `{repo_specific}`"
            );
        }
    }

    #[test]
    fn lead_and_coder_skills_document_agent_led_pr_workflow() {
        let lead = include_str!("../skills/lead/SKILL.md");
        let coder = include_str!("../skills/coder/SKILL.md");
        for (role, skill) in [("lead", lead), ("coder", coder)] {
            for phrase in LEAD_CODER_FORGE_PHRASES {
                assert!(skill.contains(phrase), "{role} skill missing `{phrase}`");
            }
            assert_forge_sop_repo_agnostic(role, skill);
            assert!(
                !skill.contains("--force "),
                "{role}: never document a bare --force"
            );
        }
        for phrase in [
            "## Pull Request Workflow (forge repos)",
            "gh pr checks <url>",
            "gh run rerun <run-id> --failed",
            "`changes_requested`",
            "`#merges`",
            "stacked PRs",
            "`upstream_unreachable`",
            "ab merge approve <slug> --local",
            "Only the verified `HEAD` may be the PR head.",
            "`sha_mismatch`",
        ] {
            assert!(lead.contains(phrase), "lead skill missing `{phrase}`");
        }
        // The PR section sits with the other workflow sections, before the newer-messages check.
        assert!(
            lead.find("## Pull Request Workflow (forge repos)").unwrap()
                < lead.find(MIDTURN_HEADING).unwrap()
        );
        assert!(coder.contains("## Pull Requests (forge repos)"));
        // The Lead SOP's CI notice wording must keep matching the router's posted text.
        let router = include_str!("forge/router.rs");
        assert!(router.contains("CI failed on {} at `{sha7}`"));
        assert!(router.contains("inspect with `gh run view --log-failed`"));
        assert!(lead.contains("CI failed on PR #n"));
        assert!(router.contains("{} New {} {} by {}{state}{quote}{url}"));
        assert!(lead.contains("New PR #n review by"));
    }

    #[test]
    fn director_skill_documents_forge_landing_and_merge_policy() {
        let director = include_str!("../skills/director/SKILL.md");
        for phrase in [
            "## Pull Requests & Forge Landing",
            "`merge_policy = \"director\"`",
            "`merge_policy = \"human\"`",
            "never `ab merge approve` a PR-backed build",
            "NEEDS YOUR INPUT: <slug> — PR #n ready for review/merge: <url>",
            "ab merge approve <slug> --local",
            "ab merge complete <slug>",
            "ab merge complete <slug> [--force]",
            "[--method <merge|squash|rebase>] [--auto]",
            "stacked PRs",
            "`upstream_unreachable`",
            "`upstream_recovered`",
            "`sha_mismatch`",
            "one PR at a time per target branch",
            "CI green",
        ] {
            assert!(
                director.contains(phrase),
                "director skill missing `{phrase}`"
            );
        }
        assert_forge_sop_repo_agnostic("director", director);
        // Merge-policy names in the SOP must be the ones config validation accepts.
        for policy in ["director", "human"] {
            let mut cfg = crate::config::Config::default();
            cfg.forge.merge_policy = policy.to_string();
            let ctx = crate::forge::PromptForgeContext {
                provider: "github".into(),
                merge_policy: cfg.forge.merge_policy.clone(),
                repo: None,
            };
            assert!(
                ctx.render_section()
                    .contains(&format!("merge_policy: `{policy}`"))
            );
        }
    }

    /// B1 (T-65 plan review): specialist prompts never carry a `## Forge` section, so the
    /// coder/reconciler SOPs must gate on the Lead's assignment or repo state, never on it.
    #[test]
    fn specialist_forge_sops_gate_on_assignment_or_repo_state_not_prompt_section() {
        let specialists = [
            (
                "coder",
                include_str!("../skills/coder/SKILL.md"),
                include_str!("../.agents/skills/ab-coder/SKILL.md"),
            ),
            (
                "reconciler",
                include_str!("../skills/reconciler/SKILL.md"),
                include_str!("../.agents/skills/ab-reconciler/SKILL.md"),
            ),
        ];
        for (role, canonical, vendored) in specialists {
            for (copy, skill) in [("product", canonical), ("vendored", vendored)] {
                for phrase in [
                    "ab build show <slug>",
                    "`pr:`",
                    "[forge] provider",
                    "autobuild.toml",
                    "assignment",
                    "`Forge:`",
                    "keep the build local",
                    "git push --force-with-lease origin ab/<slug>",
                ] {
                    assert!(
                        skill.contains(phrase),
                        "{copy} {role} skill missing `{phrase}`"
                    );
                }
                assert!(
                    !skill.contains("## Forge"),
                    "{copy} {role} skill must not gate on a `## Forge` prompt section"
                );
                assert_forge_sop_repo_agnostic(role, skill);
            }
        }
        let reconciler = include_str!("../skills/reconciler/SKILL.md");
        assert!(reconciler.contains("do not force it; report to the Lead"));

        // The Lead is told to hand forge context to specialists, with local-only precedence.
        let lead = include_str!("../skills/lead/SKILL.md");
        assert!(
            lead.contains("every `coder` and `reconciler` assignment must include a `Forge:` line")
        );
        assert!(lead.contains("keep this build local; do not push or open a PR"));
        assert!(lead.contains("always wins over the repo's provider"));

        // `runner::tests::specialist_prompt_has_no_forge_section_but_keeps_forge_assignment`
        // pins the prompt-side assumption this gate rests on.
    }

    /// Every role's repo-vendored copy (`.agents/skills/ab-<role>`) stays byte-for-byte equal to
    /// the shipped canonical skill (`skills/<role>`), which is what `default_skill_content` embeds.
    #[test]
    fn all_skill_copies_match_canonical() {
        let vendored = [
            (
                "director",
                include_str!("../.agents/skills/ab-director/SKILL.md"),
            ),
            ("lead", include_str!("../.agents/skills/ab-lead/SKILL.md")),
            (
                "planner",
                include_str!("../.agents/skills/ab-planner/SKILL.md"),
            ),
            (
                "plan-reviewer",
                include_str!("../.agents/skills/ab-plan-reviewer/SKILL.md"),
            ),
            ("coder", include_str!("../.agents/skills/ab-coder/SKILL.md")),
            (
                "code-reviewer",
                include_str!("../.agents/skills/ab-code-reviewer/SKILL.md"),
            ),
            (
                "tester",
                include_str!("../.agents/skills/ab-tester/SKILL.md"),
            ),
            (
                "reconciler",
                include_str!("../.agents/skills/ab-reconciler/SKILL.md"),
            ),
        ];
        let roles: Vec<&str> = vendored.iter().map(|(r, _)| *r).collect();
        assert_eq!(roles, ALL_ROLES, "cover every role");
        for (role, copy) in vendored {
            assert_eq!(
                Some(copy),
                default_skill_content(role),
                "skills/{role}/SKILL.md and .agents/skills/ab-{role}/SKILL.md must stay byte-for-byte identical"
            );
        }
    }

    #[test]
    fn all_role_skills_document_ticket_links_and_stay_synced() {
        let skills = [
            (
                "director",
                include_str!("../skills/director/SKILL.md"),
                include_str!("../.agents/skills/ab-director/SKILL.md"),
            ),
            (
                "lead",
                include_str!("../skills/lead/SKILL.md"),
                include_str!("../.agents/skills/ab-lead/SKILL.md"),
            ),
            (
                "planner",
                include_str!("../skills/planner/SKILL.md"),
                include_str!("../.agents/skills/ab-planner/SKILL.md"),
            ),
            (
                "plan-reviewer",
                include_str!("../skills/plan-reviewer/SKILL.md"),
                include_str!("../.agents/skills/ab-plan-reviewer/SKILL.md"),
            ),
            (
                "coder",
                include_str!("../skills/coder/SKILL.md"),
                include_str!("../.agents/skills/ab-coder/SKILL.md"),
            ),
            (
                "code-reviewer",
                include_str!("../skills/code-reviewer/SKILL.md"),
                include_str!("../.agents/skills/ab-code-reviewer/SKILL.md"),
            ),
            (
                "tester",
                include_str!("../skills/tester/SKILL.md"),
                include_str!("../.agents/skills/ab-tester/SKILL.md"),
            ),
            (
                "reconciler",
                include_str!("../skills/reconciler/SKILL.md"),
                include_str!("../.agents/skills/ab-reconciler/SKILL.md"),
            ),
        ];
        assert_eq!(skills.len(), ALL_ROLES.len());
        for (role, canonical, vendored) in skills {
            assert_eq!(
                canonical, vendored,
                "skills/{role}/SKILL.md and its vendored copy must stay byte-for-byte identical"
            );
            assert_eq!(Some(canonical), default_skill_content(role));
            assert!(
                canonical.contains("`[<id>](ticket:<id>)`"),
                "{role} skill must document internal ticket links"
            );
            assert_forge_sop_repo_agnostic(role, canonical);
        }
        for (role, canonical, _) in &skills[..2] {
            for phrase in [
                "## Ticket References",
                "`[<id>: <short title>](ticket:<id>)`",
                "`[#42](ticket:#42)`",
                "`#general` Briefing items (`NEEDS YOUR INPUT` / `FYI`)",
                "ticket bodies",
            ] {
                assert!(
                    canonical.contains(phrase),
                    "{role} skill missing `{phrase}`"
                );
            }
        }
        for (role, canonical, _) in &skills[2..] {
            assert!(
                canonical.contains("in `#build-<slug>` reports"),
                "{role} skill must scope ticket links to build reports"
            );
        }
    }

    /// forge.md §7.1: every role that posts on PRs tags its posts so the host can drop them.
    #[test]
    fn forge_skills_require_agent_attribution() {
        for role in ["lead", "coder", "reconciler", "director"] {
            let skill = default_skill_content(role).unwrap();
            for phrase in [
                "**Tag every PR comment and review.**",
                &format!("`🤖 Autobuild · {role} · <slug>`"),
                "`<!-- autobuild -->`",
                "turn off visible agent identification",
                "Never post untagged",
                "always pass `--body`",
            ] {
                assert!(skill.contains(phrase), "{role} skill missing `{phrase}`");
            }
            assert_forge_sop_repo_agnostic(role, skill);
        }
        // The literals must be the ones the adapter matches on.
        let model = include_str!("../crates/ab-forge-github/src/model.rs");
        assert!(model.contains(r#"first.starts_with("🤖 Autobuild")"#));
        assert!(model.contains(r#"first.contains("<!-- autobuild -->")"#));
        assert!(include_str!("forge/router.rs").contains("ev.agent_authored"));
    }

    #[test]
    fn install_default_skills_vendors_midturn_check() {
        let tmp = TempDir::new().unwrap();
        install_default_skills(tmp.path(), false).unwrap();
        for role in ["director", "lead"] {
            let vendored = fs::read_to_string(
                tmp.path()
                    .join(".agents")
                    .join("skills")
                    .join(format!("ab-{role}"))
                    .join("SKILL.md"),
            )
            .unwrap();
            assert_eq!(Some(vendored.as_str()), default_skill_content(role));
            assert!(vendored.contains(MIDTURN_HEADING));
            assert!(vendored.contains("ab --json inbox"));
        }
    }

    #[test]
    fn legacy_1x_skill_names_do_not_overlap_canonical_2x_roles() {
        assert_eq!(LEGACY_1X_SKILL_NAMES.len(), 14);
        let canonical_2x: Vec<String> = ALL_ROLES.iter().map(|r| format!("ab-{r}")).collect();
        for &legacy in LEGACY_1X_SKILL_NAMES {
            assert!(
                !canonical_2x.iter().any(|c| c == legacy),
                "legacy 1.x skill `{legacy}` must not overlap canonical 2.0 roles"
            );
        }
    }

    #[test]
    fn sync_claude_skills_creates_relative_symlinks_and_is_idempotent() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        install_default_skills(root, false).unwrap();

        let first = sync_claude_skills(root, false).unwrap();
        assert_eq!(first.synced.len(), ALL_ROLES.len());
        assert!(first.warnings.is_empty());

        for &role in ALL_ROLES {
            let skill_name = format!("ab-{role}");
            assert!(first.synced.contains(&skill_name));
            let link = root.join(".claude").join("skills").join(&skill_name);
            let meta = fs::symlink_metadata(&link).unwrap();
            assert!(meta.file_type().is_symlink());
            let expected_target = PathBuf::from("..")
                .join("..")
                .join(".agents")
                .join("skills")
                .join(&skill_name);
            assert_eq!(fs::read_link(&link).unwrap(), expected_target);
            let content = fs::read_to_string(link.join("SKILL.md")).unwrap();
            assert_eq!(content, default_skill_content(role).unwrap());
        }

        // Re-running is idempotent: nothing synced, no warnings.
        let second = sync_claude_skills(root, false).unwrap();
        assert!(second.synced.is_empty());
        assert!(second.warnings.is_empty());
    }

    #[test]
    fn sync_claude_skills_updates_dangling_and_outdated_symlinks_without_overwrite() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        install_default_skills(root, false).unwrap();

        let claude_skills = root.join(".claude").join("skills");
        fs::create_dir_all(&claude_skills).unwrap();

        // Broken / dangling symlink at ab-coder.
        create_dir_symlink(
            Path::new("../../.agents/skills/does-not-exist"),
            &claude_skills.join("ab-coder"),
        )
        .unwrap();

        // Outdated absolute symlink pointing to .agents/skills/ab-lead.
        let abs_lead = root.join(".agents").join("skills").join("ab-lead");
        create_dir_symlink(&abs_lead, &claude_skills.join("ab-lead")).unwrap();

        let res = sync_claude_skills(root, false).unwrap();
        assert!(res.warnings.is_empty());
        assert!(res.synced.contains(&"ab-coder".to_string()));
        assert!(res.synced.contains(&"ab-lead".to_string()));

        assert_eq!(
            fs::read_link(claude_skills.join("ab-coder")).unwrap(),
            PathBuf::from("../../.agents/skills/ab-coder")
        );
        assert_eq!(
            fs::read_link(claude_skills.join("ab-lead")).unwrap(),
            PathBuf::from("../../.agents/skills/ab-lead")
        );
        assert!(abs_lead.join("SKILL.md").exists());
    }

    #[test]
    fn sync_claude_skills_preserves_non_symlink_file_and_dir_until_overwrite() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        install_default_skills(root, false).unwrap();

        let claude_skills = root.join(".claude").join("skills");
        fs::create_dir_all(&claude_skills).unwrap();

        // Regular file at ab-director.
        let custom_file = claude_skills.join("ab-director");
        fs::write(&custom_file, "custom director file").unwrap();

        // Real directory at ab-tester with custom SKILL.md.
        let custom_dir = claude_skills.join("ab-tester");
        fs::create_dir_all(&custom_dir).unwrap();
        fs::write(custom_dir.join("SKILL.md"), "custom tester skill").unwrap();

        // Without overwrite: both preserved, other 6 synced, 2 warnings.
        let res = sync_claude_skills(root, false).unwrap();
        assert_eq!(res.synced.len(), ALL_ROLES.len() - 2);
        assert!(!res.synced.contains(&"ab-director".to_string()));
        assert!(!res.synced.contains(&"ab-tester".to_string()));
        assert_eq!(res.warnings.len(), 2);
        assert!(res.warnings.iter().any(|w| w.contains("ab-director")));
        assert!(res.warnings.iter().any(|w| w.contains("ab-tester")));
        assert!(
            !fs::symlink_metadata(&custom_file)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(
            fs::read_to_string(&custom_file).unwrap(),
            "custom director file"
        );
        assert!(
            !fs::symlink_metadata(&custom_dir)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(
            fs::read_to_string(custom_dir.join("SKILL.md")).unwrap(),
            "custom tester skill"
        );

        // With overwrite: both replaced by valid relative symlinks, no warnings.
        let res_ow = sync_claude_skills(root, true).unwrap();
        assert_eq!(res_ow.synced, vec!["ab-director", "ab-tester"]);
        assert!(res_ow.warnings.is_empty());
        assert_eq!(
            fs::read_link(&custom_file).unwrap(),
            PathBuf::from("../../.agents/skills/ab-director")
        );
        assert_eq!(
            fs::read_link(&custom_dir).unwrap(),
            PathBuf::from("../../.agents/skills/ab-tester")
        );
        assert_eq!(
            fs::read_to_string(custom_dir.join("SKILL.md")).unwrap(),
            default_skill_content("tester").unwrap()
        );
    }

    #[test]
    fn sync_claude_skills_treats_directory_symlink_alias_as_satisfied_even_with_overwrite() {
        // Case 1: `.claude/skills -> ../.agents/skills`
        {
            let tmp = TempDir::new().unwrap();
            let root = tmp.path();
            install_default_skills(root, false).unwrap();
            fs::create_dir_all(root.join(".claude")).unwrap();
            create_dir_symlink(
                Path::new("../.agents/skills"),
                &root.join(".claude").join("skills"),
            )
            .unwrap();

            for overwrite in [false, true] {
                let res = sync_claude_skills(root, overwrite).unwrap();
                assert!(res.synced.is_empty(), "overwrite={overwrite}");
                assert!(res.warnings.is_empty(), "overwrite={overwrite}");
                assert_eq!(
                    fs::read_link(root.join(".claude").join("skills")).unwrap(),
                    PathBuf::from("../.agents/skills")
                );
                for &role in ALL_ROLES {
                    let skill_dir = root
                        .join(".agents")
                        .join("skills")
                        .join(format!("ab-{role}"));
                    assert!(
                        !fs::symlink_metadata(&skill_dir)
                            .unwrap()
                            .file_type()
                            .is_symlink()
                    );
                    assert_eq!(
                        fs::read_to_string(skill_dir.join("SKILL.md")).unwrap(),
                        default_skill_content(role).unwrap()
                    );
                }
            }

            // Legacy detection does not double-report through the alias.
            fs::create_dir_all(root.join(".agents").join("skills").join("ab-plan")).unwrap();
            let legacy = detect_legacy_1x_skills(root).unwrap();
            assert_eq!(legacy, vec![".agents/skills/ab-plan"]);
        }

        // Case 2: `.claude -> .agents`
        {
            let tmp = TempDir::new().unwrap();
            let root = tmp.path();
            install_default_skills(root, false).unwrap();
            create_dir_symlink(Path::new(".agents"), &root.join(".claude")).unwrap();

            for overwrite in [false, true] {
                let res = sync_claude_skills(root, overwrite).unwrap();
                assert!(res.synced.is_empty(), "overwrite={overwrite}");
                assert!(res.warnings.is_empty(), "overwrite={overwrite}");
                for &role in ALL_ROLES {
                    let skill_md = root
                        .join(".agents")
                        .join("skills")
                        .join(format!("ab-{role}"))
                        .join("SKILL.md");
                    assert_eq!(
                        fs::read_to_string(&skill_md).unwrap(),
                        default_skill_content(role).unwrap()
                    );
                }
            }
        }

        // Case 3: Reverse alias `.agents/skills -> ../.claude/skills`
        {
            let tmp = TempDir::new().unwrap();
            let root = tmp.path();
            fs::create_dir_all(root.join(".claude").join("skills")).unwrap();
            fs::create_dir_all(root.join(".agents")).unwrap();
            create_dir_symlink(
                Path::new("../.claude/skills"),
                &root.join(".agents").join("skills"),
            )
            .unwrap();
            install_default_skills(root, false).unwrap();

            let res = sync_claude_skills(root, true).unwrap();
            assert!(res.synced.is_empty());
            assert!(res.warnings.is_empty());
            for &role in ALL_ROLES {
                let skill_md = root
                    .join(".claude")
                    .join("skills")
                    .join(format!("ab-{role}"))
                    .join("SKILL.md");
                assert_eq!(
                    fs::read_to_string(&skill_md).unwrap(),
                    default_skill_content(role).unwrap()
                );
            }
        }
    }

    #[test]
    fn sync_claude_skills_warns_and_skips_external_and_dangling_claude_symlinks() {
        let non_claude_cfg = Config::from_toml_bytes(
            b"base_branch = \"main\"\n[director]\nrunner = \"agy\"\n[roles.default]\nrunner = \"agy\"\n",
            Path::new("autobuild.toml"),
        )
        .unwrap();

        // Case A: `.claude` symlinked to an external temp directory outside the repo.
        {
            let tmp = TempDir::new().unwrap();
            let ext = TempDir::new().unwrap();
            let root = tmp.path();
            install_default_skills(root, false).unwrap();
            create_dir_symlink(ext.path(), &root.join(".claude")).unwrap();

            assert!(should_sync_claude_skills(root, &non_claude_cfg));
            let res = sync_claude_skills(root, true).unwrap();
            assert!(res.synced.is_empty());
            assert_eq!(res.warnings.len(), 1);
            assert!(res.warnings[0].contains(".claude"));
            assert!(
                fs::read_dir(ext.path()).unwrap().next().is_none(),
                "must not write anything inside external symlink target"
            );
        }

        // Case B: `.claude` is a dangling symlink (even with non-claude config).
        {
            let tmp = TempDir::new().unwrap();
            let root = tmp.path();
            install_default_skills(root, false).unwrap();
            create_dir_symlink(Path::new("does-not-exist"), &root.join(".claude")).unwrap();

            assert!(should_sync_claude_skills(root, &non_claude_cfg));
            let res = sync_claude_skills(root, false).unwrap();
            assert!(res.synced.is_empty());
            assert_eq!(res.warnings.len(), 1);
            assert!(res.warnings[0].contains(".claude"));
        }

        // Case C: `.claude` is a real dir and `.claude/skills` is a dangling symlink.
        {
            let tmp = TempDir::new().unwrap();
            let root = tmp.path();
            install_default_skills(root, false).unwrap();
            fs::create_dir_all(root.join(".claude")).unwrap();
            create_dir_symlink(
                Path::new("../nonexistent-skills"),
                &root.join(".claude").join("skills"),
            )
            .unwrap();

            let res = sync_claude_skills(root, true).unwrap();
            assert!(res.synced.is_empty());
            assert_eq!(res.warnings.len(), 1);
            assert!(res.warnings[0].contains(".claude/skills"));
        }
    }

    #[test]
    fn sync_claude_skills_preserves_per_entry_reverse_symlink_under_overwrite() {
        // H1: `.agents/skills/ab-director -> ../../.claude/skills/ab-director` with a real
        // directory at `.claude/skills/ab-director`. Under overwrite=true, must NOT remove
        // `.claude/skills/ab-director` or create a self-referential symlink loop.
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();

        let claude_director = root.join(".claude").join("skills").join("ab-director");
        fs::create_dir_all(&claude_director).unwrap();
        fs::write(
            claude_director.join("SKILL.md"),
            "hand-migrated director skill",
        )
        .unwrap();

        let agents_skills = root.join(".agents").join("skills");
        fs::create_dir_all(&agents_skills).unwrap();
        create_dir_symlink(
            Path::new("../../.claude/skills/ab-director"),
            &agents_skills.join("ab-director"),
        )
        .unwrap();

        install_default_skills(root, false).unwrap();

        let res = sync_claude_skills(root, true).unwrap();
        assert!(!res.synced.contains(&"ab-director".to_string()));
        assert_eq!(res.synced.len(), ALL_ROLES.len() - 1);
        assert_eq!(res.warnings.len(), 1);
        assert!(res.warnings[0].contains("ab-director"));

        // Real directory and SKILL.md survive untouched.
        let meta = fs::symlink_metadata(&claude_director).unwrap();
        assert!(meta.is_dir() && !meta.file_type().is_symlink());
        assert_eq!(
            fs::read_to_string(claude_director.join("SKILL.md")).unwrap(),
            "hand-migrated director skill"
        );
    }

    #[test]
    fn detect_legacy_1x_skills_finds_pristine_dirs_files_and_dangling_symlinks_only() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        install_default_skills(root, false).unwrap();

        let agents_skills = root.join(".agents").join("skills");
        let claude_skills = root.join(".claude").join("skills");
        fs::create_dir_all(agents_skills.join(".ab-pristine")).unwrap();
        fs::create_dir_all(agents_skills.join("ab-plan")).unwrap();
        fs::create_dir_all(agents_skills.join("verify-acceptance")).unwrap();
        fs::create_dir_all(&claude_skills).unwrap();
        create_dir_symlink(
            Path::new("../../.agents/skills/ab-tickets"),
            &claude_skills.join("ab-tickets"),
        )
        .unwrap();

        let detected = detect_legacy_1x_skills(root).unwrap();
        assert_eq!(
            detected,
            vec![
                ".agents/skills/.ab-pristine",
                ".agents/skills/ab-plan",
                ".claude/skills/ab-tickets",
            ]
        );

        let warning = format_legacy_1x_skills_warning(&detected).unwrap();
        assert!(warning.contains(".agents/skills/.ab-pristine"));
        assert!(warning.contains(".agents/skills/ab-plan"));
        assert!(warning.contains(".claude/skills/ab-tickets"));
        assert!(warning.contains("not deleted automatically"));

        // Verify nothing was deleted.
        assert!(agents_skills.join(".ab-pristine").exists());
        assert!(agents_skills.join("ab-plan").exists());
        assert!(fs::symlink_metadata(claude_skills.join("ab-tickets")).is_ok());
        assert!(agents_skills.join("verify-acceptance").exists());
        assert!(agents_skills.join("ab-director").exists());

        assert!(format_legacy_1x_skills_warning(&[]).is_none());
    }
}
