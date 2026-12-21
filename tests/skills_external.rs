//! `ab skills install|uninstall (--user | --local)` end to end (ADR 026 §2-§3,
//! docs/design/setup.md §5): the user-level copy outside any repository, `--local` links in a
//! personal repository with `ab doctor`'s view of both, promotion retiring the links, and the
//! shared-layout refusal.
//!
//! Every `ab` subprocess is hermetic: inherited `AB_*` and harness variables removed, `PATH`
//! limited to a temp bin dir (symlinks to the real `git` and `sh`), and `HOME` a temp dir.

mod support;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use serde_json::Value;
use tempfile::TempDir;

fn ab_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_ab"))
}

fn host_which(name: &str) -> PathBuf {
    std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
        .map(|d| d.join(name))
        .find(|p| p.is_file())
        .unwrap_or_else(|| panic!("`{name}` must be on the test host's PATH"))
}

fn git(dir: &Path, args: &[&str]) -> String {
    support::fixture_git(dir, args)
}

struct Env {
    bin: TempDir,
    home: TempDir,
}

impl Env {
    fn new() -> Self {
        let bin = TempDir::new().unwrap();
        for tool in ["git", "sh"] {
            std::os::unix::fs::symlink(host_which(tool), bin.path().join(tool)).unwrap();
        }
        Self {
            bin,
            home: TempDir::new().unwrap(),
        }
    }

    fn home(&self) -> &Path {
        self.home.path()
    }

    /// `ab` in `cwd` with no `AB_REPO_ROOT` (it may not be a repository).
    fn ab(&self, cwd: &Path, args: &[&str]) -> Output {
        support::sanitized_command(ab_bin())
            .current_dir(cwd)
            .env("AB_NO_UPDATE_CHECK", "1")
            .env("PATH", self.bin.path())
            .env("HOME", self.home())
            .env("XDG_STATE_HOME", self.home().join(".local/state"))
            .args(args)
            .stdin(Stdio::null())
            .output()
            .expect("run ab")
    }

    fn json(&self, cwd: &Path, args: &[&str]) -> (Option<i32>, Value, Output) {
        let mut full = vec!["--json"];
        full.extend_from_slice(args);
        let out = self.ab(cwd, &full);
        let json = serde_json::from_slice(&out.stdout)
            .unwrap_or_else(|e| panic!("{e}: {}\n{}", stdout(&out), stderr(&out)));
        (out.status.code(), json, out)
    }

    /// A Git repository with one commit and a personal setup.
    fn personal_repo(&self) -> TempDir {
        let repo = TempDir::new().unwrap();
        let root = repo.path();
        support::init_quiet_git_repo(root);
        git(root, &["config", "user.name", "Test User"]);
        git(root, &["config", "user.email", "test@example.com"]);
        fs::write(root.join("README.md"), "# test\n").unwrap();
        git(root, &["add", "."]);
        git(root, &["commit", "-q", "-m", "initial"]);
        let out = self.ab(root, &["--json", "init", "--no-agent"]);
        assert!(out.status.success(), "{}", stderr(&out));
        repo
    }
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

fn exists(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok()
}

fn check<'a>(json: &'a Value, id: &str) -> Option<&'a Value> {
    json["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["id"] == id)
}

fn file_outcome<'a>(json: &'a Value, skill: &str, file: &str) -> &'a str {
    json["files"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["skill"] == skill && f["file"] == file)
        .and_then(|f| f["outcome"].as_str())
        .unwrap_or_else(|| panic!("no {skill}/{file}: {json:#}"))
}

