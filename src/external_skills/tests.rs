use std::ffi::OsString;
use std::fs;
use std::os::unix::fs::symlink;
use std::path::Path;
use std::process::Command;

use tempfile::TempDir;

use super::*;
use crate::config::Config;
use crate::init::{InitOptions, run_mechanical};
use crate::skills::SkillDistribution;

fn v1() -> SkillDistribution {
    SkillDistribution::from_files([
        ("ab-guide", "SKILL.md", "v1\n"),
        ("ab-guide", "references/a.md", "a\n"),
        ("ab-guide", "references/c.md", "c\n"),
        ("ab-tickets", "SKILL.md", "t1\n"),
    ])
}

fn v2() -> SkillDistribution {
    SkillDistribution::from_files([
        ("ab-guide", "SKILL.md", "v2\n"),
        ("ab-guide", "references/b.md", "b\n"),
        ("ab-tickets", "SKILL.md", "t2\n"),
    ])
}

fn read(root: &Path, rel: &str) -> String {
    fs::read_to_string(root.join(rel)).unwrap()
}

fn write(root: &Path, rel: &str, text: &str) {
    let path = root.join(rel);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

fn exists(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok()
}

fn outcome(report: &ExternalSkillsReport, skill: &str, file: &str) -> FileStatus {
    report
        .files
        .iter()
        .find(|f| f.skill == skill && f.file == file)
        .unwrap_or_else(|| panic!("no outcome for {skill}/{file}: {report:#?}"))
        .outcome
}

fn link_status(report: &ExternalSkillsReport, path: &str) -> Option<LinkStatus> {
    report
        .links
        .iter()
        .find(|l| l.path == path)
        .map(|l| l.outcome)
}

/// Every entry under `root`, sorted (to prove a refusal wrote nothing).
fn listing(root: &Path) -> Vec<String> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(&dir).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            out.push(path.strip_prefix(root).unwrap().display().to_string());
            if entry.file_type().unwrap().is_dir() {
                stack.push(path);
            }
        }
    }
    out.sort();
    out
}

// ---------------------------------------------------------------------------------------------
// --user
// ---------------------------------------------------------------------------------------------

#[test]
fn home_dir_requires_a_non_empty_absolute_path() {
    assert!(
        home_dir(None)
            .unwrap_err()
            .to_string()
            .contains("HOME is unset")
    );
    assert!(
        home_dir(Some(OsString::new()))
            .unwrap_err()
            .to_string()
            .contains("HOME is empty")
    );
    let err = home_dir(Some("rel/home".into())).unwrap_err().to_string();
    assert!(err.contains("not absolute (`rel/home`)"), "{err}");
    assert_eq!(
        home_dir(Some("/home/me".into())).unwrap(),
        Path::new("/home/me")
    );
}

#[test]
fn user_install_writes_only_non_role_skills_with_baselines_and_is_idempotent() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path();
    let dist = SkillDistribution::non_role();
    let report = user::install(home, &dist, false, false).unwrap();
    assert!(report.ok);
    assert!(report.links.is_empty(), "no .claude, no claude runner");
    assert!(!exists(&home.join(".claude")));
    for skill in dist.skills() {
        for (rel, bytes) in dist.files(skill).unwrap() {
            assert_eq!(outcome(&report, skill, rel), FileStatus::Installed);
            let live = format!(".agents/skills/{skill}/{rel}");
            let base = format!(".agents/skills/.ab-pristine/{skill}/{rel}");
            assert_eq!(fs::read(home.join(live)).unwrap(), *bytes);
            assert_eq!(fs::read(home.join(base)).unwrap(), *bytes);
        }
    }
    let mut skills: Vec<String> = fs::read_dir(home.join(".agents/skills"))
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    skills.sort();
    assert_eq!(skills, vec![".ab-pristine", "ab-guide", "ab-tickets"]);

    let again = user::install(home, &dist, false, false).unwrap();
    assert!(again.ok);
    assert!(
        again.files.iter().all(|f| f.outcome == FileStatus::Current),
        "{again:#?}"
    );
}

