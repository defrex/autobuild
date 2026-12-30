//! Hostile-environment regression suite for the inherited `AB_REPO_ROOT` / turn-identity guard.
//!
//! Each test builds its own temp "live" repository (initialized board, a ticket, a build with a
//! linked worktree, and a seed message) entirely through sanitized `ab` children that have exited
//! before the baseline snapshot is taken. Commands are then run with a fake turn environment that
//! points at that live repository. Every expected refusal runs as its own command with its own
//! exit-status assertion, and the live tree must be byte-for-byte unchanged afterwards. Intentional
//! live writes only happen in a separate test with its own fixture and no unchanged assertion.

use std::ffi::{OsStr, OsString};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use serde_json::Value;
use tempfile::TempDir;

mod support;

const COMMAND_TIMEOUT: Duration = Duration::from_secs(30);
const FIXTURE_SLUG: &str = "fx";

fn ab_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_ab"))
}

/// Leading `git` args for every helper invocation. Git may spawn a detached
/// `git maintenance run --auto` after `commit`; that background writer can mutate
/// `.git` after the helper returns and race a `snapshot_tree` baseline/compare.
const GIT_NO_AUTO_MAINTENANCE: [&str; 2] = ["-c", "maintenance.auto=false"];

/// A `git` command with no inherited `AB_*`, global/system config, repository overrides,
/// or background auto-maintenance.
fn git(dir: &Path, args: &[&str]) {
    let out = support::sanitized_command("git")
        .current_dir(dir)
        .args(GIT_NO_AUTO_MAINTENANCE)
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "Autobuild Test")
        .env("GIT_AUTHOR_EMAIL", "test@autobuild.local")
        .env("GIT_COMMITTER_NAME", "Autobuild Test")
        .env("GIT_COMMITTER_EMAIL", "test@autobuild.local")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .output()
        .expect("spawn git");
    assert!(
        out.status.success(),
        "git {} failed in {}: {}",
        args.join(" "),
        dir.display(),
        String::from_utf8_lossy(&out.stderr)
    );
}

fn git_stdout(dir: &Path, args: &[&str]) -> String {
    let out = support::sanitized_command("git")
        .current_dir(dir)
        .args(GIT_NO_AUTO_MAINTENANCE)
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .expect("spawn git");
    assert!(out.status.success(), "git {} failed", args.join(" "));
    String::from_utf8_lossy(&out.stdout).to_string()
}

fn init_git_repo(dir: &Path) {
    git(dir, &["init", "-q", "-b", "main"]);
    fs::write(dir.join("README.md"), "# scratch\n").unwrap();
    git(dir, &["add", "README.md"]);
    git(dir, &["commit", "-q", "-m", "initial"]);
}

struct RunOutput {
    status: ExitStatus,
    stdout: String,
    stderr: String,
}

