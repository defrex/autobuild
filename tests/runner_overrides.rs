//! Integration tests for ADR 009: Director-driven runner overrides, launch capture, and their
//! CLI surface.

use std::fs;
use std::path::Path;
use std::process::{Command, Output};
use std::thread;
use std::time::{Duration, Instant};

use tempfile::TempDir;

use autobuild::board::Board;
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

fn init_temp_repo(branch: &str) -> TempDir {
    let tmp = TempDir::new().expect("tempdir");
    let root = tmp.path();
    run_git(root, &["init", "-b", branch]);
    run_git(root, &["config", "user.email", "test@autobuild.local"]);
    run_git(root, &["config", "user.name", "Autobuild Test"]);
    fs::write(root.join("README.md"), "# Test Repo\n").unwrap();
    fs::write(root.join(".gitignore"), ".autobuild/\n").unwrap();
    run_git(root, &["add", "."]);
    run_git(root, &["commit", "-m", "initial commit"]);
    tmp
}

fn write_config(repo: &Path, body: &str) {
    fs::write(repo.join("autobuild.toml"), body).unwrap();
    run_git(repo, &["add", "autobuild.toml"]);
    run_git(repo, &["commit", "-m", "add autobuild.toml"]);
}

fn open_board(root: &Path) -> Board {
    Board::open_and_init(&board_db_path(root)).unwrap()
}

fn wait_until_idle(sup: &mut Supervisor, max_ticks: usize) {
    let mut idle_streak = 0;
    for _ in 0..max_ticks {
        let launched = sup.tick_once().expect("tick_once");
        if launched == 0 && sup.active_count() == 0 {
            idle_streak += 1;
            if idle_streak >= 3 {
                return;
            }
        } else {
            idle_streak = 0;
        }
        thread::sleep(Duration::from_millis(50));
    }
}

fn wait_until<F: FnMut() -> bool>(timeout: Duration, mut pred: F, desc: &str) {
    let start = Instant::now();
    while start.elapsed() < timeout {
        if pred() {
            return;
        }
        thread::sleep(Duration::from_millis(20));
    }
    panic!("timed out waiting for: {desc}");
}

/// `(actor, runner, model, override_scope, exit_code)` for every turn run, oldest first.
type TurnRow = (String, String, Option<String>, Option<String>, Option<i32>);

fn turn_rows(board: &Board) -> Vec<TurnRow> {
    let mut stmt = board
        .conn()
        .prepare(
            "SELECT actor, runner, model, override_scope, exit_code FROM turn_runs ORDER BY rowid",
        )
        .unwrap();
    stmt.query_map([], |r| {
        Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
    })
    .unwrap()
    .map(Result::unwrap)
    .collect()
}

