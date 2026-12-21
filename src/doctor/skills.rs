//! `skills` checks against the selected layout's tree (`.autobuild/skills` personal,
//! `.agents/skills` shared): installation, baseline drift, `ab skills upgrade --check` rules,
//! leftover 1.x skills, 1.x `ab-guide` and `ab-tickets` content, and (shared only) `.claude/skills/ab-*` link
//! health. On a dual-primary conflict every check is `skipped`.

use std::fs;
use std::io::ErrorKind;
use std::path::Path;

use super::{Category, Check, Ctx, Status};
use crate::skill_upgrade;
use crate::skills::{
    LIVE_SKILLS_DIR, SkillDistribution, claude_skill_link_target,
    claude_skills_aliases_agents_skills, detect_legacy_1x_guide_in, detect_legacy_1x_skills_in,
    detect_legacy_1x_tickets_in, distributed_skill_names,
};

const CAT: Category = Category::Skills;

/// Every `skills.*` check id, in report order (emitted `skipped` on a conflict).
const CONFLICT_SKIPPED: &[&str] = &[
    "skills.installed",
    "skills.drift",
    "skills.check",
    "skills.legacy_1x",
    "skills.ab_guide_1x",
    "skills.ab_tickets_1x",
    "skills.claude_links",
];

pub(super) fn checks(ctx: &Ctx<'_>) -> Vec<Check> {
    let root = ctx.root;
    let Ok(layout) = ctx.layout.layout() else {
        return CONFLICT_SKIPPED
            .iter()
            .map(|id| {
                Check::new(
                    CAT,
                    *id,
                    Status::Skipped,
                    "resolve the dual-primary conflict first",
                )
            })
            .collect();
    };
    let tree = layout.skill_tree();
    let live_rel = tree.live_rel();
    let live = tree.live_dir();
    let mut checks = Vec::new();
    if let Some(config) = &ctx.config {
        for (name, role) in &config.roles {
            if role.kind.is_some() && role.enabled.unwrap_or(true) {
                if let Ok(Some(path)) = crate::skills::custom_skill_path(&layout, name, role)
                    && let Err(err) = fs::read_to_string(&path)
                {
                    checks.push(Check::new(
                        CAT,
                        format!("skills.custom.{name}.file"),
                        Status::Warn,
                        format!("{}: {err}", path.display()),
                    ));
                }
                let result = crate::skills::load_custom_skill(&layout, name, role);
                checks.push(Check::new(
                    CAT,
                    format!("skills.custom.{name}"),
                    if result.is_ok() {
                        Status::Ok
                    } else {
                        Status::Error
                    },
                    match result {
                        Ok(_) => format!("custom role {name} source readable"),
                        Err(e) => e.to_string(),
                    },
                ));
            }
        }
    }
    let dist = SkillDistribution::embedded();

    // 1. Installation.
    let names = distributed_skill_names();
    let missing: Vec<String> = names
        .iter()
        .filter(|name| fs::symlink_metadata(live.join(name)).is_err())
        .cloned()
        .collect();
    let none_installed = missing.len() == names.len();
    checks.push(if missing.is_empty() {
        Check::new(
            CAT,
            "skills.installed",
            Status::Ok,
            format!(
                "all {} Autobuild skills are vendored in {live_rel}/",
                names.len()
            ),
        )
    } else {
        let check = Check::new(
            CAT,
            "skills.installed",
            Status::Error,
            if none_installed {
                format!("no Autobuild skills are vendored in {live_rel}/")
            } else {
                format!(
                    "{} of {} Autobuild skills are missing",
                    missing.len(),
                    names.len()
                )
            },
        )
        .detail(
            missing
                .iter()
                .map(|m| format!("{live_rel}/{m}"))
                .collect::<Vec<_>>()
                .join("\n"),
        );
        let check = if super::fresh_non_git(root, ctx.layout) {
            check.hint(super::NON_GIT_INIT_HINT)
        } else {
            check
                .hint("run `ab init` (it never overwrites edited skills)")
                .commands(vec!["ab init".to_string()])
        };
        if none_installed {
            check.uninitialized()
        } else {
            check
        }
    });

    // 2. Baseline drift (`ab skills upgrade` pending).
    checks.push(if none_installed {
        Check::new(
            CAT,
            "skills.drift",
            Status::Skipped,
            "no Autobuild skills are vendored",
        )
    } else {
        match skill_upgrade::pending_upgrade(&tree, &dist) {
            Ok(drift) if drift.is_empty() => Check::new(
                CAT,
                "skills.drift",
                Status::Ok,
                "skill baselines match this release",
            ),
            Ok(drift) => Check::new(
                CAT,
                "skills.drift",
                Status::Warn,
                format!(
                    "{} skill(s) have a pending upgrade to this release's defaults",
                    drift.len()
                ),
            )
            .detail(
                drift
                    .iter()
                    .map(|d| format!("{} ({})", d.skill, d.kind.label()))
                    .collect::<Vec<_>>()
                    .join("\n"),
            )
            .hint("merge the new defaults into the vendored skills")
            .commands(vec!["ab skills upgrade".to_string()]),
            Err(err) => Check::new(
                CAT,
                "skills.drift",
                Status::Error,
                "cannot inspect the vendored skills' baselines",
            )
            .detail(format!("{err:#}")),
        }
    });

    // Shared by checks 3, 5 and 5b: the `skills.check` rules cannot see a 1.x guide or tickets
    // skill.
    let guide_1x = detect_legacy_1x_guide_in(&tree);
    let tickets_1x = detect_legacy_1x_tickets_in(&tree);
    let content_1x: Vec<(&str, &str)> = [
        ("ab-guide", "skills.ab_guide_1x", &guide_1x),
        ("ab-tickets", "skills.ab_tickets_1x", &tickets_1x),
    ]
    .into_iter()
    .filter(|(_, _, found)| matches!(found, Ok(found) if !found.is_empty()))
    .map(|(skill, id, _)| (skill, id))
    .collect();

    // 3. `ab skills upgrade --check` rules other than `baseline` (covered by drift above).
    checks.push(if none_installed {
        Check::new(
            CAT,
            "skills.check",
            Status::Skipped,
            "no Autobuild skills are vendored",
        )
    } else {
        match skill_upgrade::check(&tree, &dist, Some(root)) {
            Ok(report) => {
                let violations: Vec<String> = report
                    .violations
                    .iter()
                    .filter(|v| v.rule != "baseline")
                    .map(|v| format!("{} [{}]: {}", v.path, v.rule, v.problem))
                    .collect();
                if violations.is_empty() && !content_1x.is_empty() {
                    let skills: Vec<&str> = content_1x.iter().map(|(skill, _)| *skill).collect();
                    let ids: Vec<String> =
                        content_1x.iter().map(|(_, id)| format!("`{id}`")).collect();
                    Check::new(
                        CAT,
                        "skills.check",
                        Status::Info,
                        format!(
                            "vendored skills pass `ab skills upgrade --check`, but those rules do not detect a 1.x {} (see {})",
                            skills.join(" or "),
                            ids.join(", ")
                        ),
                    )
                } else if violations.is_empty() {
                    Check::new(
                        CAT,
                        "skills.check",
                        Status::Ok,
                        "vendored skills pass `ab skills upgrade --check`",
                    )
                } else {
                    Check::new(
                        CAT,
                        "skills.check",
                        Status::Error,
                        format!(
                            "{} `ab skills upgrade --check` violation(s)",
                            violations.len()
                        ),
                    )
                    .detail(violations.join("\n"))
                    .hint("resolve conflict markers and fix the listed files, then re-run")
                    .commands(vec!["ab skills upgrade --check".to_string()])
                }
            }
            Err(err) => Check::new(
                CAT,
                "skills.check",
                Status::Error,
                "cannot run the skill checks",
            )
            .detail(format!("{err:#}")),
        }
    });

    // 4. Leftover 1.x skills.
    match detect_legacy_1x_skills_in(&tree) {
        Ok(found) if found.is_empty() => {}
        Ok(found) => checks.push(
            Check::new(
                CAT,
                "skills.legacy_1x",
                Status::Warn,
                format!("{} leftover Autobuild 1.x skill artifact(s)", found.len()),
            )
            .detail(found.join("\n"))
            .hint(
                "move any customizations into the matching 2.0 skill's `## Repository Customizations`, then delete them; see the ab-guide skill's `references/migrate-1x.md` (\"Skills\")",
            )
            .legacy(),
        ),
        Err(err) => checks.push(
            Check::new(
                CAT,
                "skills.legacy_1x",
                Status::Error,
                "cannot scan for leftover 1.x skills",
            )
            .detail(format!("{err:#}")),
        ),
    }

    // 5. 1.x `ab-guide` content under the 2.0 name.
    match guide_1x {
        Ok(found) if found.is_empty() => {}
        Ok(found) => checks.push(
            Check::new(
                CAT,
                "skills.ab_guide_1x",
                Status::Error,
                "the vendored ab-guide is the Autobuild 1.x guide; agents will read wrong guidance",
            )
            .detail(found.join("\n"))
            .hint(
                "replace it with the 2.0 guide; see the \"Replace a 1.x `ab-guide`\" steps in the 2.0 guide's `references/migrate-1x.md` (`ab init --overwrite-skills` replaces every vendored skill)",
            )
            .legacy(),
        ),
        Err(err) => checks.push(
            Check::new(
                CAT,
                "skills.ab_guide_1x",
                Status::Error,
                "cannot inspect ab-guide",
            )
            .detail(format!("{err:#}")),
        ),
    }

    // 5b. 1.x `ab-tickets` content under the 2.0 name.
    match tickets_1x {
        Ok(found) if found.is_empty() => {}
        Ok(found) => checks.push(
            Check::new(
                CAT,
                "skills.ab_tickets_1x",
                Status::Error,
                "the vendored ab-tickets is the Autobuild 1.x tickets skill; agents will read wrong guidance",
            )
            .detail(found.join("\n"))
            .hint(
                "replace it with the 2.0 skill; see the \"Replace a 1.x `ab-tickets`\" steps in the 2.0 guide's `references/migrate-1x.md` (`ab init --overwrite-skills` replaces every vendored skill)",
            )
            .legacy(),
        ),
        Err(err) => checks.push(
            Check::new(
                CAT,
                "skills.ab_tickets_1x",
                Status::Error,
                "cannot inspect ab-tickets",
            )
            .detail(format!("{err:#}")),
        ),
    }

    // 6. `.claude/skills/ab-*` links: shared only (never part of a personal setup).
    if !layout.claude_links() {
        return checks;
    }
    let claude_present = fs::symlink_metadata(root.join(".claude")).is_ok();
    let uses_claude = ctx.config.as_ref().is_some_and(|c| c.uses_claude_runner());
    if claude_present || uses_claude {
        checks.push(claude_links(root));
    }

    checks
}

