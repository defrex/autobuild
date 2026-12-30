//! #1592: `ab timer list`, the `ab timer cancel` fallback-hold guard, and the `## Pending Timers`
//! section in fresh reactive Director and Lead prompts.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::thread;
use std::time::{Duration, Instant};

use rusqlite::params;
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

/// A committed temp repo with `config` as `autobuild.toml`, initialized as `user`.
fn setup_repo(config: &str) -> (TempDir, PathBuf, Service) {
    let tmp = TempDir::new().expect("tempdir");
    let root = tmp.path().to_path_buf();
    run_git(&root, &["init", "-b", "main-v2"]);
    run_git(&root, &["config", "user.email", "test@autobuild.local"]);
    run_git(&root, &["config", "user.name", "Autobuild Test"]);
    fs::write(root.join("README.md"), "# Test Repo\n").unwrap();
    fs::write(root.join(".gitignore"), ".autobuild/\n").unwrap();
    fs::write(root.join("autobuild.toml"), config).unwrap();
    run_git(&root, &["add", "."]);
    run_git(&root, &["commit", "-m", "initial commit"]);
    let user = support::service_for_repo(root.clone(), "user".into(), None).unwrap();
    user.init(false).unwrap();
    (tmp, root, user)
}

fn svc(root: &Path, actor: &str) -> Service {
    support::service_for_repo(root.to_path_buf(), actor.into(), None).unwrap()
}