fn wakes(board: &Board, target: &str) -> Vec<(String, String)> {
    let mut stmt = board
        .conn()
        .prepare("SELECT reason, status FROM wakes WHERE target = ?1 ORDER BY id")
        .unwrap();
    stmt.query_map([target], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

fn general_system_notices(board: &Board) -> Vec<String> {
    board
        .read_messages(Some("general"), None, None, 1000)
        .unwrap()
        .into_iter()
        .filter(|m| m.author == "system")
        .map(|m| m.body)
        .collect()
}

fn isolated_ab_cmd(root: &Path, actor: &str) -> Command {
    // Scrubs AB_*, pins AB_REPO_ROOT and keeps build worktrees in the test repo.
    let mut cmd = support::ab_command(Path::new(env!("CARGO_BIN_EXE_ab")), root);
    cmd.env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env("AB_ACTOR", actor);
    cmd
}

fn ab(root: &Path, actor: &str, args: &[&str]) -> Output {
    isolated_ab_cmd(root, actor)
        .args(args)
        .output()
        .expect("spawn ab")
}

fn ab_json(root: &Path, actor: &str, args: &[&str]) -> serde_json::Value {
    let mut full = vec!["--json"];
    full.extend_from_slice(args);
    let out = ab(root, actor, &full);
    assert!(
        out.status.success(),
        "ab {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).expect("valid JSON stdout")
}

const BASE_CONFIG: &str = r#"
base_branch = "main-v2"
[director]
mode = "interactive"
[runtime]
max_concurrent_turns = 2
default_turns_budget = 20
turn_timeout_seconds = 30
poll_interval_ms = 50
[verify]
commands = ["true"]
[roles.default]
runner = "sh:cat >/dev/null"
model = "cfg-model"
"#;

#[test]
fn role_and_default_overrides_select_runners_wholesale_and_record_provenance() {
    let tmp = init_temp_repo("main-v2");
    let root = tmp.path().to_path_buf();
    write_config(&root, BASE_CONFIG);
    let director = support::service_for_repo(root.clone(), "director".into(), None).unwrap();
    director.init(false).unwrap();

    director
        .runner_override(
            "coder",
            "sh:cat >/dev/null; echo OVR",
            None,
            &[],
            "1h",
            Some("coder swap"),
        )
        .unwrap();
    director
        .runner_override(
            "default",
            "sh:cat >/dev/null; echo DEF",
            None,
            &[],
            "1h",
            None,
        )
        .unwrap();

    let t = director
        .ticket_create("Overrides", "Spec", "ready", None)
        .unwrap();
    let b = director.build_start(&t.id, Some("ovr"), None).unwrap();
    let cfg = Config::load(&root).unwrap();
    let mut sup = Supervisor::new(root.clone(), cfg);
    wait_until_idle(&mut sup, 60);
    director
        .spawn_specialist("coder", "do it", None, Some(&b.slug), false)
        .unwrap();
    wait_until_idle(&mut sup, 60);

    let board = open_board(&root);
    let rows = turn_rows(&board);
    let lead = rows.iter().find(|r| r.0 == "lead:ovr").expect("lead turn");
    assert_eq!(lead.1, "sh:cat >/dev/null; echo DEF");
    assert_eq!(lead.2, None, "override replaces model wholesale");
    assert_eq!(lead.3.as_deref(), Some("default"));
    let coder = rows
        .iter()
        .find(|r| r.0 == "coder:ovr")
        .expect("coder turn");
    assert_eq!(coder.1, "sh:cat >/dev/null; echo OVR");
    assert_eq!(coder.2, None);
    assert_eq!(coder.3.as_deref(), Some("coder"));

    // Transcript header records the override scope.
    let coder_run = board
        .list_turn_runs(None, 50)
        .unwrap()
        .into_iter()
        .find(|t| t.actor == "coder:ovr")
        .unwrap();
    let transcript = fs::read_to_string(
        root.join(".autobuild/artifacts")
            .join(coder_run.transcript_path.as_deref().unwrap()),
    )
    .unwrap();
    assert!(transcript.contains("\noverride: coder\n"), "{transcript}");
    assert!(transcript.contains("out| OVR"), "{transcript}");

    // Without overrides the config (with its model) applies again.
    director.runner_clear(None, true, None).unwrap();
    director
        .spawn_specialist("coder", "again", None, Some(&b.slug), true)
        .unwrap();
    wait_until_idle(&mut sup, 60);
    let rows = turn_rows(&open_board(&root));
    let last_coder = rows.iter().rev().find(|r| r.0 == "coder:ovr").unwrap();
    assert_eq!(last_coder.1, "sh:cat >/dev/null");
    assert_eq!(last_coder.2.as_deref(), Some("cfg-model"));
    assert_eq!(last_coder.3, None);
}

/// A personal primary (docs/design/setup.md §1) layers exactly like `autobuild.toml`: Board
/// override > `.autobuild/local.toml` > `.autobuild/autobuild.toml`.
#[test]
fn personal_primary_sits_below_local_toml_and_board_overrides() {
    let tmp = init_temp_repo("main-v2");
    let root = tmp.path().to_path_buf();
    fs::create_dir_all(root.join(".autobuild")).unwrap();
    fs::write(root.join(".autobuild/autobuild.toml"), BASE_CONFIG).unwrap();
    fs::write(
        root.join(".autobuild/local.toml"),
        "[roles.coder]\nrunner = \"sh:cat >/dev/null; echo LOCAL\"\nmodel = \"m-local\"\n",
    )
    .unwrap();
    assert!(!root.join("autobuild.toml").exists());
    open_board(&root);
    let director = support::service_for_repo(root.clone(), "director".into(), None).unwrap();
    assert_eq!(director.layout.primary_label(), ".autobuild/autobuild.toml");
    assert_eq!(director.config.base_branch, "main-v2");

    let t = director
        .ticket_create("Personal", "Spec", "ready", None)
        .unwrap();
    let b = director.build_start(&t.id, Some("pers"), None).unwrap();
    let cfg = Config::load(&root).unwrap();
    let mut sup = Supervisor::new(root.clone(), cfg);
    wait_until_idle(&mut sup, 60);
    director
        .spawn_specialist("coder", "local", None, Some(&b.slug), false)
        .unwrap();
    wait_until_idle(&mut sup, 60);

    let rows = turn_rows(&open_board(&root));
    // The personal primary's default role applies to the lead.
    let lead = rows.iter().find(|r| r.0 == "lead:pers").expect("lead turn");
    assert_eq!(lead.1, "sh:cat >/dev/null");
    assert_eq!(lead.2.as_deref(), Some("cfg-model"));
    // local.toml > personal primary.
    let coder = rows
        .iter()
        .find(|r| r.0 == "coder:pers")
        .expect("coder turn");
    assert_eq!(coder.1, "sh:cat >/dev/null; echo LOCAL");
    assert_eq!(coder.2.as_deref(), Some("m-local"));
    assert_eq!(coder.3, None);

    // Board override > local.toml.
    director
        .runner_override(
            "coder",
            "sh:cat >/dev/null; echo OVR",
            None,
            &[],
            "1h",
            Some("coder swap"),
        )
        .unwrap();
    director
        .spawn_specialist("coder", "override", None, Some(&b.slug), true)
        .unwrap();
    wait_until_idle(&mut sup, 60);
    let rows = turn_rows(&open_board(&root));
    let last = rows.iter().rev().find(|r| r.0 == "coder:pers").unwrap();
    assert_eq!(last.1, "sh:cat >/dev/null; echo OVR");
    assert_eq!(last.2, None);
    assert_eq!(last.3.as_deref(), Some("coder"));
}

#[test]
fn expired_override_is_ignored_then_pruned_by_tick_with_one_wake_free_notice() {
    let tmp = init_temp_repo("main-v2");
    let root = tmp.path().to_path_buf();
    write_config(&root, BASE_CONFIG);
    let user = support::service_for_repo(root.clone(), "user".into(), None).unwrap();
    user.init(false).unwrap();
    user.runner_override("coder", "codex", None, &[], "1s", None)
        .unwrap();
    let board = open_board(&root);
    assert_eq!(general_system_notices(&board).len(), 1);
    wait_until(
        Duration::from_secs(10),
        || board.active_runner_override("coder").unwrap().is_none(),
        "override to expire",
    );
    assert!(board.get_runner_override("coder").unwrap().is_some());

    let mut sup = Supervisor::new(root.clone(), Config::load(&root).unwrap());
    sup.tick_once().unwrap();
    assert!(board.get_runner_override("coder").unwrap().is_none());
    let notices = general_system_notices(&board);
    assert_eq!(notices.len(), 2, "{notices:?}");
    assert!(notices[1].contains("expired"));
    assert!(
        wakes(&board, "director").is_empty(),
        "notices never wake director"
    );
    assert_eq!(board.runner_override_rev("coder").unwrap(), 1);
}

#[test]
fn runner_cli_enforces_authority_validates_input_and_emits_json() {
    let tmp = init_temp_repo("main-v2");
    let root = tmp.path().to_path_buf();
    write_config(&root, BASE_CONFIG);

    for actor in ["coder:x", "lead:x", "planner:x"] {
        for args in [
            vec![
                "runner", "override", "coder", "--runner", "codex", "--ttl", "30m",
            ],
            vec!["runner", "clear", "coder"],
            vec!["runner", "list"],
        ] {
            let out = ab(&root, actor, &args);
            assert!(!out.status.success(), "{actor} {args:?} must be denied");
            assert!(
                String::from_utf8_lossy(&out.stderr).contains("permission denied"),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
    }

    let set = ab_json(
        &root,
        "user",
        &[
            "runner",
            "override",
            "coder",
            "--runner",
            "codex",
            "--model",
            "gpt-x",
            "--arg",
            "--foo",
            "--arg",
            "-b",
            "--ttl",
            "30m",
            "--reason",
            "quota reset",
        ],
    );
    assert_eq!(set["override"]["scope"], "coder");
    assert_eq!(set["override"]["runner"], "codex");
    assert_eq!(set["override"]["model"], "gpt-x");
    assert_eq!(set["override"]["args"], serde_json::json!(["--foo", "-b"]));
    assert_eq!(set["override"]["set_by"], "user");
    assert!(set["override"]["expires_at"].is_string());
    assert_eq!(set["hold_lifted"], false);
    assert_eq!(set["superseded_pending"], false);
    assert!(set["previous"].is_null());

    let set2 = ab_json(
        &root,
        "director",
        &[
            "runner",
            "override",
            "default",
            "--runner",
            "sh:echo hi",
            "--ttl",
            "30m",
        ],
    );
    assert!(set2["override"]["expires_at"].is_string());

    let list = ab_json(&root, "director", &["runner", "list"]);
    assert_eq!(list.as_array().unwrap().len(), 2);
    let human = ab(&root, "user", &["runner", "list"]);
    let human = String::from_utf8_lossy(&human.stdout);
    assert!(human.contains("coder → codex (model gpt-x)"), "{human}");
    assert!(human.contains("by user, expires in"), "{human}");

    let cleared = ab_json(&root, "user", &["runner", "clear", "coder"]);
    assert_eq!(cleared["cleared"].as_array().unwrap().len(), 1);
    assert_eq!(cleared["cleared"][0]["scope"], "coder");
    assert_eq!(cleared["hold_lifted"], false);

    for bad in [
        vec![
            "runner", "override", "bogus", "--runner", "codex", "--ttl", "30m",
        ],
        vec![
            "runner", "override", "lead:x", "--runner", "codex", "--ttl", "30m",
        ],
        vec![
            "runner", "override", "coder", "--runner", "gpt", "--ttl", "30m",
        ],
        vec![
            "runner", "override", "coder", "--runner", "sh:", "--ttl", "30m",
        ],
        vec![
            "runner", "override", "coder", "--runner", "codex", "--ttl", "0",
        ],
        vec![
            "runner", "override", "coder", "--runner", "codex", "--ttl", "-5m",
        ],
        vec!["runner", "clear", "bogus"],
        vec!["runner", "clear"],
        vec!["runner", "clear", "coder", "--all"],
    ] {
        let out = ab(&root, "user", &bad);
        assert!(!out.status.success(), "{bad:?} must fail");
    }

    let all = ab_json(&root, "user", &["runner", "clear", "--all"]);
    assert_eq!(all["cleared"].as_array().unwrap().len(), 1);
    assert!(
        ab_json(&root, "user", &["runner", "list"])
            .as_array()
            .unwrap()
            .is_empty()
    );

    // Each set/clear posted exactly one wake-free #general notice.
    let board = open_board(&root);
    assert_eq!(general_system_notices(&board).len(), 4);
    assert!(wakes(&board, "director").is_empty());
}

#[test]
fn runner_override_accepts_resume_shell_forms_and_rounds_countdowns_up() {
    let tmp = init_temp_repo("main-v2");
    let root = tmp.path().to_path_buf();
    write_config(&root, BASE_CONFIG);
    let user = support::service_for_repo(root.clone(), "user".into(), None).unwrap();
    user.init(false).unwrap();

    user.runner_override("coder", "sh+resume:echo hi", None, &[], "30m", None)
        .unwrap();
    user.runner_override("lead", "cmd+resume:/bin/true", None, &[], "1h", None)
        .unwrap();
    let err = user
        .runner_override("default", "bogus", None, &[], "1h", None)
        .unwrap_err()
        .to_string();
    assert!(
        err.contains(autobuild::config::RUNNER_SPEC_FORMS),
        "unknown runner error lists every form: {err}"
    );

    // Human countdowns round up to the displayed unit: a fresh 30m TTL shows `30m`, not `29m`.
    let human = ab(&root, "user", &["runner", "list"]);
    let human = String::from_utf8_lossy(&human.stdout);
    assert!(
        human.contains("coder → sh+resume:echo hi by user, expires in 30m"),
        "{human}"
    );
    assert!(
        human.contains("lead → cmd+resume:/bin/true by user, expires in 1h"),
        "{human}"
    );
    let status = ab(&root, "user", &["status"]);
    let status = String::from_utf8_lossy(&status.stdout);
    assert!(status.contains("expires in 30m"), "{status}");

    let set = ab(
        &root,
        "user",
        &[
            "runner",
            "override",
            "coder",
            "--runner",
            "sh:echo hi",
            "--ttl",
            "2s",
        ],
    );
    assert!(
        set.status.success(),
        "{}",
        String::from_utf8_lossy(&set.stderr)
    );
    let set = String::from_utf8_lossy(&set.stdout);
    assert!(set.contains("expires in 2s"), "{set}");

    // JSON carries the exact timestamp, never a rounded countdown.
    let set = ab_json(
        &root,
        "user",
        &[
            "runner", "override", "coder", "--runner", "codex", "--ttl", "30m",
        ],
    );
    let expires = set["override"]["expires_at"].as_str().unwrap();
    let expires = chrono::DateTime::parse_from_rfc3339(expires).unwrap();
    let created =
        chrono::DateTime::parse_from_rfc3339(set["override"]["activated_at"].as_str().unwrap())
            .unwrap();
    assert_eq!(expires - created, chrono::TimeDelta::minutes(30));
    let list = ab_json(&root, "user", &["runner", "list"]);
    let coder = list
        .as_array()
        .unwrap()
        .iter()
        .find(|o| o["scope"] == "coder")
        .unwrap();
    assert_eq!(coder["expires_at"], set["override"]["expires_at"]);
}

fn install_launch_fault(board: &Board, actor_like: &str) {
    board
        .conn()
        .execute_batch(&format!(
            "CREATE TRIGGER inject_launch_fault BEFORE INSERT ON turn_runs
             WHEN NEW.actor LIKE '{actor_like}'
             BEGIN SELECT RAISE(ABORT, 'injected launch fault'); END;"
        ))
        .unwrap();
}

fn remove_launch_fault(board: &Board) {
    board
        .conn()
        .execute_batch("DROP TRIGGER inject_launch_fault;")
        .unwrap();
}

#[test]
fn specialist_launch_capture_failure_finalizes_job_releases_write_lease_and_wakes_lead() {
    let tmp = init_temp_repo("main-v2");
    let root = tmp.path().to_path_buf();
    write_config(&root, BASE_CONFIG);
    let director = support::service_for_repo(root.clone(), "director".into(), None).unwrap();
    director.init(false).unwrap();
    let t = director
        .ticket_create("Fault", "Spec", "ready", None)
        .unwrap();
    let b = director.build_start(&t.id, Some("sfault"), None).unwrap();
    let mut sup = Supervisor::new(root.clone(), Config::load(&root).unwrap());
    wait_until_idle(&mut sup, 60);

    let board = open_board(&root);
    install_launch_fault(&board, "coder:%");
    let job = director
        .spawn_specialist("coder", "write", None, Some(&b.slug), false)
        .unwrap();
    assert!(job.write_access);
    sup.tick_once().unwrap();

    let job = board.get_specialist_job(&job.id).unwrap().unwrap();
    assert_eq!(job.status, "failed");
    assert_eq!(job.exit_code, Some(-1));
    assert!(
        job.result_summary
            .as_deref()
            .unwrap()
            .contains("launch capture failed")
    );
    assert!(
        board
            .get_active_lease(&format!("worktree-write:{}", b.slug))
            .unwrap()
            .is_none(),
        "write lease released"
    );
    // The same tick may already have claimed the wake for a Lead turn.
    assert_eq!(
        wakes(&board, "lead:sfault").last().unwrap().0,
        "specialist_done"
    );
    assert!(
        turn_rows(&board).iter().all(|r| r.0 != "coder:sfault"),
        "no turn_run inserted"
    );
    remove_launch_fault(&board);
    wait_until_idle(&mut sup, 60);
    assert!(
        wakes(&board, "lead:sfault")
            .iter()
            .all(|(_, s)| s == "done")
    );
}

#[test]
fn lead_and_director_launch_capture_failure_requeue_wakes_and_release_turn_lease() {
    // Lead
    {
        let tmp = init_temp_repo("main-v2");
        let root = tmp.path().to_path_buf();
        write_config(&root, BASE_CONFIG);
        let director = support::service_for_repo(root.clone(), "director".into(), None).unwrap();
        director.init(false).unwrap();
        let board = open_board(&root);
        install_launch_fault(&board, "lead:%");
        let t = director
            .ticket_create("Fault", "Spec", "ready", None)
            .unwrap();
        director.build_start(&t.id, Some("lfault"), None).unwrap();
        let mut sup = Supervisor::new(root.clone(), Config::load(&root).unwrap());
        assert_eq!(sup.tick_once().unwrap(), 0);
        let w = wakes(&board, "lead:lfault");
        assert!(!w.is_empty());
        assert!(w.iter().all(|(_, s)| s == "pending"), "{w:?}");
        assert!(
            board
                .get_active_lease("turn:lead:lfault")
                .unwrap()
                .is_none()
        );
        assert!(turn_rows(&board).is_empty());
        remove_launch_fault(&board);
        wait_until_idle(&mut sup, 60);
        assert!(
            wakes(&board, "lead:lfault")
                .iter()
                .all(|(_, s)| s == "done")
        );
        assert_eq!(turn_rows(&board).len(), 1);
    }
    // Director
    {
        let tmp = init_temp_repo("main-v2");
        let root = tmp.path().to_path_buf();
        write_config(
            &root,
            &BASE_CONFIG.replace(
                "mode = \"interactive\"",
                "mode = \"reactive\"\nrunner = \"sh:cat >/dev/null\"",
            ),
        );
        let user = support::service_for_repo(root.clone(), "user".into(), None).unwrap();
        user.init(false).unwrap();
        let board = open_board(&root);
        install_launch_fault(&board, "director");
        user.msg_post("general", "hello director", None, &[])
            .unwrap();
        let mut sup = Supervisor::new(root.clone(), Config::load(&root).unwrap());
        assert_eq!(sup.tick_once().unwrap(), 0);
        let w = wakes(&board, "director");
        assert_eq!(w, vec![("user_message".to_string(), "pending".to_string())]);
        assert!(board.get_active_lease("turn:director").unwrap().is_none());
        remove_launch_fault(&board);
        wait_until_idle(&mut sup, 60);
        assert_eq!(
            wakes(&board, "director"),
            vec![("user_message".to_string(), "done".to_string())]
        );
    }
}

#[test]
fn interactive_capture_failure_releases_interactive_lease_and_leaves_pending_row() {
    let tmp = init_temp_repo("main-v2");
    let root = tmp.path().to_path_buf();
    write_config(&root, BASE_CONFIG);
    let user = support::service_for_repo(root.clone(), "user".into(), None).unwrap();
    user.init(false).unwrap();
    let mut board = open_board(&root);
    board
        .conn()
        .execute_batch(
            "INSERT INTO runner_overrides (scope, runner, set_by, reason, created_at, source_turn_id, pending_ttl_seconds)
                 VALUES ('director', 'codex', 'system', 'auto-failover', '2026-01-01T00:00:00+00:00', 'trn_p', 60);
             INSERT INTO counters (name, value) VALUES ('runner_override_rev:director', 1);
             CREATE TEMP TRIGGER fail_activation BEFORE UPDATE ON runner_overrides
             BEGIN SELECT RAISE(ABORT, 'injected activation fault'); END;",
        )
        .unwrap();
    let cfg = Config::load(&root).unwrap();
    let err =
        autobuild::runner::launch_interactive_director(&shared_layout(&root), &cfg, &mut board)
            .unwrap_err();
    assert!(
        format!("{err:#}").contains("injected activation fault"),
        "{err:#}"
    );
    assert!(
        board
            .get_active_lease("director:interactive")
            .unwrap()
            .is_none()
    );
    let row = board.get_runner_override("director").unwrap().unwrap();
    assert!(row.is_pending());
    assert_eq!(row.expires_at, None);
}

/// A temp repo with a pending system `director` failover row selecting `runner`
/// (`pending_ttl_seconds = 60`, `runner_override_rev:director = 1`).
fn interactive_repo_with_pending(runner: &str) -> (TempDir, Board, Config) {
    let tmp = init_temp_repo("main-v2");
    let root = tmp.path().to_path_buf();
    write_config(&root, BASE_CONFIG);
    let user = support::service_for_repo(root.clone(), "user".into(), None).unwrap();
    user.init(false).unwrap();
    let board = open_board(&root);
    board
        .conn()
        .execute(
            "INSERT INTO runner_overrides (scope, runner, set_by, reason, created_at, source_turn_id, pending_ttl_seconds)
                 VALUES ('director', ?1, 'system', 'auto-failover', '2026-01-01T00:00:00+00:00', 'trn_p', 60)",
            [runner],
        )
        .unwrap();
    board
        .conn()
        .execute_batch(
            "INSERT INTO counters (name, value) VALUES ('runner_override_rev:director', 1);",
        )
        .unwrap();
    let cfg = Config::load(&root).unwrap();
    (tmp, board, cfg)
}

fn assert_pending_and_lease_released(board: &Board) {
    let row = board.get_runner_override("director").unwrap().unwrap();
    assert!(row.is_pending(), "{row:?}");
    assert_eq!(row.activated_at, None);
    assert_eq!(row.expires_at, None);
    assert_eq!(board.runner_override_rev("director").unwrap(), 1);
    assert!(
        board
            .get_active_lease("director:interactive")
            .unwrap()
            .is_none()
    );
}

/// A directory holding an executable fake `claude` running `body`.
fn fake_claude_dir(body: &str) -> TempDir {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("claude");
    support::write_exec(&path, format!("#!/bin/sh\n{body}\n"));
    dir
}

/// The injected fault disposes of the activation transaction and errors instead of committing:
/// it exercises the rollback → kill/reap → lease-release cleanup order after a real spawn, not a
/// real SQLite COMMIT failure.
#[test]
fn interactive_commit_failure_kills_and_reaps_child_and_rolls_back() {
    let (tmp, mut board, cfg) = interactive_repo_with_pending("claude");
    let bin = fake_claude_dir("exec /bin/sleep 30");
    let mut pid = None;
    let mut record = |p: u32| pid = Some(p);
    let mut hooks = autobuild::runner::InteractiveLaunchHooks {
        path_override: Some(bin.path().as_os_str().to_owned()),
        fail_commit: true,
        on_spawn: Some(&mut record),
    };
    let start = Instant::now();
    let err = autobuild::runner::launch_interactive_director_with(
        &shared_layout(tmp.path()),
        &cfg,
        &mut board,
        &mut hooks,
    )
    .unwrap_err();
    let elapsed = start.elapsed();
    drop(hooks);
    let msg = format!("{err:#}");
    assert!(msg.contains("injected commit fault"), "{msg}");
    assert!(elapsed < Duration::from_secs(10), "took {elapsed:?}");
    let pid = pid.expect("fake claude was spawned") as libc::pid_t;
    // The guard already waited on the child: it is neither running nor a zombie we could reap.
    let rc = unsafe { libc::waitpid(pid, std::ptr::null_mut(), libc::WNOHANG) };
    assert_eq!(rc, -1, "child {pid} was not reaped");
    assert_eq!(
        std::io::Error::last_os_error().raw_os_error(),
        Some(libc::ECHILD)
    );
    assert_pending_and_lease_released(&board);
}

#[test]
fn interactive_unsupported_runner_leaves_pending_row_and_releases_lease() {
    let (tmp, mut board, cfg) = interactive_repo_with_pending("sh:echo hi");
    let err = autobuild::runner::launch_interactive_director(
        &shared_layout(tmp.path()),
        &cfg,
        &mut board,
    )
    .unwrap_err();
    let msg = format!("{err:#}");
    assert!(
        msg.contains("unsupported interactive director runner `sh:echo hi`"),
        "{msg}"
    );
    assert_pending_and_lease_released(&board);
}

#[test]
fn interactive_spawn_failure_leaves_pending_row_and_releases_lease() {
    let (tmp, mut board, cfg) = interactive_repo_with_pending("claude");
    let empty = TempDir::new().unwrap();
    let mut hooks = autobuild::runner::InteractiveLaunchHooks {
        path_override: Some(empty.path().as_os_str().to_owned()),
        ..Default::default()
    };
    let err = autobuild::runner::launch_interactive_director_with(
        &shared_layout(tmp.path()),
        &cfg,
        &mut board,
        &mut hooks,
    )
    .unwrap_err();
    let msg = format!("{err:#}");
    assert!(
        msg.contains("failed to launch interactive director `claude`"),
        "{msg}"
    );
    assert_pending_and_lease_released(&board);
}

#[test]
fn interactive_launch_activates_after_spawn() {
    let (tmp, mut board, cfg) = interactive_repo_with_pending("claude");
    let bin = fake_claude_dir("exit 7");
    let mut hooks = autobuild::runner::InteractiveLaunchHooks {
        path_override: Some(bin.path().as_os_str().to_owned()),
        ..Default::default()
    };
    let code = autobuild::runner::launch_interactive_director_with(
        &shared_layout(tmp.path()),
        &cfg,
        &mut board,
        &mut hooks,
    )
    .unwrap();
    assert_eq!(code, 7);
    let row = board.get_runner_override("director").unwrap().unwrap();
    assert!(!row.is_pending());
    let ts = |s: Option<&str>| chrono::DateTime::parse_from_rfc3339(s.unwrap()).unwrap();
    let activated = ts(row.activated_at.as_deref());
    let expires = ts(row.expires_at.as_deref());
    assert_eq!((expires - activated).num_seconds(), 60);
    assert!((expires.with_timezone(&chrono::Utc) - chrono::Utc::now()).num_seconds() <= 60);
    // Activation does not bump the scope revision.
    assert_eq!(board.runner_override_rev("director").unwrap(), 1);
    assert!(
        board
            .get_active_lease("director:interactive")
            .unwrap()
            .is_none()
    );
}

/// #1599: the interactive Director's Live Session Context carries the stored display zone and
/// the current local time.
#[test]
fn interactive_prompt_carries_the_display_timezone_bullet() {
    let (tmp, mut board, cfg) = interactive_repo_with_pending("claude");
    board
        .set_setting(
            autobuild::timezone::DISPLAY_TIMEZONE_KEY,
            "Asia/Kolkata",
            "user",
        )
        .unwrap();
    let out = TempDir::new().unwrap();
    let prompt_file = out.path().join("prompt.txt");
    let bin = fake_claude_dir(&format!(
        "for a in \"$@\"; do last=\"$a\"; done; printf '%s' \"$last\" > '{}'",
        prompt_file.display()
    ));
    let mut hooks = autobuild::runner::InteractiveLaunchHooks {
        path_override: Some(bin.path().as_os_str().to_owned()),
        ..Default::default()
    };
    autobuild::runner::launch_interactive_director_with(
        &shared_layout(tmp.path()),
        &cfg,
        &mut board,
        &mut hooks,
    )
    .unwrap();
    let prompt = fs::read_to_string(&prompt_file).unwrap();
    let ctx = prompt.split_once("## Live Session Context").unwrap().1;
    let bullet = ctx
        .lines()
        .find(|l| l.starts_with("- Display timezone:"))
        .unwrap_or_else(|| panic!("missing display timezone bullet:\n{ctx}"));
    assert!(bullet.contains("`Asia/Kolkata` (set)"), "{bullet}");
    assert!(
        bullet.contains("current local time ") && bullet.contains("IST (UTC+05:30)"),
        "{bullet}"
    );
}

// ---------------------------------------------------------------------------------------------
// Checkpoint 2: Lead-failure escalation, reactive Director failover, process teardown.
// ---------------------------------------------------------------------------------------------

const PRIMARY_FAIL: &str = "sh:cat >/dev/null; echo PRIMARY_DOWN >&2; exit 3";

/// A reactive-Director config. `director_extra` lines go under `[director]`; `fallback` (if any)
/// becomes `[director.fallback]`. TOML literal strings, so runners must not contain `'`.
fn reactive_config(primary: &str, fallback: Option<&str>, director_extra: &str) -> String {
    let mut cfg = format!(
        "base_branch = \"main-v2\"\n\
         [director]\nmode = \"reactive\"\nrunner = '{primary}'\n{director_extra}\n"
    );
    if let Some(fb) = fallback {
        cfg.push_str(&format!("[director.fallback]\nrunner = '{fb}'\n"));
    }
    cfg.push_str(
        "[runtime]\nmax_concurrent_turns = 2\ndefault_turns_budget = 20\n\
         turn_timeout_seconds = 30\npoll_interval_ms = 50\n\
         [verify]\ncommands = [\"true\"]\n\
         [roles.default]\nrunner = \"sh:cat >/dev/null\"\n",
    );
    cfg
}

fn setup_repo(config: &str) -> (TempDir, std::path::PathBuf, Service) {
    let tmp = init_temp_repo("main-v2");
    let root = tmp.path().to_path_buf();
    write_config(&root, config);
    let user = support::service_for_repo(root.clone(), "user".into(), None).unwrap();
    user.init(false).unwrap();
    (tmp, root, user)
}

#[derive(Debug, Clone)]
struct DirTurn {
    id: String,
    runner: String,
    override_scope: Option<String>,
    exit_code: Option<i32>,
    started_at: String,
    ended_at: Option<String>,
}

fn director_turns(board: &Board) -> Vec<DirTurn> {
    let mut stmt = board
        .conn()
        .prepare(
            "SELECT id, runner, override_scope, exit_code, started_at, ended_at
               FROM turn_runs WHERE actor = 'director' ORDER BY rowid",
        )
        .unwrap();
    stmt.query_map([], |r| {
        Ok(DirTurn {
            id: r.get(0)?,
            runner: r.get(1)?,
            override_scope: r.get(2)?,
            exit_code: r.get(3)?,
            started_at: r.get(4)?,
            ended_at: r.get(5)?,
        })
    })
    .unwrap()
    .map(Result::unwrap)
    .collect()
}

fn ts(s: &str) -> chrono::DateTime<chrono::Utc> {
    chrono::DateTime::parse_from_rfc3339(s)
        .unwrap_or_else(|e| panic!("bad timestamp {s}: {e}"))
        .with_timezone(&chrono::Utc)
}

fn pending_director_timers(board: &Board) -> Vec<autobuild::board::Timer> {
    board
        .list_timers(Some("pending"))
        .unwrap()
        .into_iter()
        .filter(|t| t.target == "director")
        .collect()
}

/// Ticks until the Director has no running turn and the predicate holds (monotonic, bounded).
fn tick_until<F: FnMut(&Board) -> bool>(
    sup: &mut Supervisor,
    root: &Path,
    mut pred: F,
    what: &str,
) {
    let board = open_board(root);
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(60) {
        sup.tick_once().unwrap();
        if sup.active_count() == 0 && pred(&board) {
            return;
        }
        thread::sleep(Duration::from_millis(50));
    }
    let turns = director_turns(&board);
    panic!(
        "timed out waiting for: {what}; director turns: {turns:?}; wakes: {:?}; notices: {:?}",
        wakes(&board, "director"),
        general_system_notices(&board)
    );
}

/// Waits (without ticking) until the in-flight worker finished recording its outcome.
fn wait_workers_done(sup: &Supervisor) {
    let start = Instant::now();
    while sup.active_count() > 0 {
        assert!(
            start.elapsed() < Duration::from_secs(60),
            "worker never finished"
        );
        thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn director_nonzero_exit_fails_over_ttl_starts_at_fallback_launch_and_routes_during_cooldown() {
    let side = TempDir::new().unwrap();
    let f = side.path().join("f.txt");
    let (_tmp, root, user) = setup_repo(&reactive_config(
        PRIMARY_FAIL,
        Some(&format!("sh:cat > {}", f.display())),
        "fallback_cooldown_seconds = 900",
    ));
    user.msg_post("general", "hello director XYZZY", None, &[])
        .unwrap();
    let mut sup = Supervisor::new(root.clone(), Config::load(&root).unwrap());
    tick_until(
        &mut sup,
        &root,
        |b| director_turns(b).len() == 2 && director_turns(b)[1].ended_at.is_some(),
        "fallback turn to complete",
    );
    let board = open_board(&root);
    let turns = director_turns(&board);
    assert_eq!(turns[0].runner, PRIMARY_FAIL);
    assert_eq!(turns[0].override_scope, None);
    assert_eq!(turns[0].exit_code, Some(3));
    assert_eq!(turns[1].runner, format!("sh:cat > {}", f.display()));
    assert_eq!(turns[1].override_scope.as_deref(), Some("director"));
    assert_eq!(turns[1].exit_code, Some(0));

    let row = board.get_runner_override("director").unwrap().unwrap();
    assert_eq!(row.set_by, "system");
    assert_eq!(row.source_turn_id.as_deref(), Some(turns[0].id.as_str()));
    assert_eq!(row.pending_ttl_seconds, Some(900));
    let activated = row
        .activated_at
        .clone()
        .expect("activated at fallback launch");
    assert_eq!(
        activated, turns[1].started_at,
        "TTL starts at fallback launch"
    );
    assert_eq!(
        ts(row.expires_at.as_deref().unwrap()) - ts(&activated),
        chrono::Duration::seconds(900)
    );
    assert!(ts(&activated) >= ts(turns[0].ended_at.as_deref().unwrap()));
    assert!(
        fs::read_to_string(&f)
            .unwrap()
            .contains("hello director XYZZY")
    );

    let notices = general_system_notices(&board);
    assert_eq!(notices.len(), 1, "{notices:?}");
    assert!(
        notices[0].contains("Director failing over to"),
        "{}",
        notices[0]
    );
    assert!(notices[0].contains("PRIMARY_DOWN"), "{}", notices[0]);
    assert!(notices[0].contains("exit 3"), "{}", notices[0]);
    assert!(
        wakes(&board, "director").iter().all(|(_, s)| s == "done"),
        "{:?}",
        wakes(&board, "director")
    );

    // Cooldown routing: the next wake goes straight to the fallback without a new failover.
    user.msg_post("general", "second message QWERTY", None, &[])
        .unwrap();
    tick_until(
        &mut sup,
        &root,
        |b| director_turns(b).len() == 3 && director_turns(b)[2].ended_at.is_some(),
        "cooldown-routed turn",
    );
    let turns = director_turns(&board);
    assert_eq!(turns[2].runner, turns[1].runner);
    assert_eq!(turns[2].override_scope.as_deref(), Some("director"));
    assert_eq!(turns[2].exit_code, Some(0));
    assert!(fs::read_to_string(&f).unwrap().contains("QWERTY"));
    let row2 = board.get_runner_override("director").unwrap().unwrap();
    assert_eq!(
        row2.activated_at, row.activated_at,
        "activation happens once"
    );
    assert_eq!(row2.expires_at, row.expires_at);
    assert_eq!(general_system_notices(&board).len(), 1);
}

#[test]
fn director_liveness_timeout_fails_over_hung_leader() {
    let (label, primary) = ("hung leader", "sh:cat >/dev/null; sleep 30");
    let side = TempDir::new().unwrap();
    let f = side.path().join("f.txt");
    let (_tmp, root, user) = setup_repo(&reactive_config(
        primary,
        Some(&format!("sh:cat > {}", f.display())),
        "fallback_after_seconds = 1",
    ));
    user.msg_post("general", "are you there", None, &[])
        .unwrap();
    let mut sup = Supervisor::new(root.clone(), Config::load(&root).unwrap());
    tick_until(
        &mut sup,
        &root,
        |b| director_turns(b).len() == 2 && director_turns(b)[1].ended_at.is_some(),
        label,
    );
    let board = open_board(&root);
    let turns = director_turns(&board);
    assert_ne!(turns[0].exit_code, Some(0), "{label}");
    assert_eq!(
        turns[1].override_scope.as_deref(),
        Some("director"),
        "{label}"
    );
    assert_eq!(turns[1].exit_code, Some(0), "{label}");
    let lag = ts(&turns[1].started_at) - ts(&turns[0].started_at);
    assert!(
        lag < chrono::Duration::seconds(5),
        "{label}: fallback started {lag} after primary"
    );
    let notices = general_system_notices(&board);
    assert!(
        notices[0].contains("timed out after 1s"),
        "{label}: {}",
        notices[0]
    );
    assert!(fs::read_to_string(&f).unwrap().contains("are you there"));
}

/// Ruling #1102: leader exit is the turn's completion signal. A Director whose leader exits 0
/// while a stray descendant holds its pipes is killed after `PIPE_DRAIN_GRACE` (2s) and keeps
/// its status when the liveness deadline lies past the grace: no failover, wakes done.
#[test]
fn director_leader_exit_with_pipe_holder_succeeds_without_failover() {
    let label = "leader exits but descendant holds pipes";
    let side = TempDir::new().unwrap();
    let f = side.path().join("f.txt");
    let (_tmp, root, user) = setup_repo(&reactive_config(
        "sh:cat >/dev/null; sleep 30 & exit 0",
        Some(&format!("sh:cat > {}", f.display())),
        "fallback_after_seconds = 5",
    ));
    user.msg_post("general", "are you there", None, &[])
        .unwrap();
    let mut sup = Supervisor::new(root.clone(), Config::load(&root).unwrap());
    let started = Instant::now();
    tick_until(
        &mut sup,
        &root,
        |b| {
            director_turns(b)
                .first()
                .is_some_and(|t| t.ended_at.is_some())
        },
        label,
    );
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "{label}: the drain must stop at the 2s grace, not the 5s liveness deadline: {:?}",
        started.elapsed()
    );
    wait_until_idle(&mut sup, 40);
    let board = open_board(&root);
    let turns = director_turns(&board);
    assert_eq!(turns.len(), 1, "{label}: no failover turn");
    assert_eq!(turns[0].exit_code, Some(0), "{label}");
    assert_eq!(turns[0].override_scope, None, "{label}");
    assert!(
        wakes(&board, "director").iter().all(|(_, s)| s == "done"),
        "{label}: wakes done"
    );
    assert!(general_system_notices(&board).is_empty(), "{label}");
    assert!(!f.exists(), "{label}: the fallback runner never ran");
    let log = fs::read_to_string(
        root.join(".autobuild/artifacts/runs")
            .join(format!("{}.log", turns[0].id)),
    )
    .unwrap();
    assert!(log.contains("pipe_drain_timeout=true"), "{log}");
    assert!(log.contains("timed_out=false"), "{log}");
}

#[test]
fn fallback_failure_gives_up_on_one_retry_at_and_human_set_or_clear_lifts_the_hold() {
    for clear_args in [
        vec!["runner", "clear", "director"],
        vec!["runner", "clear", "--all"],
    ] {
        let side = TempDir::new().unwrap();
        let ok = side.path().join("primary-ok");
        let primary = format!(
            "sh:cat >/dev/null; if [ -f {} ]; then exit 0; fi; echo PRIMARY_DOWN >&2; exit 3",
            ok.display()
        );
        let (_tmp, root, user) = setup_repo(&reactive_config(
            &primary,
            Some("sh:cat >/dev/null; echo FB_DOWN >&2; exit 5"),
            "fallback_cooldown_seconds = 3600",
        ));
        user.msg_post("general", "first", None, &[]).unwrap();
        let mut sup = Supervisor::new(root.clone(), Config::load(&root).unwrap());
        tick_until(
            &mut sup,
            &root,
            |b| b.director_fallback_hold().unwrap().is_some(),
            "give-up hold",
        );
        let board = open_board(&root);
        let turns = director_turns(&board);
        assert_eq!(turns.len(), 2);
        assert_eq!(turns[1].exit_code, Some(5));
        let hold = board.director_fallback_hold().unwrap().unwrap();
        let timers = pending_director_timers(&board);
        assert_eq!(timers.len(), 1);
        let row = board.get_runner_override("director").unwrap().unwrap();
        assert_eq!(timers[0].fire_at, hold.expires_at);
        assert_eq!(row.expires_at.as_deref(), Some(hold.expires_at.as_str()));
        assert_eq!(hold.holder, format!("timer:{}", timers[0].id));
        let notices = general_system_notices(&board);
        let down = notices.last().unwrap();
        assert!(down.starts_with("Director is down"), "{down}");
        assert!(
            down.contains("PRIMARY_DOWN") && down.contains("FB_DOWN"),
            "{down}"
        );
        assert!(
            wakes(&board, "director").iter().all(|(_, s)| s == "done"),
            "give-up completes wakes"
        );

        // While held, new wakes are not dispatched.
        user.msg_post("general", "during hold", None, &[]).unwrap();
        wait_until_idle(&mut sup, 40);
        assert_eq!(director_turns(&board).len(), 2, "hold gates dispatch");
        assert_eq!(
            wakes(&board, "director").last().unwrap(),
            &("user_message".to_string(), "pending".to_string())
        );

        // Early recovery: a human clear lifts the hold and cancels the timer.
        fs::write(&ok, "").unwrap();
        let cleared = ab_json(&root, "user", &clear_args);
        assert_eq!(cleared["hold_lifted"], true, "{clear_args:?}: {cleared}");
        assert!(board.director_fallback_hold().unwrap().is_none());
        assert!(pending_director_timers(&board).is_empty());
        assert!(
            wakes(&board, "director")
                .iter()
                .any(|(r, _)| r == "fallback_hold_lifted")
        );
        tick_until(
            &mut sup,
            &root,
            |b| director_turns(b).len() == 3 && director_turns(b)[2].ended_at.is_some(),
            "post-recovery turn",
        );
        let turns = director_turns(&board);
        assert_eq!(turns[2].runner, primary);
        assert_eq!(turns[2].override_scope, None);
        assert_eq!(turns[2].exit_code, Some(0));
        assert!(
            wakes(&board, "director").iter().all(|(_, s)| s == "done"),
            "{:?}",
            wakes(&board, "director")
        );
    }
}

#[test]
fn human_set_lifts_hold_and_the_new_runner_handles_queued_wakes() {
    let side = TempDir::new().unwrap();
    let h = side.path().join("h.txt");
    let (_tmp, root, user) = setup_repo(&reactive_config(
        PRIMARY_FAIL,
        Some("sh:cat >/dev/null; exit 5"),
        "fallback_cooldown_seconds = 3600",
    ));
    user.msg_post("general", "first", None, &[]).unwrap();
    let mut sup = Supervisor::new(root.clone(), Config::load(&root).unwrap());
    tick_until(
        &mut sup,
        &root,
        |b| b.director_fallback_hold().unwrap().is_some(),
        "give-up hold",
    );
    user.msg_post("general", "queued during hold", None, &[])
        .unwrap();
    let human = format!("sh:cat > {}", h.display());
    let set = user
        .runner_override("director", &human, None, &[], "1h", Some("manual"))
        .unwrap();
    assert!(set.hold_lifted);
    tick_until(
        &mut sup,
        &root,
        |b| director_turns(b).len() == 3 && director_turns(b)[2].ended_at.is_some(),
        "human runner turn",
    );
    let board = open_board(&root);
    let t = &director_turns(&board)[2];
    assert_eq!(t.runner, human);
    assert_eq!(t.exit_code, Some(0));
    assert!(
        fs::read_to_string(&h)
            .unwrap()
            .contains("queued during hold")
    );
}

#[test]
fn director_without_fallback_gives_up_with_hold_and_no_override() {
    for (label, primary, extra) in [
        (
            "non-zero exit",
            PRIMARY_FAIL,
            "fallback_cooldown_seconds = 600",
        ),
        (
            "liveness timeout",
            "sh:cat >/dev/null; sleep 30",
            "fallback_cooldown_seconds = 600\nfallback_after_seconds = 1",
        ),
    ] {
        let (_tmp, root, user) = setup_repo(&reactive_config(primary, None, extra));
        user.msg_post("general", "hi", None, &[]).unwrap();
        let mut sup = Supervisor::new(root.clone(), Config::load(&root).unwrap());
        tick_until(
            &mut sup,
            &root,
            |b| b.director_fallback_hold().unwrap().is_some(),
            label,
        );
        let board = open_board(&root);
        assert_eq!(director_turns(&board).len(), 1, "{label}");
        assert!(
            board.get_runner_override("director").unwrap().is_none(),
            "{label}"
        );
        let hold = board.director_fallback_hold().unwrap().unwrap();
        let timers = pending_director_timers(&board);
        assert_eq!(timers.len(), 1, "{label}");
        assert_eq!(timers[0].fire_at, hold.expires_at);
        let lead = ts(&hold.expires_at) - chrono::Utc::now();
        assert!(
            lead > chrono::Duration::seconds(500) && lead <= chrono::Duration::seconds(600),
            "{label}: {lead}"
        );
        let notices = general_system_notices(&board);
        assert_eq!(notices.len(), 1, "{label}: {notices:?}");
        assert!(notices[0].starts_with("Director is down"), "{label}");
        if label == "liveness timeout" {
            assert!(notices[0].contains("timed out after 1s"), "{}", notices[0]);
        }
        assert!(wakes(&board, "director").iter().all(|(_, s)| s == "done"));
    }
}

#[test]
fn failing_human_director_override_is_replaced_by_system_failover() {
    let side = TempDir::new().unwrap();
    let f = side.path().join("f.txt");
    let (_tmp, root, user) = setup_repo(&reactive_config(
        "sh:cat >/dev/null",
        Some(&format!("sh:cat > {}", f.display())),
        "",
    ));
    let human = "sh:cat >/dev/null; echo HUMAN_DOWN >&2; exit 4";
    user.runner_override("director", human, None, &[], "2h", Some("try it"))
        .unwrap();
    user.msg_post("general", "go", None, &[]).unwrap();
    let mut sup = Supervisor::new(root.clone(), Config::load(&root).unwrap());
    tick_until(
        &mut sup,
        &root,
        |b| director_turns(b).len() == 2 && director_turns(b)[1].ended_at.is_some(),
        "fallback after human override failed",
    );
    let board = open_board(&root);
    let turns = director_turns(&board);
    assert_eq!(turns[0].runner, human);
    assert_eq!(turns[0].override_scope.as_deref(), Some("director"));
    assert_eq!(turns[1].exit_code, Some(0));
    let row = board.get_runner_override("director").unwrap().unwrap();
    assert_eq!(row.set_by, "system");
    let notices = general_system_notices(&board);
    let fo = notices.last().unwrap();
    assert!(fo.contains("HUMAN_DOWN"), "{fo}");
    assert!(
        fo.contains(&format!("Replaced `{human}` set by `user`")),
        "{fo}"
    );
}

#[test]
fn cooldown_shorter_than_fallback_turn_expires_after_success_and_config_resumes() {
    let side = TempDir::new().unwrap();
    let ok = side.path().join("primary-ok");
    let f = side.path().join("f.txt");
    let primary = format!(
        "sh:cat >/dev/null; if [ -f {} ]; then exit 0; fi; exit 3",
        ok.display()
    );
    let (_tmp, root, user) = setup_repo(&reactive_config(
        &primary,
        Some(&format!("sh:cat > {}; sleep 2", f.display())),
        "fallback_cooldown_seconds = 1",
    ));
    user.msg_post("general", "one", None, &[]).unwrap();
    let mut sup = Supervisor::new(root.clone(), Config::load(&root).unwrap());
    tick_until(
        &mut sup,
        &root,
        |b| director_turns(b).len() == 2 && director_turns(b)[1].ended_at.is_some(),
        "slow fallback turn",
    );
    let board = open_board(&root);
    let turns = director_turns(&board);
    assert_eq!(
        turns[1].exit_code,
        Some(0),
        "an expired TTL never fails a running turn"
    );
    assert!(
        ts(turns[1].ended_at.as_deref().unwrap())
            > ts(&turns[1].started_at) + chrono::Duration::seconds(1)
    );
    tick_until(
        &mut sup,
        &root,
        |b| b.get_runner_override("director").unwrap().is_none(),
        "expired failover row pruned",
    );
    assert!(
        general_system_notices(&board)
            .last()
            .unwrap()
            .contains("expired")
    );
    fs::write(&ok, "").unwrap();
    user.msg_post("general", "two", None, &[]).unwrap();
    tick_until(
        &mut sup,
        &root,
        |b| director_turns(b).len() == 3 && director_turns(b)[2].ended_at.is_some(),
        "config runner resumes",
    );
    let t = &director_turns(&board)[2];
    assert_eq!(t.runner, primary);
    assert_eq!(t.override_scope, None);
    assert_eq!(t.exit_code, Some(0));
}

#[test]
fn hot_reloaded_cooldown_applies_to_fallback_launched_after_reload() {
    let both_fail = |cooldown: u64| {
        reactive_config(
            PRIMARY_FAIL,
            Some("sh:cat >/dev/null; exit 5"),
            &format!("fallback_cooldown_seconds = {cooldown}"),
        )
    };
    let (_tmp, root, user) = setup_repo(&both_fail(1800));
    user.msg_post("general", "hi", None, &[]).unwrap();
    let mut sup = Supervisor::new(root.clone(), Config::load(&root).unwrap());
    assert_eq!(sup.tick_once().unwrap(), 1, "primary launched");
    wait_workers_done(&sup);
    let board = open_board(&root);
    let pending = board.get_runner_override("director").unwrap().unwrap();
    assert!(pending.is_pending());
    assert_eq!(pending.pending_ttl_seconds, Some(1800));

    // Reload before the fallback launches: the fallback turn snapshots the new cooldown [D6].
    fs::write(root.join("autobuild.toml"), both_fail(60)).unwrap();
    tick_until(
        &mut sup,
        &root,
        |b| b.director_fallback_hold().unwrap().is_some(),
        "give-up after reload",
    );
    let row = board.get_runner_override("director").unwrap().unwrap();
    assert_eq!(
        row.pending_ttl_seconds,
        Some(1800),
        "row keeps its creation TTL"
    );
    let activated = ts(row.activated_at.as_deref().unwrap());
    let hold = board.director_fallback_hold().unwrap().unwrap();
    let retry_at = ts(&hold.expires_at);
    assert_eq!(
        row.expires_at.as_deref(),
        Some(hold.expires_at.as_str()),
        "rewritten to retry_at"
    );
    assert!(retry_at < activated + chrono::Duration::seconds(1800));
    let left = retry_at - chrono::Utc::now();
    assert!(
        left > chrono::Duration::seconds(30) && left <= chrono::Duration::seconds(60),
        "retry_at ≈ now+60, got {left}"
    );
    assert_eq!(pending_director_timers(&board)[0].fire_at, hold.expires_at);
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum MidTurnChange {
    /// `ab runner override director` during the primary turn.
    Set,
    /// `ab runner clear director` over an existing `director` row.
    ClearRow,
    /// `ab runner clear director` with no `director` row and no hold.
    ClearNoRow,
    /// `ab runner clear --all` with no `director` row and no hold.
    ClearAllNoRow,
    /// `ab runner clear director` after a previous `director` override was pruned.
    ClearAfterPrune,
}

#[test]
fn human_override_set_or_clear_during_failing_turn_supersedes_failover() {
    use MidTurnChange::*;
    for change in [Set, ClearRow, ClearNoRow, ClearAllNoRow, ClearAfterPrune] {
        let side = TempDir::new().unwrap();
        let gate = side.path().join("gate");
        let h = side.path().join("h.txt");
        let ok = side.path().join("ok");
        let started = side.path().join("started");
        let fallback_ran = side.path().join("fallback_ran");
        // `started` is written only after the `ok` check, so the test can mutate the selection
        // (and create `ok` for the retry) without racing the first turn's check.
        let primary = format!(
            "sh:cat >/dev/null; if [ -f {ok} ]; then exit 0; fi; touch {started}; while [ ! -f {gate} ]; do sleep 0.05; done; exit 3",
            ok = ok.display(),
            started = started.display(),
            gate = gate.display()
        );
        let (_tmp, root, user) = setup_repo(&reactive_config(
            &primary,
            Some(&format!(
                "sh:cat >/dev/null; touch {}; echo FALLBACK_RAN",
                fallback_ran.display()
            )),
            "",
        ));
        user.runner_override("lead", "codex", None, &[], "1h", None)
            .unwrap();
        match change {
            ClearRow => {
                user.runner_override("director", &primary, None, &[], "1h", None)
                    .unwrap();
            }
            ClearAfterPrune => {
                user.runner_override("director", "codex", None, &[], "1s", None)
                    .unwrap();
                let deadline = Instant::now() + Duration::from_secs(30);
                loop {
                    let pruned = open_board(&root).prune_expired_runner_overrides().unwrap();
                    if !pruned.is_empty() {
                        break;
                    }
                    assert!(Instant::now() < deadline, "1s override never pruned");
                    std::thread::sleep(Duration::from_millis(100));
                }
                assert!(
                    open_board(&root)
                        .get_runner_override("director")
                        .unwrap()
                        .is_none()
                );
            }
            Set | ClearNoRow | ClearAllNoRow => {}
        }
        user.msg_post("general", "msg", None, &[]).unwrap();
        let mut sup = Supervisor::new(root.clone(), Config::load(&root).unwrap());
        assert_eq!(sup.tick_once().unwrap(), 1);
        wait_until(
            Duration::from_secs(30),
            || started.exists(),
            "primary past its ok check",
        );
        let human = format!("sh:cat > {}", h.display());
        match change {
            Set => {
                user.runner_override("director", &human, None, &[], "1h", None)
                    .unwrap();
            }
            ClearAllNoRow => {
                user.runner_clear(None, true, None).unwrap();
                fs::write(&ok, "").unwrap();
            }
            ClearRow | ClearNoRow | ClearAfterPrune => {
                user.runner_clear(Some("director"), false, None).unwrap();
                fs::write(&ok, "").unwrap();
            }
        }
        fs::write(&gate, "").unwrap();
        tick_until(
            &mut sup,
            &root,
            |b| director_turns(b).len() == 2 && director_turns(b)[1].ended_at.is_some(),
            "retry on current selection",
        );
        let board = open_board(&root);
        let turns = director_turns(&board);
        assert_eq!(turns[0].exit_code, Some(3), "{change:?}");
        assert_eq!(turns[1].exit_code, Some(0), "{change:?}");
        let row = board.get_runner_override("director").unwrap();
        if change == Set {
            assert_eq!(row.unwrap().set_by, "user");
            assert_eq!(turns[1].runner, human);
            assert!(fs::read_to_string(&h).unwrap().contains("msg"));
        } else {
            assert!(row.is_none(), "{change:?}: {row:?}");
            assert_eq!(turns[1].runner, primary, "{change:?}");
            assert_eq!(turns[1].override_scope, None, "{change:?}");
        }
        assert!(!fallback_ran.exists(), "{change:?}: fallback launched");
        let notices = general_system_notices(&board);
        let sup_notice = notices.last().unwrap();
        assert!(
            sup_notice.contains("changed during the turn"),
            "{change:?}: {sup_notice}"
        );
        assert!(
            !notices.iter().any(|n| n.contains("failing over")),
            "{change:?}: {notices:?}"
        );
        assert!(board.director_fallback_hold().unwrap().is_none());
    }
}

#[test]
fn success_with_quota_like_output_never_fails_over() {
    let (_tmp, root, user) = setup_repo(&reactive_config(
        "sh:cat >/dev/null; echo \"rate limit exceeded; Resets in 33m\" >&2; exit 0",
        Some("sh:cat >/dev/null"),
        "",
    ));
    user.msg_post("general", "hi", None, &[]).unwrap();
    let mut sup = Supervisor::new(root.clone(), Config::load(&root).unwrap());
    wait_until_idle(&mut sup, 60);
    let board = open_board(&root);
    let turns = director_turns(&board);
    assert_eq!(turns.len(), 1);
    assert_eq!(turns[0].exit_code, Some(0));
    assert!(board.get_runner_override("director").unwrap().is_none());
    assert!(general_system_notices(&board).is_empty());
}

#[test]
fn pending_failover_row_activates_at_late_dispatch_after_restart_or_late_tick() {
    for restart in [false, true] {
        let side = TempDir::new().unwrap();
        let f = side.path().join("f.txt");
        let fallback = format!("sh:cat > {}", f.display());
        let (_tmp, root, user) = setup_repo(&reactive_config(
            PRIMARY_FAIL,
            Some(&fallback),
            "fallback_cooldown_seconds = 2",
        ));
        user.msg_post("general", "late LATEMSG", None, &[]).unwrap();
        let mut sup = Supervisor::new(root.clone(), Config::load(&root).unwrap());
        assert_eq!(sup.tick_once().unwrap(), 1);
        wait_workers_done(&sup);
        let board = open_board(&root);
        let pending = board.get_runner_override("director").unwrap().unwrap();
        assert!(pending.is_pending());
        if restart {
            drop(sup);
            sup = Supervisor::new(root.clone(), Config::load(&root).unwrap());
        }
        // Longer than the cooldown (monotonic): a pending row is never pruned and its TTL has
        // not started.
        thread::sleep(Duration::from_secs(3));
        let mut b = open_board(&root);
        assert!(b.prune_expired_runner_overrides().unwrap().is_empty());
        let still = board.get_runner_override("director").unwrap().unwrap();
        assert!(still.is_pending(), "restart={restart}");
        assert_eq!(
            board.active_runner_override("director").unwrap(),
            Some(still)
        );
        // One tick launches the fallback; waiting on the worker (not ticking) means no prune can
        // race the row read below.
        assert_eq!(sup.tick_once().unwrap(), 1, "late fallback dispatch");
        wait_workers_done(&sup);
        let turns = director_turns(&board);
        assert_eq!(turns.len(), 2);
        assert_eq!(turns[1].runner, fallback, "restart={restart}");
        assert_eq!(turns[1].exit_code, Some(0));
        let row = board.get_runner_override("director").unwrap().unwrap();
        let activated = row.activated_at.clone().unwrap();
        assert_eq!(activated, turns[1].started_at);
        assert!(ts(&activated) - ts(&pending.created_at) >= chrono::Duration::seconds(3));
        assert_eq!(
            ts(row.expires_at.as_deref().unwrap()) - ts(&activated),
            chrono::Duration::seconds(2)
        );
        assert!(fs::read_to_string(&f).unwrap().contains("LATEMSG"));

        // Once the activated row expires, new input dispatches on the primary again.
        tick_until(
            &mut sup,
            &root,
            |b| b.get_runner_override("director").unwrap().is_none(),
            "activated failover row expires",
        );
        user.msg_post("general", "after expiry", None, &[]).unwrap();
        tick_until(
            &mut sup,
            &root,
            |b| director_turns(b).len() >= 3 && director_turns(b)[2].ended_at.is_some(),
            "post-expiry primary turn",
        );
        let turns = director_turns(&board);
        assert_eq!(turns[2].runner, PRIMARY_FAIL, "restart={restart}");
        assert_eq!(turns[2].override_scope, None);
    }
}

#[test]
fn human_set_or_clear_before_fallback_dispatch_wins_over_pending_row() {
    for clear in [false, true] {
        let side = TempDir::new().unwrap();
        let ok = side.path().join("ok");
        let h = side.path().join("h.txt");
        let primary = format!(
            "sh:cat >/dev/null; if [ -f {} ]; then exit 0; fi; exit 3",
            ok.display()
        );
        let (_tmp, root, user) = setup_repo(&reactive_config(
            &primary,
            Some("sh:cat >/dev/null; echo FALLBACK"),
            "",
        ));
        user.msg_post("general", "msg BEFORE", None, &[]).unwrap();
        let mut sup = Supervisor::new(root.clone(), Config::load(&root).unwrap());
        assert_eq!(sup.tick_once().unwrap(), 1);
        wait_workers_done(&sup);
        let board = open_board(&root);
        assert!(
            board
                .get_runner_override("director")
                .unwrap()
                .unwrap()
                .is_pending()
        );
        let human = format!("sh:cat > {}", h.display());
        if clear {
            let out = user.runner_clear(Some("director"), false, None).unwrap();
            assert_eq!(out.cleared.len(), 1);
            fs::write(&ok, "").unwrap();
        } else {
            let out = user
                .runner_override("director", &human, None, &[], "1h", None)
                .unwrap();
            assert!(out.superseded_pending);
        }
        let notices = general_system_notices(&board);
        assert!(
            notices
                .last()
                .unwrap()
                .contains("superseded pending Director fallback")
                || clear,
            "{notices:?}"
        );
        tick_until(
            &mut sup,
            &root,
            |b| director_turns(b).len() == 2 && director_turns(b)[1].ended_at.is_some(),
            "dispatch after human change",
        );
        let turns = director_turns(&board);
        assert_eq!(turns[1].exit_code, Some(0));
        if clear {
            assert_eq!(turns[1].runner, primary);
            assert!(board.get_runner_override("director").unwrap().is_none());
        } else {
            assert_eq!(turns[1].runner, human);
            assert!(fs::read_to_string(&h).unwrap().contains("msg BEFORE"));
            assert_eq!(
                board
                    .get_runner_override("director")
                    .unwrap()
                    .unwrap()
                    .set_by,
                "user"
            );
        }
    }
}

#[test]
fn run_until_shutdown_with_slow_poll_completes_failover_before_reading_output() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    let side = TempDir::new().unwrap();
    let f = side.path().join("f.txt");
    let marker = side.path().join("done");
    let (_tmp, root, user) = setup_repo(
        &reactive_config(
            PRIMARY_FAIL,
            Some(&format!(
                "sh:cat > {}; touch {}",
                f.display(),
                marker.display()
            )),
            "",
        )
        .replace("poll_interval_ms = 50", "poll_interval_ms = 1500"),
    );
    user.msg_post("general", "slow poll SLOWMSG", None, &[])
        .unwrap();
    let shutdown = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&shutdown);
    let cfg = Config::load(&root).unwrap();
    let root2 = root.clone();
    let handle = thread::spawn(move || {
        let mut sup = Supervisor::new(root2, cfg);
        sup.run_until_shutdown(flag).unwrap();
    });
    let board = open_board(&root);
    wait_until(
        Duration::from_secs(60),
        || {
            let t = director_turns(&board);
            marker.exists() && t.len() == 2 && t[1].exit_code.is_some()
        },
        "fallback turn completion",
    );
    shutdown.store(true, Ordering::SeqCst);
    handle.join().unwrap();
    assert!(fs::read_to_string(&f).unwrap().contains("SLOWMSG"));
    let turns = director_turns(&board);
    assert_eq!(turns[1].exit_code, Some(0));
    assert!(ts(&turns[1].started_at) >= ts(turns[0].ended_at.as_deref().unwrap()));
}

#[test]
fn interactive_director_activates_pending_row_and_never_fails_over() {
    let (_tmp, root, _user) = setup_repo(BASE_CONFIG);
    let side = TempDir::new().unwrap();
    let bin = side.path().join("bin");
    fs::create_dir(&bin).unwrap();
    let marker = side.path().join("ran.txt");
    for (name, code) in [("claude", 3), ("codex", 0)] {
        let p = bin.join(name);
        support::write_exec(
            &p,
            format!(
                "#!/bin/sh\necho {name} >> {}\nexit {code}\n",
                marker.display()
            ),
        );
    }
    let path = format!(
        "{}:{}",
        bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let board = open_board(&root);
    board
        .conn()
        .execute_batch(
            "INSERT INTO runner_overrides (scope, runner, set_by, reason, created_at, source_turn_id, pending_ttl_seconds)
                 VALUES ('director', 'codex', 'system', 'auto-failover', '2026-01-01T00:00:00+00:00', 'trn_p', 60);
             INSERT INTO counters (name, value) VALUES ('runner_override_rev:director', 1);",
        )
        .unwrap();

    let before = chrono::Utc::now();
    let out = isolated_ab_cmd(&root, "user")
        .env("PATH", &path)
        .arg("director")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(fs::read_to_string(&marker).unwrap(), "codex\n");
    let row = board.get_runner_override("director").unwrap().unwrap();
    let activated = ts(row.activated_at.as_deref().expect("activated"));
    assert!(activated >= before - chrono::Duration::seconds(1));
    assert_eq!(
        ts(row.expires_at.as_deref().unwrap()) - activated,
        chrono::Duration::seconds(60)
    );
    assert_eq!(
        board.runner_override_rev("director").unwrap(),
        1,
        "activation never bumps"
    );

    // Interactive failure on the configured runner never writes a failover row.
    board
        .conn()
        .execute("DELETE FROM runner_overrides", [])
        .unwrap();
    let out = isolated_ab_cmd(&root, "user")
        .env("PATH", &path)
        .arg("director")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(3));
    assert_eq!(fs::read_to_string(&marker).unwrap(), "codex\nclaude\n");
    assert!(board.get_runner_override("director").unwrap().is_none());
    assert!(board.director_fallback_hold().unwrap().is_none());
    assert!(general_system_notices(&board).is_empty());
    assert!(director_turns(&board).is_empty());
}

// --- Lead-failure escalation ------------------------------------------------------------------

fn lead_failure_case(
    lead_runner: &str,
    runtime_override: Option<&str>,
) -> (TempDir, Board, String) {
    let mut cfg = format!("{BASE_CONFIG}[roles.lead]\nrunner = '{lead_runner}'\n");
    if let Some(r) = runtime_override {
        cfg = cfg.replace("turn_timeout_seconds = 30", r);
    }
    let tmp = init_temp_repo("main-v2");
    let root = tmp.path().to_path_buf();
    write_config(&root, &cfg);
    let director = support::service_for_repo(root.clone(), "director".into(), None).unwrap();
    director.init(false).unwrap();
    let t = director
        .ticket_create("Lead", "Spec", "ready", None)
        .unwrap();
    director.build_start(&t.id, Some("lfail"), None).unwrap();
    let mut sup = Supervisor::new(root.clone(), Config::load(&root).unwrap());
    let board = open_board(&root);
    tick_until(
        &mut sup,
        &root,
        |b| {
            b.read_messages(Some("escalations"), None, None, 10)
                .unwrap()
                .iter()
                .any(|m| m.body.contains("Lead turn failed"))
        },
        "lead escalation",
    );
    wait_until_idle(&mut sup, 40);
    let lead_turn = turn_rows(&board)
        .into_iter()
        .find(|r| r.0 == "lead:lfail")
        .unwrap();
    let _ = lead_turn;
    let turn_id: String = board
        .conn()
        .query_row(
            "SELECT id FROM turn_runs WHERE actor = 'lead:lfail' ORDER BY rowid LIMIT 1",
            [],
            |r| r.get(0),
        )
        .unwrap();
    (tmp, board, turn_id)
}

fn escalations(board: &Board) -> Vec<String> {
    board
        .read_messages(Some("escalations"), None, None, 100)
        .unwrap()
        .into_iter()
        .map(|m| m.body)
        .collect()
}

#[test]
fn lead_nonzero_exit_escalates_once_to_director_without_mention_wakes() {
    let (_tmp, board, turn_id) = lead_failure_case(
        "sh:cat >/dev/null; echo \"Resets in 33m @lead:lfail @coder\" >&2; exit 7",
        None,
    );
    let esc = escalations(&board);
    assert_eq!(esc.len(), 1, "{esc:?}");
    let body = &esc[0];
    for needle in [
        "@director",
        "`lfail`",
        turn_id.as_str(),
        "exit 7",
        "Resets in 33m",
    ] {
        assert!(body.contains(needle), "missing {needle}: {body}");
    }
    assert_eq!(
        wakes(&board, "director"),
        vec![("lead_turn_failed".to_string(), "pending".to_string())]
    );
    let lead_wakes = wakes(&board, "lead:lfail");
    assert!(
        lead_wakes.iter().all(|(_, s)| s == "done"),
        "failed turn's wakes complete; stderr mentions never wake: {lead_wakes:?}"
    );
    assert!(board.get_active_lease("turn:lead:lfail").unwrap().is_none());
    let msg = board
        .read_messages(Some("escalations"), None, None, 10)
        .unwrap()
        .remove(0);
    assert!(msg.mentions.is_empty(), "{:?}", msg.mentions);
}

#[test]
fn lead_failure_snippet_is_bounded_tail_ending_with_last_line() {
    let (_tmp, board, _) = lead_failure_case(
        "sh:cat >/dev/null; i=0; while [ $i -lt 2500 ]; do echo \"noise line $i padding padding padding\" >&2; i=$((i+1)); done; echo LAST_LINE_MARK >&2; exit 2",
        None,
    );
    let body = &escalations(&board)[0];
    assert!(body.len() <= 4096 + 600, "body len {}", body.len());
    let fence_start = body.find("```").expect("fenced snippet");
    let snippet = &body[fence_start..];
    assert!(snippet.len() <= 4096 + 16, "snippet len {}", snippet.len());
    let inner = snippet.trim_end().trim_end_matches('`').trim_end();
    assert!(inner.ends_with("LAST_LINE_MARK"), "{inner}");
    assert!(!snippet.contains("noise line 0 "), "tail, not head");
}

#[test]
fn lead_timeout_and_launch_error_escalate_with_status() {
    let (_tmp, board, _) = lead_failure_case(
        "sh:cat >/dev/null; sleep 30",
        Some("turn_timeout_seconds = 1"),
    );
    let body = &escalations(&board)[0];
    assert!(body.contains("timed out after 1s"), "{body}");

    let (_tmp, board, _) = lead_failure_case("cmd:/nonexistent/autobuild-missing-lead-xyz", None);
    let body = &escalations(&board)[0];
    assert!(body.contains("launch error"), "{body}");
}

#[test]
fn successful_lead_turn_never_escalates() {
    let tmp = init_temp_repo("main-v2");
    let root = tmp.path().to_path_buf();
    write_config(&root, BASE_CONFIG);
    let director = support::service_for_repo(root.clone(), "director".into(), None).unwrap();
    director.init(false).unwrap();
    let t = director.ticket_create("Ok", "Spec", "ready", None).unwrap();
    director.build_start(&t.id, Some("lok"), None).unwrap();
    let mut sup = Supervisor::new(root.clone(), Config::load(&root).unwrap());
    wait_until_idle(&mut sup, 60);
    let board = open_board(&root);
    assert!(
        turn_rows(&board)
            .iter()
            .any(|r| r.0 == "lead:lok" && r.4 == Some(0))
    );
    assert!(
        escalations(&board)
            .iter()
            .all(|b| !b.contains("Lead turn failed"))
    );
    assert!(
        wakes(&board, "director")
            .iter()
            .all(|(r, _)| r != "lead_turn_failed")
    );
}

// --- Shutdown teardown -------------------------------------------------------------------------

#[cfg(unix)]
fn pid_terminated(pid: u32) -> bool {
    #[cfg(target_os = "linux")]
    {
        match fs::read_to_string(format!("/proc/{pid}/stat")) {
            Err(_) => true,
            Ok(stat) => stat
                .rsplit_once(')')
                .is_some_and(|(_, rest)| rest.trim_start().starts_with('Z')),
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let out = Command::new("ps")
            .args(["-o", "stat=", "-p", &pid.to_string()])
            .output()
            .unwrap();
        let s = String::from_utf8_lossy(&out.stdout);
        s.trim().is_empty() || s.trim().starts_with('Z')
    }
}

#[cfg(unix)]
#[test]
fn run_until_shutdown_terminates_live_turn_groups_and_empties_registry() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    let side = TempDir::new().unwrap();
    let pid_file = side.path().join("pid");
    let tmp = init_temp_repo("main-v2");
    let root = tmp.path().to_path_buf();
    write_config(
        &root,
        &format!(
            "{BASE_CONFIG}[roles.lead]\nrunner = 'sh:cat >/dev/null; sleep 60 & echo $! > {p}.tmp && mv {p}.tmp {p}; wait'\n",
            p = pid_file.display()
        ),
    );
    let director = support::service_for_repo(root.clone(), "director".into(), None).unwrap();
    director.init(false).unwrap();
    let t = director.ticket_create("Sd", "Spec", "ready", None).unwrap();
    director.build_start(&t.id, Some("sd"), None).unwrap();

    let mut sup = Supervisor::new(root.clone(), Config::load(&root).unwrap());
    let registry = sup.process_registry();
    let shutdown = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&shutdown);
    let handle = thread::spawn(move || {
        sup.run_until_shutdown(flag).unwrap();
        sup.active_count()
    });
    wait_until(
        Duration::from_secs(30),
        || fs::read_to_string(&pid_file).is_ok_and(|s| s.trim().parse::<u32>().is_ok()),
        "descendant pid file",
    );
    let pid: u32 = fs::read_to_string(&pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert_eq!(registry.len(), 1);
    let start = Instant::now();
    shutdown.store(true, Ordering::SeqCst);
    let remaining = handle.join().unwrap();
    assert!(start.elapsed() < Duration::from_secs(20));
    assert_eq!(
        remaining, 0,
        "workers finished before run_until_shutdown returned"
    );
    assert!(registry.is_empty());
    assert!(registry.is_closing());
    wait_until(
        Duration::from_secs(10),
        || pid_terminated(pid),
        "descendant terminated",
    );
}

/// `/proc/<pid>/stat` start time (field 22), parsed after the `)` that closes `comm`.
#[cfg(target_os = "linux")]
fn proc_starttime(pid: u32) -> Option<u64> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    stat.rsplit_once(')')?
        .1
        .split_whitespace()
        .nth(19)?
        .parse()
        .ok()
}

/// Kills an escaped (`setsid`) test process on drop, so a failing assertion never leaks it.
/// On Linux it signals only if the PID still has the start time captured while the process was
/// known alive. This is best-effort, because a check-then-kill race remains, but the holder is
/// a long `sleep` that the test asserts is alive.
#[cfg(unix)]
struct KillOnDrop(Option<(u32, Option<u64>)>);

#[cfg(unix)]
impl Drop for KillOnDrop {
    fn drop(&mut self) {
        let Some((pid, _starttime)) = self.0 else {
            return;
        };
        #[cfg(target_os = "linux")]
        if proc_starttime(pid) != _starttime {
            return;
        }
        let _ = Command::new("kill").args(["-9", &pid.to_string()]).status();
    }
}

#[cfg(unix)]
#[test]
fn run_until_shutdown_cuts_pipe_drain_held_by_escaped_descendant() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    let side = TempDir::new().unwrap();
    let pid_file = side.path().join("pid");
    let go = side.path().join("go");
    let late_done = side.path().join("late_done");
    let tmp = init_temp_repo("main-v2");
    let root = tmp.path().to_path_buf();
    // The leader backgrounds a `setsid` descendant that escapes the turn's process group (so no
    // group signal reaches it) while inheriting stdout. It prints LATE_OUTPUT only after the test
    // creates `go` (after shutdown returned), then keeps the pipe open. The turn deadline (600 s)
    // is far beyond the shutdown grace, so only a shutdown-aware drain can finish the worker.
    let config = BASE_CONFIG.replace("turn_timeout_seconds = 30", "turn_timeout_seconds = 600");
    write_config(
        &root,
        &format!(
            "{config}[roles.lead]\nrunner = 'sh:cat >/dev/null; echo EARLY_OUTPUT; setsid sh -c \"echo \\$\\$ > {p}.tmp && mv {p}.tmp {p}; while [ ! -f {go} ]; do sleep 0.05; done; echo LATE_OUTPUT; touch {late}; exec sleep 60\" & wait'\n",
            p = pid_file.display(),
            go = go.display(),
            late = late_done.display(),
        ),
    );
    let director = support::service_for_repo(root.clone(), "director".into(), None).unwrap();
    director.init(false).unwrap();
    let t = director
        .ticket_create("Esc", "Spec", "ready", None)
        .unwrap();
    director.build_start(&t.id, Some("esc"), None).unwrap();

    let mut sup = Supervisor::new(root.clone(), Config::load(&root).unwrap());
    let registry = sup.process_registry();
    let shutdown = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&shutdown);
    let handle = thread::spawn(move || {
        sup.run_until_shutdown(flag).unwrap();
        sup.active_count()
    });
    let mut escaped = KillOnDrop(None);
    wait_until(
        Duration::from_secs(30),
        || fs::read_to_string(&pid_file).is_ok_and(|s| s.trim().parse::<u32>().is_ok()),
        "escaped descendant pid file",
    );
    let pid: u32 = fs::read_to_string(&pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    #[cfg(target_os = "linux")]
    let starttime = proc_starttime(pid);
    #[cfg(not(target_os = "linux"))]
    let starttime = None;
    escaped.0 = Some((pid, starttime));
    assert_eq!(registry.len(), 1);

    let start = Instant::now();
    shutdown.store(true, Ordering::SeqCst);
    let remaining = handle.join().unwrap();
    let elapsed = start.elapsed();
    // Leader exits on SIGTERM at once; the worker finishes within the shutdown drain grace plus
    // the post-kill reader grace — never at the 600 s turn deadline.
    assert!(
        elapsed < Duration::from_secs(5) + autobuild::runner::SHUTDOWN_WORKER_GRACE,
        "shutdown took {elapsed:?}"
    );
    assert_eq!(remaining, 0, "zero workers when run_until_shutdown returns");
    assert!(registry.is_empty(), "registry len {}", registry.len());
    assert!(registry.is_closing());
    assert!(
        !pid_terminated(pid),
        "the escaped holder survives group signals (that is the scenario under test)"
    );

    // The turn was finalized with a footer marking the shutdown-cut drain.
    let board = open_board(&root);
    let run = board
        .list_turn_runs(None, 50)
        .unwrap()
        .into_iter()
        .find(|t| t.actor == "lead:esc")
        .expect("lead turn recorded");
    assert!(run.ended_at.is_some(), "turn finalized: {run:?}");
    let transcript_path = root
        .join(".autobuild/artifacts")
        .join(run.transcript_path.as_deref().unwrap());
    let before = fs::read(&transcript_path).unwrap();
    let text = String::from_utf8_lossy(&before);
    assert!(text.contains("out| EARLY_OUTPUT"), "{text}");
    assert!(
        text.contains("pipe_drain_timeout=true shutdown=true"),
        "{text}"
    );
    assert!(!text.contains("timed_out=true"), "{text}");

    // Output the escaped holder writes after finalization never reaches the transcript.
    fs::write(&go, "").unwrap();
    wait_until(
        Duration::from_secs(10),
        || late_done.exists(),
        "escaped holder wrote its late output",
    );
    thread::sleep(Duration::from_millis(300));
    let after = fs::read(&transcript_path).unwrap();
    assert_eq!(before, after, "transcript is immutable after its footer");
    assert!(!String::from_utf8_lossy(&after).contains("out| LATE_OUTPUT"));

    drop(escaped);
    wait_until(
        Duration::from_secs(10),
        || pid_terminated(pid),
        "escaped holder killed in cleanup",
    );
}

// --- Plan v3 6c additions: 7 (failing variant), 9b, 10 (GaveUp restart), 12 ---------------------

#[test]
fn fallback_failing_after_its_row_expired_mid_turn_gives_up_without_recreating_it() {
    let (_tmp, root, user) = setup_repo(&reactive_config(
        PRIMARY_FAIL,
        Some("sh:cat >/dev/null; sleep 3; echo FB_DOWN >&2; exit 4"),
        "fallback_cooldown_seconds = 1",
    ));
    user.msg_post("general", "seven", None, &[]).unwrap();
    let mut sup = Supervisor::new(root.clone(), Config::load(&root).unwrap());
    let board = open_board(&root);
    let mut snap = None;
    tick_until(
        &mut sup,
        &root,
        |b| {
            // Capture hold + timers together the moment give-up is observed (the 1 s hold
            // expires soon after).
            if let Some(hold) = b.director_fallback_hold().unwrap() {
                snap = Some((hold, pending_director_timers(b)));
                true
            } else {
                false
            }
        },
        "give-up after the fallback outlived its TTL",
    );
    let (hold, timers) = snap.unwrap();
    let turns = director_turns(&board);
    assert_eq!(turns.len(), 2, "no primary turn while the fallback ran");
    assert_eq!(turns[1].override_scope.as_deref(), Some("director"));
    assert_eq!(turns[1].exit_code, Some(4));
    assert!(
        board.get_runner_override("director").unwrap().is_none(),
        "pruned mid-turn and not recreated by give-up"
    );
    let notices = general_system_notices(&board);
    assert_eq!(
        notices
            .iter()
            .filter(|n| n.starts_with("Runner override expired"))
            .count(),
        1,
        "{notices:?}"
    );
    let down = notices
        .iter()
        .find(|n| n.starts_with("Director is down"))
        .expect("give-up notice");
    assert!(
        down.contains("PRIMARY_DOWN") && down.contains("FB_DOWN"),
        "provenance survives pruning: {down}"
    );
    assert_eq!(timers.len(), 1);
    assert_eq!(timers[0].fire_at, hold.expires_at);
}

#[test]
fn human_clear_during_fallback_turn_supersedes_give_up_and_primary_runs_next() {
    let side = TempDir::new().unwrap();
    let ok = side.path().join("ok");
    let started = side.path().join("fb-started");
    let gate = side.path().join("gate");
    let primary = format!(
        "sh:cat >/dev/null; if [ -f {} ]; then exit 0; fi; echo PRIMARY_DOWN >&2; exit 3",
        ok.display()
    );
    let fallback = format!(
        "sh:cat >/dev/null; touch {}; while [ ! -f {} ]; do sleep 0.05; done; echo FB_DOWN >&2; exit 4",
        started.display(),
        gate.display()
    );
    let (_tmp, root, user) = setup_repo(&reactive_config(
        &primary,
        Some(&fallback),
        "fallback_cooldown_seconds = 3600",
    ));
    user.msg_post("general", "nine-b", None, &[]).unwrap();
    let mut sup = Supervisor::new(root.clone(), Config::load(&root).unwrap());
    let board = open_board(&root);
    let start = Instant::now();
    while !started.exists() {
        assert!(
            start.elapsed() < Duration::from_secs(60),
            "fallback never started"
        );
        sup.tick_once().unwrap();
        thread::sleep(Duration::from_millis(50));
    }
    let cleared = user.runner_clear(Some("director"), false, None).unwrap();
    assert!(!cleared.hold_lifted);
    fs::write(&ok, "").unwrap();
    fs::write(&gate, "").unwrap();
    tick_until(
        &mut sup,
        &root,
        |b| director_turns(b).len() == 3 && director_turns(b)[2].ended_at.is_some(),
        "retry on the primary after supersession",
    );
    let turns = director_turns(&board);
    assert_eq!(turns[1].exit_code, Some(4));
    assert_eq!(turns[2].runner, primary);
    assert_eq!(turns[2].override_scope, None);
    assert_eq!(turns[2].exit_code, Some(0));
    assert!(board.get_runner_override("director").unwrap().is_none());
    assert!(board.director_fallback_hold().unwrap().is_none());
    assert!(pending_director_timers(&board).is_empty());
    let notices = general_system_notices(&board);
    assert!(
        notices
            .iter()
            .any(|n| n.contains("changed during the turn")),
        "{notices:?}"
    );
    assert!(!notices.iter().any(|n| n.starts_with("Director is down")));
    assert!(wakes(&board, "director").iter().all(|(_, s)| s == "done"));
}

#[test]
fn committed_give_up_survives_restart_and_keeps_wakes_pending_until_retry_at() {
    let (_tmp, root, user) = setup_repo(&reactive_config(
        PRIMARY_FAIL,
        Some("sh:cat >/dev/null; exit 5"),
        "fallback_cooldown_seconds = 3600",
    ));
    user.msg_post("general", "first", None, &[]).unwrap();
    let mut sup = Supervisor::new(root.clone(), Config::load(&root).unwrap());
    tick_until(
        &mut sup,
        &root,
        |b| b.director_fallback_hold().unwrap().is_some(),
        "give-up hold",
    );
    drop(sup);
    let mut sup = Supervisor::new(root.clone(), Config::load(&root).unwrap());
    user.msg_post("general", "after restart", None, &[])
        .unwrap();
    wait_until_idle(&mut sup, 40);
    let board = open_board(&root);
    assert_eq!(director_turns(&board).len(), 2, "no retry before retry_at");
    assert!(board.director_fallback_hold().unwrap().is_some());
    assert_eq!(pending_director_timers(&board).len(), 1);
    assert_eq!(
        wakes(&board, "director").last().unwrap(),
        &("user_message".to_string(), "pending".to_string())
    );
}

/// Board-state fingerprint for the no-classification test: everything except IDs/timestamps.
fn failover_fingerprint(board: &Board) -> String {
    let row = board.get_runner_override("director").unwrap();
    let row = row.map(|r| {
        (
            r.scope,
            r.runner,
            r.model,
            r.args,
            r.set_by,
            r.pending_ttl_seconds,
            r.activated_at.is_some(),
            r.expires_at.is_some(),
        )
    });
    let turns: Vec<_> = director_turns(board)
        .into_iter()
        .map(|t| (t.runner, t.override_scope, t.exit_code))
        .collect();
    format!(
        "{row:?} {turns:?} {:?} notices={} hold={} timers={}",
        wakes(board, "director"),
        general_system_notices(board).len(),
        board.director_fallback_hold().unwrap().is_some(),
        pending_director_timers(board).len()
    )
}

#[test]
fn failure_handling_never_classifies_error_text() {
    let mut prints = Vec::new();
    for text in [
        "429 quota exceeded. Resets in 33m",
        "segfault (core dumped)",
    ] {
        let (_tmp, root, user) = setup_repo(&reactive_config(
            &format!("sh:cat >/dev/null; echo \"{text}\" >&2; exit 3"),
            Some("sh:cat >/dev/null"),
            "fallback_cooldown_seconds = 900",
        ));
        user.msg_post("general", "classify me", None, &[]).unwrap();
        let mut sup = Supervisor::new(root.clone(), Config::load(&root).unwrap());
        tick_until(
            &mut sup,
            &root,
            |b| director_turns(b).len() == 2 && director_turns(b)[1].ended_at.is_some(),
            text,
        );
        let board = open_board(&root);
        let fp = failover_fingerprint(&board);
        prints.push(fp.replace(text, "<TEXT>"));
        assert!(general_system_notices(&board)[0].contains(text));
    }
    assert_eq!(prints[0], prints[1]);

    let mut lead_prints = Vec::new();
    for text in [
        "429 quota exceeded. Resets in 33m",
        "segfault (core dumped)",
    ] {
        let (_tmp, board, _) = lead_failure_case(
            &format!("sh:cat >/dev/null; echo \"{text}\" >&2; exit 3"),
            None,
        );
        let esc = escalations(&board);
        assert_eq!(esc.len(), 1);
        assert!(esc[0].contains(text));
        lead_prints.push((esc.len(), wakes(&board, "director")));
    }
    assert_eq!(lead_prints[0], lead_prints[1]);
}

#[test]
fn status_surfaces_active_overrides_pending_rows_and_fallback_hold() {
    let (_tmp, root, user) = setup_repo(BASE_CONFIG);
    let out = ab(&root, "user", &["status"]);
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("Runner overrides (0):\n  (none)"), "{text}");
    let js = ab_json(&root, "user", &["status"]);
    assert_eq!(js["runner_overrides"], serde_json::json!([]));
    assert!(js["director_fallback_hold"].is_null());

    user.runner_override("coder", "codex", None, &[], "1h", Some("quota"))
        .unwrap();
    let board = open_board(&root);
    board
        .conn()
        .execute_batch(
            "INSERT INTO runner_overrides (scope, runner, set_by, reason, created_at,
                                           source_turn_id, activated_at, pending_ttl_seconds)
             VALUES ('director', 'codex', 'system', 'auto-failover', '2026-01-01T00:00:00Z',
                     'trn_p', NULL, 1800);
             INSERT INTO leases (resource, holder, expires_at, acquired_at)
             VALUES ('director:fallback-hold', 'timer:tmr_s', '2099-01-01T00:00:00+00:00',
                     '2026-01-01T00:00:00Z');",
        )
        .unwrap();
    let out = ab(&root, "user", &["status"]);
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("Runner overrides (2):"), "{text}");
    assert!(
        text.contains(
            "- director → codex (system, pending — cooldown 30m starts at first fallback launch) — auto-failover"
        ),
        "{text}"
    );
    assert!(
        text.contains("- coder → codex by user, expires in"),
        "{text}"
    );
    assert!(
        text.contains("Director fallback hold until 2099-01-01T00:00:00+00:00 (timer tmr_s)"),
        "{text}"
    );
    let js = ab_json(&root, "user", &["status"]);
    let rows = js["runner_overrides"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    let dir = rows.iter().find(|r| r["scope"] == "director").unwrap();
    assert!(dir["activated_at"].is_null());
    assert_eq!(dir["pending_ttl_seconds"], 1800);
    assert_eq!(js["director_fallback_hold"]["timer_id"], "tmr_s");
}

// --- G1/G2: supervisor shutdown interrupts, it does not fail ---------------------------------

/// Runs `run_until_shutdown` with the flag already set: the loop is skipped and only the
/// teardown (begin_shutdown, SIGTERM, SIGKILL stragglers, wait for workers) executes.
fn shutdown_now(sup: &mut Supervisor) {
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;
    sup.run_until_shutdown(Arc::new(AtomicBool::new(true)))
        .unwrap();
    assert_eq!(
        sup.active_count(),
        0,
        "workers recorded before shutdown returned"
    );
    assert!(sup.process_registry().is_empty());
}

/// Ticks (without waiting for idleness) until `path` exists, i.e. the turn is in flight.
fn tick_until_file(sup: &mut Supervisor, path: &Path, what: &str) {
    let start = Instant::now();
    while !path.exists() {
        assert!(
            start.elapsed() < Duration::from_secs(60),
            "timed out waiting for: {what}"
        );
        sup.tick_once().unwrap();
        thread::sleep(Duration::from_millis(50));
    }
}

fn open_turn_runs(board: &Board) -> i64 {
    board
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM turn_runs WHERE ended_at IS NULL",
            [],
            |r| r.get(0),
        )
        .unwrap()
}

