//! Integration tests for the ADR 009 amendment: per-spawn (`ab spawn --runner/--model/--arg`)
//! and per-build (`ab runner override --build`) partial runner overrides.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::Value;
use tempfile::TempDir;

use autobuild::board::{Board, TurnRun};
use autobuild::config::{Config, board_db_path};
use autobuild::service::Service;
use autobuild::supervisor::Supervisor;

mod support;

fn run_git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .current_dir(dir)
        .args(args)
        .output()
        .expect("git command failed to spawn");
    assert!(
        out.status.success(),
        "git {} failed: {}",
        args.join(" "),
        String::from_utf8_lossy(&out.stderr)
    );
}

/// A repo plus a scripts dir outside it holding the `cmd:` runners.
struct Env {
    _repo: TempDir,
    _scripts: TempDir,
    root: PathBuf,
    echo: String,
    echo2: String,
    sentinel: PathBuf,
}

fn write_script(dir: &Path, name: &str, body: &str) -> String {
    let path = dir.join(name);
    support::write_exec(&path, format!("#!/bin/sh\n{body}\n"));
    path.display().to_string()
}

/// `[roles.default]` runs `cmd:<echo>` with model `cfg-model` and args `["--cfg"]`; `tester`
/// runs a runner that blocks until `sentinel` exists.
fn setup() -> Env {
    let repo = TempDir::new().unwrap();
    let scripts = TempDir::new().unwrap();
    let root = repo.path().to_path_buf();
    let echo = write_script(
        scripts.path(),
        "echo.sh",
        "cat >/dev/null\necho \"ARGV:$*\"",
    );
    let echo2 = write_script(
        scripts.path(),
        "echo2.sh",
        "cat >/dev/null\necho \"ARGV2:$*\"",
    );
    let sentinel = scripts.path().join("release");
    let block = write_script(
        scripts.path(),
        "block.sh",
        &format!(
            "cat >/dev/null\nwhile [ ! -f '{}' ]; do sleep 0.05; done\necho \"BLOCK:$*\"",
            sentinel.display()
        ),
    );
    run_git(&root, &["init", "-q", "-b", "main-v2"]);
    run_git(&root, &["config", "user.email", "t@example.com"]);
    run_git(&root, &["config", "user.name", "T"]);
    fs::write(root.join("README.md"), "# t\n").unwrap();
    fs::write(root.join(".gitignore"), ".autobuild/\n").unwrap();
    fs::write(
        root.join("autobuild.toml"),
        format!(
            r#"base_branch = "main-v2"
[director]
mode = "interactive"
[runtime]
max_concurrent_turns = 4
default_turns_budget = 40
turn_timeout_seconds = 60
poll_interval_ms = 50
[verify]
commands = ["true"]
[roles.default]
runner = "cmd:{echo}"
model = "cfg-model"
args = ["--cfg"]
[roles.tester]
runner = "cmd:{block}"
args = ["--blk"]
"#
        ),
    )
    .unwrap();
    run_git(&root, &["add", "."]);
    run_git(&root, &["commit", "-q", "-m", "init"]);
    let env = Env {
        _repo: repo,
        _scripts: scripts,
        root,
        echo: format!("cmd:{echo}"),
        echo2: format!("cmd:{echo2}"),
        sentinel,
    };
    director(&env).init(false).unwrap();
    env
}

fn director(env: &Env) -> Service {
    support::service_for_repo(env.root.clone(), "director".into(), None).unwrap()
}

fn start_build(env: &Env, slug: &str) -> String {
    let svc = director(env);
    let t = svc.ticket_create(slug, "spec", "ready", None).unwrap();
    svc.build_start(&t.id, Some(slug), None).unwrap().id
}

fn open_board(root: &Path) -> Board {
    Board::open_and_init(&board_db_path(root)).unwrap()
}

fn supervisor(env: &Env) -> Supervisor {
    Supervisor::new(env.root.clone(), Config::load(&env.root).unwrap())
}