#[test]
fn user_install_upgrade_rows() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path();
    user::install(home, &v1(), false, false).unwrap();
    write(home, ".agents/skills/ab-guide/SKILL.md", "mine\n");
    write(home, ".agents/skills/ab-guide/references/c.md", "c-mine\n");

    let r = user::install(home, &v2(), false, false).unwrap();
    assert!(!r.ok, "an edited file this release changes is preserved");
    assert_eq!(outcome(&r, "ab-guide", "SKILL.md"), FileStatus::Preserved);
    assert_eq!(read(home, ".agents/skills/ab-guide/SKILL.md"), "mine\n");
    assert_eq!(
        read(home, ".agents/skills/.ab-pristine/ab-guide/SKILL.md"),
        "v1\n"
    );
    assert_eq!(
        outcome(&r, "ab-guide", "references/a.md"),
        FileStatus::Removed
    );
    assert!(!exists(
        &home.join(".agents/skills/ab-guide/references/a.md")
    ));
    assert!(!exists(
        &home.join(".agents/skills/.ab-pristine/ab-guide/references/a.md")
    ));
    assert_eq!(
        outcome(&r, "ab-guide", "references/c.md"),
        FileStatus::Released
    );
    assert_eq!(
        read(home, ".agents/skills/ab-guide/references/c.md"),
        "c-mine\n"
    );
    assert!(!exists(
        &home.join(".agents/skills/.ab-pristine/ab-guide/references/c.md")
    ));
    assert_eq!(
        outcome(&r, "ab-guide", "references/b.md"),
        FileStatus::Installed
    );
    assert_eq!(outcome(&r, "ab-tickets", "SKILL.md"), FileStatus::Updated);
    assert_eq!(read(home, ".agents/skills/ab-tickets/SKILL.md"), "t2\n");
    assert_eq!(
        read(home, ".agents/skills/.ab-pristine/ab-tickets/SKILL.md"),
        "t2\n"
    );
    assert!(r.render().contains("--force"), "{}", r.render());

    let forced = user::install(home, &v2(), false, true).unwrap();
    assert!(forced.ok);
    assert_eq!(
        outcome(&forced, "ab-guide", "SKILL.md"),
        FileStatus::Overwritten
    );
    assert_eq!(read(home, ".agents/skills/ab-guide/SKILL.md"), "v2\n");
    assert_eq!(
        read(home, ".agents/skills/.ab-pristine/ab-guide/SKILL.md"),
        "v2\n"
    );
    // A released file is now an unmanaged extra: never touched.
    assert_eq!(
        read(home, ".agents/skills/ab-guide/references/c.md"),
        "c-mine\n"
    );
}

#[test]
fn user_install_customized_current_file_is_ok_until_forced_and_baselines_are_repaired() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path();
    user::install(home, &v1(), false, false).unwrap();
    write(home, ".agents/skills/ab-tickets/SKILL.md", "mine\n");

    // Row 5: edited, baseline current → `current` (ok) and untouched.
    let r = user::install(home, &v1(), false, false).unwrap();
    assert!(r.ok);
    let f = r
        .files
        .iter()
        .find(|f| f.skill == "ab-tickets" && f.file == "SKILL.md")
        .unwrap();
    assert_eq!(f.outcome, FileStatus::Current);
    assert!(f.reason.as_deref().unwrap().contains("customized"));
    assert_eq!(read(home, ".agents/skills/ab-tickets/SKILL.md"), "mine\n");

    // `--force` restores it.
    let r = user::install(home, &v1(), false, true).unwrap();
    assert_eq!(
        outcome(&r, "ab-tickets", "SKILL.md"),
        FileStatus::Overwritten
    );
    assert_eq!(read(home, ".agents/skills/ab-tickets/SKILL.md"), "t1\n");

    // A missing or wrong baseline under a current live file is re-recorded.
    fs::remove_file(home.join(".agents/skills/.ab-pristine/ab-guide/SKILL.md")).unwrap();
    write(
        home,
        ".agents/skills/.ab-pristine/ab-tickets/SKILL.md",
        "junk\n",
    );
    let r = user::install(home, &v1(), false, false).unwrap();
    assert!(r.ok);
    assert_eq!(outcome(&r, "ab-guide", "SKILL.md"), FileStatus::Baselined);
    assert_eq!(outcome(&r, "ab-tickets", "SKILL.md"), FileStatus::Baselined);
    assert_eq!(
        read(home, ".agents/skills/.ab-pristine/ab-tickets/SKILL.md"),
        "t1\n"
    );

    // A pre-existing file without a baseline that differs is preserved.
    let tmp2 = TempDir::new().unwrap();
    write(
        tmp2.path(),
        ".agents/skills/ab-tickets/SKILL.md",
        "theirs\n",
    );
    let r = user::install(tmp2.path(), &v1(), false, false).unwrap();
    assert!(!r.ok);
    assert_eq!(outcome(&r, "ab-tickets", "SKILL.md"), FileStatus::Preserved);
}