fn all_pending(w: &[(String, String)]) -> bool {
    !w.is_empty() && w.iter().all(|(_, status)| status == "pending")
}

#[cfg(unix)]
#[test]
fn shutdown_during_director_primary_turn_requeues_without_failover() {
    let side = TempDir::new().unwrap();
    let started = side.path().join("started");
    let release = side.path().join("release");
    let fb_ran = side.path().join("fb_ran");
    let (_tmp, root, user) = setup_repo(&reactive_config(
        &format!(
            "sh:cat >/dev/null; touch {s}; [ -f {r} ] && exit 0; sleep 300",
            s = started.display(),
            r = release.display()
        ),
        Some(&format!("sh:cat >/dev/null; touch {}", fb_ran.display())),
        "fallback_after_seconds = 120",
    ));
    user.msg_post("general", "@director shutdown-primary", None, &[])
        .unwrap();
    let mut sup = Supervisor::new(root.clone(), Config::load(&root).unwrap());
    tick_until_file(&mut sup, &started, "primary turn in flight");
    shutdown_now(&mut sup);

    let board = open_board(&root);
    let turns = director_turns(&board);
    assert_eq!(turns.len(), 1, "{turns:?}");
    assert!(turns[0].ended_at.is_some(), "turn run closed");
    assert!(
        board.list_runner_overrides(true).unwrap().is_empty(),
        "no FailedOver pending row"
    );
    assert!(board.director_fallback_hold().unwrap().is_none());
    assert!(pending_director_timers(&board).is_empty());
    assert!(
        general_system_notices(&board).is_empty(),
        "no notice: {:?}",
        general_system_notices(&board)
    );
    assert!(all_pending(&wakes(&board, "director")), "wakes requeued");
    assert!(board.get_active_lease("turn:director").unwrap().is_none());
    assert_eq!(board.get_cursor("director", "general").unwrap(), 0);
    assert!(!fb_ran.exists());

    // The next `ab up` replays the same input on the primary.
    fs::write(&release, "").unwrap();
    let mut sup = Supervisor::new(root.clone(), Config::load(&root).unwrap());
    tick_until(
        &mut sup,
        &root,
        |b| director_turns(b).len() == 2 && director_turns(b)[1].ended_at.is_some(),
        "primary retry after restart",
    );
    let turns = director_turns(&board);
    assert_eq!(turns[1].override_scope, None);
    assert_eq!(turns[1].exit_code, Some(0));
    assert!(!fb_ran.exists());
    assert!(
        wakes(&board, "director")
            .iter()
            .all(|(_, status)| status != "pending")
    );
}