fn wait_until_idle(sup: &mut Supervisor) {
    let mut idle = 0;
    for _ in 0..200 {
        let launched = sup.tick_once().expect("tick_once");
        if launched == 0 && sup.active_count() == 0 {
            idle += 1;
            if idle >= 3 {
                return;
            }
        } else {
            idle = 0;
        }
        thread::sleep(Duration::from_millis(50));
    }
    panic!("supervisor never went idle");
}

fn ab(root: &Path, actor: &str, args: &[&str]) -> Output {
    // Scrubs AB_*, pins AB_REPO_ROOT and keeps build worktrees in the test repo.
    let mut cmd = support::ab_command(Path::new(env!("CARGO_BIN_EXE_ab")), root);
    cmd.env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env("AB_ACTOR", actor)
        .args(args)
        .output()
        .expect("spawn ab")
}

fn ab_ok(root: &Path, actor: &str, args: &[&str]) -> String {
    let out = ab(root, actor, args);
    assert!(
        out.status.success(),
        "{actor}: ab {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn ab_err(root: &Path, actor: &str, args: &[&str]) -> String {
    let out = ab(root, actor, args);
    assert!(!out.status.success(), "{actor}: ab {args:?} must fail");
    String::from_utf8_lossy(&out.stderr).into_owned()
}

fn ab_json(root: &Path, actor: &str, args: &[&str]) -> Value {
    let mut full = vec!["--json"];
    full.extend_from_slice(args);
    serde_json::from_str(&ab_ok(root, actor, &full)).expect("valid JSON stdout")
}

fn turn_for(board: &Board, actor: &str) -> TurnRun {
    board
        .list_turn_runs(None, 200)
        .unwrap()
        .into_iter()
        .find(|t| t.actor == actor)
        .unwrap_or_else(|| panic!("no turn for {actor}"))
}

fn transcript(env: &Env, t: &TurnRun) -> String {
    fs::read_to_string(
        env.root
            .join(".autobuild/artifacts")
            .join(t.transcript_path.as_deref().unwrap()),
    )
    .unwrap()
}

fn strs(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| s.to_string()).collect()
}

