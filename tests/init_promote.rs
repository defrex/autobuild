//! Promotion end to end: `ab init --shared` on a personal setup (docs/design/setup.md §4,
//! ADR 023, docs/design/runtime.md §7). Preview and consent, refusals that write nothing, the
//! export and backup, restore, repeat runs, a fresh clone and team adoption.
//!
//! Every `ab` subprocess is hermetic: inherited `AB_*` and harness variables removed, `PATH`
//! limited to a temp bin dir (symlinks to the real `git` and `sh`), and `HOME` a temp dir.

mod support;

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use serde_json::Value;
use support::snapshot_worktree;
use tempfile::TempDir;

const PERSONAL_PRIMARY: &str = ".autobuild/autobuild.toml";
const CUSTOM: &str = "\n## Repository Customizations\n\nAlways run the linter first.\n";
const MARKER: &str = "marker-LOCAL-ONLY";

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

/// A hermetic repository with one commit and a personal setup (customized `ab-coder`, a local
/// override marker), a temp bin dir and a temp `HOME`.
struct Env {
    repo: TempDir,
    bin: TempDir,
    home: TempDir,
}

impl Env {
    fn new() -> Self {
        let repo = TempDir::new().unwrap();
        let root = repo.path();
        support::init_quiet_git_repo(root);
        git(root, &["config", "user.name", "Test User"]);
        git(root, &["config", "user.email", "test@example.com"]);
        fs::write(root.join("README.md"), "# test\n").unwrap();
        git(root, &["add", "."]);
        git(root, &["commit", "-q", "-m", "initial"]);
        let bin = TempDir::new().unwrap();
        for tool in ["git", "sh"] {
            std::os::unix::fs::symlink(host_which(tool), bin.path().join(tool)).unwrap();
        }
        let env = Self {
            repo,
            bin,
            home: TempDir::new().unwrap(),
        };
        let out = env.ab(&["--json", "init", "--no-agent"]);
        assert!(out.status.success(), "{}", stderr(&out));
        let root = env.root();
        append(root, ".autobuild/skills/ab-coder/SKILL.md", CUSTOM);
        fs::write(root.join(".autobuild/local.toml"), format!("# {MARKER}\n")).unwrap();
        env
    }

    fn root(&self) -> &Path {
        self.repo.path()
    }

    fn command_at(&self, root: &Path, args: &[&str]) -> Command {
        let mut cmd = support::ab_command(&ab_bin(), root);
        cmd.current_dir(root)
            .env("PATH", self.bin.path())
            .env("HOME", self.home.path())
            .env_remove("GITHUB_TOKEN")
            .env_remove("GH_TOKEN")
            .env_remove("XDG_CONFIG_HOME")
            .args(args);
        cmd
    }

    fn ab_at(&self, root: &Path, args: &[&str]) -> Output {
        self.command_at(root, args)
            .stdin(Stdio::null())
            .output()
            .expect("run ab")
    }

    fn ab(&self, args: &[&str]) -> Output {
        self.ab_at(self.root(), args)
    }

    fn promote_json(&self) -> Value {
        let out = self.ab(&["--json", "init", "--shared", "--yes"]);
        assert!(out.status.success(), "{}\n{}", stdout(&out), stderr(&out));
        serde_json::from_slice(&out.stdout).expect("stdout is one JSON document")
    }
}

fn append(root: &Path, rel: &str, text: &str) {
    let mut body = fs::read_to_string(root.join(rel)).unwrap();
    body.push_str(text);
    fs::write(root.join(rel), body).unwrap();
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

fn without_board(
    snap: std::collections::BTreeMap<PathBuf, support::Entry>,
) -> std::collections::BTreeMap<PathBuf, support::Entry> {
    snap.into_iter()
        .filter(|(p, _)| !p.to_string_lossy().starts_with(".autobuild/board.db"))
        .collect()
}

/// `git status --porcelain` lines.
fn status(root: &Path) -> BTreeSet<String> {
    git(root, &["status", "--porcelain"])
        .lines()
        .map(str::to_string)
        .collect()
}

/// Regular files (outside `.git/` and `.autobuild/`) that contain `needle`.
fn files_containing(root: &Path, needle: &str) -> Vec<PathBuf> {
    support::snapshot_tree(root)
        .into_iter()
        .filter(|(p, _)| !p.starts_with(".git") && !p.starts_with(".autobuild"))
        .filter_map(|(p, e)| match e {
            support::Entry::File(bytes) if String::from_utf8_lossy(&bytes).contains(needle) => {
                Some(p)
            }
            _ => None,
        })
        .collect()
}

fn doctor(env: &Env, root: &Path) -> Value {
    let out = env.ab_at(root, &["--json", "doctor"]);
    serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("{e}: {}", stdout(&out)))
}