#[test]
fn user_install_refuses_unsafe_paths_writing_nothing() {
    // A symlinked `.agents`.
    let tmp = TempDir::new().unwrap();
    let home = tmp.path();
    fs::create_dir(home.join("elsewhere")).unwrap();
    symlink("elsewhere", home.join(".agents")).unwrap();
    let before = listing(home);
    let err = user::install(home, &v1(), false, false).unwrap_err();
    assert!(
        format!("{err:#}").contains(".agents is a symlink"),
        "{err:#}"
    );
    assert_eq!(listing(home), before);

    // A symlinked skill directory refuses even when the other skill is fine.
    let tmp = TempDir::new().unwrap();
    let home = tmp.path();
    fs::create_dir_all(home.join(".agents/skills")).unwrap();
    fs::create_dir(home.join("elsewhere")).unwrap();
    symlink("../../elsewhere", home.join(".agents/skills/ab-tickets")).unwrap();
    let before = listing(home);
    assert!(user::install(home, &v1(), false, true).is_err());
    assert!(user::uninstall(home, &v1(), true).is_err());
    assert_eq!(listing(home), before);

    // An unreadable baseline directory (an I/O fault) refuses too.
    use std::os::unix::fs::PermissionsExt;
    let tmp = TempDir::new().unwrap();
    let home = tmp.path();
    user::install(home, &v1(), false, false).unwrap();
    let base = home.join(".agents/skills/.ab-pristine/ab-guide");
    fs::set_permissions(&base, fs::Permissions::from_mode(0o000)).unwrap();
    let unreadable = fs::read_dir(&base).is_err();
    let result = user::install(home, &v2(), false, true);
    fs::set_permissions(&base, fs::Permissions::from_mode(0o755)).unwrap();
    if unreadable {
        assert!(result.is_err());
        assert_eq!(read(home, ".agents/skills/ab-tickets/SKILL.md"), "t1\n");
    }
}