#[test]
fn spawn_flags_route_one_job_and_record_runner_args_and_layers() {
    let env = setup();
    let root = &env.root;
    start_build(&env, "a");
    let mut sup = supervisor(&env);
    wait_until_idle(&mut sup);

    // `--model` only keeps the resolved runner and its args.
    let out = ab_ok(
        root,
        "lead:a",
        &["spawn", "coder", "--prompt", "p", "--model", "m2"],
    );
    assert!(out.contains("runner override: model `m2`"), "{out}");
    // A different `--runner` drops the inherited model and args; only `--arg` applies.
    ab_ok(
        root,
        "lead:a",
        &[
            "spawn",
            "code-reviewer",
            "--prompt",
            "p",
            "--runner",
            &env.echo2,
            "--arg",
            "x",
        ],
    );
    // `--arg` alone replaces the inherited args on the same runner.
    ab_ok(
        root,
        "lead:a",
        &["spawn", "planner", "--prompt", "p", "--arg", "--y"],
    );
    wait_until_idle(&mut sup);

    let board = open_board(root);
    let coder = turn_for(&board, "coder:a");
    assert_eq!(coder.runner, env.echo);
    assert_eq!(coder.model.as_deref(), Some("m2"));
    assert_eq!(coder.runner_args, strs(&["--cfg"]));
    assert_eq!(coder.override_scope, None);
    let layers = coder.override_layers.clone().unwrap();
    assert!(layers.build.is_empty());
    assert_eq!(layers.spawn.unwrap().model.as_deref(), Some("m2"));
    assert!(transcript(&env, &coder).contains("ARGV:--cfg"));

    let reviewer = turn_for(&board, "code-reviewer:a");
    assert_eq!(reviewer.runner, env.echo2);
    assert_eq!(
        reviewer.model, None,
        "a runner change drops the inherited model"
    );
    assert_eq!(reviewer.runner_args, strs(&["x"]));
    let t = transcript(&env, &reviewer);
    assert!(t.contains("ARGV2:x") && !t.contains("--cfg"), "{t}");

    let planner = turn_for(&board, "planner:a");
    assert_eq!(planner.runner, env.echo);
    assert_eq!(planner.model.as_deref(), Some("cfg-model"));
    assert_eq!(planner.runner_args, strs(&["--y"]));

    // A job spawned without flags carries no request and records config provenance.
    let jobs = board.list_specialist_jobs(None, None).unwrap();
    assert!(jobs.iter().all(|j| j.spawn_override.is_some()));

    // `ab build show` surfaces the job request and the turn provenance.
    let show = ab_json(root, "user", &["build", "show", "a"]);
    let coder_job = show["specialist_jobs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|j| j["role"] == "coder")
        .unwrap();
    assert_eq!(
        coder_job["spawn_override"],
        serde_json::json!({"model": "m2"})
    );
    let human = ab_ok(root, "user", &["build", "show", "a"]);
    assert!(human.contains("override: model `m2`"), "{human}");
    assert!(
        human.contains("runner `") && human.contains("(spawn)"),
        "turn lines carry provenance: {human}"
    );

    // Same RunnerSpec / model validation as `ab runner override`.
    let err = ab_err(
        root,
        "lead:a",
        &["spawn", "tester", "--prompt", "p", "--runner", "gpt"],
    );
    let repo_err = ab_err(
        root,
        "user",
        &[
            "runner", "override", "coder", "--runner", "gpt", "--ttl", "1h",
        ],
    );
    let first_line = |s: &str| s.lines().last().unwrap_or("").to_string();
    assert_eq!(first_line(&err), first_line(&repo_err));
    ab_err(
        root,
        "lead:a",
        &["spawn", "tester", "--prompt", "p", "--model", " "],
    );
}

#[test]
fn per_build_overrides_route_only_their_build_including_the_lead() {
    let env = setup();
    let root = &env.root;
    start_build(&env, "a");
    start_build(&env, "b");
    // Both Leads have pending wakes; route them before the first tick.
    ab_ok(
        root,
        "director",
        &[
            "runner", "override", "--build", "a", "lead", "--model", "m-lead",
        ],
    );
    let set = ab_json(
        root,
        "user",
        &[
            "runner", "override", "--build", "b", "default", "--runner", &env.echo2, "--model",
            "m-b", "--arg", "z", "--ttl", "2h", "--reason", "trial",
        ],
    );
    assert_eq!(set["override"]["build"], "b");
    assert_eq!(set["override"]["scope"], "default");
    assert!(set["override"]["expires_at"].is_string());

    let mut sup = supervisor(&env);
    wait_until_idle(&mut sup);
    let d = director(&env);
    d.spawn_specialist("coder", "p", None, Some("a"), false)
        .unwrap();
    d.spawn_specialist("coder", "p", None, Some("b"), false)
        .unwrap();
    wait_until_idle(&mut sup);

    let board = open_board(root);
    let lead_a = turn_for(&board, "lead:a");
    assert_eq!(lead_a.runner, env.echo);
    assert_eq!(lead_a.model.as_deref(), Some("m-lead"));
    assert_eq!(
        lead_a.runner_args,
        strs(&["--cfg"]),
        "model-only keeps args"
    );
    assert_eq!(lead_a.override_layers.unwrap().build, strs(&["lead"]));
    // The `lead` scope never applies to build a's specialists.
    let coder_a = turn_for(&board, "coder:a");
    assert_eq!(coder_a.model.as_deref(), Some("cfg-model"));
    assert_eq!(coder_a.override_layers, None);

    for actor in ["lead:b", "coder:b"] {
        let t = turn_for(&board, actor);
        assert_eq!(t.runner, env.echo2, "{actor}");
        assert_eq!(t.model.as_deref(), Some("m-b"), "{actor}");
        assert_eq!(t.runner_args, strs(&["z"]), "{actor}");
        assert_eq!(t.override_layers.unwrap().build, strs(&["default"]));
    }

    // Observability: status and build show.
    let status = ab_json(root, "user", &["status"]);
    assert_eq!(
        status["build_runner_overrides"].as_array().unwrap().len(),
        2
    );
    assert!(
        status["spawn_runner_overrides"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    let human = ab_ok(root, "user", &["status"]);
    assert!(
        human.contains("build a/lead → model `m-lead` (set by `director`, no expiry)"),
        "{human}"
    );
    assert!(human.contains("build b/default → runner `"), "{human}");
    let show = ab_json(root, "user", &["build", "show", "a"]);
    let rows = show["runner_overrides"]["build"].as_array().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["scope"], "lead");
    assert!(rows[0]["runner"].is_null());
    let human = ab_ok(root, "user", &["build", "show", "b"]);
    assert!(human.contains("runner overrides:"), "{human}");
    assert!(human.contains("build b/default"), "{human}");
}

#[test]
fn override_authority_is_checked_before_any_spawn_write() {
    let env = setup();
    let root = &env.root;
    let b_id = start_build(&env, "a");
    let b_id_b = start_build(&env, "b");
    let _ = b_id;

    let err = ab_err(
        root,
        "lead:a",
        &[
            "spawn", "coder", "--build", "b", "--prompt", "p", "--model", "x",
        ],
    );
    assert!(
        err.contains("may only override specialists on its own build"),
        "{err}"
    );
    let board = open_board(root);
    assert!(
        board
            .list_specialist_jobs(Some(&b_id_b), None)
            .unwrap()
            .is_empty(),
        "no job row on build b"
    );
    let queued_notices = board
        .read_messages(Some("build-b"), None, None, 100)
        .unwrap()
        .into_iter()
        .filter(|m| m.body.starts_with("Queued specialist"))
        .count();
    assert_eq!(queued_notices, 0, "no notice on build b");

    // Other actors stay refused; a Lead's own build and Director/User are allowed.
    let err = ab_err(
        root,
        "coder:a",
        &["spawn", "tester", "--prompt", "p", "--model", "x"],
    );
    assert!(err.contains("permission denied"), "{err}");
    ab_ok(
        root,
        "lead:a",
        &["spawn", "coder", "--prompt", "p", "--model", "x"],
    );
    ab_ok(
        root,
        "director",
        &[
            "spawn", "coder", "--build", "b", "--prompt", "p", "--model", "x",
        ],
    );
    ab_ok(
        root,
        "user",
        &[
            "spawn", "tester", "--build", "b", "--prompt", "p", "--runner", "codex",
        ],
    );

    // `ab runner *` stays Director/User-only, per-build included.
    for args in [
        vec!["runner", "override", "--build", "a", "lead", "--model", "m"],
        vec!["runner", "clear", "--build", "a", "--all"],
        vec!["runner", "list", "--build", "a"],
    ] {
        let err = ab_err(root, "lead:a", &args);
        assert!(err.contains("permission denied"), "{args:?}: {err}");
    }
    let err = ab_err(
        root,
        "user",
        &[
            "runner", "override", "--build", "a", "director", "--model", "m",
        ],
    );
    assert!(err.contains("repo-wide"), "{err}");
    let err = ab_err(
        root,
        "user",
        &["runner", "override", "coder", "--model", "m"],
    );
    assert!(
        err.contains("`--runner` is required for repo-wide overrides"),
        "{err}"
    );
    let err = ab_err(
        root,
        "user",
        &["runner", "override", "--build", "a", "coder"],
    );
    assert!(err.contains("at least one of"), "{err}");
    let err = ab_err(
        root,
        "user",
        &[
            "runner", "override", "--build", "nope", "coder", "--model", "m",
        ],
    );
    assert!(err.contains("build not found"), "{err}");
    ab_ok(
        root,
        "director",
        &[
            "runner", "override", "--build", "a", "coder", "--model", "m",
        ],
    );
}

/// Pre-change `ab runner list --json` repo keys.
const REPO_KEYS: &[&str] = &[
    "scope",
    "runner",
    "model",
    "args",
    "expires_at",
    "set_by",
    "reason",
    "created_at",
    "source_turn_id",
    "activated_at",
    "pending_ttl_seconds",
];

fn keys(v: &Value) -> Vec<String> {
    let mut k: Vec<String> = v.as_object().unwrap().keys().cloned().collect();
    k.sort();
    k
}

#[test]
fn runner_list_reports_spawn_only_jobs_with_a_discriminated_filtered_shape() {
    let env = setup();
    let root = &env.root;
    start_build(&env, "a");
    start_build(&env, "b");
    ab_ok(
        root,
        "user",
        &[
            "runner", "override", "lead", "--runner", "codex", "--ttl", "1h",
        ],
    );
    let mut expected_repo_keys: Vec<String> = REPO_KEYS.iter().map(|s| s.to_string()).collect();
    expected_repo_keys.push("kind".into());
    expected_repo_keys.sort();

    // Spawn-only: spawned by the Lead, listed by the user.
    ab_ok(
        root,
        "lead:a",
        &["spawn", "coder", "--prompt", "p", "--model", "m2"],
    );
    let list = ab_json(root, "user", &["runner", "list"]);
    let list = list.as_array().unwrap();
    let repo: Vec<_> = list.iter().filter(|e| e["kind"] == "repo").collect();
    assert_eq!(repo.len(), 1);
    assert_eq!(
        keys(repo[0]),
        expected_repo_keys,
        "repo entries keep every field"
    );
    assert_eq!(repo[0]["scope"], "lead");
    assert!(list.iter().all(|e| e["kind"] != "build"));
    let jobs: Vec<_> = list.iter().filter(|e| e["kind"] == "job").collect();
    assert_eq!(jobs.len(), 1);
    let j = jobs[0];
    assert_eq!(j["build"], "a");
    assert_eq!(j["role"], "coder");
    assert_eq!(j["status"], "queued");
    assert_eq!(j["override"], serde_json::json!({"model": "m2"}));
    assert_eq!(j["effective"]["source"], "preview");
    assert!(j["effective"]["turn_id"].is_null());
    assert_eq!(j["effective"]["runner"], env.echo.as_str());
    assert_eq!(j["effective"]["model"], "m2");
    assert_eq!(j["effective"]["args"], serde_json::json!(["--cfg"]));
    let human = ab_ok(root, "director", &["runner", "list"]);
    assert!(human.contains("Runner overrides (1):"), "{human}");
    assert!(human.contains("Spawn overrides (1):"), "{human}");
    assert!(human.contains("would resolve now"), "{human}");
    assert!(!human.contains("Build overrides"), "{human}");

    // Build b gets a per-build row and its own job; `--build a` shows only a's entries.
    ab_ok(
        root,
        "user",
        &[
            "runner", "override", "--build", "b", "coder", "--model", "mb",
        ],
    );
    ab_ok(
        root,
        "lead:b",
        &["spawn", "planner", "--prompt", "p", "--arg", "-q"],
    );
    let all = ab_json(root, "user", &["runner", "list"]);
    let all = all.as_array().unwrap();
    assert!(
        all.iter()
            .all(|e| ["repo", "build", "job"].contains(&e["kind"].as_str().unwrap()))
    );
    assert_eq!(all.iter().filter(|e| e["kind"] == "job").count(), 2);
    let build_row = all.iter().find(|e| e["kind"] == "build").unwrap();
    assert_eq!(build_row["build"], "b");
    assert_eq!(build_row["scope"], "coder");
    let only_a = ab_json(root, "user", &["runner", "list", "--build", "a"]);
    let only_a = only_a.as_array().unwrap();
    assert_eq!(only_a.iter().filter(|e| e["kind"] == "repo").count(), 1);
    assert!(
        only_a
            .iter()
            .all(|e| e["kind"] == "repo" || e["build"] == "a")
    );
    assert_eq!(only_a.iter().filter(|e| e["kind"] == "job").count(), 1);
    let human = ab_ok(root, "user", &["runner", "list", "--build", "b"]);
    assert!(human.contains("Build overrides (1):"), "{human}");
    assert!(human.contains("b/coder → model `mb`"), "{human}");
    let err = ab_err(root, "user", &["runner", "list", "--build", "nope"]);
    assert!(err.contains("build not found"), "{err}");

    // `ab status --json` carries the same job entries.
    let status = ab_json(root, "user", &["status"]);
    assert_eq!(
        status["spawn_runner_overrides"].as_array().unwrap().len(),
        2
    );
}

#[test]
fn running_job_reports_launch_facts_even_after_a_later_override() {
    let env = setup();
    let root = &env.root;
    let build_id = start_build(&env, "a");
    let mut sup = supervisor(&env);
    wait_until_idle(&mut sup);
    ab_ok(
        root,
        "lead:a",
        &["spawn", "tester", "--prompt", "p", "--model", "mt"],
    );
    sup.tick_once().unwrap();
    let board = open_board(root);
    let start = Instant::now();
    let job = loop {
        let job = board
            .list_specialist_jobs(Some(&build_id), None)
            .unwrap()
            .into_iter()
            .find(|j| j.role == "tester")
            .unwrap();
        if job.status == "running" && job.turn_id.is_some() {
            break job;
        }
        assert!(
            start.elapsed() < Duration::from_secs(20),
            "tester never ran"
        );
        sup.tick_once().unwrap();
        thread::sleep(Duration::from_millis(50));
    };

    let entry = |list: &Value| {
        list.as_array()
            .unwrap()
            .iter()
            .find(|e| e["kind"] == "job")
            .cloned()
            .unwrap()
    };
    let j = entry(&ab_json(root, "user", &["runner", "list"]));
    assert_eq!(j["status"], "running");
    assert_eq!(j["effective"]["source"], "launch");
    assert_eq!(j["effective"]["turn_id"], job.turn_id.as_deref().unwrap());
    assert_eq!(j["effective"]["model"], "mt");
    assert_eq!(j["effective"]["args"], serde_json::json!(["--blk"]));
    // A later repo-wide change never misreports what is running.
    ab_ok(
        root,
        "user",
        &[
            "runner", "override", "tester", "--runner", "codex", "--ttl", "1h",
        ],
    );
    let j = entry(&ab_json(root, "user", &["runner", "list"]));
    assert_eq!(j["effective"]["source"], "launch");
    assert!(
        j["effective"]["runner"]
            .as_str()
            .unwrap()
            .ends_with("block.sh")
    );
    let human = ab_ok(root, "user", &["runner", "list"]);
    assert!(
        human.contains("[running] requested model `mt`; launched `"),
        "{human}"
    );

    fs::write(&env.sentinel, "go").unwrap();
    wait_until_idle(&mut sup);
}

fn install_hold(board: &mut Board) -> String {
    let timer = board
        .set_timer("director", "general", "cooldown", 3600)
        .unwrap();
    board
        .conn()
        .execute(
            "INSERT INTO leases (resource, holder, expires_at, acquired_at) VALUES (?1, ?2, ?3, ?4)",
            rusqlite::params![
                autobuild::runner_overrides::DIRECTOR_FALLBACK_HOLD_LEASE,
                format!("timer:{}", timer.id),
                timer.fire_at,
                timer.created_at
            ],
        )
        .unwrap();
    timer.id
}

#[test]
fn build_scoped_clear_leaves_siblings_and_the_hold_while_bare_all_clears_everything() {
    let env = setup();
    let root = &env.root;
    start_build(&env, "a");
    start_build(&env, "b");
    for (build, scope) in [("a", "lead"), ("a", "coder"), ("b", "lead")] {
        ab_ok(
            root,
            "user",
            &[
                "runner", "override", "--build", build, scope, "--model", "m",
            ],
        );
    }
    ab_ok(
        root,
        "user",
        &[
            "runner", "override", "coder", "--runner", "codex", "--ttl", "1h",
        ],
    );
    let timer = install_hold(&mut open_board(root));

    let one = ab_json(root, "user", &["runner", "clear", "--build", "a", "coder"]);
    assert_eq!(one["cleared_build"].as_array().unwrap().len(), 1);
    assert!(one["cleared"].as_array().unwrap().is_empty());
    let out = ab_ok(root, "user", &["runner", "clear", "--build", "a", "--all"]);
    assert!(
        out.contains("Cleared build override a/lead (was model `m`"),
        "{out}"
    );
    assert!(!out.contains("Lifted the Director fallback hold"), "{out}");
    let board = open_board(root);
    assert!(
        board.director_fallback_hold().unwrap().is_some(),
        "hold kept"
    );
    assert_eq!(board.list_runner_overrides(true).unwrap().len(), 1);
    let rows = board.list_build_runner_overrides(None, true).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].build, "b");
    let err = ab_err(
        root,
        "user",
        &["runner", "clear", "--build", "a", "director"],
    );
    assert!(err.contains("repo-wide"), "{err}");

    let all = ab_json(root, "user", &["runner", "clear", "--all"]);
    assert_eq!(all["cleared"].as_array().unwrap().len(), 1);
    assert_eq!(all["cleared_build"].as_array().unwrap().len(), 1);
    assert_eq!(all["hold_lifted"], true);
    let board = open_board(root);
    assert!(board.director_fallback_hold().unwrap().is_none());
    assert!(
        board
            .list_build_runner_overrides(None, true)
            .unwrap()
            .is_empty()
    );
    assert!(
        board
            .list_timers(None)
            .unwrap()
            .iter()
            .any(|t| t.id == timer && t.status == "cancelled")
    );
    let out = ab_ok(root, "user", &["runner", "clear", "--all"]);
    assert!(out.contains("No runner overrides to clear."), "{out}");
}

