//! Mid-turn message handling regression tests (ADR 011, `docs/design/runtime.md` §1).
//!
//! A message posted while a coordinator turn is running must not be lost: it stays unread, its
//! wake stays pending, and exactly one follow-up turn delivers it. The read-only "newer messages"
//! check the Director and Lead skills prescribe (`ab --json inbox`, an exact
//! `ab msg read <channel_id> --since <message_id - 1> --limit 1` per pending wake, and a paginated
//! `ab msg read <channel> --since <id>` sweep) must be able to see that message mid-turn without
//! mutating any cursor or wake, including when the inbox's 100-message-per-channel page masks it.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};

use serde_json::Value;
use tempfile::TempDir;

use autobuild::board::{Board, Message, build_channel_id};
use autobuild::config::{Config, board_db_path};
use autobuild::supervisor::Supervisor;

mod support;

/// Single test-side deadline; deliberately below the runner's `GATE_TIMEOUT_SECS` (90s).
const WAIT: Duration = Duration::from_secs(60);
/// Page size used by the fallback sweep (`ab msg read --limit 50`).
const SWEEP_PAGE: usize = 50;
/// Page size the supervisor and `ab inbox` read per channel.
const DISPATCH_PAGE: i64 = 100;

// ---------------------------------------------------------------------------------------------
// Generic helpers (copied from integration.rs / prompt_bounds.rs / live_turn_streaming.rs)
// ---------------------------------------------------------------------------------------------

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

fn write_executable_script(path: &Path, body: &str) {
    fs::write(path, body).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = fs::metadata(path).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(path, perms).unwrap();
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
    panic!("timed out after {timeout:?} waiting for: {desc}");
}

/// Ticks until the supervisor is idle (no launches, no active workers) for 3 consecutive ticks.
/// Panics instead of returning silently when that never happens within `max_ticks`.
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
    panic!("supervisor did not become idle within {max_ticks} ticks");
}

fn all_wakes_for_target(board: &Board, target: &str) -> Vec<(i64, String, String)> {
    let mut stmt = board
        .conn()
        .prepare("SELECT id, reason, status FROM wakes WHERE target = ?1 ORDER BY id ASC")
        .unwrap();
    stmt.query_map([target], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
        .map(|r| r.unwrap())
        .collect()
}

fn turn_runs_count_for_actor(board: &Board, actor: &str) -> i64 {
    board
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM turn_runs WHERE actor = ?1",
            [actor],
            |r| r.get(0),
        )
        .unwrap()
}

fn wake_status(board: &Board, target: &str, id: i64) -> String {
    all_wakes_for_target(board, target)
        .into_iter()
        .find(|(wid, _, _)| *wid == id)
        .map(|(_, _, status)| status)
        .unwrap_or_else(|| panic!("wake {id} for `{target}` not found"))
}

type CursorRow = (String, String, i64);
type WakeRow = (i64, String, String, Option<String>);

/// Every cursor and every wake, deterministically ordered, for before/after non-mutation checks.
fn board_snapshot(board: &Board) -> (Vec<CursorRow>, Vec<WakeRow>) {
    let mut stmt = board
        .conn()
        .prepare(
            "SELECT actor, channel_id, last_read_message_id FROM actor_cursors
             ORDER BY actor, channel_id",
        )
        .unwrap();
    let cursors: Vec<CursorRow> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
        .map(|r| r.unwrap())
        .collect();
    let mut stmt = board
        .conn()
        .prepare("SELECT id, target, status, processed_at FROM wakes ORDER BY id")
        .unwrap();
    let wakes: Vec<WakeRow> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
        .unwrap()
        .map(|r| r.unwrap())
        .collect();
    (cursors, wakes)
}

// ---------------------------------------------------------------------------------------------
// Barrier runner
// ---------------------------------------------------------------------------------------------

/// Releases both barrier gates on drop so a failing assertion never leaves a runner blocked.
/// Declared after the temp dirs so it drops (and releases) before they are deleted.
struct BarrierCleanupGuard {
    cap: PathBuf,
}