#[test]
fn user_install_claude_links() {
    // `.claude` exists: links, then kept.
    let tmp = TempDir::new().unwrap();
    let home = tmp.path();
    fs::create_dir(home.join(".claude")).unwrap();
    let r = user::install(home, &v1(), false, false).unwrap();
    for name in ["ab-guide", "ab-tickets"] {
        let rel = format!(".claude/skills/{name}");
        assert_eq!(link_status(&r, &rel), Some(LinkStatus::Created));
        assert_eq!(
            fs::read_link(home.join(&rel)).unwrap(),
            Path::new("../../.agents/skills").join(name)
        );
    }
    let r = user::install(home, &v1(), false, false).unwrap();
    assert_eq!(
        link_status(&r, ".claude/skills/ab-guide"),
        Some(LinkStatus::Kept)
    );
    // A stale link is replaced; a non-symlink entry is preserved even under `--force`.
    fs::remove_file(home.join(".claude/skills/ab-guide")).unwrap();
    symlink("/nowhere", home.join(".claude/skills/ab-guide")).unwrap();
    fs::remove_file(home.join(".claude/skills/ab-tickets")).unwrap();
    write(home, ".claude/skills/ab-tickets/SKILL.md", "claude-only\n");
    let r = user::install(home, &v1(), false, true).unwrap();
    assert_eq!(
        link_status(&r, ".claude/skills/ab-guide"),
        Some(LinkStatus::Replaced)
    );
    assert_eq!(
        link_status(&r, ".claude/skills/ab-tickets"),
        Some(LinkStatus::Preserved)
    );
    assert_eq!(
        read(home, ".claude/skills/ab-tickets/SKILL.md"),
        "claude-only\n"
    );
    assert!(
        r.warnings
            .iter()
            .any(|w| w.contains("re-run `ab skills install --user`")),
        "{:?}",
        r.warnings
    );

    // No `.claude`: links only when the repository uses the claude runner.
    let tmp = TempDir::new().unwrap();
    user::install(tmp.path(), &v1(), false, false).unwrap();
    assert!(!exists(&tmp.path().join(".claude")));
    user::install(tmp.path(), &v1(), true, false).unwrap();
    assert!(exists(&tmp.path().join(".claude/skills/ab-guide")));

    // `.claude/skills` aliasing `.agents/skills`: no links, no warnings.
    let tmp = TempDir::new().unwrap();
    let home = tmp.path();
    fs::create_dir(home.join(".claude")).unwrap();
    symlink("../.agents/skills", home.join(".claude/skills")).unwrap();
    let r = user::install(home, &v1(), false, false).unwrap();
    assert!(r.links.is_empty() && r.warnings.is_empty(), "{r:#?}");

    // A non-aliasing `.claude/skills` link is never written through.
    let tmp = TempDir::new().unwrap();
    let home = tmp.path();
    fs::create_dir_all(home.join(".claude")).unwrap();
    fs::create_dir(home.join("other")).unwrap();
    symlink("../other", home.join(".claude/skills")).unwrap();
    let r = user::install(home, &v1(), false, false).unwrap();
    assert_eq!(
        link_status(&r, ".claude/skills/ab-guide"),
        Some(LinkStatus::Skipped)
    );
    assert!(fs::read_dir(home.join("other")).unwrap().next().is_none());
}

#[test]
fn user_uninstall_removes_managed_files_links_and_baselines() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path();
    fs::create_dir(home.join(".claude")).unwrap();
    let dist = SkillDistribution::non_role();
    user::install(home, &dist, false, false).unwrap();
    // A foreign link is never removed.
    fs::remove_file(home.join(".claude/skills/ab-tickets")).unwrap();
    symlink("/somewhere", home.join(".claude/skills/ab-tickets")).unwrap();

    let r = user::uninstall(home, &dist, false).unwrap();
    assert!(r.ok, "{r:#?}");
    assert!(r.files.iter().all(|f| f.outcome == FileStatus::Removed));
    assert_eq!(
        listing(&home.join(".agents")),
        vec!["skills"],
        "skill dirs and .ab-pristine are pruned, .agents/skills stays"
    );
    assert!(!exists(&home.join(".claude/skills/ab-guide")));
    assert_eq!(
        fs::read_link(home.join(".claude/skills/ab-tickets")).unwrap(),
        Path::new("/somewhere")
    );

    // Already absent: a clean no-op.
    let r = user::uninstall(home, &dist, false).unwrap();
    assert!(r.ok && r.files.is_empty() && r.links.is_empty());
    let empty = TempDir::new().unwrap();
    assert!(user::uninstall(empty.path(), &dist, false).unwrap().ok);
}

