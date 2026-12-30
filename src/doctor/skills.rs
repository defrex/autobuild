//! `skills` checks against the selected layout's tree (`.autobuild/skills` personal,
//! `.agents/skills` shared): installation, baseline drift, `ab skills upgrade --check` rules,
//! leftover 1.x skills, 1.x `ab-guide` and `ab-tickets` content, and (shared only) `.claude/skills/ab-*` link
//! health. On a dual-primary conflict every check is `skipped`. Outside the tree:
//! `skills.user_skills` (the `ab skills install --user` copy under `$HOME`) and, in a personal
//! setup, `skills.local_links` (`ab skills install --local` links) (setup §5).

use std::fs;
use std::io::ErrorKind;
use std::path::Path;

use super::{Category, Check, Ctx, Status};
use crate::config::LayoutKind;
use crate::external_skills::{self, ClaudeDir, claude_dir, claude_present};
use crate::skill_fs;
use crate::skill_upgrade;
use crate::skills::{
    self as skills_mod, LIVE_SKILLS_DIR, SkillDistribution, SkillTree, claude_skill_link_target,
    claude_skills_aliases_agents_skills, detect_legacy_1x_guide_in, detect_legacy_1x_skills_in,
    detect_legacy_1x_tickets_in, distributed_skill_names, non_role_skill_names,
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
    "skills.user_skills",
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
                // Built-in skill keys resolve through load_skill (ab-<key>), not a
                // custom directory. Installation and drift are checked below.
                let builtin = role
                    .skill
                    .as_deref()
                    .is_some_and(|s| crate::skills::ALL_ROLES.contains(&s));
                if !builtin
                    && let Ok(Some(path)) = crate::skills::custom_skill_path(&layout, name, role)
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
                if builtin && result.is_ok() {
                    continue;
                }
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

    // 5c. External-agent discovery (setup §5).
    let personal = layout.kind() == LayoutKind::Personal;
    let local = if personal { local_links(ctx) } else { None };
    checks.extend(user_skills(ctx, personal, local.is_some()));
    checks.extend(local);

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
    for (status, line) in link_findings(root, &distributed_skill_names()) {
        worst = worst.max(status);
        lines.push(line);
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

/// Per-entry findings for `.claude/skills/<name>` → `../../.agents/skills/<name>` links under
/// `root` (a checkout or `$HOME`): missing, dangling or wrong links `warn`; a non-symlink entry
/// `info`. Exact, resolving links have no finding.
fn link_findings(root: &Path, names: &[String]) -> Vec<(Status, String)> {
    let claude_skills = root.join(".claude").join("skills");
    let mut out = Vec::new();
    for name in names {
        let link = claude_skills.join(name);
        let agents_entry = root.join(LIVE_SKILLS_DIR).join(name);
        match fs::symlink_metadata(&link) {
            Err(err) if matches!(err.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
                out.push((Status::Warn, format!(".claude/skills/{name}: missing")));
            }
            Err(err) => out.push((
                Status::Warn,
                format!(".claude/skills/{name}: cannot inspect ({err})"),
            )),
            Ok(meta) if meta.file_type().is_symlink() => {
                let target = fs::read_link(&link).ok();
                let resolves_same = matches!(
                    (fs::canonicalize(&link), fs::canonicalize(&agents_entry)),
                    (Ok(a), Ok(b)) if a == b
                );
                if target.as_deref() == Some(claude_skill_link_target(name).as_path()) {
                    if fs::metadata(&link).is_err() {
                        out.push((
                            Status::Warn,
                            format!(
                                ".claude/skills/{name}: dangling (the vendored skill is missing)"
                            ),
                        ));
                    }
                } else if !resolves_same {
                    out.push((
                        Status::Warn,
                        format!(
                            ".claude/skills/{name}: points to {} instead of {}",
                            target
                                .map(|t| t.display().to_string())
                                .unwrap_or_else(|| "?".to_string()),
                            claude_skill_link_target(name).display()
                        ),
                    ));
                }
            }
            Ok(_) => out.push((
                Status::Info,
                format!(
                    ".claude/skills/{name}: a preserved non-symlink entry; it won't receive skill upgrades"
                ),
            )),
        }
    }
    out
}

const USER_INSTALL: &str = "ab skills install --user";
const LOCAL_INSTALL: &str = "ab skills install --local";

/// `skills.user_skills`: the `ab skills install --user` copy in `$HOME/.agents/skills/`. Installed:
/// `ok`, or `warn` on drift, a missing live file, or unhealthy `$HOME/.claude/skills/` links
/// (never `error`, never `info`). Not installed: `info` with the choices in a personal setup
/// without `--local` links (the only `info`, which the setup prompt keys on), else not emitted.
/// `skipped` without a usable `HOME`.
fn user_skills(ctx: &Ctx<'_>, personal: bool, local_links: bool) -> Option<Check> {
    let id = "skills.user_skills";
    let home = match external_skills::home_dir((ctx.env.var)("HOME").map(Into::into)) {
        Ok(home) => home,
        Err(err) => {
            return Some(Check::new(
                CAT,
                id,
                Status::Skipped,
                format!("cannot check user-level skills: {err}"),
            ));
        }
    };
    let dist = SkillDistribution::non_role();
    let names = non_role_skill_names();
    let tree = SkillTree::shared(&home);
    if !external_skills::user::is_installed(&home) {
        if !personal || local_links {
            return None;
        }
        return Some(
            Check::new(
                CAT,
                id,
                Status::Info,
                "outside coding agents cannot discover ab-guide and ab-tickets in this personal setup",
            )
            .hint(format!(
                "choose one (or skip): `{USER_INSTALL}` (recommended: a user-level copy for every repository), `ab init --shared` (commit the setup for the team), or `{LOCAL_INSTALL}` (Git-ignored links in this repository only)"
            ))
            .commands(vec![USER_INSTALL.to_string()]),
        );
    }

    let mut lines: Vec<String> = Vec::new();
    let mut fixable = false;
    match skill_upgrade::pending_upgrade(&tree, &dist) {
        Ok(drift) => {
            for d in &drift {
                lines.push(format!(
                    "~/{LIVE_SKILLS_DIR}/{} ({})",
                    d.skill,
                    d.kind.label()
                ));
                fixable = true;
            }
        }
        Err(err) => {
            lines.push(format!("cannot inspect the baselines: {err:#}"));
            fixable = true;
        }
    }
    for skill in dist.skills() {
        for rel in dist.files(skill).expect("distributed skill").keys() {
            let path = format!("{LIVE_SKILLS_DIR}/{skill}/{rel}");
            match skill_fs::probe_file(&home, &path) {
                Ok(true) => {}
                Ok(false) => {
                    lines.push(format!("~/{path}: missing live file"));
                    fixable = true;
                }
                Err(fault) => {
                    lines.push(format!("~/{fault}"));
                    fixable = true;
                }
            }
        }
    }
    if claude_present(&home) {
        match claude_dir(&home) {
            Ok(ClaudeDir::Aliased | ClaudeDir::Absent) => {}
            Ok(ClaudeDir::Foreign(rel)) | Ok(ClaudeDir::NotADir(rel)) => {
                lines.push(format!(
                    "~/{rel} is not a directory aliasing or holding links to ~/{LIVE_SKILLS_DIR}; Claude Code links are not managed"
                ));
            }
            Ok(ClaudeDir::Real) => {
                for (status, line) in link_findings(&home, &names) {
                    if status == Status::Info {
                        lines.push(format!("~/{line} (remove it, then run `{USER_INSTALL}`)"));
                    } else {
                        lines.push(format!("~/{line}"));
                        fixable = true;
                    }
                }
            }
            Err(err) => {
                lines.push(format!("cannot inspect ~/.claude: {err}"));
            }
        }
    }
    if lines.is_empty() {
        return Some(Check::new(
            CAT,
            id,
            Status::Ok,
            format!("ab-guide and ab-tickets are installed and current in ~/{LIVE_SKILLS_DIR}/"),
        ));
    }
    let check = Check::new(
        CAT,
        id,
        Status::Warn,
        format!("the user-level skills in ~/{LIVE_SKILLS_DIR}/ need attention"),
    )
    .detail(lines.join("\n"));
    Some(if fixable {
        check
            .hint(format!(
                "run `{USER_INSTALL}` to refresh them (edited files are kept unless you pass `--force`)"
            ))
            .commands(vec![USER_INSTALL.to_string()])
    } else {
        check.hint("fix the listed entries by hand; Autobuild never writes through them")
    })
}

/// `skills.local_links` (personal only): emitted when any exact `ab skills install --local` link
/// exists. `ok` when every expected link is exact, resolves, is ignored and untracked; else `warn`.
fn local_links(ctx: &Ctx<'_>) -> Option<Check> {
    let id = "skills.local_links";
    let root = ctx.root;
    let names = non_role_skill_names();
    let present: Vec<String> = skills_mod::LOCAL_LINK_DIRS
        .iter()
        .flat_map(|dir| names.iter().map(move |n| format!("{dir}/{n}")))
        .filter(|rel| skills_mod::is_local_discovery_link(root, rel))
        .collect();
    if present.is_empty() {
        return None;
    }
    let mut lines: Vec<String> = Vec::new();
    let mut expected: Vec<String> = names
        .iter()
        .map(|n| format!("{LIVE_SKILLS_DIR}/{n}"))
        .collect();
    let claude_wanted = claude_present(root)
        || ctx.config.as_ref().is_some_and(|c| c.uses_claude_runner())
        || present.iter().any(|p| p.starts_with(".claude/"));
    if claude_wanted {
        match claude_dir(root) {
            Ok(ClaudeDir::Absent | ClaudeDir::Real) => {
                expected.extend(names.iter().map(|n| format!(".claude/skills/{n}")));
            }
            Ok(ClaudeDir::Aliased) => {}
            Ok(ClaudeDir::Foreign(rel) | ClaudeDir::NotADir(rel)) => lines.push(format!(
                "`{rel}` is a symlink (or not a directory) not aliasing `.agents/skills`; Claude Code links are not managed"
            )),
            Err(err) => lines.push(format!("cannot inspect .claude: {err}")),
        }
    }
    let informational = lines.len();
    let refs: Vec<&str> = expected.iter().map(String::as_str).collect();
    let tracked = crate::git::tracked_paths(root, &refs);
    for rel in &expected {
        let name = rel.rsplit('/').next().unwrap_or(rel);
        if !skills_mod::is_local_discovery_link(root, rel) {
            lines.push(format!(
                "{rel}: missing or not an exact link to {}",
                skills_mod::local_link_target(name).display()
            ));
            continue;
        }
        if fs::metadata(root.join(rel)).is_err() {
            lines.push(format!(
                "{rel}: dangling (.autobuild/skills/{name} is missing)"
            ));
        }
        if crate::git::is_ignored(root, rel) != Some(true) {
            lines.push(format!("{rel}: not ignored by Git"));
        }
        match &tracked {
            Ok(t) if t.iter().any(|p| p == rel) => lines.push(format!("{rel}: tracked by Git")),
            Ok(_) => {}
            Err(err) => lines.push(format!(
                "{rel}: cannot check whether Git tracks it ({err:#})"
            )),
        }
    }
    if lines.len() == informational {
        return Some(
            Check::new(
                CAT,
                id,
                Status::Ok,
                format!(
                    "{} `--local` discovery link(s) into .autobuild/skills/ are intact and ignored",
                    expected.len()
                ),
            )
            .detail(lines.join("\n")),
        );
    }
    Some(
        Check::new(
            CAT,
            id,
            Status::Warn,
            "the `--local` discovery links are broken, incomplete or not ignored",
        )
        .detail(lines.join("\n"))
        .hint(format!(
            "re-run `{LOCAL_INSTALL}` (or `ab skills uninstall --local` to remove them)"
        ))
        .commands(vec![LOCAL_INSTALL.to_string()]),
    )
}