#[test]
fn user_install_outside_git_refreshes_preserves_and_uninstalls() {
    let env = Env::new();
    let cwd = TempDir::new().unwrap();
    let home = env.home();
    fs::create_dir(home.join(".claude")).unwrap();

    let (code, json, out) = env.json(cwd.path(), &["skills", "install", "--user"]);
    assert_eq!(code, Some(0), "{}", stderr(&out));
    assert_eq!(json["ok"], true);
    assert_eq!(json["scope"], "user");
    let mut skills: Vec<String> = fs::read_dir(home.join(".agents/skills"))
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    skills.sort();
    assert_eq!(skills, [".ab-pristine", "ab-guide", "ab-tickets"]);
    assert!(
        home.join(".agents/skills/ab-guide/references/cli.md")
            .is_file()
    );
    assert!(
        home.join(".agents/skills/.ab-pristine/ab-tickets/SKILL.md")
            .is_file()
    );
    for name in ["ab-guide", "ab-tickets"] {
        assert_eq!(
            fs::read_link(home.join(".claude/skills").join(name)).unwrap(),
            Path::new("../../.agents/skills").join(name)
        );
    }

    // An edit on the current release stays `current`; `--force` restores it.
    let skill = home.join(".agents/skills/ab-tickets/SKILL.md");
    let original = fs::read_to_string(&skill).unwrap();
    fs::write(&skill, format!("{original}\nmine\n")).unwrap();
    let (code, json, _) = env.json(cwd.path(), &["skills", "install", "--user"]);
    assert_eq!(code, Some(0));
    assert_eq!(file_outcome(&json, "ab-tickets", "SKILL.md"), "current");
    assert!(fs::read_to_string(&skill).unwrap().ends_with("mine\n"));
    let (code, json, _) = env.json(cwd.path(), &["skills", "install", "--user", "--force"]);
    assert_eq!(code, Some(0));
    assert_eq!(file_outcome(&json, "ab-tickets", "SKILL.md"), "overwritten");
    assert_eq!(fs::read_to_string(&skill).unwrap(), original);

    // An edit plus a simulated upgrade (an older baseline): preserved, exit 1, until `--force`.
    fs::write(&skill, "mine\n").unwrap();
    fs::write(
        home.join(".agents/skills/.ab-pristine/ab-tickets/SKILL.md"),
        "an older release\n",
    )
    .unwrap();
    let out = env.ab(cwd.path(), &["skills", "install", "--user"]);
    assert_eq!(out.status.code(), Some(1), "{}", stdout(&out));
    assert!(
        stdout(&out).contains("preserved   ab-tickets/SKILL.md"),
        "{}",
        stdout(&out)
    );
    assert_eq!(fs::read_to_string(&skill).unwrap(), "mine\n");
    let out = env.ab(cwd.path(), &["skills", "install", "--user", "--force"]);
    assert!(out.status.success(), "{}", stdout(&out));
    assert_eq!(fs::read_to_string(&skill).unwrap(), original);

    let (code, json, _) = env.json(cwd.path(), &["skills", "uninstall", "--user"]);
    assert_eq!(code, Some(0), "{json:#}");
    assert!(!exists(&home.join(".agents/skills/ab-guide")));
    assert!(!exists(&home.join(".agents/skills/.ab-pristine")));
    assert!(!exists(&home.join(".claude/skills/ab-guide")));
    assert!(home.join(".agents/skills").is_dir());

    // HOME must be usable.
    let out = support::sanitized_command(ab_bin())
        .current_dir(cwd.path())
        .env("PATH", env.bin.path())
        .env("HOME", "relative")
        .args(["skills", "install", "--user"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(
        stderr(&out).contains("HOME is not absolute"),
        "{}",
        stderr(&out)
    );
}

#[test]
fn local_links_in_a_personal_repo_with_doctor() {
    let env = Env::new();
    let repo = env.personal_repo();
    let root = repo.path();

    // `info` never makes a personal setup unhealthy: no `skills.*` check warns or errors (the
    // starter config and the missing runner CLIs do, elsewhere).
    let (_, doctor, _) = env.json(root, &["doctor"]);
    let errors: Vec<&Value> = doctor["checks"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|c| c["status"] == "error" || c["status"] == "warn")
        .collect();
    assert!(
        errors
            .iter()
            .all(|c| !c["id"].as_str().unwrap().starts_with("skills.")),
        "{errors:#?}"
    );
    let user = check(&doctor, "skills.user_skills").expect("user_skills");
    assert_eq!(user["status"], "info", "{user:#}");
    assert!(check(&doctor, "skills.local_links").is_none());

    let (code, json, out) = env.json(root, &["skills", "install", "--local"]);
    assert_eq!(code, Some(0), "{}", stderr(&out));
    assert_eq!(
        json["excludes_added"].as_array().unwrap().len(),
        4,
        "{json:#}"
    );
    assert_eq!(git(root, &["status", "--porcelain"]), "");
    for rel in [
        ".agents/skills/ab-guide",
        ".agents/skills/ab-tickets",
        ".claude/skills/ab-guide",
        ".claude/skills/ab-tickets",
    ] {
        let out = Command::new("git")
            .args(["check-ignore", "-q", "--", rel])
            .current_dir(root)
            .status()
            .unwrap();
        assert!(out.success(), "{rel} is not ignored");
        assert!(root.join(rel).join("SKILL.md").is_file(), "{rel}");
    }

    let (_, doctor, _) = env.json(root, &["doctor"]);
    assert!(check(&doctor, "skills.user_skills").is_none(), "{doctor:#}");
    assert_eq!(
        check(&doctor, "skills.local_links").unwrap()["status"],
        "ok"
    );
    assert_eq!(doctor["layout"]["basis"]["kind"], "personal_primary");

    let (code, json, _) = env.json(root, &["skills", "uninstall", "--local"]);
    assert_eq!(code, Some(0));
    assert_eq!(json["excludes_removed"].as_array().unwrap().len(), 4);
    let exclude = fs::read_to_string(root.join(".git/info/exclude")).unwrap();
    assert!(!exclude.contains("skills/ab-"), "{exclude}");
    assert!(!exists(&root.join(".agents")));
}

#[test]
fn promotion_retires_local_links() {
    let env = Env::new();
    let repo = env.personal_repo();
    let root = repo.path();
    let out = env.ab(root, &["skills", "install", "--local"]);
    assert!(out.status.success(), "{}", stderr(&out));

    let out = env.ab(root, &["--json", "init", "--shared", "--yes"]);
    assert!(out.status.success(), "{}\n{}", stdout(&out), stderr(&out));
    let json: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(
        json["promotion"]["report"]["retired_links"]
            .as_array()
            .unwrap()
            .len(),
        4,
        "{json:#}"
    );
    for rel in [
        ".agents/skills/ab-guide/SKILL.md",
        ".agents/skills/ab-guide/references/cli.md",
        ".agents/skills/ab-tickets/SKILL.md",
    ] {
        assert!(
            fs::symlink_metadata(root.join(rel))
                .unwrap()
                .file_type()
                .is_file(),
            "{rel}"
        );
    }
    assert!(
        fs::symlink_metadata(root.join(".agents/skills/ab-guide"))
            .unwrap()
            .is_dir()
    );
    let exclude = fs::read_to_string(root.join(".git/info/exclude")).unwrap();
    assert!(!exclude.contains("skills/ab-"), "{exclude}");
    let (_, doctor, _) = env.json(root, &["doctor"]);
    assert_eq!(doctor["layout"]["kind"], "shared", "{doctor:#}");
    // The exported skills show up for committing.
    let status = git(root, &["status", "--porcelain", "--untracked-files=all"]);
    assert!(
        status.contains(".agents/skills/ab-guide/SKILL.md"),
        "{status}"
    );
}

#[test]
fn local_install_refuses_in_a_shared_repo() {
    let env = Env::new();
    let repo = TempDir::new().unwrap();
    let root = repo.path();
    support::init_quiet_git_repo(root);
    let out = env.ab(root, &["--json", "init", "--shared", "--no-agent"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let before = support::snapshot_tree(root);
    let out = env.ab(root, &["skills", "install", "--local"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(
        stderr(&out).contains("already exposes ab-guide and ab-tickets"),
        "{}",
        stderr(&out)
    );
    support::assert_tree_unchanged(root, &before, "ab skills install --local (shared)");
}
