//! Personal-by-default `ab init` end to end (docs/design/setup.md §1–2, ADR 023,
//! docs/design/runtime.md §7): Git exclusion before any personal write, refusals that write
//! nothing, preserved customizations, no discovery files, shared repair and `--shared`.
//!
//! Every `ab` subprocess is hermetic: inherited `AB_*` and harness variables removed, `PATH`
//! limited to a temp bin dir (symlinks to the real `git` and `sh`), and `HOME` a temp dir.

mod support;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};

use serde_json::Value;
use support::{git_state, snapshot_worktree};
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

/// A hermetic repository with one commit, a temp bin dir and a temp `HOME`.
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
        Self {
            repo,
            bin,
            home: TempDir::new().unwrap(),
        }
    }

    fn root(&self) -> &Path {
        self.repo.path()
    }

    fn ab_in(&self, cwd: &Path, args: &[&str]) -> Output {
        let mut cmd = support::ab_command(&ab_bin(), self.root());
        cmd.current_dir(cwd)
            .env("PATH", self.bin.path())
            .env("HOME", self.home.path())
            .env_remove("GITHUB_TOKEN")
            .env_remove("GH_TOKEN")
            .env_remove("XDG_CONFIG_HOME")
            .stdin(Stdio::null())
            .args(args);
        cmd.output().expect("run ab")
    }

    fn ab(&self, args: &[&str]) -> Output {
        self.ab_in(self.root(), args)
    }

    fn ok_json(&self, args: &[&str]) -> Value {
        let out = self.ab(args);
        assert!(
            out.status.success(),
            "ab {args:?}: {}\n{}",
            stdout(&out),
            stderr(&out)
        );
        serde_json::from_slice(&out.stdout).unwrap()
    }

    /// Commits `.gitignore` with `body`.
    fn commit_gitignore(&self, body: &str) {
        fs::write(self.root().join(".gitignore"), body).unwrap();
        git(self.root(), &["add", ".gitignore"]);
        git(self.root(), &["commit", "-q", "-m", "gitignore"]);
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

/// Asserts `ab init <extra>` refuses (exit 1) without changing the checkout or its Git view, and
/// returns stderr. `exclude_may_change` allows the preflight's exclude line.
fn assert_refuses_unchanged(env: &Env, extra: &[&str], exclude_may_change: bool) -> String {
    let before_tree = snapshot_worktree(env.root());
    let before_git = git_state(env.root());
    let mut args = vec!["init"];
    args.extend_from_slice(extra);
    let out = env.ab(&args);
    assert_eq!(
        out.status.code(),
        Some(1),
        "stdout: {}\nstderr: {}",
        stdout(&out),
        stderr(&out)
    );
    assert!(stdout(&out).is_empty(), "{}", stdout(&out));
    let err = stderr(&out);
    assert!(err.contains("error: ") && err.contains("hint: "), "{err}");
    let diffs = support::snapshot_diff(&before_tree, &snapshot_worktree(env.root()));
    assert!(
        diffs.is_empty(),
        "ab {args:?} wrote:\n  {}",
        diffs.join("\n  ")
    );
    let mut after_git = git_state(env.root());
    if exclude_may_change {
        after_git.exclude = before_git.exclude.clone();
    }
    assert_eq!(after_git, before_git);
    err
}

const PERSONAL_PRIMARY: &str = ".autobuild/autobuild.toml";

#[test]
fn dm_and_wait_use_the_installed_address_and_returned_channel() {
    for (shared, legacy) in [(false, false), (true, false), (true, true)] {
        let env = Env::new();
        if legacy {
            fs::write(env.root().join("autobuild.toml"), "[director]\n").unwrap();
        }
        let run = |args: &[&str]| {
            let out = env.ab(args);
            assert!(out.status.success(), "{args:?}: {}", stderr(&out));
            stdout(&out).trim().to_owned()
        };
        let mut args = vec!["init", "--no-agent"];
        if shared {
            args.push("--shared");
        }
        run(&args);
        let (address, absent) = if legacy {
            ("director", "project-lead")
        } else {
            ("project-lead", "director")
        };
        for help in [&["dm", "open", "--help"][..], &["wait", "--help"]] {
            assert!(run(help).contains("project-lead"));
        }
        let bad = env.ab(&["dm", "open", absent]);
        let err = stderr(&bad);
        assert!(
            !bad.status.success()
                && err.contains("unknown instance")
                && err.contains(&format!("valid peers: {address}")),
            "{err}"
        );
        assert!(
            !err.split_once("valid peers: ").unwrap().1.contains(absent),
            "{err}"
        );
        // Execute the installed example, including the channel capture. Legacy setups
        // substitute the address as instructed in the guide.
        let skills = if shared { ".agents" } else { ".autobuild" };
        let guide = fs::read_to_string(
            env.root()
                .join(skills)
                .join("skills/ab-guide/references/cli.md"),
        )
        .unwrap();
        let example = guide
            .split_once("### `ab dm open|")
            .unwrap()
            .1
            .split_once("```sh\n")
            .unwrap()
            .1
            .split_once("```")
            .unwrap()
            .0
            .replace("project-lead", address);
        std::os::unix::fs::symlink(ab_bin(), env.bin.path().join("ab")).unwrap();
        let out = support::ab_command(&env.bin.path().join("sh"), env.root())
            .env("PATH", env.bin.path())
            .env("HOME", env.home.path())
            .env_remove("XDG_CONFIG_HOME")
            .args(["-ec", &example])
            .output()
            .unwrap();
        assert!(out.status.success(), "{example}: {}", stderr(&out));
        let wake = stdout(&out);
        assert!(
            wake.contains("hello") && wake.contains(&format!("dm-{address}")),
            "{wake}"
        );
    }
}

// --- A. Exclusion before personal writes ---

#[test]
fn both_init_layouts_generate_explicit_rosters() {
    for primary in [PERSONAL_PRIMARY, "autobuild.toml"] {
        let env = Env::new();
        let mut args = vec!["--json", "init", "--no-agent"];
        if primary != PERSONAL_PRIMARY {
            args.push("--shared");
        }
        env.ok_json(&args);
        let raw = fs::read_to_string(env.root().join(primary)).unwrap();
        let config: toml::Table = toml::from_str(&raw).unwrap();
        assert_eq!(config["role_version"].as_integer(), Some(1));
        assert!(!config.contains_key("director") && !config.contains_key("director_migration"));
        let cfg = autobuild::config::Config::load(env.root()).unwrap();
        assert_eq!(cfg.intake_responder.as_deref(), Some("project-lead"));
        assert!(cfg.schedules.is_empty() && cfg.hooks.is_empty());
        assert!(
            autobuild::board::Board::open(&env.root().join(".autobuild/board.db"))
                .unwrap()
                .instance("director")
                .unwrap()
                .is_none()
        );
        let sources = autobuild::config::ConfigSources::read(env.root()).unwrap();
        let roster =
            autobuild::config::roster::ResolvedRoster::from_sources(&sources, env.root()).unwrap();
        roster.validate_for_build("project-lead").unwrap();
        let expected = autobuild::config::roster::RosterDocument::generated("project-lead")
            .unwrap()
            .resolve(env.root())
            .unwrap();
        assert_eq!(roster, expected);
        assert_eq!(roster.iter().count(), 8);
    }
}

#[test]
fn fresh_personal_init_excludes_then_writes_and_leaves_git_status_alone() {
    let env = Env::new();
    let root = env.root();
    fs::write(root.join("README.md"), "# dirty\n").unwrap();
    fs::write(root.join("notes.txt"), "mine\n").unwrap();
    let before = git_state(root);

    let json = env.ok_json(&["--json", "init", "--no-agent"]);
    assert_eq!(
        json["git_excludes_added"],
        serde_json::json!(["/.autobuild/"])
    );
    assert_eq!(json["config_created"], true);
    assert_eq!(json["repair"], false);
    assert_eq!(json["layout"]["kind"], "personal");
    assert_eq!(json["layout"]["basis"]["kind"], "personal_primary");
    assert!(
        json["layout"]["primary"]
            .as_str()
            .unwrap()
            .ends_with(PERSONAL_PRIMARY)
    );
    // The same object shape as the doctor report's layout.
    assert_eq!(
        json["layout"]
            .as_object()
            .unwrap()
            .keys()
            .collect::<Vec<_>>(),
        json["doctor"]["layout"]
            .as_object()
            .unwrap()
            .keys()
            .collect::<Vec<_>>()
    );

    assert!(root.join(PERSONAL_PRIMARY).is_file());
    assert!(root.join(".autobuild/skills/ab-coder/SKILL.md").is_file());
    assert!(
        root.join(".autobuild/skills/.ab-pristine/ab-coder/SKILL.md")
            .is_file()
    );
    for shared in ["autobuild.toml", ".agents", ".claude"] {
        assert!(!exists(&root.join(shared)), "{shared}");
    }
    let exclude = fs::read_to_string(root.join(".git/info/exclude")).unwrap();
    assert!(exclude.lines().any(|l| l == "/.autobuild/"), "{exclude}");

    let after = git_state(root);
    assert_eq!(after.status, before.status);
    assert_eq!(after.cached, before.cached);
    assert_eq!(after.gitignore, before.gitignore);
}

#[test]
fn already_ignored_directory_adds_no_exclude() {
    let env = Env::new();
    env.commit_gitignore(".autobuild/\n");
    let exclude_before = fs::read(env.root().join(".git/info/exclude")).ok();
    let json = env.ok_json(&["--json", "init"]);
    assert_eq!(json["git_excludes_added"], serde_json::json!([]));
    assert_eq!(
        fs::read(env.root().join(".git/info/exclude")).ok(),
        exclude_before
    );
    assert!(env.root().join(PERSONAL_PRIMARY).is_file());
}

#[test]
fn tracked_personal_destination_refuses_without_writes() {
    for tracked in [
        PERSONAL_PRIMARY,
        ".autobuild/skills/ab-coder/SKILL.md",
        ".autobuild/board.db",
    ] {
        let env = Env::new();
        let root = env.root();
        let path = root.join(tracked);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "tracked\n").unwrap();
        git(root, &["add", "-f", tracked]);
        git(root, &["commit", "-q", "-m", "tracked"]);
        // A tracked primary is a personal primary: the refusal still comes before any write.
        let err = assert_refuses_unchanged(&env, &[], false);
        assert!(err.contains(tracked), "{tracked}: {err}");
        assert!(err.contains("git rm --cached -r"), "{err}");
        assert!(err.contains("ab init --shared"), "{err}");
    }

    // `--json`: `{error, remedy, layout}` on stdout.
    let env = Env::new();
    let root = env.root();
    fs::create_dir_all(root.join(".autobuild")).unwrap();
    fs::write(root.join(".autobuild/board.db"), "x").unwrap();
    git(root, &["add", "-f", ".autobuild/board.db"]);
    git(root, &["commit", "-q", "-m", "tracked"]);
    let out = env.ab(&["--json", "init"]);
    assert_eq!(out.status.code(), Some(1));
    let json: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(
        json["error"]
            .as_str()
            .unwrap()
            .contains(".autobuild/board.db")
    );
    assert!(
        json["remedy"]
            .as_str()
            .unwrap()
            .contains("git rm --cached -r")
    );
    assert_eq!(json["layout"]["kind"], "personal");
    assert_eq!(json["layout"]["basis"]["kind"], "fresh");
    assert_eq!(json["layout"]["candidates"].as_array().unwrap().len(), 2);
}