fn open_board(root: &Path) -> Board {
    Board::open_and_init(&board_db_path(root)).unwrap()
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

fn ab_ok(root: &Path, actor: &str, args: &[&str]) -> String {
    let out = ab(root, actor, args);
    assert!(
        out.status.success(),
        "ab {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

fn ab_json(root: &Path, actor: &str, args: &[&str]) -> serde_json::Value {
    let mut full = vec!["--json"];
    full.extend_from_slice(args);
    serde_json::from_str(&ab_ok(root, actor, &full)).expect("valid JSON stdout")
}

/// Timer ids of a `ab --json timer list` array, in order.
fn json_ids(v: &serde_json::Value) -> Vec<String> {
    v.as_array()
        .expect("top-level array")
        .iter()
        .map(|e| e["id"].as_str().unwrap().to_string())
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

/// Turn ids for `actor`, oldest first.
fn turn_ids(board: &Board, actor: &str) -> Vec<String> {
    let mut stmt = board
        .conn()
        .prepare("SELECT id FROM turn_runs WHERE actor = ?1 ORDER BY rowid")
        .unwrap();
    stmt.query_map([actor], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

fn ended_turns(board: &Board, actor: &str) -> usize {
    board
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM turn_runs WHERE actor = ?1 AND ended_at IS NOT NULL",
            [actor],
            |r| r.get::<_, i64>(0),
        )
        .unwrap() as usize
}

fn timer_status(board: &Board, id: &str) -> String {
    board
        .conn()
        .query_row("SELECT status FROM timers WHERE id = ?1", [id], |r| {
            r.get(0)
        })
        .unwrap()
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

/// Ticks until no turn runs and `pred` holds (bounded).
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
    panic!(
        "timed out waiting for: {what}; director wakes: {:?}",
        wakes(&board, "director")
    );
}

const CLI_CONFIG: &str = r#"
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
"#;

#[test]
fn timer_list_scopes_filters_and_cancel_round_trips() {
    let (_tmp, root, user) = setup_repo(CLI_CONFIG);
    let director = svc(&root, "director");
    let t = director
        .ticket_create("Timers", "Spec", "ready", None)
        .unwrap();
    director.build_start(&t.id, Some("tl"), None).unwrap();
    director
        .build_start(
            &director
                .ticket_create("Other", "Spec", "ready", None)
                .unwrap()
                .id,
            Some("other"),
            None,
        )
        .unwrap();
    let lead = svc(&root, "lead:tl");

    let dir_t = director
        .timer_set(600, "proceed unless\nvetoed", Some("escalations"), None)
        .unwrap();
    let lead_t = lead.timer_set(1200, "check CI", None, None).unwrap();
    assert_eq!(lead_t.channel_id, "tl");
    for actor in ["director", "lead:tl"] {
        let out = ab(
            &root,
            actor,
            &[
                "timer",
                "set",
                "--in",
                "10m",
                "--note",
                "foreign",
                "--target",
                "@lead:other",
            ],
        );
        assert!(
            !out.status.success() && String::from_utf8_lossy(&out.stderr).contains("own timers"),
            "{out:?}"
        );
    }
    let other_t = user
        .timer_set(300, "poke other", None, Some("lead:other"))
        .unwrap();
    assert_eq!(other_t.target, "lead:other");
    for actor in ["director", "lead:tl"] {
        let out = ab(&root, actor, &["timer", "cancel", &other_t.id]);
        assert!(
            !out.status.success() && String::from_utf8_lossy(&out.stderr).contains("own timers"),
            "{out:?}"
        );
    }
    let own = lead.timer_set(600, "mine", None, Some("@lead:tl")).unwrap();
    assert!(lead.timer_cancel(&own.id).unwrap());

    // Default scoping: own actor; `user` sees everything (ordered by fire_at).
    assert_eq!(
        json_ids(&ab_json(&root, "director", &["timer", "list"])),
        [dir_t.id.as_str()]
    );
    assert_eq!(
        json_ids(&ab_json(&root, "lead:tl", &["timer", "list"])),
        [lead_t.id.as_str()]
    );
    assert_eq!(
        json_ids(&ab_json(&root, "user", &["timer", "list"])),
        [other_t.id.as_str(), dir_t.id.as_str(), lead_t.id.as_str()]
    );
    // Explicit --target, `@` prefix, and `all`.
    assert_eq!(
        json_ids(&ab_json(
            &root,
            "director",
            &["timer", "list", "--target", "lead:other"]
        )),
        [other_t.id.as_str()]
    );
    assert_eq!(
        json_ids(&ab_json(
            &root,
            "lead:tl",
            &["timer", "list", "--target", "@director"]
        )),
        [dir_t.id.as_str()]
    );
    assert_eq!(
        json_ids(&ab_json(
            &root,
            "lead:tl",
            &["timer", "list", "--target", "all"]
        ))
        .len(),
        3
    );

    // JSON: flat timer fields plus kind.
    let v = ab_json(&root, "director", &["timer", "list"]);
    let e = &v[0];
    assert_eq!(e["id"], dir_t.id.as_str());
    assert_eq!(e["target"], "director");
    assert_eq!(e["channel_id"], "escalations");
    assert_eq!(
        e["note"], "proceed unless\nvetoed",
        "JSON keeps the raw note"
    );
    assert_eq!(e["fire_at"], dir_t.fire_at.as_str());
    assert_eq!(e["status"], "pending");
    assert_eq!(e["created_at"], dir_t.created_at.as_str());
    assert_eq!(e["kind"], "scheduled");
    assert_eq!(e.as_object().unwrap().len(), 8, "{e}");

    // Text: one line per timer, note collapsed.
    let text = ab_ok(&root, "director", &["timer", "list"]);
    assert_eq!(
        text,
        format!(
            "{}  pending  director  #escalations  fires {}  proceed unless vetoed\n",
            dir_t.id, dir_t.fire_at
        )
    );

    // Cancel drops it from the default view; it shows under cancelled / all.
    let out = ab_ok(&root, "director", &["timer", "cancel", &dir_t.id]);
    assert!(out.contains("Cancelled timer"), "{out}");
    assert_eq!(
        ab_json(&root, "director", &["timer", "list"]),
        serde_json::json!([])
    );
    assert_eq!(
        ab_ok(&root, "director", &["timer", "list"]),
        "No pending timers for director.\n"
    );
    assert_eq!(
        json_ids(&ab_json(
            &root,
            "director",
            &["timer", "list", "--status", "cancelled"]
        )),
        [dir_t.id.as_str()]
    );
    let all = ab_json(&root, "director", &["timer", "list", "--status", "all"]);
    assert_eq!(all[0]["status"], "cancelled");
    assert_eq!(
        ab_ok(&root, "user", &["timer", "list", "--status", "fired"]),
        "No fired timers for all targets.\n"
    );
    // Cancelling again keeps the existing no-op message.
    let out = ab_ok(&root, "director", &["timer", "cancel", &dir_t.id]);
    assert!(out.contains("was not pending"), "{out}");

    // A cancelled short timer never fires.
    let short = user
        .timer_set(1, "never fires", Some("general"), Some("director"))
        .unwrap();
    assert!(user.timer_cancel(&short.id).unwrap());
    thread::sleep(Duration::from_millis(1100));
    let mut board = open_board(&root);
    assert!(board.fire_due_timers().unwrap().is_empty());
    assert_eq!(timer_status(&board, &short.id), "cancelled");
    assert!(
        board
            .read_messages(Some("general"), None, None, 1000)
            .unwrap()
            .iter()
            .all(|m| !m.body.contains("never fires"))
    );
    // A due timer does fire and shows under --status fired.
    let due = user
        .timer_set(1, "fires", Some("general"), Some("director"))
        .unwrap();
    thread::sleep(Duration::from_millis(1100));
    assert_eq!(board.fire_due_timers().unwrap().len(), 1);
    assert_eq!(
        json_ids(&ab_json(
            &root,
            "director",
            &["timer", "list", "--status", "fired"]
        )),
        [due.id.as_str()]
    );
}

fn reactive_config(primary: &str, fallback: Option<&str>, director_extra: &str) -> String {
    let mut cfg = format!(
        "base_branch = \"main-v2\"\n\
         [director]\nmode = \"reactive\"\nrunner = '{primary}'\nhealth_check_interval_seconds = 0\n{director_extra}\n"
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

#[test]
fn fallback_hold_timer_is_listed_as_such_refuses_cancel_and_stays_out_of_prompts() {
    let side = TempDir::new().unwrap();
    let d = side.path().display().to_string();
    let ok = side.path().join("primary-ok");
    let primary = format!(
        "sh:cat > {d}/director-$AB_TURN_ID.prompt.txt; if [ -f {} ]; then exit 0; fi; echo PRIMARY_DOWN >&2; exit 3",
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
    let hold = board.director_fallback_hold().unwrap().unwrap();
    let hold_id = hold.holder.strip_prefix("timer:").unwrap().to_string();

    // Listed with kind fallback_hold and a text hint.
    let v = ab_json(&root, "user", &["timer", "list", "--target", "director"]);
    assert_eq!(json_ids(&v), [hold_id.as_str()]);
    assert_eq!(v[0]["kind"], "fallback_hold");
    let text = ab_ok(&root, "director", &["timer", "list"]);
    assert!(text.starts_with(&hold_id), "{text}");
    assert!(
        text.contains("[fallback-hold cooldown — lift with `ab runner clear director`]"),
        "{text}"
    );

    // Cancel refuses; the timer and the hold both remain unchanged.
    let owner = ab(&root, "director", &["timer", "cancel", &hold_id]);
    assert!(
        !owner.status.success()
            && String::from_utf8_lossy(&owner.stderr).contains("ab runner clear director")
    );
    let out = ab(&root, "user", &["timer", "cancel", &hold_id]);
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("fallback-hold cooldown"), "{err}");
    assert!(err.contains("ab runner clear director"), "{err}");
    assert_eq!(timer_status(&board, &hold_id), "pending");
    let after = board.director_fallback_hold().unwrap().unwrap();
    assert_eq!(after.holder, format!("timer:{hold_id}"));
    assert_eq!(after.expires_at, hold.expires_at);

    // An ordinary Director timer set during the hold is what the recovery prompt lists.
    let ordinary = svc(&root, "director")
        .timer_set(1800, "proceed unless vetoed", Some("escalations"), None)
        .unwrap();

    // The lift path still works: hold lifted, timer cancelled, recovery wake queued.
    fs::write(&ok, "").unwrap();
    let cleared = ab_json(&root, "user", &["runner", "clear", "director"]);
    assert_eq!(cleared["hold_lifted"], true, "{cleared}");
    assert!(board.director_fallback_hold().unwrap().is_none());
    assert_eq!(timer_status(&board, &hold_id), "cancelled");
    assert!(
        wakes(&board, "director")
            .iter()
            .any(|(r, _)| r == "fallback_hold_lifted")
    );
    tick_until(
        &mut sup,
        &root,
        |b| ended_turns(b, "director") == 3,
        "post-recovery turn",
    );
    let turns = turn_ids(&board, "director");
    let recovery = fs::read_to_string(
        side.path()
            .join(format!("director-{}.prompt.txt", turns[2])),
    )
    .unwrap();
    let section = generated(&recovery)
        .split_once("## Pending Timers\n")
        .map(|(_, rest)| rest.split_once("\n## ").map_or(rest, |(s, _)| s))
        .unwrap_or_else(|| panic!("no Pending Timers section: {recovery}"));
    assert!(section.contains(&ordinary.id), "{section}");
    // (The hold id may appear in the system notices among unread messages, never here.)
    assert!(!section.contains(&hold_id), "{section}");
}

fn capture_config(dir: &Path) -> String {
    format!(
        r#"base_branch = "main-v2"

[director]
runner = "sh:cat > {d}/director-$AB_TURN_ID.prompt.txt"
health_check_interval_seconds = 0

[runtime]
max_concurrent_turns = 3
poll_interval_ms = 50
turn_timeout_seconds = 60

[roles.default]
runner = "sh:cat >/dev/null"

[roles.lead]
runner = "sh:cat > {d}/lead-$AB_TURN_ID.prompt.txt"
"#,
        d = dir.display()
    )
}

/// Generated (post-skill) part of a captured prompt.
fn generated(prompt: &str) -> &str {
    prompt
        .split_once("\n\n---\n\n")
        .map(|(_, g)| g)
        .unwrap_or(prompt)
}

fn latest_prompt(side: &Path, board: &Board, actor: &str, prefix: &str) -> String {
    let id = turn_ids(board, actor).pop().expect("a turn ran");
    fs::read_to_string(side.join(format!("{prefix}-{id}.prompt.txt"))).unwrap()
}

#[test]
fn fresh_director_and_lead_prompts_list_then_drop_pending_timers() {
    let side = TempDir::new().unwrap();
    let (_tmp, root, user) = setup_repo(&capture_config(side.path()));
    let board = open_board(&root);
    let mut sup = Supervisor::new(root.clone(), Config::load(&root).unwrap());

    // Director: no timers → no section.
    user.msg_post("general", "hello", None, &[]).unwrap();
    wait_until_idle(&mut sup, 80);
    let p = latest_prompt(side.path(), &board, "director", "director");
    assert!(!generated(&p).contains("## Pending Timers"), "{p}");

    let director = svc(&root, "director");
    let t = director
        .timer_set(600, "proceed unless vetoed", Some("escalations"), None)
        .unwrap();
    user.msg_post("general", "any news?", None, &[]).unwrap();
    wait_until_idle(&mut sup, 80);
    let p = latest_prompt(side.path(), &board, "director", "director");
    let g = generated(&p);
    assert!(g.contains("## Pending Timers"), "{g}");
    assert!(
        g.contains(&format!(
            "- `{}` fires `{}` in `#escalations` — proceed unless vetoed",
            t.id, t.fire_at
        )),
        "{g}"
    );
    assert!(
        g.find("## Pending Timers").unwrap() < g.find("## Current Briefing").unwrap(),
        "{g}"
    );

    assert!(director.timer_cancel(&t.id).unwrap());
    user.msg_post("general", "replying now", None, &[]).unwrap();
    wait_until_idle(&mut sup, 80);
    let p = latest_prompt(side.path(), &board, "director", "director");
    assert!(!generated(&p).contains("## Pending Timers"), "{p}");
    assert_eq!(ended_turns(&board, "director"), 3);

    // Lead: same flow on its own target.
    let ticket = director.ticket_create("T", "Spec", "ready", None).unwrap();
    director.build_start(&ticket.id, Some("cap"), None).unwrap();
    wait_until_idle(&mut sup, 80);
    let p = latest_prompt(side.path(), &board, "lead:cap", "lead");
    assert!(!generated(&p).contains("## Pending Timers"), "{p}");

    let lead = svc(&root, "lead:cap");
    let lt = lead.timer_set(900, "check CI", None, None).unwrap();
    // A Director timer never shows in the Lead's prompt.
    let dt = director
        .timer_set(900, "director-only", Some("general"), None)
        .unwrap();
    user.msg_post("cap", "status?", None, &[]).unwrap();
    wait_until_idle(&mut sup, 80);
    let p = latest_prompt(side.path(), &board, "lead:cap", "lead");
    let g = generated(&p);
    assert!(
        g.contains(&format!(
            "- `{}` fires `{}` in `#cap` — check CI",
            lt.id, lt.fire_at
        )),
        "{g}"
    );
    assert!(!g.contains(&dt.id), "{g}");
    assert!(
        g.find("## Recent Specialist Jobs").unwrap() < g.find("## Pending Timers").unwrap()
            && g.find("## Pending Timers").unwrap() < g.find("## New / Unread Messages").unwrap(),
        "{g}"
    );

    assert!(lead.timer_cancel(&lt.id).unwrap());
    user.msg_post("cap", "done", None, &[]).unwrap();
    wait_until_idle(&mut sup, 80);
    let p = latest_prompt(side.path(), &board, "lead:cap", "lead");
    assert!(!generated(&p).contains("## Pending Timers"), "{p}");
}

/// A timer row whose `fire_at` is a BLOB: it never fires (BLOB sorts after TEXT), but mapping it
/// as a `Timer` fails, so the launch-time pending-timer read errors.
fn insert_unreadable_timer(board: &Board, target: &str) {
    board
        .conn()
        .execute(
            "INSERT INTO timers (id, target, channel_id, note, fire_at, status, created_at)
             VALUES ('tmr_bad', ?1, 'general', 'bad', X'00', 'pending', '2026-01-01T00:00:00+00:00')",
            params![target],
        )
        .unwrap();
}

fn remove_unreadable_timer(board: &Board) {
    board
        .conn()
        .execute("DELETE FROM timers WHERE id = 'tmr_bad'", [])
        .unwrap();
}

#[test]
fn timer_read_failure_requeues_wakes_and_releases_turn_lease() {
    // Lead
    {
        let (_tmp, root, _user) = setup_repo(CLI_CONFIG);
        let director = svc(&root, "director");
        let board = open_board(&root);
        insert_unreadable_timer(&board, "lead:tfault");
        let t = director.ticket_create("F", "Spec", "ready", None).unwrap();
        director.build_start(&t.id, Some("tfault"), None).unwrap();
        let mut sup = Supervisor::new(root.clone(), Config::load(&root).unwrap());
        let err = sup.tick_once().unwrap_err();
        assert!(
            format!("{err:#}").contains("failed to read pending timers for the Lead prompt"),
            "{err:#}"
        );
        assert_eq!(sup.active_count(), 0);
        let w = wakes(&board, "lead:tfault");
        assert!(!w.is_empty());
        assert!(w.iter().all(|(_, s)| s == "pending"), "{w:?}");
        assert!(
            board
                .get_active_lease("turn:lead:tfault")
                .unwrap()
                .is_none()
        );
        assert!(turn_ids(&board, "lead:tfault").is_empty());
        remove_unreadable_timer(&board);
        wait_until_idle(&mut sup, 60);
        assert!(
            wakes(&board, "lead:tfault")
                .iter()
                .all(|(_, s)| s == "done")
        );
        assert_eq!(turn_ids(&board, "lead:tfault").len(), 1);
    }
    // Director
    {
        let (_tmp, root, user) = setup_repo(&reactive_config("sh:cat >/dev/null", None, ""));
        let board = open_board(&root);
        insert_unreadable_timer(&board, "director");
        user.msg_post("general", "hello director", None, &[])
            .unwrap();
        let mut sup = Supervisor::new(root.clone(), Config::load(&root).unwrap());
        let err = sup.tick_once().unwrap_err();
        assert!(
            format!("{err:#}").contains("failed to read pending timers for the Director prompt"),
            "{err:#}"
        );
        assert_eq!(sup.active_count(), 0);
        assert_eq!(
            wakes(&board, "director"),
            vec![("user_message".to_string(), "pending".to_string())]
        );
        assert!(board.get_active_lease("turn:director").unwrap().is_none());
        assert!(turn_ids(&board, "director").is_empty());
        remove_unreadable_timer(&board);
        wait_until_idle(&mut sup, 60);
        assert_eq!(
            wakes(&board, "director"),
            vec![("user_message".to_string(), "done".to_string())]
        );
        assert_eq!(turn_ids(&board, "director").len(), 1);
    }
}