fn skills_errors(doctor: &Value) -> Vec<String> {
    doctor["checks"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|c| c["id"].as_str().unwrap().starts_with("skills.") && c["status"] == "error")
        .map(|c| c.to_string())
        .collect()
}

#[test]
fn noninteractive_promotion_refuses_with_the_preview_and_writes_nothing() {
    let env = Env::new();
    let before = snapshot_worktree(env.root());
    let out = env.ab(&["init", "--shared"]);
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
    let text = stdout(&out);
    assert!(text.contains("Promotion preview"), "{text}");
    assert!(
        text.contains(
            ".agents/skills/ab-coder/SKILL.md  <-  .autobuild/skills/ab-coder/SKILL.md (customized)"
        ),
        "{text}"
    );
    let err = stderr(&out);
    assert!(err.contains("error: ") && err.contains("--yes"), "{err}");
    assert_eq!(snapshot_worktree(env.root()), before);

    let out = env.ab(&["--json", "init", "--shared"]);
    assert_eq!(out.status.code(), Some(1));
    let json: Value = serde_json::from_slice(&out.stdout).expect("one JSON document");
    assert!(json["error"].as_str().unwrap().contains("confirmation"));
    assert!(json["remedy"].as_str().unwrap().contains("--yes"));
    assert_eq!(json["layout"]["basis"]["kind"], "personal_primary");
    assert!(json["preview"]["files"].as_array().unwrap().len() > 9);
    assert_eq!(
        snapshot_worktree(env.root()),
        before,
        "the Board is untouched too"
    );
}