/// Resume preservation (D4): `ab spawn <role>` with no flags inherits the interrupted job's
/// request (and resumes when the folded runner/model still match), `--fresh` inherits it too,
/// and any override flag replaces it wholesale and re-checks eligibility.
#[test]
fn respawn_inherits_or_replaces_the_previous_spawn_override() {
    let repo = TempDir::new().unwrap();
    let root = repo.path().to_path_buf();
    run_git(&root, &["init", "-q", "-b", "main-v2"]);
    run_git(&root, &["config", "user.email", "t@example.com"]);
    run_git(&root, &["config", "user.name", "T"]);
    fs::write(root.join(".gitignore"), ".autobuild/\n").unwrap();
    fs::write(
        root.join("autobuild.toml"),
        "base_branch = \"main-v2\"\n\n[director]\nmode = \"interactive\"\n",
    )
    .unwrap();
    run_git(&root, &["add", "."]);
    run_git(&root, &["commit", "-q", "-m", "init"]);
    let d = support::service_for_repo(root.clone(), "director".into(), None).unwrap();
    d.init(false).unwrap();
    let t = d.ticket_create("r", "spec", "ready", None).unwrap();
    let build = d.build_start(&t.id, Some("r"), None).unwrap();

    // Marks `job` interrupted on a native-session turn launched with `model`.
    let interrupt = |job: &str, turn: &str, model: &str| {
        let b = open_board(&root);
        b.conn()
            .execute(
                "INSERT INTO turn_runs (id, actor, build_id, runner, model, started_at, ended_at,
                     outcome, outcome_cause, runner_session_id)
                 VALUES (?1, 'coder:r', ?2, 'claude', ?3, '2026-01-01T00:00:00Z',
                     '2026-01-01T00:01:00Z', 'interrupted', 'orphaned', ?4)",
                rusqlite::params![turn, build.id, model, format!("sess-{turn}")],
            )
            .unwrap();
        b.conn()
            .execute(
                "UPDATE specialist_jobs SET status = 'interrupted', turn_id = ?2 WHERE id = ?1",
                rusqlite::params![job, turn],
            )
            .unwrap();
    };
    let last_queued_notice = || -> String {
        open_board(&root)
            .conn()
            .query_row(
                "SELECT body FROM messages WHERE body LIKE 'Queued specialist%'
                  ORDER BY id DESC LIMIT 1",
                [],
                |r| r.get(0),
            )
            .unwrap()
    };

    let j1 = ab_json(
        &root,
        "lead:r",
        &["spawn", "coder", "--prompt", "p", "--model", "m2"],
    );
    assert_eq!(j1["spawn_override"], serde_json::json!({"model": "m2"}));
    assert!(last_queued_notice().contains("with override model `m2`"));
    interrupt(j1["id"].as_str().unwrap(), "t1", "m2");

    // No flags: inherits, and the folded model still matches, so it resumes.
    let j2 = ab_json(&root, "lead:r", &["spawn", "coder"]);
    assert_eq!(j2["retry_mode"], "resume");
    assert_eq!(j2["retry_of_job_id"], j1["id"]);
    assert_eq!(j2["spawn_override"], j1["spawn_override"]);
    interrupt(j2["id"].as_str().unwrap(), "t2", "m2");

    // `--fresh`: inherits too.
    let j3 = ab_json(&root, "lead:r", &["spawn", "coder", "--fresh"]);
    assert_eq!(j3["retry_mode"], "fresh_continuation");
    assert_eq!(j3["spawn_override"], j1["spawn_override"]);
    interrupt(j3["id"].as_str().unwrap(), "t3", "m2");

    // Any flag replaces the whole request; the changed model makes it not resumable.
    let j4 = ab_json(&root, "lead:r", &["spawn", "coder", "--model", "m3"]);
    assert_eq!(j4["retry_mode"], "fresh_continuation");
    assert_eq!(j4["retry_of_job_id"], j3["id"]);
    assert_eq!(j4["spawn_override"], serde_json::json!({"model": "m3"}));
    let notice = last_queued_notice();
    assert!(
        notice.contains("the effective model changed (`m2` -> `m3`)"),
        "{notice}"
    );
    assert!(
        notice.contains("with override model `m3`, replacing previous override model `m2`"),
        "{notice}"
    );
}