/// Runs `cmd` with stdout/stderr captured to files outside every fixture tree, bounded by
/// [`COMMAND_TIMEOUT`] (the child is killed and the test fails if it does not exit).
fn run(mut cmd: Command, context: &str) -> RunOutput {
    let capture = TempDir::new().expect("capture tempdir");
    let out_path = capture.path().join("stdout");
    let err_path = capture.path().join("stderr");
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(fs::File::create(&out_path).unwrap())
        .stderr(fs::File::create(&err_path).unwrap())
        .spawn()
        .unwrap_or_else(|e| panic!("{context}: spawn failed: {e}"));
    let deadline = Instant::now() + COMMAND_TIMEOUT;
    let status = loop {
        if let Some(status) = child.try_wait().expect("try_wait") {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!(
                "{context}: did not exit within {COMMAND_TIMEOUT:?}; stderr: {}",
                fs::read_to_string(&err_path).unwrap_or_default()
            );
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    RunOutput {
        status,
        stdout: fs::read_to_string(&out_path).unwrap(),
        stderr: fs::read_to_string(&err_path).unwrap(),
    }
}

fn assert_success(out: &RunOutput, context: &str) {
    assert!(
        out.status.success(),
        "{context}: expected success; status={} stdout={} stderr={}",
        out.status,
        out.stdout,
        out.stderr
    );
}

/// Asserts a refusal: non-zero exit and a diagnostic containing `needle`.
fn assert_refused(out: &RunOutput, needle: &str, context: &str) {
    assert!(
        !out.status.success(),
        "{context}: expected refusal but command succeeded; stdout={} stderr={}",
        out.stdout,
        out.stderr
    );
    assert!(
        out.stderr.contains(needle),
        "{context}: stderr should contain {needle:?}; stderr={}",
        out.stderr
    );
}

/// Replaces (or adds) `key` in an environment list.
fn with_var(env: &[(OsString, OsString)], key: &str, value: &OsStr) -> Vec<(OsString, OsString)> {
    let mut env = without_var(env, key);
    env.push((OsString::from(key), value.to_os_string()));
    env
}

fn without_var(env: &[(OsString, OsString)], key: &str) -> Vec<(OsString, OsString)> {
    env.iter()
        .filter(|(k, _)| k.as_os_str() != OsStr::new(key))
        .cloned()
        .collect()
}

/// A temp "live" repository with an initialized board, one ticket, one build (branch + linked
/// worktree), and a seed message, all created by sanitized `ab` children that have exited.
struct LiveFixture {
    _tmp: TempDir,
    root: PathBuf,
    worktree: PathBuf,
}

impl LiveFixture {
    fn new() -> Self {
        Self::with_setup(|_| {})
    }

    /// Like [`LiveFixture::new`], running `setup` on the live root before returning so any extra
    /// fixture paths exist before a test takes its baseline.
    fn with_setup(setup: impl FnOnce(&Path)) -> Self {
        let tmp = TempDir::new().expect("live tempdir");
        let root = fs::canonicalize(tmp.path()).unwrap();
        init_git_repo(&root);
        let bin = ab_bin();
        for args in [
            vec!["init"],
            vec!["ticket", "create", "Fixture ticket"],
            vec!["build", "start", "T-1", "--slug", FIXTURE_SLUG],
            vec!["msg", "post", "general", "seed"],
        ] {
            let mut cmd = support::ab_command(&bin, &root);
            cmd.args(&args);
            let out = run(cmd, &format!("fixture ab {}", args.join(" ")));
            assert_success(&out, &format!("fixture ab {}", args.join(" ")));
        }
        // The worktree lives under the (test) state home, not the checkout (runtime.md §3); read
        // the recorded path rather than deriving one.
        let mut show = support::ab_command(&bin, &root);
        show.args(["--json", "build", "show", FIXTURE_SLUG]);
        let out = run(show, "fixture ab build show");
        assert_success(&out, "fixture ab build show");
        let shown: Value = serde_json::from_str(&out.stdout).expect("build show json");
        let worktree = PathBuf::from(
            shown["build"]["worktree_path"]
                .as_str()
                .expect("build worktree_path"),
        );
        assert!(worktree.is_dir(), "fixture build worktree missing");
        setup(&root);
        Self {
            _tmp: tmp,
            root,
            worktree,
        }
    }

    fn hostile_env(&self) -> Vec<(OsString, OsString)> {
        support::turn_env(&self.root, "x")
    }
}

/// Commands an agent might run in a scratch directory; each must be refused on its own.
fn scratch_commands() -> Vec<Vec<&'static str>> {
    vec![
        vec!["init"],
        vec!["msg", "post", "general", "hi"],
        vec!["ticket", "create", "t"],
        vec!["build", "start", "T-1"],
        vec!["up", "--no-ui"],
    ]
}

fn assert_each_refused(cwd: &Path, env: &[(OsString, OsString)], needle: &str) {
    let bin = ab_bin();
    for args in scratch_commands() {
        let mut cmd = support::leaky_ab_command(&bin, cwd, env);
        cmd.args(&args);
        let context = format!("ab {} in {}", args.join(" "), cwd.display());
        let out = run(cmd, &context);
        assert_refused(&out, needle, &context);
        assert!(
            out.stderr.contains("refusing to run"),
            "{context}: stderr={}",
            out.stderr
        );
    }
}

fn assert_no_autobuild_artifacts(dir: &Path) {
    for name in [".autobuild", ".claude", ".agents", "autobuild.toml"] {
        assert!(
            fs::symlink_metadata(dir.join(name)).is_err(),
            "{} must not be created in {}",
            name,
            dir.display()
        );
    }
}

fn read_messages(root: &Path, channel: &str) -> Vec<Value> {
    let mut cmd = support::ab_command(&ab_bin(), root);
    cmd.args(["--json", "msg", "read", channel, "--limit", "100"]);
    let out = run(cmd, &format!("read #{channel}"));
    assert_success(&out, &format!("read #{channel}"));
    serde_json::from_str::<Value>(&out.stdout)
        .unwrap_or_else(|e| panic!("parse msg read JSON: {e}; stdout={}", out.stdout))
        .as_array()
        .cloned()
        .expect("message array")
}

/// A fresh non-Git scratch board opted into explicitly with `AB_REPO_ROOT=<scratch>` under an
/// otherwise hostile turn environment. A personal setup needs Git, so the board is shared
/// (`ab init --shared`, ADR 012 §3).
fn opt_in_scratch(live: &LiveFixture) -> (TempDir, Vec<(OsString, OsString)>) {
    let scratch = TempDir::new().unwrap();
    let scratch_root = fs::canonicalize(scratch.path()).unwrap();
    let env = with_var(
        &live.hostile_env(),
        "AB_REPO_ROOT",
        scratch_root.as_os_str(),
    );
    let bin = ab_bin();
    for args in [
        vec!["init", "--shared"],
        vec!["msg", "post", "general", "hi"],
    ] {
        if args[0] == "msg" {
            // The explicit roster provisions its default instances on first sync.
            let mut board =
                autobuild::board::Board::open(&scratch_root.join(".autobuild/board.db")).unwrap();
            board
                .sync_instances(
                    &autobuild::config::Config::load(&scratch_root).unwrap(),
                    &scratch_root,
                )
                .unwrap();
            support::managed_turn(&scratch_root, "planner", "x", "trn_x");
        }
        let mut cmd = support::leaky_ab_command(&bin, &scratch_root, &env);
        cmd.args(&args);
        let context = format!("opt-in ab {}", args.join(" "));
        let out = run(cmd, &context);
        assert_success(&out, &context);
    }
    (scratch, env)
}

#[test]
fn non_git_scratch_personal_init_refuses_with_git_init_remedy() {
    let live = LiveFixture::new();
    let scratch = TempDir::new().unwrap();
    let scratch_root = fs::canonicalize(scratch.path()).unwrap();
    let env = with_var(
        &live.hostile_env(),
        "AB_REPO_ROOT",
        scratch_root.as_os_str(),
    );
    let before = support::snapshot_tree(&scratch_root);
    let mut cmd = support::leaky_ab_command(&ab_bin(), &scratch_root, &env);
    cmd.arg("init");
    let out = run(cmd, "opt-in personal ab init");
    assert_eq!(out.status.code(), Some(1), "{}", out.stderr);
    assert!(out.stderr.contains("git init"), "{}", out.stderr);
    assert!(out.stderr.contains("ab init --shared"), "{}", out.stderr);
    support::assert_tree_unchanged(&scratch_root, &before, "non-git personal init refusal");
    assert_no_autobuild_artifacts(&scratch_root);
}

#[test]
fn non_git_scratch_commands_are_refused_and_live_is_untouched() {
    let live = LiveFixture::new();
    let baseline = support::snapshot_tree(&live.root);
    let scratch = TempDir::new().unwrap();
    let scratch_baseline = support::snapshot_tree(scratch.path());

    assert_each_refused(scratch.path(), &live.hostile_env(), "AB_REPO_ROOT");

    assert_no_autobuild_artifacts(scratch.path());
    support::assert_tree_unchanged(scratch.path(), &scratch_baseline, "non-git scratch");
    support::assert_tree_unchanged(&live.root, &baseline, "live after non-git scratch refusals");
}

#[test]
fn git_scratch_commands_are_refused_and_live_is_untouched() {
    let live = LiveFixture::new();
    let baseline = support::snapshot_tree(&live.root);
    let scratch = TempDir::new().unwrap();
    init_git_repo(scratch.path());
    let scratch_baseline = support::snapshot_tree(scratch.path());

    assert_each_refused(scratch.path(), &live.hostile_env(), "AB_REPO_ROOT");

    assert_no_autobuild_artifacts(scratch.path());
    assert_eq!(
        git_stdout(scratch.path(), &["branch", "--list", "--format=%(refname)"]).trim(),
        "refs/heads/main"
    );
    support::assert_tree_unchanged(scratch.path(), &scratch_baseline, "git scratch");
    support::assert_tree_unchanged(&live.root, &baseline, "live after git scratch refusals");
}

#[test]
fn unresolvable_inherited_root_is_refused_with_specific_diagnostic() {
    let live = LiveFixture::new();
    let baseline = support::snapshot_tree(&live.root);
    let scratch = TempDir::new().unwrap();
    init_git_repo(scratch.path());
    let bin = ab_bin();

    let missing = live.root.join("does-not-exist");
    let env = with_var(&live.hostile_env(), "AB_REPO_ROOT", missing.as_os_str());
    let mut cmd = support::leaky_ab_command(&bin, scratch.path(), &env);
    cmd.args(["msg", "post", "general", "hi"]);
    let out = run(cmd, "nonexistent AB_REPO_ROOT");
    assert_refused(
        &out,
        "AB_REPO_ROOT does not exist",
        "nonexistent AB_REPO_ROOT",
    );

    // A regular file resolves, but is not a usable root: reported as a resolution error.
    let file = live.root.join("README.md");
    let env = with_var(&live.hostile_env(), "AB_REPO_ROOT", file.as_os_str());
    let mut cmd = support::leaky_ab_command(&bin, scratch.path(), &env);
    cmd.args(["msg", "post", "general", "hi"]);
    let out = run(cmd, "regular-file AB_REPO_ROOT");
    assert_refused(
        &out,
        "AB_REPO_ROOT could not be resolved",
        "regular-file AB_REPO_ROOT",
    );
    assert!(!out.stderr.contains("does not exist"), "{}", out.stderr);

    // A path beneath a regular file fails canonicalization with ENOTDIR (deterministic, even as
    // root), which is not reported as "does not exist".
    let beneath = file.join("child");
    let env = with_var(&live.hostile_env(), "AB_REPO_ROOT", beneath.as_os_str());
    let mut cmd = support::leaky_ab_command(&bin, scratch.path(), &env);
    cmd.args(["msg", "post", "general", "hi"]);
    let out = run(cmd, "file/child AB_REPO_ROOT");
    assert_refused(
        &out,
        "AB_REPO_ROOT could not be resolved",
        "file/child AB_REPO_ROOT",
    );
    assert!(!out.stderr.contains("does not exist"), "{}", out.stderr);

    assert_no_autobuild_artifacts(scratch.path());
    support::assert_tree_unchanged(&live.root, &baseline, "live after unresolvable roots");
}

#[test]
fn explicit_scratch_root_opt_in_keeps_turn_identity() {
    let live = LiveFixture::new();
    let baseline = support::snapshot_tree(&live.root);

    let (scratch, _env) = opt_in_scratch(&live);

    let messages = read_messages(scratch.path(), "general");
    let hi: Vec<&Value> = messages.iter().filter(|m| m["body"] == "hi").collect();
    assert_eq!(hi.len(), 1, "{messages:?}");
    assert_eq!(hi[0]["author"], "planner:x");
    support::assert_tree_unchanged(&live.root, &baseline, "live after scratch opt-in");
}

#[test]
fn turn_identity_cannot_post_as_user() {
    let live = LiveFixture::new();
    let baseline = support::snapshot_tree(&live.root);
    let (scratch, env) = opt_in_scratch(&live);
    let scratch_root = fs::canonicalize(scratch.path()).unwrap();
    let bin = ab_bin();

    let cases: Vec<(&str, Vec<(OsString, OsString)>)> = vec![
        (
            "AB_ACTOR unset with AB_TURN_ID",
            without_var(&env, "AB_ACTOR"),
        ),
        (
            "AB_ACTOR=user with AB_ROLE",
            vec![
                ("AB_REPO_ROOT".into(), scratch_root.clone().into_os_string()),
                ("AB_ACTOR".into(), "user".into()),
                ("AB_ROLE".into(), "coder".into()),
            ],
        ),
        (
            "empty AB_ACTOR with AB_TURN_ID",
            vec![
                ("AB_REPO_ROOT".into(), scratch_root.clone().into_os_string()),
                ("AB_ACTOR".into(), "".into()),
                ("AB_TURN_ID".into(), "trn_x".into()),
            ],
        ),
    ];
    for (context, case_env) in &cases {
        let mut cmd = support::leaky_ab_command(&bin, &scratch_root, case_env);
        cmd.args(["msg", "post", "general", "impersonation"]);
        let out = run(cmd, context);
        assert_refused(&out, "refusing to act as `user`", context);
    }

    let messages = read_messages(&scratch_root, "general");
    assert!(
        messages.iter().all(|m| m["author"] != "user"),
        "no message may be authored by user: {messages:?}"
    );
    assert!(messages.iter().all(|m| m["body"] != "impersonation"));

    // A fully sanitized human invocation pinned to the scratch board still posts as `user`.
    let mut cmd = support::ab_command(&bin, &scratch_root);
    cmd.args(["msg", "post", "general", "human"]);
    let out = run(cmd, "sanitized human post");
    assert_success(&out, "sanitized human post");
    let messages = read_messages(&scratch_root, "general");
    let human: Vec<&Value> = messages.iter().filter(|m| m["body"] == "human").collect();
    assert_eq!(human.len(), 1);
    assert_eq!(human[0]["author"], "user");

    support::assert_tree_unchanged(&live.root, &baseline, "live after identity checks");
}

#[test]
fn nested_non_git_dir_inside_live_tree_is_refused() {
    let live = LiveFixture::with_setup(|root| fs::create_dir(root.join("sub")).unwrap());
    let baseline = support::snapshot_tree(&live.root);
    let sub = live.root.join("sub");
    let env = with_var(&live.hostile_env(), "AB_REPO_ROOT", sub.as_os_str());
    let bin = ab_bin();

    for args in [vec!["init"], vec!["msg", "post", "general", "hi"]] {
        let mut cmd = support::leaky_ab_command(&bin, &sub, &env);
        cmd.args(&args);
        let context = format!("nested ab {}", args.join(" "));
        let out = run(cmd, &context);
        assert_refused(&out, "current directory belongs to repository", &context);
    }

    support::assert_tree_unchanged(&live.root, &baseline, "live after nested-dir refusals");
}

#[test]
fn legitimate_turn_cwds_write_to_live_board() {
    // Separate fixture and no unchanged-snapshot assertion: these writes are intentional.
    let live = LiveFixture::new();
    let env = support::turn_env(&live.root, FIXTURE_SLUG);
    support::managed_turn(
        &live.root,
        "planner",
        FIXTURE_SLUG,
        &format!("trn_{FIXTURE_SLUG}"),
    );
    let worktree_sub = live.worktree.join("nested/dir");
    fs::create_dir_all(&worktree_sub).unwrap();
    let links = TempDir::new().unwrap();
    let link = links.path().join("live-link");
    std::os::unix::fs::symlink(&live.root, &link).unwrap();
    let link_env = with_var(&env, "AB_REPO_ROOT", link.as_os_str());

    let channel = FIXTURE_SLUG.to_string();
    let bin = ab_bin();
    let cases: Vec<(&Path, &Vec<(OsString, OsString)>)> = vec![
        (&live.root, &env),
        (&live.worktree, &env),
        (&worktree_sub, &env),
        (&live.worktree, &link_env),
    ];
    for (i, (cwd, case_env)) in cases.iter().enumerate() {
        let body = format!("ok-{i}");
        let mut cmd = support::leaky_ab_command(&bin, cwd, case_env);
        cmd.args(["msg", "post", &channel, &body]);
        let context = format!("legit post from {}", cwd.display());
        let out = run(cmd, &context);
        assert_success(&out, &context);
    }

    let messages = read_messages(&live.root, &channel);
    for i in 0..cases.len() {
        let body = format!("ok-{i}");
        let found: Vec<&Value> = messages.iter().filter(|m| m["body"] == body).collect();
        assert_eq!(found.len(), 1, "{body} must land on live: {messages:?}");
        assert_eq!(found[0]["author"], format!("planner:{FIXTURE_SLUG}"));
    }
}

#[test]
fn ab_command_isolates_scratch_repo_from_managed_parent() {
    let live = LiveFixture::new();
    let baseline = support::snapshot_tree(&live.root);
    let scratch = TempDir::new().unwrap();
    let root = fs::canonicalize(scratch.path()).unwrap();
    init_git_repo(&root);

    let mut parent: std::collections::HashMap<OsString, OsString> = std::env::vars_os().collect();
    parent.extend(support::turn_env(&live.root, "x"));
    parent.insert("AB_BOARD_ID".into(), "fixture-board".into());
    parent.insert("AB_BOARD_STATE".into(), live.root.join(".autobuild").into());
    parent.insert("AB_HOME".into(), live.root.clone().into());
    parent.insert("AB_REPO".into(), "default".into());
    parent.insert("XDG_STATE_HOME".into(), live.root.join("state").into());
    parent.insert("CLAUDECODE".into(), "1".into());

    let mut cmd = support::ab_command_from_env(&ab_bin(), &root, parent);
    assert_eq!(cmd.get_current_dir(), Some(root.as_path()));
    let env: std::collections::HashMap<_, _> = cmd.get_envs().collect();
    assert_eq!(env[OsStr::new("AB_REPO_ROOT")], Some(root.as_os_str()));
    assert_eq!(
        env[OsStr::new("XDG_STATE_HOME")],
        Some(support::test_state_home(&root).as_os_str())
    );
    assert_eq!(env[OsStr::new("AB_NO_UPDATE_CHECK")], Some(OsStr::new("1")));
    assert!(!env.contains_key(OsStr::new("CLAUDECODE")));
    for key in env.keys() {
        if key.as_encoded_bytes().starts_with(b"AB_") {
            assert!(
                *key == "AB_REPO_ROOT" || *key == "AB_NO_UPDATE_CHECK",
                "{key:?} leaked"
            );
        }
    }

    cmd.args(["init", "--shared"]);
    assert_success(&run(cmd, "scratch init"), "scratch init");
    support::assert_tree_unchanged(&live.root, &baseline, "live after sanitized init");
}

#[test]
fn sanitizer_strips_external_agent_harness_detectors() {
    // Every detector key set on the parent side must be removed, so a test suite run from inside
    // an agent harness (e.g. `CLAUDECODE=1`) still posts as `user` by default (ADR 018).
    let mut parent: Vec<(OsString, OsString)> = std::env::vars_os().collect();
    for (var, _) in autobuild::service::EXTERNAL_AGENT_ENV_DETECTORS {
        parent.retain(|(k, _)| k != var);
        parent.push(((*var).into(), "1".into()));
    }
    parent.retain(|(k, _)| k != "AI_AGENT");
    parent.push(("AI_AGENT".into(), "amp".into()));
    parent.push(("AB_ACTOR".into(), "coder:leak".into()));
    parent.push(("AB_ROLE".into(), "coder".into()));

    let probe = support::sanitized_command_from_env("true", parent.clone());
    let kept: Vec<String> = probe
        .get_envs()
        .map(|(k, _)| k.to_string_lossy().into_owned())
        .collect();
    for (var, _) in autobuild::service::EXTERNAL_AGENT_ENV_DETECTORS {
        assert!(!kept.iter().any(|k| k == var), "{var} leaked: {kept:?}");
    }
    assert!(!kept.iter().any(|k| k == "AI_AGENT"));
    assert!(!kept.iter().any(|k| k.starts_with("AB_")), "{kept:?}");

    let scratch = TempDir::new().unwrap();
    let root = fs::canonicalize(scratch.path()).unwrap();
    let bin = ab_bin();
    let mut cmd = support::ab_command_from_env(&bin, &root, parent.clone());
    cmd.args(["init", "--shared"]);
    assert_success(&run(cmd, "init"), "init");

    let mut cmd = support::ab_command_from_env(&bin, &root, parent);
    cmd.args(["msg", "post", "general", "human"]);
    let out = run(cmd, "sanitized post under harness env");
    assert_success(&out, "sanitized post under harness env");
    assert!(out.stdout.contains(" as user"), "{}", out.stdout);
    let messages = read_messages(&root, "general");
    let human: Vec<&Value> = messages.iter().filter(|m| m["body"] == "human").collect();
    assert_eq!(human.len(), 1);
    assert_eq!(human[0]["author"], "user");
}
