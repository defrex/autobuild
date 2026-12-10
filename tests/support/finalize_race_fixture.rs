//! Shared setup for the finalization race tests (`tests/finalize_race.rs`,
//! `tests/finalize_race_cli_loser.rs`).
//!
//! Each binary includes this file with `#[path = "support/finalize_race_fixture.rs"] mod fixture;`
//! and also declares `mod support;` (for [`crate::support::ab_command`]). It is kept out of
//! `support/mod.rs` because every test binary compiles that module.
#![allow(dead_code)]

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde_json::json;
use tempfile::TempDir;

use autobuild::board::finalize::BuildFinalization;
use autobuild::board::{Board, Build};
use autobuild::config::board_db_path;
use autobuild::service::{PrLinkArg, Service};

/// Debug-build pause hook read per process by `finalize::debug_env_hooks`.
pub const PAUSE_ENV: &str = "AB_TEST_FINALIZE_PAUSE_AT";
/// The merge commit SHA the fake forge reports for PR #42.
pub const MERGED_SHA: &str = "f00df00df00d";

/// A temp repo with a fake-forge `autobuild.toml`, a ticket, build `feat` linked to PR #42, and
/// forge state in which PR #42 is already merged.
pub struct Fixture {
    pub tmp: TempDir,
    pub side: TempDir,
    pub root: PathBuf,
    pub events: PathBuf,
    pub branch: String,
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}");
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

pub fn svc(root: &Path) -> Service {
    crate::support::service_for_repo(root.to_path_buf(), "director".into(), None).unwrap()
}

pub fn setup() -> Fixture {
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
            "merge_commit_sha": MERGED_SHA}}}))
        .unwrap(),
    )
    .unwrap();
    Fixture {
        tmp,
        side,
        root,
        events,
        branch: b.branch,
    }
}

impl Fixture {
    /// Creates (and returns) a fresh pause-barrier directory under the side dir.
    pub fn barrier(&self, name: &str) -> PathBuf {
        let dir = self.side.path().join(name);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Delivers `event.pr_merged` for PR #42 to the Supervisor's forge event stream.
    pub fn write_pr_merged_event(&self) {
        fs::write(
            &self.events,
            format!(
                "{}\n",
                json!({"notify": "event.pr_merged", "params": {
                    "branch": self.branch, "target_branch": "main", "pr_number": 42,
                    "merge_commit_sha": MERGED_SHA, "merged_by": "octo"}})
            ),
        )
        .unwrap();
    }

    /// `ab --json merge complete feat` as the director, with piped stdout/stderr and every
    /// inherited `AB_*` variable (including [`PAUSE_ENV`]) removed.
    pub fn merge_complete_cmd(&self) -> Command {
        let mut cmd = crate::support::ab_command(Path::new(env!("CARGO_BIN_EXE_ab")), &self.root);
        cmd.args(["--json", "merge", "complete", "feat"])
            .env("AB_ACTOR", "director")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        cmd
    }

    pub fn board(&self) -> Board {
        Board::open_and_init(&board_db_path(&self.root)).unwrap()
    }

    pub fn build(&self) -> Build {
        self.board().get_build_by_slug("feat").unwrap().unwrap()
    }

    pub fn journal(&self) -> Option<BuildFinalization> {
        let board = self.board();
        let build = board.get_build_by_slug("feat").unwrap().unwrap();
        board.get_build_finalization(&build.id).unwrap()
    }

    /// Holder of the active `finalize:feat` claim lease, if any.
    pub fn claim_holder(&self) -> Option<String> {
        self.board()
            .get_active_lease("finalize:feat")
            .unwrap()
            .map(|l| l.holder)
    }

    pub fn count_msgs(&self, channel: &str, needle: &str) -> usize {
        svc(&self.root)
            .msg_read(channel, None, None, 500)
            .unwrap()
            .iter()
            .filter(|m| m.body.contains(needle))
            .count()
    }

    /// Number of `Merged \`feat\`` notices in `#merges` and `#build-feat`.
    pub fn notice_counts(&self) -> (usize, usize) {
        (
            self.count_msgs("merges", "Merged `feat`"),
            self.count_msgs("build-feat", "Merged `feat`"),
        )
    }
}

pub fn wait_until(within: Duration, mut f: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + within;
    while Instant::now() < deadline {
        if f() {
            return true;
        }
        thread::sleep(Duration::from_millis(30));
    }
    f()
}

/// File names in a pause-barrier directory.
pub fn barrier_entries(dir: &Path) -> Vec<String> {
    fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect()
}

/// Number of processes currently paused at `dir` (`<pid>.paused` markers).
pub fn paused(dir: &Path) -> usize {
    barrier_entries(dir)
        .iter()
        .filter(|n| n.ends_with(".paused"))
        .count()
}

pub fn release(dir: &Path) {
    fs::write(dir.join("release"), "").unwrap();
}

/// Reads a child pipe to EOF on its own thread.
fn drain(mut pipe: impl Read + Send + 'static) -> JoinHandle<Vec<u8>> {
    thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = pipe.read_to_end(&mut buf);
        buf
    })
}