#[test]
fn user_uninstall_preserves_edits_unless_forced_and_keeps_extras() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path();
    fs::create_dir(home.join(".claude")).unwrap();
    user::install(home, &v1(), false, false).unwrap();
    write(home, ".agents/skills/ab-tickets/SKILL.md", "mine\n");
    write(home, ".agents/skills/ab-guide/notes.md", "my notes\n");

    let r = user::uninstall(home, &v1(), false).unwrap();
    assert!(!r.ok);
    assert_eq!(outcome(&r, "ab-tickets", "SKILL.md"), FileStatus::Preserved);
    assert_eq!(read(home, ".agents/skills/ab-tickets/SKILL.md"), "mine\n");
    assert!(exists(
        &home.join(".agents/skills/.ab-pristine/ab-tickets/SKILL.md")
    ));
    // Its link stays while the skill does.
    assert_eq!(
        link_status(&r, ".claude/skills/ab-tickets"),
        Some(LinkStatus::Preserved)
    );
    assert_eq!(read(home, ".agents/skills/ab-guide/notes.md"), "my notes\n");
    assert!(r.warnings.iter().any(|w| w.contains("notes.md")), "{r:#?}");
    assert_eq!(
        link_status(&r, ".claude/skills/ab-guide"),
        Some(LinkStatus::Preserved)
    );

    let r = user::uninstall(home, &v1(), true).unwrap();
    assert!(r.ok);
    assert!(!exists(&home.join(".agents/skills/ab-tickets")));
    assert!(!exists(&home.join(".agents/skills/.ab-pristine")));
    assert!(!exists(&home.join(".claude/skills/ab-tickets")));

    // A symlinked `~/.claude/skills`: links are never touched.
    let tmp = TempDir::new().unwrap();
    let home = tmp.path();
    user::install(home, &v1(), false, false).unwrap();
    fs::create_dir_all(home.join("real")).unwrap();
    symlink(
        "../../.agents/skills/ab-guide",
        home.join("real").join("ab-guide"),
    )
    .unwrap();
    fs::create_dir(home.join(".claude")).unwrap();
    symlink("../real", home.join(".claude/skills")).unwrap();
    let r = user::uninstall(home, &v1(), false).unwrap();
    assert!(r.links.is_empty());
    assert!(exists(&home.join("real/ab-guide")));
}

// ---------------------------------------------------------------------------------------------
// --local
// ---------------------------------------------------------------------------------------------