#[test]
fn overwrite_skills_and_a_live_supervisor_refuse_without_writes() {
    let env = Env::new();
    let before = snapshot_worktree(env.root());
    let out = env.ab(&["init", "--shared", "--overwrite-skills", "--yes"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(
        stderr(&out).contains("--overwrite-skills"),
        "{}",
        stderr(&out)
    );
    assert_eq!(snapshot_worktree(env.root()), before);

    // A live lease held by this (running) test process.
    {
        let db = env.root().join(".autobuild/board.db");
        let mut board = autobuild::board::Board::open_and_init(&db).unwrap();
        let ours = autobuild::supervisor::lifecycle::SupervisorHolder::current().encode();
        board.take_over_supervisor_lease(None, &ours, 30).unwrap();
    }
    let before = snapshot_worktree(env.root());
    let out = env.ab(&["init", "--shared", "--yes"]);
    assert_eq!(out.status.code(), Some(1));
    let err = stderr(&out);
    assert!(
        err.contains(&format!("pid {}", std::process::id())) && err.contains("stop `ab up`"),
        "{err}"
    );
    assert_eq!(snapshot_worktree(env.root()), before, "including board.db*");
}

#[test]
fn yes_promotes_reports_and_leaves_git_alone() {
    let env = Env::new();
    let root = env.root();
    fs::create_dir_all(root.join(".autobuild/logs")).unwrap();
    fs::write(root.join(".autobuild/logs/run.log"), MARKER).unwrap();
    fs::write(root.join(".autobuild/artifacts/a.txt"), MARKER).unwrap();
    append(root, PERSONAL_PRIMARY, "\n# Review ~/private\n");
    let head = git(root, &["rev-parse", "HEAD"]);
    let primary = fs::read(root.join(PERSONAL_PRIMARY)).unwrap();

    let out = env.ab(&["init", "--shared", "--yes"]);
    assert!(out.status.success(), "{}\n{}", stdout(&out), stderr(&out));
    let text = stdout(&out);
    for want in [
        "Promoted the personal setup to shared.",
        "backup: .autobuild/promoted/",
        "Review before committing:",
        "  personal values to review:\n    autobuild.toml:",
        ".agents/skills/ab-coder/",
        "did not stage, commit or push",
        "mv -- .autobuild/promoted/",
    ] {
        assert!(text.contains(want), "{want}: {text}");
    }
    assert_eq!(
        status(root),
        BTreeSet::from([
            "?? .agents/".to_string(),
            "?? .claude/".to_string(),
            "?? autobuild.toml".to_string()
        ])
    );
    assert_eq!(git(root, &["diff", "--cached", "--name-only"]), "");
    assert_eq!(git(root, &["rev-parse", "HEAD"]), head);
    assert_eq!(fs::read(root.join("autobuild.toml")).unwrap(), primary);
    assert!(
        fs::read_to_string(root.join(".agents/skills/ab-coder/SKILL.md"))
            .unwrap()
            .ends_with(CUSTOM)
    );
    assert!(files_containing(root, MARKER).is_empty());

    let report = doctor(&env, root);
    assert_eq!(report["layout"]["kind"], "shared");
    assert_eq!(report["layout"]["basis"]["kind"], "shared_primary");
    assert!(
        report["layout"]["primary"]
            .as_str()
            .unwrap()
            .ends_with("/autobuild.toml")
            && !report["layout"]["primary"]
                .as_str()
                .unwrap()
                .contains(".autobuild/")
    );
    assert!(
        skills_errors(&report).is_empty(),
        "{:?}",
        skills_errors(&report)
    );

    // Repeat runs are shared repairs that change nothing but the Board.
    let before = without_board(snapshot_worktree(root));
    for args in [
        &["init", "--no-agent"][..],
        &["init", "--shared", "--no-agent"],
    ] {
        let out = env.ab(args);
        assert!(out.status.success(), "{args:?}: {}", stderr(&out));
        assert!(
            stdout(&out).contains("layout: shared (repair)"),
            "{}",
            stdout(&out)
        );
    }
    assert_eq!(without_board(snapshot_worktree(root)), before);
}

#[test]
fn json_promotion_is_one_document_and_restore_commands_work() {
    let env = Env::new();
    let root = env.root();
    let json = env.promote_json();
    assert_eq!(json["layout"]["basis"]["kind"], "shared_primary");
    assert_eq!(json["repair"], true);
    assert!(
        json["skills_installed"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s == "ab-coder")
    );
    assert!(
        json["claude_skills_synced"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s == "ab-coder")
    );
    assert!(json["doctor"].is_object());
    let report = &json["promotion"]["report"];
    let preview = &json["promotion"]["preview"];
    assert!(
        preview["files"]
            .as_array()
            .unwrap()
            .iter()
            .any(|f| f["customized"] == true)
    );
    let backup = report["backup"].as_str().unwrap();
    assert!(root.join(backup).is_file());

    let restore: Vec<&str> = report["restore"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c.as_str().unwrap())
        .collect();
    let out = Command::new("sh")
        .args(["-c", &restore.join(" && ")])
        .current_dir(root)
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let report = doctor(&env, root);
    assert_eq!(report["layout"]["basis"]["kind"], "personal_primary");
    assert!(status(root).is_empty(), "{:?}", status(root));
    let promoted: Vec<_> = fs::read_dir(root.join(".autobuild/promoted"))
        .unwrap()
        .collect();
    assert!(promoted.is_empty());
}

#[test]
fn promotion_seeds_from_the_validated_primary_without_prior_state() {
    let env = Env::new();
    fs::remove_file(env.root().join(".autobuild/board.db")).unwrap();
    env.promote_json();
    let board = autobuild::board::Board::open(&env.root().join(".autobuild/board.db")).unwrap();
    assert!(board.instance("director").unwrap().is_none());
}

#[test]
fn a_fresh_clone_uses_the_committed_shared_setup() {
    let env = Env::new();
    env.promote_json();
    git(env.root(), &["add", "-A"]);
    git(
        env.root(),
        &["commit", "-q", "-m", "share the Autobuild setup"],
    );
    let clones = TempDir::new().unwrap();
    let clone = clones.path().join("clone");
    git(
        clones.path(),
        &["clone", "-q", env.root().to_str().unwrap(), "clone"],
    );
    assert_eq!(git(&clone, &["ls-files", ".autobuild"]), "");
    assert!(files_containing(&clone, MARKER).is_empty());
    assert!(
        fs::read_to_string(clone.join(".agents/skills/ab-coder/SKILL.md"))
            .unwrap()
            .ends_with(CUSTOM)
    );
    let report = doctor(&env, &clone);
    assert_eq!(report["layout"]["basis"]["kind"], "shared_primary");
    assert!(
        skills_errors(&report).is_empty(),
        "{:?}",
        skills_errors(&report)
    );
    let out = env.ab_at(&clone, &["init", "--no-agent"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(
        autobuild::board::Board::open(&clone.join(".autobuild/board.db"))
            .unwrap()
            .instance("director")
            .unwrap()
            .is_none()
    );
    assert!(status(&clone).is_empty(), "{:?}", status(&clone));
}

/// A teammate's clone of `env`'s repository that commits `files` (path, body).
fn teammate_commits(env: &Env, files: &[(&str, &str)]) -> TempDir {
    let team = TempDir::new().unwrap();
    git(
        team.path(),
        &["clone", "-q", env.root().to_str().unwrap(), "t"],
    );
    let t = team.path().join("t");
    git(&t, &["config", "user.name", "Teammate"]);
    git(&t, &["config", "user.email", "team@example.com"]);
    for (rel, body) in files {
        let p = t.join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, body).unwrap();
    }
    git(&t, &["add", "-A"]);
    git(&t, &["commit", "-q", "-m", "team setup"]);
    git(
        env.root(),
        &["pull", "-q", "--no-rebase", t.to_str().unwrap(), "main"],
    );
    team
}

#[test]
fn a_team_shared_setup_is_never_overwritten() {
    // (a) The team commits a shared primary: a conflict naming both candidates.
    let env = Env::new();
    let personal = fs::read(env.root().join(PERSONAL_PRIMARY)).unwrap();
    let _team = teammate_commits(&env, &[("autobuild.toml", "base_branch = \"main\"\n")]);
    let out = env.ab(&["--json", "init", "--shared", "--yes"]);
    assert_eq!(out.status.code(), Some(1));
    let json: Value = serde_json::from_slice(&out.stdout).unwrap();
    let error = json["error"].as_str().unwrap();
    assert!(
        error.contains("autobuild.toml") && error.contains(".autobuild/autobuild.toml"),
        "{error}"
    );
    assert_eq!(json["layout"]["basis"]["kind"], "conflict");
    assert_eq!(
        fs::read(env.root().join(PERSONAL_PRIMARY)).unwrap(),
        personal
    );
    assert_eq!(
        fs::read_to_string(env.root().join("autobuild.toml")).unwrap(),
        "base_branch = \"main\"\n"
    );

    // (b) The team commits only a skill: a collision naming it.
    let env = Env::new();
    let _team = teammate_commits(
        &env,
        &[(".agents/skills/ab-coder/SKILL.md", "team coder\n")],
    );
    let before = snapshot_worktree(env.root());
    let out = env.ab(&["--json", "init", "--shared", "--yes"]);
    assert_eq!(out.status.code(), Some(1));
    let json: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(
        json["error"]
            .as_str()
            .unwrap()
            .contains(".agents/skills/ab-coder"),
        "{json}"
    );
    assert_eq!(snapshot_worktree(env.root()), before);
}

#[test]
fn init_help_names_promotion_and_yes_requires_shared() {
    let env = Env::new();
    let out = env.ab(&["init", "--help"]);
    assert!(out.status.success());
    let help = stdout(&out);
    assert!(
        help.contains("--yes") && help.contains("promotion"),
        "{help}"
    );
    let out = env.ab(&["init", "--yes"]);
    assert_eq!(out.status.code(), Some(2), "{}", stderr(&out));
    assert!(stderr(&out).contains("--shared"), "{}", stderr(&out));
}

#[cfg(target_os = "linux")]
mod pty {
    use super::*;

    fn run(env: &Env, input: &[u8]) -> support::pty::PtyRun {
        support::pty::run_on_pty_with_input(
            env.command_at(env.root(), &["init", "--shared"]),
            input,
        )
    }

    #[test]
    fn declining_on_a_terminal_changes_nothing() {
        for answer in [&b"n\n"[..], b"\n"] {
            let env = Env::new();
            let before = snapshot_worktree(env.root());
            let r = run(&env, answer);
            assert_eq!(r.code, Some(1), "{}", r.output);
            assert!(r.output.contains("Share this setup? [y/N]"), "{}", r.output);
            assert!(r.output.contains("nothing changed"), "{}", r.output);
            assert_eq!(snapshot_worktree(env.root()), before);
        }
    }

    #[test]
    fn accepting_on_a_terminal_promotes() {
        let env = Env::new();
        let r = run(&env, b"y\n");
        assert_eq!(r.code, Some(0), "{}", r.output);
        assert!(
            r.output.contains("Promoted the personal setup to shared."),
            "{}",
            r.output
        );
        assert!(!r.output.contains("Launching"), "{}", r.output);
        assert!(env.root().join("autobuild.toml").is_file());
        assert!(!exists(&env.root().join(PERSONAL_PRIMARY)));
    }
}