/// Prepares an unsafe destination in a fixture root.
type Setup<'a> = Box<dyn Fn(&Path) + 'a>;

#[test]
fn unsafe_paths_refuse_without_writes() {
    let outside = TempDir::new().unwrap();
    let cases: Vec<(&str, Setup, &str)> = vec![
        (
            ".autobuild symlink",
            Box::new(|root: &Path| {
                std::os::unix::fs::symlink(outside.path(), root.join(".autobuild")).unwrap()
            }),
            "real directory",
        ),
        (
            ".autobuild file",
            Box::new(|root: &Path| fs::write(root.join(".autobuild"), "x").unwrap()),
            "real directory",
        ),
        (
            "skills symlink",
            Box::new(|root: &Path| {
                fs::create_dir_all(root.join(".autobuild")).unwrap();
                std::os::unix::fs::symlink(outside.path(), root.join(".autobuild/skills")).unwrap()
            }),
            "real directory",
        ),
        (
            "artifacts symlink",
            Box::new(|root: &Path| {
                fs::create_dir_all(root.join(".autobuild")).unwrap();
                std::os::unix::fs::symlink(outside.path(), root.join(".autobuild/artifacts"))
                    .unwrap()
            }),
            "real directory",
        ),
        (
            "board.db symlink",
            Box::new(|root: &Path| {
                fs::create_dir_all(root.join(".autobuild")).unwrap();
                fs::write(outside.path().join("outside.db"), "OUTSIDE").unwrap();
                std::os::unix::fs::symlink(
                    outside.path().join("outside.db"),
                    root.join(".autobuild/board.db"),
                )
                .unwrap()
            }),
            "regular file",
        ),
    ];
    for (name, setup, remedy) in cases {
        let env = Env::new();
        setup(env.root());
        let outside_before = support::snapshot_tree(outside.path());
        let err = assert_refuses_unchanged(&env, &[], false);
        assert!(err.contains(remedy), "{name}: {err}");
        support::assert_tree_unchanged(outside.path(), &outside_before, name);
    }
    assert!(
        fs::read_dir(outside.path())
            .unwrap()
            .all(|e| { e.unwrap().file_name() == "outside.db" })
    );
    assert_eq!(
        fs::read(outside.path().join("outside.db")).unwrap(),
        b"OUTSIDE"
    );
}