impl Drop for BarrierCleanupGuard {
    fn drop(&mut self) {
        let _ = fs::write(self.cap.join("check.go"), "go\n");
        let _ = fs::write(self.cap.join("release"), "go\n");
    }
}

/// A `cmd:` runner shared by all roles. Every turn captures its prompt to `$CAP/turn-<n>.txt`.
/// The first turn started after `$CAP/arm` exists blocks on `check.go`, runs the read-only
/// newer-messages commands from inside the live turn, signals `check.done`, then blocks on
/// `release`. Gate timeouts and command failures exit non-zero with a marker file; they never
/// fall through to success.
fn barrier_runner_script(ab_bin: &Path, cap: &Path) -> String {
    format!(
        r#"#!/usr/bin/env bash
set -uo pipefail
AB="{ab}"
CAP="{cap}"
GATE_TIMEOUT_SECS=90
shopt -s nullglob
files=("$CAP"/turn-*.txt)
N=$(( ${{#files[@]}} + 1 ))
cat > "$CAP/turn-$N.txt"

gate() {{
  local name="$1"
  local i=0
  local max=$(( GATE_TIMEOUT_SECS * 20 ))
  while [ ! -f "$CAP/$name" ]; do
    if [ "$i" -ge "$max" ]; then
      touch "$CAP/timeout-$name"
      exit 4
    fi
    sleep 0.05
    i=$((i + 1))
  done
}}

if [ -f "$CAP/arm" ] && mkdir "$CAP/lock" 2>/dev/null; then
  echo "$N" > "$CAP/armed-turn"
  touch "$CAP/started"
  gate check.go
  "$AB" inbox > "$CAP/inbox.txt" || {{ echo "$?" > "$CAP/cmd-failed"; exit 3; }}
  "$AB" --json inbox > "$CAP/inbox.json" || {{ echo "$?" > "$CAP/cmd-failed"; exit 3; }}
  if [ -n "${{AB_BUILD:-}}" ]; then
    "$AB" msg read "build-$AB_BUILD" --since 0 --limit 50 > "$CAP/read.txt" || {{ echo "$?" > "$CAP/cmd-failed"; exit 3; }}
  fi
  touch "$CAP/check.done"
  gate release
fi
exit 0
"#,
        ab = ab_bin.display(),
        cap = cap.display(),
    )
}

fn assert_no_gate_failures(cap: &Path, when: &str) {
    let mut bad = Vec::new();
    for entry in fs::read_dir(cap).unwrap() {
        let name = entry.unwrap().file_name().to_string_lossy().into_owned();
        if name.starts_with("timeout-") || name == "cmd-failed" {
            let detail = fs::read_to_string(cap.join(&name)).unwrap_or_default();
            bad.push(format!("{name}: {}", detail.trim()));
        }
    }
    assert!(
        bad.is_empty(),
        "barrier runner failure markers {when}: {bad:?}"
    );
}

// ---------------------------------------------------------------------------------------------
// Read-only fallback helpers (all CLI calls via `support::ab_command`, never bare `Command`)
// ---------------------------------------------------------------------------------------------

fn ab_as(bin: &Path, root: &Path, actor: &str) -> Command {
    let mut cmd = support::ab_command(bin, root);
    cmd.env("AB_ACTOR", actor);
    cmd
}

#[derive(Debug)]
enum Resolution {
    Resolved(Message),
    Unresolved(String),
}

/// Exact fetch of a wake's referenced message. Resolved only when the returned ID equals the
/// wake's `message_id`; a missing field, command failure, empty result, or different ID is
/// unresolved.
fn resolve_wake(bin: &Path, root: &Path, actor: &str, wake: &Value) -> Resolution {
    let Some(channel_id) = wake.get("channel_id").and_then(Value::as_str) else {
        return Resolution::Unresolved("missing channel_id".into());
    };
    let Some(message_id) = wake.get("message_id").and_then(Value::as_i64) else {
        return Resolution::Unresolved("missing message_id".into());
    };
    let out = ab_as(bin, root, actor)
        .args([
            "--json",
            "msg",
            "read",
            channel_id,
            "--since",
            &(message_id - 1).to_string(),
            "--limit",
            "1",
        ])
        .output()
        .expect("spawn ab msg read");
    if !out.status.success() {
        return Resolution::Unresolved(format!(
            "ab msg read failed ({}): {}",
            out.status,
            String::from_utf8_lossy(&out.stderr)
        ));
    }
    let msgs: Vec<Message> = match serde_json::from_slice(&out.stdout) {
        Ok(msgs) => msgs,
        Err(err) => return Resolution::Unresolved(format!("unparseable output: {err}")),
    };
    match msgs.into_iter().next() {
        None => Resolution::Unresolved("empty result".into()),
        Some(m) if m.id != message_id => {
            Resolution::Unresolved(format!("expected #{message_id}, got #{}", m.id))
        }
        Some(m) => Resolution::Resolved(m),
    }
}

/// Paginated `ab --json msg read <channel> --since <since> --limit 50` until a short page.
fn sweep(bin: &Path, root: &Path, actor: &str, channel: &str, mut since: i64) -> Vec<Vec<Message>> {
    let mut pages = Vec::new();
    loop {
        let out = ab_as(bin, root, actor)
            .args([
                "--json",
                "msg",
                "read",
                channel,
                "--since",
                &since.to_string(),
                "--limit",
                &SWEEP_PAGE.to_string(),
            ])
            .output()
            .expect("spawn ab msg read");
        assert!(
            out.status.success(),
            "sweep `ab msg read {channel} --since {since}` failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let page: Vec<Message> =
            serde_json::from_slice(&out.stdout).expect("sweep output is a JSON message list");
        let n = page.len();
        if let Some(last) = page.last() {
            since = last.id;
        }
        if n > 0 {
            pages.push(page);
        }
        if n < SWEEP_PAGE {
            break;
        }
    }
    pages
}

fn assert_sweep_monotonic(pages: &[Vec<Message>]) {
    let ids: Vec<i64> = pages.iter().flatten().map(|m| m.id).collect();
    assert!(
        ids.windows(2).all(|w| w[0] < w[1]),
        "sweep IDs must be strictly increasing: {ids:?}"
    );
    for pair in pages.windows(2) {
        assert!(
            pair[1].first().unwrap().id > pair[0].last().unwrap().id,
            "each sweep page must start after the previous page ends"
        );
    }
}

// ---------------------------------------------------------------------------------------------
// Shared driver
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Director,
    Lead,
}

#[derive(Clone, Copy, Debug)]
struct Case {
    kind: Kind,
    /// Short tag embedded in every body token.
    tag: &'static str,
    /// Author of the mid-turn foreign post F.
    foreign_author: &'static str,
    /// Channel F is posted in; `None` means the actor's primary channel.
    foreign_channel: Option<&'static str>,
    /// Post self-authored S1 before F and S2 after F.
    interleave: bool,
    /// Number of foreign backlog posts made to F's channel before the turn launches.
    backlog: usize,
}

fn tok(kind: &str, tag: &str) -> String {
    format!("MIDTURN-{kind}-{tag}-END")
}

fn backlog_tok(tag: &str, i: usize) -> String {
    format!("BACKLOG-{tag}-{i:03}-END")
}

fn run_midturn_case(case: Case) {
    let tmp = init_temp_repo("main-v2");
    let root = tmp.path().to_path_buf();
    let cap_tmp = TempDir::new().expect("capture tempdir");
    let cap = cap_tmp.path().join("cap");
    fs::create_dir_all(&cap).unwrap();
    // Declared after both temp dirs so it releases the barrier before they are deleted.
    let _guard = BarrierCleanupGuard { cap: cap.clone() };

    let bin = PathBuf::from(env!("CARGO_BIN_EXE_ab"));
    let runner = cap_tmp.path().join("barrier-runner.sh");
    write_executable_script(&runner, &barrier_runner_script(&bin, &cap));

    let mode = match case.kind {
        Kind::Director => "reactive",
        Kind::Lead => "interactive",
    };
    write_config(
        &root,
        &format!(
            r#"
base_branch = "main-v2"

[director]
mode = "{mode}"
runner = "cmd:{runner}"

[runtime]
max_concurrent_turns = 2
default_turns_budget = 10
poll_interval_ms = 50

[verify]
commands = ["true"]

[roles.default]
runner = "cmd:{runner}"
"#,
            runner = runner.display()
        ),
    );

    let director_svc = support::service_for_repo(root.clone(), "director".into(), None).unwrap();
    director_svc.init(false).unwrap();
    let user_svc = support::service_for_repo(root.clone(), "user".into(), None).unwrap();

    let cfg = Config::load(&root).unwrap();
    let mut sup = Supervisor::new(root.clone(), cfg);
    let board = Board::open_and_init(&board_db_path(&root)).unwrap();

    // ---- 1. Setup --------------------------------------------------------------------------
    let (actor, primary, slug) = match case.kind {
        Kind::Director => ("director".to_string(), "general".to_string(), None),
        Kind::Lead => {
            let ticket = director_svc
                .ticket_create("Mid-turn message test", "Spec", "ready", None)
                .unwrap();
            let build = director_svc
                .build_start(&ticket.id, Some("midturn"), None)
                .unwrap();
            // Drain the kickoff turn while the barrier is unarmed.
            wait_until_idle(&mut sup, 200);
            (
                format!("lead:{}", build.slug),
                build_channel_id(&build.slug),
                Some(build.slug),
            )
        }
    };
    let fch = case
        .foreign_channel
        .map(str::to_string)
        .unwrap_or_else(|| primary.clone());
    let f_in_primary = fch == primary;
    // Taken after the Lead kickoff turn so only the armed turn and its follow-up are counted.
    let turns_before = turn_runs_count_for_actor(&board, &actor);
    // Pre-backlog baseline of F's own channel (never an ID from an unrelated channel).
    let base_fch = board.latest_message_id(&fch).unwrap();

    let mut backlog_ids = Vec::new();
    for i in 1..=case.backlog {
        let m = user_svc
            .msg_post(&fch, &backlog_tok(case.tag, i), None, &[])
            .unwrap();
        backlog_ids.push(m.id);
    }

    fs::write(cap.join("arm"), "arm\n").unwrap();
    let u0_tok = tok("U0", case.tag);
    let u0 = user_svc.msg_post(&primary, &u0_tok, None, &[]).unwrap();

    let cur0_primary = board.get_cursor(&actor, &primary).unwrap();
    let latest_at_launch = board.latest_message_id(&primary).unwrap();
    let launch_page = board
        .read_messages(Some(&primary), None, Some(cur0_primary), DISPATCH_PAGE)
        .unwrap();
    let launch_page_snapshot = launch_page.last().expect("launch page non-empty").id;
    let pre_wakes: Vec<i64> = board
        .list_pending_wakes(Some(&actor))
        .unwrap()
        .iter()
        .map(|w| w.id)
        .collect();
    let expected_pre_wakes = if case.kind == Kind::Director {
        // Backlog posts in #general each wake the Director; they coalesce into one turn.
        case.backlog + 1
    } else {
        1
    };
    assert_eq!(
        pre_wakes.len(),
        expected_pre_wakes,
        "pending `{actor}` wakes before launch"
    );

    // Launch the armed turn.
    assert_eq!(sup.tick_once().unwrap(), 1, "exactly one turn launches");
    wait_until(WAIT, || cap.join("started").exists(), "armed turn to start");

    assert_eq!(latest_at_launch, u0.id);
    if case.kind == Kind::Director && case.backlog > 0 {
        assert_eq!(launch_page.len(), 100);
        let b100 = launch_page.last().unwrap();
        assert!(
            b100.body.contains(&backlog_tok(case.tag, 100)),
            "launch page must end at B100, got: {}",
            b100.body
        );
        assert_eq!(launch_page_snapshot, backlog_ids[99]);
        assert!(launch_page_snapshot < latest_at_launch);
    } else {
        assert_eq!(launch_page_snapshot, latest_at_launch);
        assert_eq!(launch_page_snapshot, u0.id);
    }
    for id in &pre_wakes {
        assert_eq!(wake_status(&board, &actor, *id), "running");
    }

    // ---- 2. Post while the turn is running -------------------------------------------------
    let actor_svc = support::service_for_repo(root.clone(), actor.clone(), slug.clone()).unwrap();
    let foreign_svc =
        support::service_for_repo(root.clone(), case.foreign_author.into(), None).unwrap();
    let s1_tok = tok("S1", case.tag);
    let s2_tok = tok("S2", case.tag);
    let f_tok = tok("F", case.tag);
    let s1 = case
        .interleave
        .then(|| actor_svc.msg_post(&primary, &s1_tok, None, &[]).unwrap());
    let f_body = match (case.kind, case.foreign_channel) {
        (Kind::Director, _) => f_tok.clone(),
        (Kind::Lead, None) => format!("@lead {f_tok}"),
        (Kind::Lead, Some(_)) => format!("@{actor} HOLD {f_tok}"),
    };
    let f = foreign_svc.msg_post(&fch, &f_body, None, &[]).unwrap();
    if case.interleave {
        actor_svc.msg_post(&primary, &s2_tok, None, &[]).unwrap();
    }

    // ---- 3. While the lease is held ---------------------------------------------------------
    let pending = board.list_pending_wakes(Some(&actor)).unwrap();
    assert_eq!(
        pending.len(),
        1,
        "exactly one new pending wake: {pending:?}"
    );
    assert_eq!(pending[0].message_id, Some(f.id));
    let f_wake_id = pending[0].id;
    for id in &pre_wakes {
        assert_eq!(wake_status(&board, &actor, *id), "running");
    }
    assert!(
        board
            .get_active_lease(&format!("turn:{actor}"))
            .unwrap()
            .is_some(),
        "turn lease must be held during the armed turn"
    );
    assert_eq!(
        sup.tick_once().unwrap(),
        0,
        "no concurrent turn for `{actor}`"
    );

    // ---- 4. Mid-turn read-only check --------------------------------------------------------
    let snap_a = board_snapshot(&board);
    let merges_before = (case.kind == Kind::Lead && case.backlog > 0).then(|| {
        (
            board.get_cursor(&actor, &fch).unwrap(),
            board.unread_count_for_channel(&actor, &fch).unwrap(),
        )
    });

    fs::write(cap.join("check.go"), "go\n").unwrap();
    wait_until(
        WAIT,
        || {
            cap.join("check.done").exists()
                || cap.join("cmd-failed").exists()
                || cap.join("timeout-check.go").exists()
        },
        "in-turn newer-messages check to finish",
    );
    assert_no_gate_failures(&cap, "during the in-turn check");
    assert!(cap.join("check.done").exists());

    // Fallback, run from the test while the lease is still held.
    let inbox_json: Value =
        serde_json::from_str(&fs::read_to_string(cap.join("inbox.json")).unwrap()).unwrap();
    let inbox_wakes = inbox_json["pending_wakes"]
        .as_array()
        .expect("pending_wakes array")
        .clone();
    assert_eq!(inbox_wakes.len(), 1, "inbox lists exactly F's pending wake");
    for wake in &inbox_wakes {
        match resolve_wake(&bin, &root, &actor, wake) {
            Resolution::Resolved(m) => {
                assert_eq!(m.id, f.id);
                assert_eq!(m.body, f_body);
            }
            Resolution::Unresolved(why) => panic!("wake {wake} unresolved: {why}"),
        }
    }

    let sweep_since = if case.backlog > 0 {
        base_fch
    } else {
        assert!(f_in_primary, "small cases post F in the primary channel");
        launch_page_snapshot
    };
    let pages = sweep(&bin, &root, &actor, &fch, sweep_since);
    assert_sweep_monotonic(&pages);
    let swept: Vec<&Message> = pages.iter().flatten().collect();
    assert!(
        swept
            .iter()
            .any(|m| m.id == f.id && m.body.contains(&f_tok)),
        "sweep of #{fch} must contain F"
    );

    let snap_b = board_snapshot(&board);
    assert_eq!(
        snap_a, snap_b,
        "in-turn and fallback checks must not mutate cursors or wakes"
    );

    let inbox_txt = fs::read_to_string(cap.join("inbox.txt")).unwrap();
    assert!(
        inbox_txt.contains("pending wakes: 1"),
        "inbox text: {inbox_txt}"
    );
    if case.backlog == 0 {
        assert!(inbox_txt.contains(&f_tok), "inbox text must show F");
    } else {
        // Masking precondition: the inbox page cap hides F, so the fallback is required.
        assert!(
            !inbox_txt.contains(&f_tok),
            "inbox text must not show F behind a 100-message backlog"
        );
    }
    if case.kind == Kind::Lead && f_in_primary {
        let read_txt = fs::read_to_string(cap.join("read.txt")).unwrap();
        assert!(read_txt.contains(&f_tok), "build-channel read must show F");
    }

    if case.backlog > 0 {
        // Backlog sweeps traverse at least three pages from the pre-backlog baseline.
        assert!(
            pages.len() >= 3,
            "expected >= 3 sweep pages, got {}",
            pages.len()
        );
        for i in 1..=case.backlog {
            let t = backlog_tok(case.tag, i);
            assert!(
                swept.iter().any(|m| m.body == t),
                "sweep missing backlog token {t}"
            );
        }
        let expected_total = case.backlog + 1 + usize::from(case.kind == Kind::Director);
        assert_eq!(swept.len(), expected_total, "sweep message count");
        if case.kind == Kind::Director {
            assert!(swept.iter().any(|m| m.id == u0.id));
        }

        let group = inbox_json["unread"]
            .as_array()
            .unwrap()
            .iter()
            .find(|g| g["channel_id"] == fch.as_str())
            .unwrap_or_else(|| panic!("inbox.json has no #{fch} group"));
        let group_msgs = group["messages"].as_array().unwrap();
        assert_eq!(group_msgs.len(), 100, "inbox #{fch} group is capped at 100");
        let group_end = group_msgs.last().unwrap()["id"].as_i64().unwrap();
        if case.kind == Kind::Director {
            assert_eq!(
                group_end, backlog_ids[99],
                "inbox #general page ends at B100"
            );
            assert!(!inbox_txt.contains(&u0_tok), "U0 also masked by the cap");
        } else {
            let (m_cur, _) = merges_before.unwrap();
            let inbox_page_end = board
                .read_messages(Some(&fch), None, Some(m_cur), DISPATCH_PAGE)
                .unwrap()
                .last()
                .unwrap()
                .id;
            assert!(inbox_page_end < f.id);
            assert_eq!(group_end, inbox_page_end);
            assert_eq!(inbox_wakes[0]["channel_id"], fch.as_str());
            assert_eq!(inbox_wakes[0]["message_id"], f.id);

            // Negative resolution: wrong channel or missing channel is unresolved, never clearance.
            let mut wrong_channel = inbox_wakes[0].clone();
            wrong_channel["channel_id"] = Value::from("general");
            assert!(matches!(
                resolve_wake(&bin, &root, &actor, &wrong_channel),
                Resolution::Unresolved(_)
            ));
            let mut no_channel = inbox_wakes[0].clone();
            no_channel.as_object_mut().unwrap().remove("channel_id");
            assert!(matches!(
                resolve_wake(&bin, &root, &actor, &no_channel),
                Resolution::Unresolved(_)
            ));
            assert_eq!(
                board_snapshot(&board),
                snap_a,
                "negative resolution checks must not mutate"
            );
        }
    }

    // ---- 5. Release the armed turn ----------------------------------------------------------
    fs::write(cap.join("release"), "go\n").unwrap();
    wait_until(
        WAIT,
        || sup.active_count() == 0,
        "armed turn worker to exit",
    );
    assert_no_gate_failures(&cap, "after release");
    for id in &pre_wakes {
        assert_eq!(wake_status(&board, &actor, *id), "done");
    }
    let pending = board.list_pending_wakes(Some(&actor)).unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].id, f_wake_id);
    assert_eq!(turn_runs_count_for_actor(&board, &actor), turns_before + 1);

    let cursor_after_release = board.get_cursor(&actor, &fch).unwrap();
    match (case.kind, case.backlog) {
        (_, 0) => {
            let expected = s1.as_ref().map_or(launch_page_snapshot, |m| m.id);
            assert_eq!(cursor_after_release, expected, "cursor after armed turn");
            assert!(f.id > cursor_after_release);
            assert_eq!(board.unread_count_for_channel(&actor, &fch).unwrap(), 1);
        }
        (Kind::Director, _) => {
            assert_eq!(
                cursor_after_release, launch_page_snapshot,
                "cursor stops at B100"
            );
            assert_eq!(
                board.unread_count_for_channel(&actor, &fch).unwrap(),
                22,
                "B101..B120, U0 and F stay unread"
            );
            let remaining: Vec<String> = board
                .read_messages(Some(&fch), None, Some(launch_page_snapshot), DISPATCH_PAGE)
                .unwrap()
                .into_iter()
                .filter(|m| m.author != actor)
                .map(|m| m.body)
                .collect();
            let mut expected: Vec<String> = (101..=120).map(|i| backlog_tok(case.tag, i)).collect();
            expected.push(u0_tok.clone());
            expected.push(f_body.clone());
            assert_eq!(remaining, expected);
            assert!(f.id > cursor_after_release);
            assert!(u0.id > cursor_after_release);
        }
        (Kind::Lead, _) => {
            assert_eq!(board.get_cursor(&actor, &primary).unwrap(), u0.id);
            assert_eq!(board.unread_count_for_channel(&actor, &primary).unwrap(), 0);
            let (m_cur, m_unread) = merges_before.unwrap();
            let pre_existing: i64 = board
                .conn()
                .query_row(
                    "SELECT COUNT(*) FROM messages WHERE channel_id = ?1 AND id <= ?2 AND author != ?3",
                    rusqlite::params![fch, base_fch, actor],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(m_unread, case.backlog as i64 + 1 + pre_existing);
            assert_eq!(board.get_cursor(&actor, &fch).unwrap(), m_cur);
            assert_eq!(
                board.unread_count_for_channel(&actor, &fch).unwrap(),
                m_unread
            );
        }
    }

    // ---- 6. Exactly one follow-up turn delivers F ------------------------------------------
    wait_until_idle(&mut sup, 200);
    assert_eq!(
        turn_runs_count_for_actor(&board, &actor),
        turns_before + 2,
        "exactly one follow-up turn"
    );
    assert!(board.list_pending_wakes(Some(&actor)).unwrap().is_empty());
    assert_eq!(wake_status(&board, &actor, f_wake_id), "done");
    for _ in 0..3 {
        assert_eq!(sup.tick_once().unwrap(), 0);
    }
    assert_no_gate_failures(&cap, "after the follow-up turn");

    let armed: usize = fs::read_to_string(cap.join("armed-turn"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let launch_prompt = fs::read_to_string(cap.join(format!("turn-{armed}.txt"))).unwrap();
    let follow_prompt = fs::read_to_string(cap.join(format!("turn-{}.txt", armed + 1))).unwrap();
    assert!(
        !cap.join(format!("turn-{}.txt", armed + 2)).exists(),
        "no second follow-up turn"
    );

    match (case.kind, case.backlog) {
        (_, 0) => {
            assert!(launch_prompt.contains(&u0_tok));
            assert!(!launch_prompt.contains(&f_tok));
            assert!(follow_prompt.contains(&f_tok));
            for absent in [&u0_tok, &s1_tok, &s2_tok] {
                assert!(
                    !follow_prompt.contains(absent.as_str()),
                    "follow-up prompt must not contain {absent}"
                );
            }
            assert!(board.get_cursor(&actor, &primary).unwrap() >= f.id);
            assert_eq!(board.unread_count_for_channel(&actor, &primary).unwrap(), 0);
        }
        (Kind::Director, _) => {
            assert!(launch_prompt.contains(&backlog_tok(case.tag, 100)));
            assert!(!launch_prompt.contains(&u0_tok));
            assert!(!launch_prompt.contains(&f_tok));
            for i in 101..=120 {
                assert!(!launch_prompt.contains(&backlog_tok(case.tag, i)));
            }
            assert!(follow_prompt.contains(&u0_tok));
            assert!(follow_prompt.contains(&f_tok));
            for i in 101..=120 {
                assert!(follow_prompt.contains(&backlog_tok(case.tag, i)));
            }
            for i in 1..=100 {
                assert!(!follow_prompt.contains(&backlog_tok(case.tag, i)));
            }
            assert_eq!(board.get_cursor(&actor, &fch).unwrap(), f.id);
            assert_eq!(board.unread_count_for_channel(&actor, &fch).unwrap(), 0);
        }
        (Kind::Lead, _) => {
            assert!(launch_prompt.contains(&u0_tok));
            assert!(!launch_prompt.contains(&f_tok));
            assert!(!launch_prompt.contains("BACKLOG-"));
            assert!(follow_prompt.contains(&f_tok));
            assert!(!follow_prompt.contains(&u0_tok));
            assert!(!follow_prompt.contains("BACKLOG-"));
            assert_eq!(board.get_cursor(&actor, &primary).unwrap(), u0.id);
            assert_eq!(board.unread_count_for_channel(&actor, &primary).unwrap(), 0);
            let (m_cur, m_unread) = merges_before.unwrap();
            assert_eq!(board.get_cursor(&actor, &fch).unwrap(), m_cur);
            assert_eq!(
                board.unread_count_for_channel(&actor, &fch).unwrap(),
                m_unread
            );
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------------------------

#[test]
fn director_midturn_user_post_stays_unread_and_drives_one_follow_up_turn() {
    run_midturn_case(Case {
        kind: Kind::Director,
        tag: "d1",
        foreign_author: "user",
        foreign_channel: None,
        interleave: false,
        backlog: 0,
    });
}

#[test]
fn director_midturn_interleaved_self_and_user_posts_keep_foreign_post_unread() {
    run_midturn_case(Case {
        kind: Kind::Director,
        tag: "d2",
        foreign_author: "user",
        foreign_channel: None,
        interleave: true,
        backlog: 0,
    });
}

#[test]
fn lead_midturn_user_post_interleaved_with_self_posts_stays_unread() {
    run_midturn_case(Case {
        kind: Kind::Lead,
        tag: "l3",
        foreign_author: "user",
        foreign_channel: None,
        interleave: true,
        backlog: 0,
    });
}

#[test]
fn lead_midturn_director_post_stays_unread_and_drives_one_follow_up_turn() {
    run_midturn_case(Case {
        kind: Kind::Lead,
        tag: "l4",
        foreign_author: "director",
        foreign_channel: None,
        interleave: false,
        backlog: 0,
    });
}

#[test]
fn lead_midturn_cross_channel_directive_behind_100_message_backlog_is_resolvable_read_only() {
    run_midturn_case(Case {
        kind: Kind::Lead,
        tag: "l5",
        foreign_author: "director",
        foreign_channel: Some("merges"),
        interleave: false,
        backlog: 120,
    });
}

#[test]
fn director_midturn_post_behind_100_message_backlog_stays_unread_past_launch_page() {
    run_midturn_case(Case {
        kind: Kind::Director,
        tag: "d6",
        foreign_author: "user",
        foreign_channel: None,
        interleave: false,
        backlog: 120,
    });
}