#[test]
fn per_build_and_per_spawn_overrides_sit_above_the_local_toml_layer() {
    let env = setup();
    let root = &env.root;
    // `.autobuild/local.toml` (runtime.md §6) moves `coder` off the committed default.
    fs::write(
        root.join(".autobuild/local.toml"),
        format!(
            "[roles.coder]\nrunner = \"{}\"\nmodel = \"m-local\"\nargs = [\"--local\"]\n",
            env.echo2
        ),
    )
    .unwrap();
    for slug in ["a", "b", "c"] {
        start_build(&env, slug);
    }
    for slug in ["b", "c"] {
        ab_ok(
            root,
            "director",
            &[
                "runner", "override", "--build", slug, "coder", "--model", "m-build",
            ],
        );
    }
    let mut sup = supervisor(&env);
    wait_until_idle(&mut sup);
    let d = director(&env);
    d.spawn_specialist("coder", "p", None, Some("a"), false)
        .unwrap();
    d.spawn_specialist("coder", "p", None, Some("b"), false)
        .unwrap();
    ab_ok(
        root,
        "lead:c",
        &["spawn", "coder", "--prompt", "p", "--model", "m-spawn"],
    );
    wait_until_idle(&mut sup);

    let board = open_board(root);
    // local.toml > autobuild.toml.
    let a = turn_for(&board, "coder:a");
    assert_eq!(a.runner, env.echo2);
    assert_eq!(a.model.as_deref(), Some("m-local"));
    assert_eq!(a.runner_args, strs(&["--local"]));
    assert_eq!(a.override_layers, None);
    // per-build > local.toml: the model is replaced, the local runner and args are kept.
    let b = turn_for(&board, "coder:b");
    assert_eq!(b.runner, env.echo2);
    assert_eq!(b.model.as_deref(), Some("m-build"));
    assert_eq!(b.runner_args, strs(&["--local"]));
    assert!(transcript(&env, &b).contains("ARGV2:--local"));
    // per-spawn > per-build > local.toml.
    let c = turn_for(&board, "coder:c");
    assert_eq!(c.runner, env.echo2);
    assert_eq!(c.model.as_deref(), Some("m-spawn"));
    assert_eq!(c.runner_args, strs(&["--local"]));
    let layers = c.override_layers.unwrap();
    assert_eq!(layers.build, strs(&["coder"]));
    assert_eq!(layers.spawn.unwrap().model.as_deref(), Some("m-spawn"));
}