#[cfg(unix)]
#[test]
fn shutdown_during_director_fallback_turn_requeues_without_giving_up() {
    let side = TempDir::new().unwrap();
    let fb_started = side.path().join("fb_started");
    let (_tmp, root, user) = setup_repo(&reactive_config(
        PRIMARY_FAIL,
        Some(&format!(
            "sh:cat >/dev/null; touch {}; sleep 300",
            fb_started.display()
        )),
        "fallback_cooldown_seconds = 900",
    ));
    user.msg_post("general", "@director shutdown-fallback", None, &[])
        .unwrap();
    let mut sup = Supervisor::new(root.clone(), Config::load(&root).unwrap());
    tick_until_file(&mut sup, &fb_started, "fallback turn in flight");
    let board = open_board(&root);
    let notices_before = general_system_notices(&board);
    let overrides_before = format!("{:?}", board.list_runner_overrides(true).unwrap());
    assert_eq!(board.list_runner_overrides(true).unwrap().len(), 1);
    shutdown_now(&mut sup);

    let turns = director_turns(&board);
    assert_eq!(turns.len(), 2, "{turns:?}");
    assert_eq!(turns[1].override_scope.as_deref(), Some("director"));
    assert!(turns[1].ended_at.is_some(), "fallback turn run closed");
    assert_eq!(
        general_system_notices(&board),
        notices_before,
        "no 'Director is down' notice"
    );
    assert!(board.director_fallback_hold().unwrap().is_none(), "no hold");
    assert!(pending_director_timers(&board).is_empty(), "no timer");
    assert_eq!(
        format!("{:?}", board.list_runner_overrides(true).unwrap()),
        overrides_before,
        "system fallback row untouched"
    );
    assert!(all_pending(&wakes(&board, "director")), "wakes requeued");
    assert!(board.get_active_lease("turn:director").unwrap().is_none());
    assert_eq!(open_turn_runs(&board), 0);
}