/// Read-only mirror of `sync_claude_skills`'s cases.
pub(super) fn claude_links(root: &Path) -> Check {
    let id = "skills.claude_links";
    let claude = root.join(".claude");
    let claude_skills = claude.join("skills");
    let link_meta = |p: &Path| fs::symlink_metadata(p).map(|m| m.file_type().is_symlink());
    for (dir, label) in [(&claude, ".claude"), (&claude_skills, ".claude/skills")] {
        if let Ok(true) = link_meta(dir) {
            return if claude_skills_aliases_agents_skills(root) {
                Check::new(
                    CAT,
                    id,
                    Status::Ok,
                    format!("{label} aliases {LIVE_SKILLS_DIR}"),
                )
            } else {
                Check::new(
                    CAT,
                    id,
                    Status::Warn,
                    format!(
                        "{label} is a symlink that does not alias {LIVE_SKILLS_DIR}; ab-* links are not managed"
                    ),
                )
            };
        }
    }
    if claude_skills_aliases_agents_skills(root) {
        return Check::new(
            CAT,
            id,
            Status::Ok,
            format!(".claude/skills aliases {LIVE_SKILLS_DIR}"),
        );
    }

    let mut worst = Status::Ok;
    let mut lines = Vec::new();
    let mut bump = |status: Status, line: String, worst: &mut Status| {
        *worst = (*worst).max(status);
        lines.push(line);
    };
    for name in distributed_skill_names() {
        let link = claude_skills.join(&name);
        let agents_entry = root.join(LIVE_SKILLS_DIR).join(&name);
        match fs::symlink_metadata(&link) {
            Err(err) if matches!(err.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
                bump(
                    Status::Warn,
                    format!(".claude/skills/{name}: missing"),
                    &mut worst,
                );
            }
            Err(err) => bump(
                Status::Warn,
                format!(".claude/skills/{name}: cannot inspect ({err})"),
                &mut worst,
            ),
            Ok(meta) if meta.file_type().is_symlink() => {
                let target = fs::read_link(&link).ok();
                let resolves_same = matches!(
                    (fs::canonicalize(&link), fs::canonicalize(&agents_entry)),
                    (Ok(a), Ok(b)) if a == b
                );
                if target.as_deref() == Some(claude_skill_link_target(&name).as_path()) {
                    if fs::metadata(&link).is_err() {
                        bump(
                            Status::Warn,
                            format!(
                                ".claude/skills/{name}: dangling (the vendored skill is missing)"
                            ),
                            &mut worst,
                        );
                    }
                } else if !resolves_same {
                    bump(
                        Status::Warn,
                        format!(
                            ".claude/skills/{name}: points to {} instead of {}",
                            target
                                .map(|t| t.display().to_string())
                                .unwrap_or_else(|| "?".to_string()),
                            claude_skill_link_target(&name).display()
                        ),
                        &mut worst,
                    );
                }
            }
            Ok(_) => bump(
                Status::Info,
                format!(
                    ".claude/skills/{name}: a preserved non-symlink entry; it won't receive skill upgrades"
                ),
                &mut worst,
            ),
        }
    }
    let check = match worst {
        Status::Ok => Check::new(
            CAT,
            id,
            Status::Ok,
            format!(".claude/skills/ab-* link to {LIVE_SKILLS_DIR}/"),
        ),
        Status::Info => Check::new(
            CAT,
            id,
            Status::Info,
            ".claude/skills has preserved non-symlink ab-* entries",
        )
        .hint("to link it, save any Claude-only content, delete the entry and re-run `ab init`"),
        _ => Check::new(
            CAT,
            id,
            worst,
            ".claude/skills/ab-* links are missing or wrong",
        )
        .hint("run `ab init` to (re)create the links")
        .commands(vec!["ab init".to_string()]),
    };
    check.detail(lines.join("\n"))
}
