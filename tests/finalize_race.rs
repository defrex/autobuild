#![cfg(unix)]
//! F20 (T-63): a CLI `ab merge complete` and a Supervisor `event.pr_merged` both reach the
//! finalization commit point at the same time; exactly one commits.
//!
//! This test sets the process-wide `AB_TEST_FINALIZE_PAUSE_AT` hook (debug builds), so it lives
//! in its own test binary where no other test can hit the pause.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::json;
use tempfile::TempDir;

use autobuild::board::Board;
use autobuild::config::board_db_path;
use autobuild::service::{PrLinkArg, Service};

mod support;

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}");
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn wait_until(within: Duration, mut f: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + within;
    while Instant::now() < deadline {
        if f() {
            return true;
        }
        thread::sleep(Duration::from_millis(30));
    }
    f()
}

fn svc(root: &Path) -> Service {
    Service::for_repo(root.to_path_buf(), "director".into(), None).unwrap()
}

fn count_msgs(root: &Path, channel: &str, needle: &str) -> usize {
    svc(root)
        .msg_read(channel, None, None, 500)
        .unwrap()
        .iter()
        .filter(|m| m.body.contains(needle))
        .count()
}

#[test]
fn concurrent_cli_and_event_finalization_single_owner() {
    let tmp = TempDir::new().unwrap();
    let side = TempDir::new().unwrap();
    let root = tmp.path().to_path_buf();
    git(&root, &["init", "-q", "-b", "main"]);
    git(&root, &["config", "user.name", "T"]);
    git(&root, &["config", "user.email", "t@t"]);
    fs::write(
        root.join(".gitignore"),
        ".autobuild/\n.agents/\n.claude/\nautobuild.toml\n",
    )
    .unwrap();
    git(&root, &["add", "."]);
    git(&root, &["commit", "-q", "-m", "init"]);

    let script =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake_forge_adapter.py");
    let state = side.path().join("forge-state.json");
    let events = side.path().join("events.jsonl");
    let cmd = json!([
        "python3",
        script,
        "--state-file",
        state,
        "--trace-file",
        side.path().join("trace.jsonl"),
        "--events-file",
        events,
        "--events-cursor-file",
        side.path().join("cursor")
    ]);
    fs::write(
        root.join("autobuild.toml"),
        format!(
            "base_branch = \"main\"\n[director]\nmode = \"interactive\"\n[runtime]\npoll_interval_ms = 50\n[roles.default]\nrunner = \"cmd:true\"\n[verify]\ncommands = [\"true\"]\n\n[forge]\nprovider = \"command\"\ncommand = {cmd}\n"
        ),
    )
    .unwrap();
    let d = svc(&root);
    d.init(false).unwrap();
    let t = d.ticket_create("Feature", "Body", "ready", None).unwrap();
    let b = d.build_start(&t.id, Some("feat"), None).unwrap();
    d.build_update_detailed(
        Some("feat"),
        None,
        None,
        None,
        None,
        Some(PrLinkArg::Set {
            url: Some("https://forge.example/o/r/pull/42".into()),
            number: Some(42),
        }),
    )
    .unwrap();
    // The forge already merged PR #42.
    fs::write(
        &state,
        serde_json::to_string(&json!({"prs": {"42": {
            "number": 42, "url": "https://forge.example/o/r/pull/42", "title": "F",
            "state": "merged", "head_branch": b.branch, "base_branch": "main",
            "head_sha": "abc", "mergeable": true, "merged": true,
            "merge_commit_sha": "f00df00df00d"}}}))
        .unwrap(),
    )
    .unwrap();

    // Commit-point barrier for both executors.
    let pause = side.path().join("pause");
    fs::create_dir_all(&pause).unwrap();
    let spec = format!("before_commit:{}", pause.display());
    // SAFETY: set before any thread of this (single-test) binary reads it.
    unsafe { std::env::set_var("AB_TEST_FINALIZE_PAUSE_AT", &spec) };

    let stop = Arc::new(AtomicBool::new(false));
    let sup = {
        let (root, stop) = (root.clone(), Arc::clone(&stop));
        thread::spawn(move || {
            let cfg = autobuild::config::Config::load(&root).unwrap();
            let mut s = autobuild::supervisor::Supervisor::new(root.clone(), cfg);
            let _ = s.run_until_shutdown(stop);
        })
    };
    let cli = support::ab_command(Path::new(env!("CARGO_BIN_EXE_ab")), &root)
        .args(["--json", "merge", "complete", "feat"])
        .env("AB_ACTOR", "director")
        .env("AB_TEST_FINALIZE_PAUSE_AT", &spec)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    fs::write(
        &events,
        format!(
            "{}\n",
            json!({"notify": "event.pr_merged", "params": {
                "branch": b.branch, "target_branch": "main", "pr_number": 42,
                "merge_commit_sha": "f00df00df00d", "merged_by": "octo"}})
        ),
    )
    .unwrap();

    let paused = || {
        fs::read_dir(&pause)
            .unwrap()
            .filter(|e| {
                e.as_ref()
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .ends_with(".paused")
            })
            .count()
    };
    if !wait_until(Duration::from_secs(30), || paused() == 2) {
        let names: Vec<String> = fs::read_dir(&pause)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        fs::write(pause.join("release"), "").unwrap();
        let out = cli.wait_with_output().unwrap();
        panic!(
            "both executors must reach the commit point: {names:?}; cli {:?}: {} {}",
            out.status,
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }
    fs::write(pause.join("release"), "").unwrap();

    let out = cli.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let db = board_db_path(&root);
    assert!(wait_until(Duration::from_secs(30), || {
        let board = Board::open_and_init(&db).unwrap();
        let build = board.get_build_by_slug("feat").unwrap().unwrap();
        build.status == "merged"
            && board
                .get_build_finalization(&build.id)
                .unwrap()
                .is_some_and(|j| j.is_complete())
    }));
    // Let the supervisor settle any retry before counting.
    thread::sleep(Duration::from_millis(500));
    stop.store(true, Ordering::SeqCst);
    sup.join().unwrap();
    assert_eq!(
        count_msgs(&root, "merges", "Merged `feat`"),
        1,
        "one set of notices"
    );
    assert_eq!(count_msgs(&root, "build-feat", "Merged `feat`"), 1);
}