fn git(root: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(args)
        .current_dir(root)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {out:?}");
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn repo() -> TempDir {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    git(root, &["init", "-q", "-b", "main"]);
    git(root, &["config", "user.name", "Test"]);
    git(root, &["config", "user.email", "test@example.com"]);
    git(root, &["config", "commit.gpgsign", "false"]);
    fs::write(root.join("README.md"), "# test\n").unwrap();
    git(root, &["add", "."]);
    git(root, &["commit", "-q", "-m", "initial"]);
    tmp
}

fn personal() -> TempDir {
    let tmp = repo();
    run_mechanical(tmp.path(), &InitOptions::default()).unwrap();
    tmp
}

fn exclude(root: &Path) -> String {
    fs::read_to_string(root.join(".git/info/exclude")).unwrap_or_default()
}

fn claude() -> Config {
    Config::default()
}

#[test]
fn local_install_links_ignores_and_is_idempotent() {
    let tmp = personal();
    let root = tmp.path();
    let r = local::install(root, Some(&claude()), false).unwrap();
    assert!(r.ok);
    for dir in [".agents/skills", ".claude/skills"] {
        for name in ["ab-guide", "ab-tickets"] {
            let rel = format!("{dir}/{name}");
            assert_eq!(link_status(&r, &rel), Some(LinkStatus::Created), "{rel}");
            assert_eq!(
                fs::read_link(root.join(&rel)).unwrap().as_os_str(),
                format!("../../.autobuild/skills/{name}").as_str()
            );
            assert!(exclude(root).lines().any(|l| l == format!("/{rel}")));
            assert!(root.join(&rel).join("SKILL.md").is_file());
        }
    }
    assert_eq!(r.excludes_added.len(), 4);
    assert_eq!(git(root, &["status", "--porcelain"]), "");
    assert_eq!(
        crate::config::resolve_layout(root).basis,
        crate::config::layout::LayoutBasis::PersonalPrimary
    );

    let again = local::install(root, Some(&claude()), false).unwrap();
    assert!(again.links.iter().all(|l| l.outcome == LinkStatus::Kept));
    assert!(again.excludes_added.is_empty());
}

#[test]
fn local_install_without_claude_links_only_agents_skills() {
    let tmp = personal();
    let root = tmp.path();
    let codex = Config::from_toml_bytes(
        b"base_branch = \"main\"\n\n[director]\nrunner = \"codex\"\n\n[roles.default]\nrunner = \"codex\"\n",
        Path::new("autobuild.toml"),
    )
    .unwrap();
    let r = local::install(root, Some(&codex), false).unwrap();
    assert_eq!(r.links.len(), 2);
    assert!(!exists(&root.join(".claude")));
}

#[test]
fn local_install_honors_a_claude_alias_before_agents_skills_exists() {
    let tmp = personal();
    let root = tmp.path();
    fs::create_dir(root.join(".claude")).unwrap();
    symlink("../.agents/skills", root.join(".claude/skills")).unwrap();
    git(root, &["add", ".claude"]);
    git(root, &["commit", "-q", "-m", "alias"]);
    let r = local::install(root, Some(&claude()), false).unwrap();
    assert!(r.warnings.is_empty(), "{:?}", r.warnings);
    let paths: Vec<&str> = r.links.iter().map(|l| l.path.as_str()).collect();
    assert_eq!(
        paths,
        vec![".agents/skills/ab-guide", ".agents/skills/ab-tickets"]
    );
    assert!(root.join(".claude/skills/ab-guide/SKILL.md").is_file());
}

#[test]
fn local_install_refuses_collisions_unless_forced_for_foreign_links() {
    let tmp = personal();
    let root = tmp.path();
    // A real directory collides, even with `--force`.
    fs::create_dir_all(root.join(".agents/skills/ab-tickets")).unwrap();
    for force in [false, true] {
        let err = format!(
            "{:#}",
            local::install(root, Some(&claude()), force).unwrap_err()
        );
        assert!(
            err.contains(".agents/skills/ab-tickets (a directory)"),
            "{err}"
        );
    }
    assert!(!exists(&root.join(".agents/skills/ab-guide")));
    assert!(!exclude(root).contains("/.agents/skills/"));
    fs::remove_dir(root.join(".agents/skills/ab-tickets")).unwrap();

    // A foreign link: refused, then replaced under `--force`.
    symlink("/elsewhere", root.join(".agents/skills/ab-tickets")).unwrap();
    let err = format!(
        "{:#}",
        local::install(root, Some(&claude()), false).unwrap_err()
    );
    assert!(err.contains("--force"), "{err}");
    let r = local::install(root, Some(&claude()), true).unwrap();
    assert_eq!(
        link_status(&r, ".agents/skills/ab-tickets"),
        Some(LinkStatus::Replaced)
    );
    assert!(skills::is_local_discovery_link(
        root,
        ".agents/skills/ab-tickets"
    ));
}

#[test]
fn local_install_refuses_tracked_targets_and_symlinked_parents() {
    let tmp = personal();
    let root = tmp.path();
    fs::create_dir_all(root.join(".agents/skills")).unwrap();
    symlink(
        "../../.autobuild/skills/ab-guide",
        root.join(".agents/skills/ab-guide"),
    )
    .unwrap();
    git(root, &["add", "-f", ".agents/skills/ab-guide"]);
    let err = format!(
        "{:#}",
        local::install(root, Some(&claude()), false).unwrap_err()
    );
    assert!(err.contains("Git tracks .agents/skills/ab-guide"), "{err}");
    assert!(!exclude(root).contains("/.agents/skills/"));

    let tmp = personal();
    let root = tmp.path();
    fs::create_dir_all(root.join("real/skills")).unwrap();
    symlink("real", root.join(".agents")).unwrap();
    let err = format!(
        "{:#}",
        local::install(root, Some(&claude()), false).unwrap_err()
    );
    assert!(err.contains(".agents is a symlink"), "{err}");
    assert!(
        fs::read_dir(root.join("real/skills"))
            .unwrap()
            .next()
            .is_none()
    );
}

#[test]
fn local_install_rolls_back_exclude_lines_when_a_rule_overrides_them() {
    let tmp = personal();
    let root = tmp.path();
    fs::write(root.join(".gitignore"), "!/.agents/skills/ab-guide\n").unwrap();
    git(root, &["add", ".gitignore"]);
    git(root, &["commit", "-q", "-m", "unignore"]);
    let before = exclude(root);
    let err = format!(
        "{:#}",
        local::install(root, Some(&claude()), false).unwrap_err()
    );
    assert!(
        err.contains("Git does not ignore .agents/skills/ab-guide"),
        "{err}"
    );
    assert!(
        err.contains(".gitignore:1:!/.agents/skills/ab-guide"),
        "{err}"
    );
    assert_eq!(exclude(root), before, "added lines are rolled back");
    assert!(!exists(&root.join(".agents")));
}

#[test]
fn local_install_refuses_outside_a_personal_setup() {
    let msg = |root: &Path| format!("{:#}", local::install(root, None, false).unwrap_err());

    // Shared.
    let tmp = repo();
    run_mechanical(
        tmp.path(),
        &InitOptions {
            shared: true,
            ..Default::default()
        },
    )
    .unwrap();
    assert!(msg(tmp.path()).contains("shared layout"));

    // Conflict.
    let tmp = personal();
    fs::write(
        tmp.path().join("autobuild.toml"),
        "base_branch = \"main\"\n",
    )
    .unwrap();
    assert!(msg(tmp.path()).contains("ab doctor"));

    // Fresh.
    let tmp = repo();
    assert!(msg(tmp.path()).contains("run `ab init` first"));

    // Not Git.
    let tmp = TempDir::new().unwrap();
    assert!(msg(tmp.path()).contains("git init"));

    // The linked skill is missing.
    let tmp = personal();
    fs::remove_dir_all(tmp.path().join(".autobuild/skills/ab-guide")).unwrap();
    assert!(msg(tmp.path()).contains(".autobuild/skills/ab-guide is missing"));
}

#[test]
fn local_install_refuses_during_an_unfinished_promotion() {
    use crate::init::promote::{self, Faults, PromoteError, Step};
    let tmp = personal();
    let root = tmp.path();
    let plan = promote::plan(root).unwrap();
    let mut faults = Faults {
        stop_before: Some(Step::Primary),
        ..Default::default()
    };
    assert_eq!(
        promote::execute_with(&plan, &mut faults).unwrap_err(),
        PromoteError::Stopped
    );
    let err = format!("{:#}", local::install(root, None, false).unwrap_err());
    assert!(err.contains("an earlier promotion did not finish"), "{err}");
    // The interrupted promotion exported real files there; nothing was linked.
    assert!(!skills::is_local_discovery_link(
        root,
        ".agents/skills/ab-guide"
    ));
}

#[test]
fn local_uninstall_removes_only_exact_links_and_managed_lines() {
    let tmp = personal();
    let root = tmp.path();
    fs::write(root.join(".git/info/exclude"), "# mine\n/keep\n").unwrap();
    local::install(root, Some(&claude()), false).unwrap();
    // A foreign link replaces one exact link; another skill sits in `.agents/skills`.
    fs::remove_file(root.join(".claude/skills/ab-tickets")).unwrap();
    symlink("/elsewhere", root.join(".claude/skills/ab-tickets")).unwrap();
    write(root, ".agents/skills/other/SKILL.md", "other\n");

    let r = local::uninstall(root).unwrap();
    assert!(r.ok);
    assert_eq!(r.links.len(), 3, "{r:#?}");
    assert!(r.links.iter().all(|l| l.outcome == LinkStatus::Removed));
    assert_eq!(exclude(root), "# mine\n/keep\n");
    assert_eq!(r.excludes_removed.len(), 4);
    assert!(exists(&root.join(".claude/skills/ab-tickets")));
    assert!(root.join(".agents/skills/other/SKILL.md").is_file());
    assert!(root.join(".autobuild/skills/ab-guide/SKILL.md").is_file());

    // Empty directories go (never `.claude`).
    fs::remove_dir_all(root.join(".agents/skills/other")).unwrap();
    fs::remove_file(root.join(".claude/skills/ab-tickets")).unwrap();
    local::uninstall(root).unwrap();
    assert!(!exists(&root.join(".agents")));
    assert!(!exists(&root.join(".claude/skills")));
    assert!(exists(&root.join(".claude")));
}

#[test]
fn local_uninstall_leaves_tracked_links_alone() {
    let tmp = personal();
    let root = tmp.path();
    local::install(root, None, false).unwrap();
    git(root, &["add", "-f", ".agents/skills/ab-guide"]);
    let r = local::uninstall(root).unwrap();
    assert_eq!(
        link_status(&r, ".agents/skills/ab-guide"),
        Some(LinkStatus::Skipped)
    );
    assert!(skills::is_local_discovery_link(
        root,
        ".agents/skills/ab-guide"
    ));
    assert!(r.warnings.iter().any(|w| w.contains("Git tracks it")));
    assert!(!exists(&root.join(".agents/skills/ab-tickets")));
}