#[test]
fn exclusion_failure_refuses() {
    // (a) The local exclude cannot be written.
    let env = Env::new();
    let info = env.root().join(".git/info");
    if info.exists() {
        fs::remove_dir_all(&info).unwrap();
    }
    fs::write(&info, "not a directory").unwrap();
    let err = assert_refuses_unchanged(&env, &[], false);
    assert!(err.contains(".git/info/exclude"), "{err}");
    assert!(!exists(&env.root().join(".autobuild")));

    // (b) A committed negation un-ignores `.autobuild`: the rule is named.
    let env = Env::new();
    env.commit_gitignore("!/.autobuild\n");
    let err = assert_refuses_unchanged(&env, &[], true);
    assert!(err.contains(".gitignore:1:!/.autobuild"), "{err}");
    assert!(!exists(&env.root().join(".autobuild")));

    // A directory-only negation before `.autobuild/` exists: Git names no rule, and the remedy
    // still reads cleanly.
    let env = Env::new();
    env.commit_gitignore("!/.autobuild/\n");
    let out = env.ab(&["--json", "init"]);
    assert_eq!(out.status.code(), Some(1));
    let json: Value = serde_json::from_slice(&out.stdout).unwrap();
    let remedy = json["remedy"].as_str().unwrap();
    assert!(remedy.contains("`!` rule"), "{remedy}");
    assert!(!remedy.contains("``"), "{remedy}");
    assert!(!exists(&env.root().join(".autobuild")));
}