#[cfg(unix)]
#[test]
fn shutdown_during_lead_turn_requeues_without_escalation() {
    let side = TempDir::new().unwrap();
    let started = side.path().join("started");
    let tmp = init_temp_repo("main-v2");
    let root = tmp.path().to_path_buf();
    write_config(
        &root,
        &format!(
            "{BASE_CONFIG}[roles.lead]\nrunner = 'sh:cat >/dev/null; touch {}; sleep 300'\n",
            started.display()
        ),
    );
    let director = support::service_for_repo(root.clone(), "director".into(), None).unwrap();
    director.init(false).unwrap();
    let t = director.ticket_create("Sl", "Spec", "ready", None).unwrap();
    director.build_start(&t.id, Some("sl"), None).unwrap();
    let mut sup = Supervisor::new(root.clone(), Config::load(&root).unwrap());
    tick_until_file(&mut sup, &started, "lead turn in flight");
    shutdown_now(&mut sup);

    let board = open_board(&root);
    assert!(escalations(&board).is_empty(), "{:?}", escalations(&board));
    assert!(
        !wakes(&board, "director")
            .iter()
            .any(|(reason, _)| reason == "lead_turn_failed")
    );
    assert!(all_pending(&wakes(&board, "lead:sl")), "lead wake requeued");
    assert!(board.get_active_lease("turn:lead:sl").unwrap().is_none());
    assert_eq!(open_turn_runs(&board), 0);
}