/// Unwind guard for the race tests' live resources: pause barriers, the in-process Supervisor
/// thread and an `ab` child process.
///
/// Install it **before** spawning anything (resources are spawned through it), and declare it
/// after the [`Fixture`] so it drops first, while the temp dirs still exist. `Drop` is
/// best-effort and never panics:
/// 1. writes `release` into every barrier dir (a paused executor never sees `stop`);
/// 2. kills **and reaps** a still-owned child, then joins its pipe readers (bounded);
/// 3. stops and joins the Supervisor, ignoring its result.
///
/// The happy path ends with [`RaceGuard::finish`], which propagates a Supervisor panic.
pub struct RaceGuard {
    release_dirs: Vec<PathBuf>,
    child: Option<Child>,
    /// Pipe readers for the child's `[stdout, stderr]`.
    readers: [Option<JoinHandle<Vec<u8>>>; 2],
    stop: Arc<AtomicBool>,
    sup: Option<JoinHandle<()>>,
}

impl RaceGuard {
    pub fn new(release_dirs: Vec<PathBuf>) -> Self {
        Self {
            release_dirs,
            child: None,
            readers: [None, None],
            stop: Arc::new(AtomicBool::new(false)),
            sup: None,
        }
    }

    /// Spawns the Supervisor (`run_until_shutdown`) on a thread owned by the guard.
    pub fn spawn_supervisor(&mut self, root: &Path) {
        assert!(self.sup.is_none(), "supervisor already running");
        let (root, stop) = (root.to_path_buf(), Arc::clone(&self.stop));
        self.sup = Some(thread::spawn(move || {
            let cfg = autobuild::config::Config::load(&root).unwrap();
            let mut s = autobuild::supervisor::Supervisor::new(root.clone(), cfg);
            let _ = s.run_until_shutdown(stop);
        }));
    }

    /// Spawns `cmd` as the guarded child; the guard owns it until [`RaceGuard::wait_child`]
    /// reaps it.
    pub fn spawn_child(&mut self, cmd: &mut Command) {
        assert!(self.child.is_none(), "a child is already running");
        self.child = Some(cmd.spawn().expect("spawn ab"));
    }

    pub fn child_running(&mut self) -> bool {
        self.child
            .as_mut()
            .is_some_and(|c| matches!(c.try_wait(), Ok(None)))
    }

    /// Waits up to `within` for the guarded child to exit, draining its pipes on reader threads.
    /// Ownership stays with the guard until the child has exited and been reaped; on timeout this
    /// panics and `Drop` kills and reaps the child and joins the readers.
    pub fn wait_child(&mut self, within: Duration) -> Output {
        let child = self.child.as_mut().expect("no guarded child");
        let (out, err) = (child.stdout.take(), child.stderr.take());
        self.readers = [out.map(drain), err.map(drain)];
        let deadline = Instant::now() + within;
        let status = loop {
            let child = self.child.as_mut().expect("no guarded child");
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(20)),
                Ok(None) => panic!("`ab` child did not exit within {within:?}"),
                Err(e) => panic!("try_wait on `ab` child: {e}"),
            }
        };
        // `try_wait` returned the status, so the child is reaped.
        self.child = None;
        let [out, err] = std::mem::take(&mut self.readers)
            .map(|r| r.map(|h| h.join().unwrap_or_default()).unwrap_or_default());
        Output {
            status,
            stdout: out,
            stderr: err,
        }
    }

    fn release_all(&self) {
        for d in &self.release_dirs {
            let _ = fs::write(d.join("release"), "");
        }
    }

    /// Happy-path teardown: releases every barrier, stops the Supervisor and joins it,
    /// re-raising a Supervisor panic.
    pub fn finish(mut self) {
        assert!(self.child.is_none(), "guarded child was never reaped");
        self.release_all();
        self.stop.store(true, Ordering::SeqCst);
        if let Some(sup) = self.sup.take()
            && let Err(panic) = sup.join()
        {
            std::panic::resume_unwind(panic);
        }
    }
}

impl Drop for RaceGuard {
    fn drop(&mut self) {
        self.release_all();
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        // The child is dead and reaped, so its pipes are at EOF unless a grandchild still holds
        // them; never block teardown on that.
        let deadline = Instant::now() + Duration::from_secs(5);
        for r in std::mem::take(&mut self.readers).into_iter().flatten() {
            while !r.is_finished() && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(10));
            }
            if r.is_finished() {
                let _ = r.join();
            }
        }
        self.stop.store(true, Ordering::SeqCst);
        if let Some(sup) = self.sup.take() {
            let _ = sup.join();
        }
    }
}
