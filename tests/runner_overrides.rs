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
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_ab"));
    cmd.current_dir(root);
    for (k, _) in std::env::vars() {
        if k.starts_with("AB_") {
            cmd.env_remove(k);
        }
    }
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
    let director = Service::for_repo(root.clone(), "director".into(), None).unwrap();
    director.init(false).unwrap();

    director
        .runner_override(
            "coder",
            "sh:cat >/dev/null; echo OVR",
            None,
            &[],
            None,
            Some("coder swap"),
        )
        .unwrap();
    director
        .runner_override(
            "default",
            "sh:cat >/dev/null; echo DEF",
            None,
            &[],
            Some("1h"),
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
    director.runner_clear(None, true).unwrap();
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

#[test]
fn expired_override_is_ignored_then_pruned_by_tick_with_one_wake_free_notice() {
    let tmp = init_temp_repo("main-v2");
    let root = tmp.path().to_path_buf();
    write_config(&root, BASE_CONFIG);
    let user = Service::for_repo(root.clone(), "user".into(), None).unwrap();
    user.init(false).unwrap();
    user.runner_override("coder", "codex", None, &[], Some("1s"), None)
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
            vec!["runner", "override", "coder", "--runner", "codex"],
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
        &["runner", "override", "default", "--runner", "sh:echo hi"],
    );
    assert!(set2["override"]["expires_at"].is_null());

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
        vec!["runner", "override", "bogus", "--runner", "codex"],
        vec!["runner", "override", "lead:x", "--runner", "codex"],
        vec!["runner", "override", "coder", "--runner", "gpt"],
        vec!["runner", "override", "coder", "--runner", "sh:"],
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
    let director = Service::for_repo(root.clone(), "director".into(), None).unwrap();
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
        let director = Service::for_repo(root.clone(), "director".into(), None).unwrap();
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
        let user = Service::for_repo(root.clone(), "user".into(), None).unwrap();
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
    let user = Service::for_repo(root.clone(), "user".into(), None).unwrap();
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
    let err = autobuild::runner::launch_interactive_director(&root, &cfg, &mut board).unwrap_err();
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