// --- #797: shutdown attribution on runner errors is typed, not inferred ---------------------

fn turn_count(board: &Board, actor: &str) -> i64 {
    board
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM turn_runs WHERE actor = ?1",
            [actor],
            |r| r.get(0),
        )
        .unwrap()
}

/// Begins registry shutdown (without the teardown loop), ticks until exactly one `actor` turn
/// has launched, then waits for its worker to record the outcome. No further ticks run, so a
/// requeued wake is never re-dispatched.
fn launch_one_turn_while_closing(sup: &mut Supervisor, root: &Path, actor: &str) {
    sup.process_registry().begin_shutdown();
    let board = open_board(root);
    let start = Instant::now();
    while turn_count(&board, actor) == 0 {
        assert!(
            start.elapsed() < Duration::from_secs(60),
            "`{actor}` turn never launched"
        );
        sup.tick_once().unwrap();
        thread::sleep(Duration::from_millis(20));
    }
    wait_workers_done(sup);
    assert_eq!(turn_count(&board, actor), 1);
    assert_eq!(open_turn_runs(&board), 0, "turn run closed");
    assert!(sup.process_registry().is_empty());
}

fn lead_repo(lead_runner: &str, slug: &str) -> (TempDir, std::path::PathBuf) {
    let tmp = init_temp_repo("main-v2");
    let root = tmp.path().to_path_buf();
    write_config(
        &root,
        &format!("{BASE_CONFIG}[roles.lead]\nrunner = '{lead_runner}'\n"),
    );
    let director = support::service_for_repo(root.clone(), "director".into(), None).unwrap();
    director.init(false).unwrap();
    let t = director.ticket_create("Sd", "Spec", "ready", None).unwrap();
    director.build_start(&t.id, Some(slug), None).unwrap();
    (tmp, root)
}