#[test]
fn init_from_a_linked_worktree_writes_personal_files_to_the_main_checkout() {
    let env = Env::new();
    let root = fs::canonicalize(env.root()).unwrap();
    let wt_parent = TempDir::new().unwrap();
    let wt = wt_parent.path().join("wt");
    git(
        &root,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "feature",
            wt.to_str().unwrap(),
        ],
    );
    let mut cmd = support::ab_command(&ab_bin(), &root);
    let out = cmd
        .current_dir(&wt)
        .env_remove("AB_REPO_ROOT")
        .env("PATH", env.bin.path())
        .env("HOME", env.home.path())
        .stdin(Stdio::null())
        .args(["--json", "init"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(root.join(PERSONAL_PRIMARY).is_file());
    assert!(root.join(".autobuild/skills/ab-guide/SKILL.md").is_file());
    assert!(!exists(&wt.join(".autobuild/autobuild.toml")));
    assert!(!exists(&wt.join(".autobuild/skills")));
    let exclude = fs::read_to_string(root.join(".git/info/exclude")).unwrap();
    assert!(exclude.lines().any(|l| l == "/.autobuild/"));
}

#[test]
fn non_git_checkout_refuses_personal_but_allows_shared() {
    let scratch = TempDir::new().unwrap();
    let root = fs::canonicalize(scratch.path()).unwrap();
    let bin = TempDir::new().unwrap();
    std::os::unix::fs::symlink(host_which("git"), bin.path().join("git")).unwrap();
    let run = |args: &[&str]| {
        support::ab_command(&ab_bin(), &root)
            .env("PATH", bin.path())
            .stdin(Stdio::null())
            .args(args)
            .output()
            .unwrap()
    };
    let out = run(&["--json", "init"]);
    assert_eq!(out.status.code(), Some(1));
    let json: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(json["remedy"].as_str().unwrap().contains("git init"));
    assert!(json["layout"].is_object());
    assert!(fs::read_dir(&root).unwrap().next().is_none());

    let json: Value = serde_json::from_slice(&run(&["--json", "init", "--shared"]).stdout).unwrap();
    assert_eq!(json["layout"]["kind"], "shared");
    assert!(root.join("autobuild.toml").is_file());
    let out = run(&["msg", "post", "general", "hi"]);
    assert!(out.status.success(), "{}", stderr(&out));
}

// --- B. Personal files, preservation, no discovery, shared repair, migration, broken config ---

#[test]
fn rerun_preserves_personal_customizations() {
    let env = Env::new();
    env.ok_json(&["--json", "init"]);
    let root = env.root();
    let primary = root.join(PERSONAL_PRIMARY);
    let mut cfg = fs::read_to_string(&primary).unwrap();
    cfg.push_str("\n# my edit\n");
    fs::write(&primary, &cfg).unwrap();
    let lead = root.join(".autobuild/skills/ab-lead/SKILL.md");
    let mut skill = fs::read_to_string(&lead).unwrap();
    skill.push_str("\nAlways say hi.\n");
    fs::write(&lead, &skill).unwrap();

    let json = env.ok_json(&["--json", "init"]);
    assert_eq!(json["repair"], true);
    assert_eq!(json["config_created"], false);
    assert_eq!(json["skills_installed"], serde_json::json!([]));
    assert_eq!(fs::read_to_string(&primary).unwrap(), cfg);
    assert_eq!(fs::read_to_string(&lead).unwrap(), skill);

    let out = env.ab(&["init", "--no-agent"]);
    assert!(
        stdout(&out).contains("  layout: personal (repair)\n"),
        "{}",
        stdout(&out)
    );
}

#[test]
fn personal_init_never_creates_discovery_files() {
    let env = Env::new();
    let root = env.root();
    fs::create_dir_all(root.join(".claude/skills/mine")).unwrap();
    fs::write(root.join(".claude/settings.json"), "{}").unwrap();
    fs::write(root.join("AGENTS.md"), "# agents\n").unwrap();
    git(root, &["add", "."]);
    git(root, &["commit", "-q", "-m", "discovery"]);
    let claude_before = support::snapshot_tree(&root.join(".claude"));
    let agents_before = fs::read(root.join("AGENTS.md")).unwrap();
    let git_before = git_state(root);

    let out = env.ab(&["init", "--no-agent"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let text = stdout(&out);
    assert!(text.contains("  layout: personal\n"), "{text}");
    assert!(
        text.contains("  created: .autobuild/autobuild.toml\n"),
        "{text}"
    );
    support::assert_tree_unchanged(&root.join(".claude"), &claude_before, ".claude");
    assert_eq!(fs::read(root.join("AGENTS.md")).unwrap(), agents_before);
    assert!(!exists(&root.join(".agents")));
    assert!(!exists(&root.join("autobuild.toml")));
    let git_after = git_state(root);
    assert_eq!(git_after.status, git_before.status);
    assert_eq!(git_after.gitignore, git_before.gitignore);
}

#[test]
fn shared_repair_without_primary() {
    for args in [vec!["--json", "init"], vec!["--json", "init", "--shared"]] {
        let env = Env::new();
        let root = env.root();
        let coder = root.join(".agents/skills/ab-coder/SKILL.md");
        fs::create_dir_all(coder.parent().unwrap()).unwrap();
        fs::write(&coder, "MY CODER\n").unwrap();
        fs::create_dir_all(root.join(".claude")).unwrap();

        let json = env.ok_json(&args);
        assert_eq!(json["repair"], true, "{args:?}");
        assert_eq!(json["config_created"], true);
        assert_eq!(json["layout"]["kind"], "shared");
        assert_eq!(json["layout"]["basis"]["kind"], "shared_primary");
        assert!(root.join("autobuild.toml").is_file());
        assert!(!exists(&root.join(PERSONAL_PRIMARY)));
        assert!(!exists(&root.join(".autobuild/skills")));
        assert_eq!(fs::read_to_string(&coder).unwrap(), "MY CODER\n");
        assert!(root.join(".agents/skills/ab-guide/SKILL.md").is_file());
        assert!(
            fs::symlink_metadata(root.join(".claude/skills/ab-guide"))
                .unwrap()
                .file_type()
                .is_symlink()
        );
    }
}

#[test]
fn fresh_shared_init() {
    let env = Env::new();
    let root = env.root();
    fs::create_dir_all(root.join(".claude")).unwrap();
    let json = env.ok_json(&["--json", "init", "--shared"]);
    assert_eq!(json["repair"], false);
    assert_eq!(json["layout"]["kind"], "shared");
    assert_eq!(
        json["git_excludes_added"],
        serde_json::json!(["/.autobuild/"])
    );
    assert!(root.join("autobuild.toml").is_file());
    assert!(root.join(".agents/skills/ab-coder/SKILL.md").is_file());
    assert!(root.join(".claude/skills/ab-coder").exists());
    assert!(!exists(&root.join(PERSONAL_PRIMARY)));
    assert!(!exists(&root.join(".autobuild/skills")));
}

#[test]
fn shared_on_personal_needs_confirmation_and_writes_nothing() {
    let env = Env::new();
    env.ok_json(&["--json", "init"]);
    let before = snapshot_worktree(env.root());
    let out = env.ab(&["init", "--shared"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(
        stdout(&out).contains("Promotion preview"),
        "{}",
        stdout(&out)
    );
    let err = stderr(&out);
    assert!(
        err.contains("needs confirmation") && err.contains("--yes"),
        "{err}"
    );
    assert_eq!(snapshot_worktree(env.root()), before);

    let out = env.ab(&["--json", "init", "--shared"]);
    assert_eq!(out.status.code(), Some(1));
    let json: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(json["error"].as_str().unwrap().contains("confirmation"));
    assert!(json["remedy"].as_str().unwrap().contains("--shared --yes"));
    assert_eq!(json["layout"]["kind"], "personal");
    assert_eq!(json["layout"]["basis"]["kind"], "personal_primary");
    assert_eq!(snapshot_worktree(env.root()), before);
}

#[test]
fn dual_primary_init_refuses_with_both_candidates() {
    let env = Env::new();
    let root = fs::canonicalize(env.root()).unwrap();
    fs::write(root.join("autobuild.toml"), "base_branch = \"main\"\n").unwrap();
    fs::create_dir_all(root.join(".autobuild")).unwrap();
    fs::write(root.join(PERSONAL_PRIMARY), "base_branch = \"main\"\n").unwrap();
    let err = assert_refuses_unchanged(&env, &[], false);
    assert!(
        err.contains(&root.join("autobuild.toml").display().to_string()),
        "{err}"
    );
    assert!(err.contains(&root.join(PERSONAL_PRIMARY).display().to_string()));
    assert!(err.contains("ab doctor"), "{err}");

    let out = env.ab(&["--json", "init", "--shared"]);
    assert_eq!(out.status.code(), Some(1));
    let json: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(json["layout"]["kind"].is_null());
    let candidates = json["layout"]["candidates"].as_array().unwrap();
    assert_eq!(candidates.len(), 2);
    assert!(candidates.iter().all(|c| c["present"] == true));
}

#[test]
fn broken_personal_config_still_installs_and_reports() {
    let env = Env::new();
    let root = env.root();
    fs::create_dir_all(root.join(".autobuild")).unwrap();
    fs::write(root.join(PERSONAL_PRIMARY), "[[[\n").unwrap();
    let json = env.ok_json(&["--json", "init"]);
    assert!(json["config_error"].is_string());
    assert!(root.join(".autobuild/skills/ab-guide/SKILL.md").is_file());
    let check = json["doctor"]["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["id"] == "config.autobuild_toml")
        .unwrap();
    assert_eq!(check["status"], "error");
    assert!(
        check["summary"]
            .as_str()
            .unwrap()
            .contains(PERSONAL_PRIMARY)
    );

    // A 1.x key in the personal primary is a 1.x finding.
    fs::write(root.join(PERSONAL_PRIMARY), "baseBranch = \"main\"\n").unwrap();
    let json = env.ok_json(&["--json", "init"]);
    assert_eq!(json["doctor"]["state"], "legacy_1x");
    fs::write(root.join(PERSONAL_PRIMARY), "[director]").unwrap();
    env.ok_json(&["--json", "init"]);
    assert_eq!(
        autobuild::board::Board::open(&root.join(".autobuild/board.db"))
            .unwrap()
            .intake_instance()
            .unwrap()
            .unwrap()
            .id,
        "director"
    );
}

#[test]
fn skills_only_1x_checkout_is_a_shared_repair() {
    let env = Env::new();
    let root = env.root();
    fs::create_dir_all(root.join(".agents/skills/ab-implement")).unwrap();
    fs::write(root.join(".agents/skills/ab-implement/SKILL.md"), "1.x\n").unwrap();
    let json = env.ok_json(&["--json", "init"]);
    assert_eq!(json["layout"]["kind"], "shared");
    assert_eq!(json["repair"], true);
    assert_eq!(
        json["legacy_skills_detected"],
        serde_json::json!([".agents/skills/ab-implement"])
    );
    assert!(root.join("autobuild.toml").is_file());
    assert!(!exists(&root.join(PERSONAL_PRIMARY)));
    assert!(!exists(&root.join(".autobuild/skills")));
}

#[test]
fn init_help_names_both_layouts() {
    let env = Env::new();
    let out = env.ab(&["init", "--help"]);
    assert!(out.status.success());
    let help = stdout(&out);
    assert!(help.contains("--shared"), "{help}");
    assert!(help.contains(".autobuild/skills/ab-*"), "{help}");
    assert!(help.contains("personal by default"), "{help}");
}

#[test]
fn explicit_checkout_delivery_and_intake() -> anyhow::Result<()> {
    use autobuild::{
        board::Board,
        config::roster::RosterDocument,
        tui::data::{ChannelReplyState, FeedLoadTarget, HarnessProbe, TuiDataLoader},
    };
    for primary in [PERSONAL_PRIMARY, "autobuild.toml"] {
        let env = Env::new();
        let root = env.root();
        git(root, &["branch", "-M", "main"]);
        let path = root.join(primary);
        fs::create_dir_all(path.parent().unwrap())?;
        let mut doc = RosterDocument::generated("project-lead")?.0;
        doc.insert("base_branch".into(), "main".into());
        let text = toml::to_string(&doc)?;
        fs::write(
            path,
            format!(
                "{text}\n[roles.project-lead.fallback]\nrunner='codex'\nmodel='reserve'\n[verify]\ncommands=['git diff --exit-code']"
            ),
        )?;
        for _ in 0..2 {
            env.ok_json(&["--json", "init", "--no-agent"]);
            assert!(
                Board::open(&root.join(".autobuild/board.db"))?
                    .instance("director")?
                    .is_none()
            );
        }
        if primary != "autobuild.toml" {
            assert_eq!(git(root, &["status", "--porcelain"]), "");
        } else {
            git(root, &["add", "autobuild.toml", ".agents"]);
            git(root, &["commit", "-qm", "team"]);
        }
        let svc = support::service_for_repo(root.into(), "user".into(), None)?;
        let mut ui = TuiDataLoader::new(root.into());
        ui.set_harness_probe(HarnessProbe::AllBuiltIn);
        let mut board = svc.open_board()?;
        let hold = "project-lead:fallback-hold";
        assert!(board.acquire_lease(hold, "test", 300)?);
        let held = ui.load_full(None)?;
        assert!(held.director_fallback_hold.is_none());
        assert!(held.project_leads[0].fallback_hold.is_some());
        assert_eq!(
            held.project_leads[0].recovery,
            "ab runner clear project-lead"
        );
        board.release_lease(hold, Some("test"))?;
        assert!(ui.load_full(None)?.project_leads[0].fallback_hold.is_none());
        let channels = ["general", "intake", "merges", "escalations"];
        for ch in channels {
            svc.msg_post(ch, "@project-lead review", None, &[])?;
        }
        let mut check = |state| -> anyhow::Result<()> {
            for ch in channels {
                let snap = ui.load_full(Some(&FeedLoadTarget::Channel(ch.into())))?;
                assert_eq!(snap.loaded_channel_reply_state, state, "{ch}");
                assert_eq!(snap.intake.as_ref().unwrap().label, "project-lead");
                assert!(
                    snap.dm_harnesses
                        .iter()
                        .any(|h| h.runner == "codex" && h.models.iter().any(|m| m.0 == "reserve"))
                );
                if state == ChannelReplyState::Idle {
                    assert!(snap.director_last_seen_at.is_some());
                }
                if ch == "general" {
                    let mut app = autobuild::tui::app::App::new(None);
                    app.apply_snapshot(snap);
                    let mut term =
                        ratatui::Terminal::new(ratatui::backend::TestBackend::new(160, 48))?;
                    term.draw(|f| {
                        autobuild::tui::ui::render(f, &app);
                    })?;
                    let screen: String = term
                        .backend()
                        .buffer()
                        .content()
                        .iter()
                        .map(|c| c.symbol())
                        .collect();
                    let label = match state {
                        ChannelReplyState::Idle => "Pinned · ",
                        ChannelReplyState::Queued => "waiting for project-lead",
                        ChannelReplyState::Replying => "project-lead is replying",
                    };
                    assert!(screen.contains(label), "{label}: {screen}");
                }
            }
            Ok(())
        };
        check(ChannelReplyState::Queued)?;
        board.claim_wakes_for_target("project-lead")?;
        board.start_turn_run(None, "project-lead", None, "sh:true", None, None)?;
        check(ChannelReplyState::Replying)?;
        for ch in channels {
            board.post_message(ch, None, "project-lead", "reply", &[])?;
        }
        check(ChannelReplyState::Idle)?;
        let agents = env.ok_json(&["--json", "agent", "list", "--all"]);
        assert!(
            agents
                .as_array()
                .unwrap()
                .iter()
                .all(|a| a["address"] != "director")
        );
        let t = svc.ticket_create("Deliver", "demo", "ready", None)?;
        let mut commands = include_str!("../skills/guide/references/cookbook.md")
            .split_once("## One checkout")
            .unwrap()
            .1
            .split_once("```sh\n")
            .unwrap()
            .1
            .split_once("```")
            .unwrap()
            .0
            .lines();
        let mut next = |slug: &str| {
            let line = commands
                .next()
                .unwrap()
                .replace("<id>", &t.id)
                .replace("<slug>", slug);
            let out = env.ab(&line.split_whitespace().skip(1).collect::<Vec<_>>());
            assert!(out.status.success(), "{line}: {}", stderr(&out));
            out
        };
        let started: Value = serde_json::from_slice(&next("").stdout)?;
        let slug = started["slug"].as_str().unwrap();
        let build = board.get_build_by_slug(slug)?.unwrap();
        assert_eq!(build.change_count, 1);
        let wt = Path::new(build.worktree_path.as_deref().unwrap());
        next(slug);
        fs::write(wt.join("delivered"), "ok")?;
        git(wt, &["add", "delivered"]);
        git(wt, &["commit", "-qm", "deliver"]);
        next(slug);
        let verified = board.get_build_by_slug(slug)?.unwrap();
        let receipt = board
            .get_verify_receipt(verified.verify_receipt_id.as_deref().unwrap())?
            .unwrap();
        assert!(receipt.clean && receipt.passed);
        next(slug);
        assert_eq!(board.get_build_by_slug(slug)?.unwrap().status, "merged");
        assert_eq!(fs::read_to_string(root.join("delivered"))?, "ok");
    }
    Ok(())
}