/// #797 (a): an ordinary launch error is a real failure even when it returns while the registry
/// is closing. The supervisor must not reclassify it from the registry's state: the Director
/// primary still fails over and the Lead still escalates (no silent requeue).
#[cfg(unix)]
#[test]
fn launch_error_returned_while_registry_closing_still_fails_over_and_escalates() {
    // Director primary: FailedOver to the configured fallback.
    let side = TempDir::new().unwrap();
    let fb_ran = side.path().join("fb_ran");
    let (_tmp, root, user) = setup_repo(&reactive_config(
        "cmd:/nonexistent/autobuild-missing-director-797",
        Some(&format!("sh:cat >/dev/null; touch {}", fb_ran.display())),
        "fallback_cooldown_seconds = 900",
    ));
    user.msg_post("general", "@director launch-error-797", None, &[])
        .unwrap();
    let mut sup = Supervisor::new(root.clone(), Config::load(&root).unwrap());
    launch_one_turn_while_closing(&mut sup, &root, "director");
    let board = open_board(&root);
    let turns = director_turns(&board);
    assert_eq!(turns[0].exit_code, Some(-1), "{turns:?}");
    let rows = board.list_runner_overrides(true).unwrap();
    assert_eq!(rows.len(), 1, "FailedOver pending row written: {rows:?}");
    assert_eq!(rows[0].scope, "director");
    assert!(
        rows[0].activated_at.is_none(),
        "pending until fallback launch"
    );
    let notices = general_system_notices(&board);
    assert!(
        notices
            .iter()
            .any(|n| n.contains("Director failing over to")),
        "{notices:?}"
    );
    assert!(!fb_ran.exists(), "no further dispatch after shutdown");

    // Lead: escalated to the Director; its wakes are consumed, not silently requeued.
    let (_tmp, root) = lead_repo("cmd:/nonexistent/autobuild-missing-lead-797", "sdle");
    let mut sup = Supervisor::new(root.clone(), Config::load(&root).unwrap());
    launch_one_turn_while_closing(&mut sup, &root, "lead:sdle");
    let board = open_board(&root);
    let esc = escalations(&board);
    assert_eq!(esc.len(), 1, "{esc:?}");
    assert!(esc[0].contains("launch error"), "{}", esc[0]);
    assert!(
        wakes(&board, "director")
            .iter()
            .any(|(reason, _)| reason == "lead_turn_failed")
    );
    assert!(
        wakes(&board, "lead:sdle")
            .iter()
            .all(|(_, status)| status == "done"),
        "{:?}",
        wakes(&board, "lead:sdle")
    );
    assert!(board.get_active_lease("turn:lead:sdle").unwrap().is_none());
}

/// #797 (b): a launch the closing registry refuses is explicitly marked as a shutdown
/// interruption and requeued via `turn_interrupted_by_shutdown`, for Director and Lead alike.
#[cfg(unix)]
#[test]
fn launch_refused_by_closing_registry_requeues_as_shutdown_interruption() {
    let side = TempDir::new().unwrap();
    let ran = side.path().join("ran");
    let fb_ran = side.path().join("fb_ran");
    let (_tmp, root, user) = setup_repo(&reactive_config(
        &format!("sh:cat >/dev/null; touch {}", ran.display()),
        Some(&format!("sh:cat >/dev/null; touch {}", fb_ran.display())),
        "fallback_cooldown_seconds = 900",
    ));
    user.msg_post("general", "@director refused-797", None, &[])
        .unwrap();
    let mut sup = Supervisor::new(root.clone(), Config::load(&root).unwrap());
    launch_one_turn_while_closing(&mut sup, &root, "director");
    let board = open_board(&root);
    assert!(
        board.list_runner_overrides(true).unwrap().is_empty(),
        "no FailedOver row"
    );
    assert!(board.director_fallback_hold().unwrap().is_none());
    assert!(pending_director_timers(&board).is_empty());
    assert!(
        general_system_notices(&board).is_empty(),
        "{:?}",
        general_system_notices(&board)
    );
    assert!(all_pending(&wakes(&board, "director")), "wakes requeued");
    assert!(board.get_active_lease("turn:director").unwrap().is_none());
    assert_eq!(board.get_cursor("director", "general").unwrap(), 0);
    assert!(
        !ran.exists() && !fb_ran.exists(),
        "refused launch never ran"
    );

    let lead_ran = side.path().join("lead_ran");
    let (_tmp, root) = lead_repo(
        &format!("sh:cat >/dev/null; touch {}", lead_ran.display()),
        "sdlr",
    );
    let mut sup = Supervisor::new(root.clone(), Config::load(&root).unwrap());
    launch_one_turn_while_closing(&mut sup, &root, "lead:sdlr");
    let board = open_board(&root);
    assert!(escalations(&board).is_empty(), "{:?}", escalations(&board));
    assert!(
        !wakes(&board, "director")
            .iter()
            .any(|(reason, _)| reason == "lead_turn_failed")
    );
    assert!(
        all_pending(&wakes(&board, "lead:sdlr")),
        "lead wake requeued"
    );
    assert!(board.get_active_lease("turn:lead:sdlr").unwrap().is_none());
    assert!(!lead_ran.exists(), "refused launch never ran");
}

/// G2: SIGTERM to a real `ab up --no-tui` takes the same teardown and G1 path as Ctrl-C.
#[cfg(unix)]
#[test]
fn sigterm_to_ab_up_tears_down_turn_groups_and_requeues_lead_turn() {
    struct KillChild(std::process::Child);
    impl Drop for KillChild {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    let side = TempDir::new().unwrap();
    let pid_file = side.path().join("pid");
    let tmp = init_temp_repo("main-v2");
    let root = tmp.path().to_path_buf();
    write_config(
        &root,
        &format!(
            "{BASE_CONFIG}[roles.lead]\nrunner = 'sh:cat >/dev/null; sleep 300 & echo $! > {p}.tmp && mv {p}.tmp {p}; wait'\n",
            p = pid_file.display()
        ),
    );
    let director = support::service_for_repo(root.clone(), "director".into(), None).unwrap();
    director.init(false).unwrap();
    let t = director.ticket_create("St", "Spec", "ready", None).unwrap();
    director.build_start(&t.id, Some("st"), None).unwrap();

    let mut up = KillChild(
        isolated_ab_cmd(&root, "user")
            .args(["up", "--no-tui"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn ab up"),
    );
    wait_until(
        Duration::from_secs(30),
        || fs::read_to_string(&pid_file).is_ok_and(|s| s.trim().parse::<u32>().is_ok()),
        "lead descendant pid file",
    );
    let pid: u32 = fs::read_to_string(&pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let st = Command::new("kill")
        .args(["-TERM", &up.0.id().to_string()])
        .status()
        .unwrap();
    assert!(st.success());
    let start = Instant::now();
    let status = loop {
        if let Some(s) = up.0.try_wait().unwrap() {
            break s;
        }
        assert!(
            start.elapsed() < Duration::from_secs(30),
            "ab up did not exit on SIGTERM"
        );
        thread::sleep(Duration::from_millis(50));
    };
    assert!(status.success(), "graceful exit on SIGTERM: {status:?}");
    wait_until(
        Duration::from_secs(10),
        || pid_terminated(pid),
        "turn-group descendant terminated (no orphan)",
    );

    let board = open_board(&root);
    assert_eq!(open_turn_runs(&board), 0, "no open turn_run");
    assert!(
        board.get_active_lease("turn:lead:st").unwrap().is_none(),
        "no stale turn lease"
    );
    assert!(escalations(&board).is_empty(), "{:?}", escalations(&board));
    assert!(all_pending(&wakes(&board, "lead:st")), "lead wake requeued");
}

fn shared_layout(root: &std::path::Path) -> autobuild::config::Layout {
    autobuild::config::Layout::new(root.to_path_buf(), autobuild::config::LayoutKind::Shared)
}

#[test]
fn custom_specialists_launch_and_reject_removed_sources_terminally() {
    for writer in [false, true] {
        let tmp = init_temp_repo("main-v2");
        let root = tmp.path().to_path_buf();
        write_config(
            &root,
            &format!(
                "{BASE_CONFIG}\n[roles.audit]\nkind='specialist'\nprompt='Audit'\nwrite_access={writer}\n"
            ),
        );
        let user = support::service_for_repo(root.clone(), "user".into(), None).unwrap();
        user.init(false).unwrap();
        let t = user
            .ticket_create("Custom audit", "Spec", "ready", None)
            .unwrap();
        let b = user.build_start(&t.id, Some("audit"), None).unwrap();
        let mut sup = Supervisor::new(root.clone(), Config::load(&root).unwrap());
        wait_until_idle(&mut sup, 60);
        let job = user
            .spawn_specialist("audit", "inspect", None, Some(&b.slug), false)
            .unwrap();
        assert_eq!(job.write_access, writer);
        assert!(
            user.spawn_specialist("audit", "duplicate", None, Some(&b.slug), false)
                .is_err()
        );
        user.runner_build_override(
            &b.slug,
            "audit",
            Some("sh:cat >/dev/null"),
            None,
            &[],
            None,
            None,
        )
        .unwrap();
        wait_until_idle(&mut sup, 60);
        let board = open_board(&root);
        let done = board.list_specialist_jobs(Some(&b.id), None).unwrap();
        assert_eq!(
            done.iter().find(|j| j.id == job.id).unwrap().status,
            "completed"
        );
        assert!(turn_rows(&board).iter().any(|r| r.0 == "audit:audit"));
        drop(board);
        let job = user
            .spawn_specialist("audit", "inspect again", None, Some(&b.slug), false)
            .unwrap();
        let terminal_wakes = |board: &Board| {
            wakes(board, "lead:audit")
                .iter()
                .filter(|(r, _)| r == "specialist_done")
                .count()
        };
        let before = terminal_wakes(&open_board(&root));
        sup.config.roles.get_mut("audit").unwrap().enabled = Some(false);
        wait_until_idle(&mut sup, 60);
        let done = open_board(&root)
            .list_specialist_jobs(Some(&b.id), None)
            .unwrap();
        assert_eq!(
            done.iter().find(|j| j.id == job.id).unwrap().status,
            "failed"
        );
        assert_eq!(terminal_wakes(&open_board(&root)), before + 1);
        sup.config.roles.get_mut("audit").unwrap().enabled = Some(true);
        let missing = user
            .spawn_specialist("audit", "missing source", None, Some(&b.slug), false)
            .unwrap();
        sup.config.roles.get_mut("audit").unwrap().prompt = Some(String::new());
        wait_until_idle(&mut sup, 60);
        assert_eq!(
            open_board(&root)
                .get_specialist_job(&missing.id)
                .unwrap()
                .unwrap()
                .status,
            "failed"
        );
        assert_eq!(terminal_wakes(&open_board(&root)), before + 2);
        fs::write(root.join("autobuild.toml"), BASE_CONFIG).unwrap();
        let removed = support::service_for_repo(root.clone(), "user".into(), None).unwrap();
        removed
            .runner_clear(Some("audit"), false, Some(&b.slug))
            .unwrap();
        assert!(
            removed
                .runner_clear(Some("bogus"), false, Some(&b.slug))
                .is_err()
        );
    }
}

#[cfg(unix)]
#[test]
fn custom_admission_survives_config_flips_and_interruption() {
    use autobuild::worktree_lock::WorktreeLock;
    for writer in [false, true] {
        for mode in ["queued", "continue", "fresh", "recovery"] {
            let tmp = init_temp_repo("main-v2");
            let root = tmp.path().to_path_buf();
            let config = |write| {
                format!(
                    "{BASE_CONFIG}\n[roles.audit]\nkind='specialist'\nprompt='Audit'\nwrite_access={write}\nrunner='sh:cat >/dev/null; sleep 1'\n"
                )
            };
            write_config(&root, &config(writer));
            let user = support::service_for_repo(root.clone(), "user".into(), None).unwrap();
            user.init(false).unwrap();
            let t = user
                .ticket_create("Admission", "Spec", "ready", None)
                .unwrap();
            let b = user.build_start(&t.id, Some("admission"), None).unwrap();
            let mut sup = Supervisor::new(root.clone(), Config::load(&root).unwrap());
            wait_until_idle(&mut sup, 60);
            let job = user
                .spawn_specialist("audit", "inspect", None, Some(&b.slug), false)
                .unwrap();
            let board = open_board(&root);
            let done_count = || {
                wakes(&board, "lead:admission")
                    .iter()
                    .filter(|(r, _)| r == "specialist_done")
                    .count()
            };
            let baseline = done_count();
            if mode != "queued" {
                if mode == "recovery" {
                    board.conn().execute("INSERT INTO turn_runs (id, actor, build_id, runner, started_at, ended_at, outcome, outcome_cause) VALUES ('interrupted-audit', 'audit:admission', ?1, 'sh:cat >/dev/null; sleep 1', datetime('now'), datetime('now'), 'interrupted', 'shutdown')", [&b.id]).unwrap();
                    board.conn().execute("UPDATE specialist_jobs SET status='running', turn_id='interrupted-audit' WHERE id=?1", [&job.id]).unwrap();
                } else {
                    board
                        .conn()
                        .execute(
                            "UPDATE specialist_jobs SET status='interrupted' WHERE id=?1",
                            [&job.id],
                        )
                        .unwrap();
                }
            }
            fs::write(root.join("autobuild.toml"), config(!writer)).unwrap();
            sup.config = Config::load(&root).unwrap();
            let updated = support::service_for_repo(root.clone(), "user".into(), None).unwrap();
            let expected_id = if mode == "continue" || mode == "fresh" {
                let next = updated
                    .spawn_specialist_with(
                        "audit",
                        None,
                        None,
                        Some(&b.slug),
                        false,
                        mode == "fresh",
                    )
                    .unwrap();
                assert_eq!(next.write_access, writer, "{mode}");
                assert_eq!(next.retry_of_job_id.as_deref(), Some(job.id.as_str()));
                Some(next.id)
            } else if mode == "queued" {
                Some(job.id.clone())
            } else {
                None
            };
            assert_eq!(done_count(), baseline, "interruption must not wake Lead");
            if mode == "recovery" {
                let mut repair = open_board(&root);
                let ctx = autobuild::supervisor::reconcile::resume_context_for(
                    &sup.config,
                    &sup.config.resolve_role("audit"),
                    std::path::Path::new(b.worktree_path.as_deref().unwrap()),
                );
                repair
                    .repair_job_for_ended_turn(&job.id, Some(ctx), None)
                    .unwrap();
                repair
                    .repair_job_for_ended_turn(&job.id, None, None)
                    .unwrap();
                assert_eq!(done_count(), baseline);
            }
            let lock = WorktreeLock::try_acquire(&root, &b.slug).unwrap().unwrap();
            sup.tick_once().unwrap();
            let active = board
                .list_specialist_jobs(Some(&b.id), None)
                .unwrap()
                .into_iter()
                .find(|j| {
                    expected_id.as_ref().map_or(
                        j.retry_of_job_id.as_deref() == Some(job.id.as_str()),
                        |id| &j.id == id,
                    )
                })
                .expect("admitted job or recovery successor");
            assert_eq!(active.write_access, writer, "{mode}");
            assert_eq!(
                active.status,
                if writer { "queued" } else { "running" },
                "flock admission: {mode}"
            );
            assert_eq!(done_count(), baseline);
            drop(lock);
            if writer {
                sup.tick_once().unwrap();
            }
            assert_eq!(
                board
                    .get_active_lease(&format!("worktree-write:{}", b.slug))
                    .unwrap()
                    .is_some(),
                writer,
                "lease: {mode}"
            );
            // flock excludes admission while held above; the live turn is serialized by
            // its Board write lease after the admission probe is released.
            wait_until_idle(&mut sup, 100);
            assert_eq!(
                board
                    .get_specialist_job(&active.id)
                    .unwrap()
                    .unwrap()
                    .status,
                "completed"
            );
            assert_eq!(
                done_count(),
                baseline + 1,
                "exactly one terminal wake: {mode}"
            );
            assert!(
                board
                    .get_active_lease(&format!("worktree-write:{}", b.slug))
                    .unwrap()
                    .is_none()
            );
            assert!(WorktreeLock::try_acquire(&root, &b.slug).unwrap().is_some());
        }
    }
}

#[test]
fn custom_writer_pr_boundary_and_spawn_override() {
    use autobuild::runner_overrides::PartialRunnerOverride;
    use autobuild::service::{PrLinkArg, SpawnOptions};
    let tmp = init_temp_repo("main-v2");
    let root = tmp.path().to_path_buf();
    write_config(
        &root,
        &format!(
            "{BASE_CONFIG}\n[roles.audit]\nkind='specialist'\nprompt='Audit'\nwrite_access=true\nallow=['spawn']\n"
        ),
    );
    let user = support::service_for_repo(root.clone(), "user".into(), None).unwrap();
    user.init(false).unwrap();
    for slug in ["own", "foreign"] {
        let t = user.ticket_create(slug, "Spec", "ready", None).unwrap();
        user.build_start(&t.id, Some(slug), None).unwrap();
    }
    let mut board = user.open_board().unwrap();
    let writer = support::running_writer(&mut board, "own", "audit");
    let audit = support::service_for_repo(root.clone(), "audit:own".into(), None).unwrap();
    audit
        .build_update_detailed(
            Some("own"),
            None,
            None,
            None,
            None,
            Some(PrLinkArg::Set {
                url: Some("https://example.com/pr/1".into()),
                number: Some(1),
            }),
        )
        .unwrap();
    assert!(
        audit
            .build_update_detailed(
                Some("foreign"),
                None,
                None,
                None,
                None,
                Some(PrLinkArg::Clear)
            )
            .is_err()
    );
    assert!(
        audit
            .build_update_detailed(
                Some("own"),
                None,
                None,
                Some("forbidden"),
                None,
                Some(PrLinkArg::Clear)
            )
            .is_err()
    );
    assert!(audit.runner_list(None).is_err());
    board
        .finish_specialist_job(&writer, true, Some(0), None, None)
        .unwrap();
    let job = audit
        .spawn_specialist_opts(
            "audit",
            &SpawnOptions {
                dir: None,
                change: None,
                prompt: Some("inspect"),
                thread_id: None,
                build: Some("own"),
                force: false,
                fresh: false,
                runner_override: PartialRunnerOverride::from_flags(Some("sh:true"), None, &[]),
            },
        )
        .unwrap();
    assert_eq!(
        job.spawn_override.unwrap().runner.as_deref(),
        Some("sh:true")
    );
    let cfg = fs::read_to_string(root.join("autobuild.toml")).unwrap();
    for change in ["write_access=false", "write_access=true\nenabled=false"] {
        fs::write(
            root.join("autobuild.toml"),
            cfg.replace("write_access=true", change),
        )
        .unwrap();
        let denied = support::service_for_repo(root.clone(), "audit:own".into(), None).unwrap();
        assert!(
            denied
                .build_update_detailed(Some("own"), None, None, None, None, Some(PrLinkArg::Clear))
                .is_err()
        );
    }
    fs::write(
        root.join("autobuild.toml"),
        cfg.replace("allow=['spawn']", "allow=['builds']"),
    )
    .unwrap();
    let granted = support::service_for_repo(root.clone(), "audit:own".into(), None).unwrap();
    granted
        .build_update(Some("foreign"), None, None, Some("permitted"), None)
        .unwrap();
}

// --- Required repo-wide TTL + Director prompt visibility (ADR 009 amendment 2026-12-21) -------

#[test]
fn repo_wide_override_requires_ttl_but_per_build_override_does_not() {
    let tmp = init_temp_repo("main-v2");
    let root = tmp.path().to_path_buf();
    write_config(&root, BASE_CONFIG);
    let director = support::service_for_repo(root.clone(), "director".into(), None).unwrap();
    director.init(false).unwrap();

    let out = ab(
        &root,
        "user",
        &["runner", "override", "coder", "--runner", "codex"],
    );
    assert!(!out.status.success(), "missing --ttl must fail");
    let err = String::from_utf8_lossy(&out.stderr);
    for needle in [
        "--ttl <duration>",
        "autobuild.toml",
        ".autobuild/local.toml",
    ] {
        assert!(err.contains(needle), "missing `{needle}`: {err}");
    }
    let list = ab_json(&root, "user", &["runner", "list"]);
    assert!(list.as_array().unwrap().is_empty(), "{list}");

    // Service and Board reject non-positive TTLs too.
    for bad in ["0", "-5m", "abc"] {
        assert!(
            director
                .runner_override("coder", "codex", None, &[], bad, None)
                .is_err(),
            "{bad}"
        );
    }

    let ok = ab(
        &root,
        "user",
        &[
            "runner", "override", "coder", "--runner", "codex", "--ttl", "30m", "--reason", "quota",
        ],
    );
    assert!(
        ok.status.success(),
        "{}",
        String::from_utf8_lossy(&ok.stderr)
    );
    let stdout = String::from_utf8_lossy(&ok.stdout);
    assert!(
        stdout.contains("coder → codex by user, expires in 30m — quota"),
        "{stdout}"
    );

    let t = director.ticket_create("T", "S", "ready", None).unwrap();
    director.build_start(&t.id, Some("ttlb"), None).unwrap();
    let no_ttl = ab_json(
        &root,
        "user",
        &[
            "runner", "override", "--build", "ttlb", "default", "--model", "m",
        ],
    );
    assert!(no_ttl["override"]["expires_at"].is_null(), "{no_ttl}");
    let with_ttl = ab_json(
        &root,
        "user",
        &[
            "runner", "override", "--build", "ttlb", "lead", "--model", "m", "--ttl", "1h",
        ],
    );
    assert!(with_ttl["override"]["expires_at"].is_string(), "{with_ttl}");
    let svc_none = director
        .runner_build_override("ttlb", "coder", None, Some("m2"), &[], None, None)
        .unwrap();
    assert_eq!(svc_none.override_row.expires_at, None);
    let svc_some = director
        .runner_build_override("ttlb", "coder", None, Some("m2"), &[], Some("2h"), None)
        .unwrap();
    assert!(svc_some.override_row.expires_at.is_some());
}

#[test]
fn legacy_no_expiry_override_stays_active_readable_and_clearable() {
    let tmp = init_temp_repo("main-v2");
    let root = tmp.path().to_path_buf();
    write_config(&root, BASE_CONFIG);
    let user = support::service_for_repo(root.clone(), "user".into(), None).unwrap();
    user.init(false).unwrap();
    // A pre-enforcement activated row: no expiry.
    open_board(&root)
        .conn()
        .execute(
            "INSERT INTO runner_overrides (scope, runner, set_by, created_at, activated_at)
             VALUES ('lead', 'codex', 'user', '2026-01-01T00:00:00+00:00',
                     '2026-01-01T00:00:00+00:00')",
            [],
        )
        .unwrap();

    let active = open_board(&root)
        .active_runner_override("lead")
        .unwrap()
        .expect("legacy row stays active");
    assert_eq!(active.expires_at, None);

    let human = ab(&root, "user", &["runner", "list"]);
    let human = String::from_utf8_lossy(&human.stdout);
    assert!(
        human.contains("lead → codex by user, no expiry (legacy)"),
        "{human}"
    );
    let json = ab_json(&root, "user", &["runner", "list"]);
    let rows = json.as_array().unwrap();
    assert_eq!(rows.len(), 1, "{json}");
    assert!(rows[0]["expires_at"].is_null(), "{json}");
    let status = ab(&root, "user", &["status"]);
    let status = String::from_utf8_lossy(&status.stdout);
    assert!(status.contains("no expiry (legacy)"), "{status}");

    let cleared = ab_json(&root, "user", &["runner", "clear", "lead"]);
    assert_eq!(cleared["cleared"].as_array().unwrap().len(), 1);
    assert!(
        ab_json(&root, "user", &["runner", "list"])
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert!(
        open_board(&root)
            .active_runner_override("lead")
            .unwrap()
            .is_none()
    );
}

#[test]
fn fresh_reactive_director_prompt_lists_active_runner_overrides_only_when_present() {
    let capture = TempDir::new().unwrap();
    let runner = format!(
        "sh:cat > {}/director-$AB_TURN_ID.prompt.txt",
        capture.path().display()
    );
    let (_tmp, root, user) = setup_repo(&reactive_config(&runner, None, ""));
    let prompt_for = |turn: &DirTurn| {
        fs::read_to_string(
            capture
                .path()
                .join(format!("director-{}.prompt.txt", turn.id)),
        )
        .unwrap()
    };
    let mut sup = Supervisor::new(root.clone(), Config::load(&root).unwrap());

    user.msg_post("general", "first", None, &[]).unwrap();
    tick_until(
        &mut sup,
        &root,
        |b| director_turns(b).iter().any(|t| t.ended_at.is_some()),
        "first Director turn",
    );
    let before = director_turns(&open_board(&root));
    let first = prompt_for(before.last().unwrap());
    // The heading line, not the skill text that mentions it.
    assert!(!first.contains("\n## Active Runner Overrides\n"), "{first}");

    let t = user.ticket_create("T", "S", "ready", None).unwrap();
    user.build_start(&t.id, Some("ovb"), None).unwrap();
    let set = ab(
        &root,
        "user",
        &[
            "runner",
            "override",
            "coder",
            "--runner",
            "sh:cat >/dev/null",
            "--ttl",
            "1h",
            "--reason",
            "quota",
        ],
    );
    assert!(
        set.status.success(),
        "{}",
        String::from_utf8_lossy(&set.stderr)
    );
    let set = ab(
        &root,
        "user",
        &[
            "runner", "override", "--build", "ovb", "lead", "--model", "m",
        ],
    );
    assert!(
        set.status.success(),
        "{}",
        String::from_utf8_lossy(&set.stderr)
    );

    user.msg_post("general", "second", None, &[]).unwrap();
    let n = before.len();
    tick_until(
        &mut sup,
        &root,
        |b| {
            let turns = director_turns(b);
            turns.len() > n && turns.iter().all(|t| t.ended_at.is_some())
        },
        "second Director turn",
    );
    let turns = director_turns(&open_board(&root));
    let second = turns[n..]
        .iter()
        .map(prompt_for)
        .find(|p| p.contains("second"))
        .expect("a prompt carrying the second message");
    assert!(
        second.contains(
            "\n## Active Runner Overrides\n- repo coder → sh:cat >/dev/null by user, expires in "
        ),
        "{second}"
    );
    assert!(
        second.contains("- build ovb/lead → model `m` (set by `user`, no expiry)"),
        "{second}"
    );
    assert!(second.contains("`ab runner clear <scope>`"), "{second}");
}
