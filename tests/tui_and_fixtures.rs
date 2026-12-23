use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{OnceLock, mpsc as std_mpsc};
use std::thread;
use std::time::{Duration, Instant};

use autobuild::board::Board;
use autobuild::config::{Config, board_db_path, state_dir};
use tempfile::TempDir;

mod support;

const SUBPROCESS_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(10);

fn ab_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_ab"))
}

fn init_temp_git_repo() -> TempDir {
    let dir = TempDir::new().expect("create temp git repo");
    let run = |args: &[&str]| {
        let out = Command::new("git")
            .args(args)
            .current_dir(dir.path())
            .output()
            .expect("run git");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    };
    run(&["init", "-b", "main-v2"]);
    run(&["config", "user.name", "Autobuild Test"]);
    run(&["config", "user.email", "test@example.com"]);
    fs::write(dir.path().join("README.md"), "# test\n").unwrap();
    fs::write(
        dir.path().join("autobuild.toml"),
        Config::default_toml("main-v2", &[]),
    )
    .unwrap();
    run(&["add", "."]);
    run(&["commit", "-m", "initial"]);
    dir
}

/// Returns a cached directory containing failing stubs for real CLI runners (`claude`, `codex`,
/// `agy`) so isolated `ab` subprocess tests never silently invoke a host LLM CLI.
fn failing_runner_stub_dir() -> &'static Path {
    static STUB_DIR: OnceLock<TempDir> = OnceLock::new();
    STUB_DIR
        .get_or_init(|| {
            let dir = TempDir::new().expect("create failing runner stub dir");
            for name in ["claude", "codex", "agy"] {
                let path = dir.path().join(name);
                support::write_exec(
                    &path,
                    "#!/bin/sh\necho \"ERROR: real CLI runner '$0' invoked unexpectedly during isolated test\" >&2\nexit 97\n",
                );
            }
            dir
        })
        .path()
}

/// Builds an isolated `ab` command that strips inherited `AB_*` vars and applies explicit
/// `extra_env` overrides, with deterministic non-TTY stdio (`stdin(Stdio::null())`).
fn build_isolated_ab_command_from_env<I, K, V>(
    workdir: &Path,
    args: &[&str],
    parent_env: I,
    extra_env: &[(&str, &OsStr)],
) -> Command
where
    I: IntoIterator<Item = (K, V)>,
    K: AsRef<OsStr>,
    V: AsRef<OsStr>,
{
    let canonical_dir = fs::canonicalize(workdir).expect("canonicalize workdir");
    let mut cmd = support::sanitized_command_from_env(ab_bin(), parent_env);
    cmd.env("AB_NO_UPDATE_CHECK", "1");
    // Never resolves the user's real state home (build worktree root, runtime.md §3).
    cmd.env("XDG_STATE_HOME", support::test_state_home(&canonical_dir));
    let parent_path: Option<OsString> = cmd
        .get_envs()
        .find(|(k, _)| *k == OsStr::new("PATH"))
        .and_then(|(_, v)| v.map(OsStr::to_os_string));
    let stub_dir = failing_runner_stub_dir();
    let guarded_path = match parent_path {
        Some(existing) if !existing.is_empty() => {
            let mut paths = vec![stub_dir.to_path_buf()];
            paths.extend(std::env::split_paths(&existing));
            std::env::join_paths(paths).expect("join guarded PATH")
        }
        _ => stub_dir.as_os_str().to_os_string(),
    };
    cmd.args(args)
        .current_dir(&canonical_dir)
        .env("PATH", guarded_path);
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    cmd
}

struct ChildGuard {
    child: Option<Child>,
}

impl ChildGuard {
    fn new(child: Child) -> Self {
        Self { child: Some(child) }
    }

    fn take_stderr(&mut self) -> std::process::ChildStderr {
        self.child
            .as_mut()
            .expect("child already reaped")
            .stderr
            .take()
            .expect("child stderr piped")
    }

    fn try_wait(&mut self) -> Option<std::process::ExitStatus> {
        self.child
            .as_mut()
            .expect("child already reaped")
            .try_wait()
            .expect("try_wait on subprocess")
    }

    fn stop_and_wait_bounded(&mut self, timeout: Duration) -> std::process::ExitStatus {
        let mut child = self.child.take().expect("child already reaped");
        let pid = child.id();
        send_sigint(pid);
        let deadline = Instant::now() + timeout;
        loop {
            match child.try_wait() {
                Ok(Some(status)) => return status,
                Ok(None) => {
                    if Instant::now() >= deadline {
                        let _ = child.kill();
                        let _ = child.wait();
                        panic!(
                            "subprocess (pid={pid}) did not exit within {timeout:?} after SIGINT (killed)"
                        );
                    }
                    thread::sleep(Duration::from_millis(25));
                }
                Err(err) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    panic!("try_wait failed on subprocess (pid={pid}): {err}");
                }
            }
        }
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            if matches!(child.try_wait(), Ok(None) | Err(_)) {
                let _ = child.kill();
            }
            let _ = child.wait();
        }
    }
}

fn send_sigint(pid: u32) {
    let status = Command::new("kill")
        .args(["-INT", &pid.to_string()])
        .status()
        .expect("invoke kill -INT");
    assert!(status.success(), "kill -INT {pid} failed");
}

fn spawn_stderr_collector(
    stderr: std::process::ChildStderr,
) -> (std_mpsc::Receiver<String>, thread::JoinHandle<Vec<String>>) {
    let (tx, rx) = std_mpsc::channel();
    let handle = thread::spawn(move || {
        let mut all = Vec::new();
        let reader = BufReader::new(stderr);
        for line in reader.lines().map_while(Result::ok) {
            let _ = tx.send(line.clone());
            all.push(line);
        }
        all
    });
    (rx, handle)
}

fn wait_for_stderr_match<T, F>(
    child: &mut ChildGuard,
    rx: &std_mpsc::Receiver<String>,
    timeout: Duration,
    mut matcher: F,
) -> T
where
    F: FnMut(&str) -> Option<T>,
{
    let deadline = Instant::now() + timeout;
    let mut seen = Vec::new();
    while Instant::now() < deadline {
        match rx.recv_timeout(Duration::from_millis(50)) {
            Ok(line) => {
                if let Some(matched) = matcher(&line) {
                    return matched;
                }
                seen.push(line);
            }
            Err(std_mpsc::RecvTimeoutError::Timeout) => {
                if let Some(status) = child.try_wait() {
                    while let Ok(line) = rx.try_recv() {
                        if let Some(matched) = matcher(&line) {
                            return matched;
                        }
                        seen.push(line);
                    }
                    panic!(
                        "subprocess exited early ({status}) before expected stderr line; stderr={seen:?}"
                    );
                }
            }
            Err(std_mpsc::RecvTimeoutError::Disconnected) => {
                panic!("subprocess stderr closed before expected line; stderr={seen:?}");
            }
        }
    }
    panic!("timed out after {timeout:?} waiting for expected stderr line; stderr={seen:?}");
}

#[test]
fn fixture_dump_frame_works_outside_git_and_isolates_decoy_repo() {
    // 1. Clean non-git TempDir + decoy git repo pointed to by AB_REPO_ROOT / AB_ACTOR / AB_BUILD.
    let non_git = TempDir::new().unwrap();
    let decoy_repo = init_temp_git_repo();
    let decoy_canonical = fs::canonicalize(decoy_repo.path()).unwrap();

    let decoy_env: Vec<(&str, &OsStr)> = vec![
        ("AB_REPO_ROOT", decoy_canonical.as_os_str()),
        ("AB_ACTOR", OsStr::new("director")),
        ("AB_BUILD", OsStr::new("decoy-build")),
    ];

    // Default showcase fixture at 120x40
    let out_120 = build_isolated_ab_command_from_env(
        non_git.path(),
        &["ui", "--fixture", "--dump-frame", "120x40"],
        std::env::vars_os(),
        &decoy_env,
    )
    .output()
    .unwrap();
    assert!(
        out_120.status.success(),
        "ab ui --fixture --dump-frame failed: {}",
        String::from_utf8_lossy(&out_120.stderr)
    );
    let frame_120 = String::from_utf8(out_120.stdout).unwrap();
    assert!(frame_120.contains(&format!("Autobuild {}", env!("CARGO_PKG_VERSION"))));
    assert!(frame_120.contains("[FIXTURE: showcase]"));
    assert!(frame_120.contains(" Agents "));
    assert!(!frame_120.contains("[Web:"));
    assert!(!frame_120.contains("Agents ("));
    assert!(!frame_120.contains("window:"));
    assert!(!frame_120.contains("[*] "));
    assert!(frame_120.contains("  CHANNEL "));
    // Ticket rows are labelled by their channel id (ADR 029), never the ticket title.
    let builds_line = |needle: &str| {
        frame_120
            .lines()
            .find(|l| l.contains(needle))
            .unwrap_or_else(|| panic!("missing ticket row {needle:?}:\n{frame_120}"))
            .to_string()
    };
    let parent_row = builds_line("◈ #t-105-observability-v2");
    assert!(parent_row.contains("(1/3)"), "{parent_row}");
    assert!(parent_row.contains("COLLECTING"), "{parent_row}");
    let child_row = builds_line("├─#t-102-streaming-log-tailer");
    assert!(child_row.contains("● coder"), "{child_row}");
    assert!(!frame_120.contains("Observability v2 integration"));
    assert!(frame_120.contains("Dashboard"));
    assert!(frame_120.contains("Channels"));
    assert!(frame_120.contains("NEEDS YOUR INPUT"));
    // Unified `#general` frame with `Pinned · HH:MM` on the right and no background working badge.
    assert!(frame_120.contains("┌ #general ─"));
    assert!(frame_120.contains("Pinned · "));
    assert!(!frame_120.contains("┌ Briefing ─"));
    assert!(!frame_120.contains("┌ @director ─"));
    assert!(!frame_120.contains("● working"));
    assert!(!frame_120.contains("last seen"));

    // Scripted keys at 80x24: `j,Tab` zooms out and moves focus to `#general` (stacked vertically on narrow width).
    let out_80 = build_isolated_ab_command_from_env(
        non_git.path(),
        &[
            "ui",
            "--fixture",
            "--dump-frame",
            "80x24",
            "--keys",
            "j,Tab",
        ],
        std::env::vars_os(),
        &decoy_env,
    )
    .output()
    .unwrap();
    assert!(
        out_80.status.success(),
        "ab ui --fixture --dump-frame --keys failed: {}",
        String::from_utf8_lossy(&out_80.stderr)
    );
    let frame_80 = String::from_utf8(out_80.stdout).unwrap();
    assert!(frame_80.contains("Pinned · "));
    assert!(!frame_80.contains("[*] "));
    assert_ne!(frame_120, frame_80);

    // Empty fixture scenario at 100x30
    let out_empty = build_isolated_ab_command_from_env(
        non_git.path(),
        &["ui", "--fixture", "empty", "--dump-frame", "100x30"],
        std::env::vars_os(),
        &decoy_env,
    )
    .output()
    .unwrap();
    assert!(
        out_empty.status.success(),
        "ab ui --fixture empty --dump-frame failed: {}",
        String::from_utf8_lossy(&out_empty.stderr)
    );
    let frame_empty = String::from_utf8(out_empty.stdout).unwrap();
    assert!(frame_empty.contains("[FIXTURE: empty]"));
    assert!(frame_empty.contains(" Agents "));
    assert!(!frame_empty.contains("Agents ("));
    assert!(!frame_empty.contains("[*] "));
    assert!(frame_empty.contains("(no agents running — post in #general below)"));
    assert!(frame_empty.contains("Nothing needs your input"));

    // Neither cwd nor decoy repo's `.autobuild/` was created or touched.
    assert!(
        !state_dir(non_git.path()).exists(),
        "non-git cwd must not have .autobuild created by --fixture"
    );
    assert!(
        !state_dir(&decoy_canonical).exists(),
        "decoy AB_REPO_ROOT must not have .autobuild created by --fixture"
    );

    // 2. Also verify against a pre-initialized decoy repo: existing Board stays untouched.
    let mut decoy_board = Board::open_and_init(&board_db_path(&decoy_canonical)).unwrap();
    let _ = decoy_board
        .post_message("general", None, "director", "Decoy baseline", &[])
        .unwrap();
    let snap_before = decoy_board.change_snapshot("user").unwrap();
    drop(decoy_board);

    let out_in_repo = build_isolated_ab_command_from_env(
        &decoy_canonical,
        &["ui", "--fixture", "--dump-frame", "100x30"],
        std::env::vars_os(),
        &decoy_env,
    )
    .output()
    .unwrap();
    assert!(out_in_repo.status.success());
    let frame_in_repo = String::from_utf8(out_in_repo.stdout).unwrap();
    assert!(frame_in_repo.contains("[FIXTURE: showcase]"));
    assert!(!frame_in_repo.contains("Decoy baseline"));

    let decoy_after = Board::open(&board_db_path(&decoy_canonical)).unwrap();
    let snap_after = decoy_after.change_snapshot("user").unwrap();
    assert_eq!(
        snap_before, snap_after,
        "pre-initialized decoy repo Board must remain completely untouched"
    );
}

/// T-47: headless `--fixture --dump-frame` uses a fixed clock shared by the fixture builder
/// and the renderer, so dumps from separate processes are byte-identical. Covers the default
/// frame, an opened agent feed (`RUNNING · elapsed` + HH:MM chat lines), and clock-sensitive
/// zoom/pan key replay under two host `TZ` values (the fixture stores a fixed UTC display
/// zone), and asserts fixed-time evidence rather than mere equality.
#[test]
fn fixture_dump_frame_is_byte_identical_across_processes() {
    let workdir = TempDir::new().unwrap();
    let dump_in = |tz: &str, keys: Option<&str>| -> String {
        let env: Vec<(&str, &OsStr)> = vec![("TZ", OsStr::new(tz))];
        let mut args = vec!["ui", "--fixture", "--no-sim", "--dump-frame", "160x50"];
        if let Some(k) = keys {
            args.extend(["--keys", k]);
        }
        let out =
            build_isolated_ab_command_from_env(workdir.path(), &args, std::env::vars_os(), &env)
                .output()
                .unwrap();
        assert!(
            out.status.success(),
            "ab {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    };
    // Separate processes under different host `TZ` values: the fixture stores a fixed UTC
    // display zone, so the frames (including absolute HH:MM) must not differ.
    let assert_identical = |keys: Option<&str>| -> String {
        let a = dump_in("UTC", keys);
        let b = dump_in("Asia/Kolkata", keys);
        assert_eq!(
            a, b,
            "separate-process dumps differ for keys {keys:?}:\n--- a ---\n{a}\n--- b ---\n{b}"
        );
        a
    };

    // Default frame: `#general` pinned summary and chat lines render at the fixed clock
    // (FIXTURE_FIXED_NOW = 2026-01-15T12:00:30Z) in the fixture's stored UTC display zone.
    let home = assert_identical(None);
    assert!(home.contains("[FIXTURE: showcase]"), "{home}");
    assert!(home.contains("Pinned · 12:00"), "{home}");
    assert!(home.contains("12:00 director"), "{home}");
    assert!(home.contains("-15m"), "{home}");

    // Agent feed for the live coder turn (first AGENTS entry after 18 channels and the
    // `@director` DM).
    let agent_keys = format!("f{}", ",j".repeat(19));
    let agent = assert_identical(Some(&agent_keys));
    assert!(
        agent.contains("@coder:t-102-streaming-log-tailer [RUNNING · 05:30"),
        "agent feed must be open with fixed-clock elapsed:\n{agent}"
    );
    assert!(
        agent.contains("runner: agy · model: gemini-2.5-pro"),
        "{agent}"
    );
    assert!(
        agent.contains("● @director                00:00"),
        "{agent}"
    );
    // Parsed stream: coalesced `text_delta` frames, a compact edit, a failed command, and
    // no per-step usage rows.
    assert!(agent.contains("✓ Edit  src/tui/data.rs · 12ms"), "{agent}");
    assert!(
        !agent.contains("    + const MAX_LIVE_EVENTS: usize = 300;"),
        "{agent}"
    );
    assert!(agent.contains("✗ Run  cargo test tailer · 4.2s"), "{agent}");
    assert!(
        agent.contains("Implementing incremental offset reader with partial-line"),
        "{agent}"
    );
    assert!(!agent.contains("[usage]"), "{agent}");

    // The next AGENTS entry is the `claude` `stream-json` coder: `tool_result`s recover their
    // tool names from the calls.
    let claude_keys = format!("f{}", ",j".repeat(20));
    let claude = assert_identical(Some(&claude_keys));
    assert!(
        claude.contains("@coder:t-109-worktree-gc-sweep [RUNNING · 04:50"),
        "{claude}"
    );
    assert!(
        claude.contains("runner: claude · model: claude-opus-5-5"),
        "{claude}"
    );
    assert!(claude.contains("✓ Read"), "{claude}");
    assert!(claude.contains("✗ Bash"), "{claude}");
    assert!(claude.contains("✓ Edit  src/worktree.rs"), "{claude}");
    assert!(!claude.contains("error[E0425]"), "{claude}");
    assert!(!claude.contains("✓ tool"), "{claude}");
    assert!(!claude.contains("[usage]"), "{claude}");

    // Opening the seeded `@director` DM from the New chat picker (ADR 025).
    let dm = assert_identical(Some("ctrl+n,d,i,r,e,Enter"));
    assert!(dm.contains("┌ @director ─"), "{dm}");
    assert!(dm.contains("Only the T-6 merge window"), "{dm}");
    assert!(dm.contains(" CHATS"), "{dm}");
    let picker = assert_identical(Some("ctrl+n"));
    assert!(picker.contains("New chat"), "{picker}");
    assert!(
        picker.contains("REPO AGENTS") && picker.contains("BUILD LEADS"),
        "{picker}"
    );

    // Clock-sensitive key replay: zoom in to 5m then pan left twice (window -7m..-2m).
    let zoomed = assert_identical(Some("[,Left,Left"));
    let header = zoomed
        .lines()
        .find(|l| l.contains("CHANNEL") && l.contains("STATUS"))
        .unwrap_or_else(|| panic!("missing Gantt header:\n{zoomed}"));
    assert!(
        header.contains("-7m") && header.trim_end().ends_with("-2m│"),
        "{header}"
    );
    let zoomed_out = assert_identical(Some("]"));
    assert!(zoomed_out.contains("-30m"), "{zoomed_out}");
}

/// ADR 027 §5: headless renders offer every built-in chat harness regardless of `PATH` (so
/// fixture frames are deterministic), the model step follows, and starting a chat stays local.
#[test]
fn fixture_new_chat_picker_lists_every_harness_regardless_of_path() {
    let workdir = TempDir::new().unwrap();
    let env: Vec<(&str, &OsStr)> = vec![
        ("TZ", OsStr::new("UTC")),
        ("PATH", OsStr::new("/usr/bin:/bin")),
    ];
    let dump = |keys: &str| -> String {
        let args = [
            "ui",
            "--fixture",
            "showcase",
            "--no-sim",
            "--dump-frame",
            "120x40",
            "--keys",
            keys,
        ];
        let out =
            build_isolated_ab_command_from_env(workdir.path(), &args, std::env::vars_os(), &env)
                .output()
                .unwrap();
        assert!(
            out.status.success(),
            "ab {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    };
    let picker = dump("ctrl+n");
    for needle in ["NEW AGENT", "+ Claude Code", "+ Codex", "+ Antigravity"] {
        assert!(picker.contains(needle), "missing {needle:?}:\n{picker}");
    }
    assert_eq!(picker, dump("ctrl+n"), "byte-identical across processes");

    let step = dump("ctrl+n,c,l,a,Enter");
    assert!(step.contains("New chat · Claude Code"), "{step}");
    assert!(step.contains("MODEL"), "{step}");
    assert!(step.contains("Model:"), "{step}");

    let chat = dump("ctrl+n,c,l,a,Enter,Enter");
    assert!(chat.contains("@claude-1 · claude default"), "{chat}");
    assert!(
        chat.contains("Ctrl-X: archive"),
        "composer focused:\n{chat}"
    );
}

/// T-74: `Ctrl+R` toggles the Verify Receipt from the focused `#<slug>` composer without
/// typing into it, and the channel's draft survives the toggle and a sidebar round trip.
#[test]
fn fixture_ctrl_r_receipt_toggle_and_per_channel_draft_survive_switches() {
    let workdir = TempDir::new().unwrap();
    let env: Vec<(&str, &OsStr)> = vec![("TZ", OsStr::new("UTC"))];
    let dump = |keys: &str| -> String {
        let args = [
            "ui",
            "--fixture",
            "--no-sim",
            "--dump-frame",
            "160x50",
            "--keys",
            keys,
        ];
        let out =
            build_isolated_ab_command_from_env(workdir.path(), &args, std::env::vars_os(), &env)
                .output()
                .unwrap();
        assert!(
            out.status.success(),
            "ab {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    };

    // `#t-104-sqlite-wal-checkpoint` (the showcase's ready receipt) is the 9th channel
    // (after the repo channels and `#user-feedback`).
    let to_t104 = format!("f{}", ",j".repeat(8));
    let typed = dump(&format!("{to_t104},i,x,y"));
    assert!(
        typed.contains("┌ #t-104-sqlite-wal-checkpoint ─"),
        "{typed}"
    );
    assert!(typed.contains("> xy"), "{typed}");
    assert!(typed.contains(" ^R receipt ┘"), "{typed}");
    assert!(
        typed.lines().last().unwrap().contains("Ctrl-R: receipt"),
        "{typed}"
    );

    // 1. Ctrl+R from the focused composer opens the receipt; nothing is typed.
    let receipt = dump(&format!("{to_t104},i,x,y,ctrl+r"));
    assert!(receipt.contains("[Verify Receipt]"), "{receipt}");
    assert!(receipt.contains(" v messages ┘"), "{receipt}");
    assert!(receipt.contains("cargo fmt --check"), "{receipt}");
    assert!(!receipt.contains("> xy"), "{receipt}");
    assert!(!receipt.contains("xyr"), "{receipt}");

    // 2. Ctrl+R back, Tab to the sidebar, leave the channel: the next one has no draft.
    let other = dump(&format!("{to_t104},i,x,y,ctrl+r,ctrl+r,Tab,j"));
    assert!(other.contains("┌ #t-105-observability-v2 ─"), "{other}");
    assert!(!other.contains("> xy"), "{other}");
    assert!(!other.contains("├─ draft ─"), "{other}");

    // ...and coming back restores the draft, tagged while the sidebar keeps focus.
    let back = dump(&format!("{to_t104},i,x,y,ctrl+r,ctrl+r,Tab,j,k"));
    assert!(back.contains("┌ #t-104-sqlite-wal-checkpoint ─"), "{back}");
    assert!(!back.contains("[Verify Receipt]"), "{back}");
    assert!(back.contains("├─ draft ─"), "{back}");
    assert!(back.contains("> xy"), "{back}");
    assert!(back.contains(" v receipt ┘"), "{back}");
    assert_eq!(
        back.lines().last().unwrap().trim_end(),
        "Tab: pane  v: receipt  Esc: tabs  q: quit"
    );
}

#[test]
fn dump_frame_against_real_initialized_board_renders_and_stays_read_only() {
    let repo = init_temp_git_repo();
    let canonical = fs::canonicalize(repo.path()).unwrap();

    let mut board = Board::open_and_init(&board_db_path(&canonical)).unwrap();
    let build = board
        .create_build(
            "t-77-real-board-check",
            None,
            "main-v2",
            "ab/t-77-real-board-check",
            "/tmp/wt/t-77",
            Some("1234567890abcdef"),
            20,
        )
        .unwrap();
    board
        .update_build_fields(
            &build.slug,
            Some("active"),
            Some("review"),
            Some("Awaiting code review"),
            None,
            None,
        )
        .unwrap();
    let _ = board
        .post_message(
            "t-77-real-board-check",
            None,
            "coder:t-77-real-board-check",
            "Real board message for dump-frame",
            &[],
        )
        .unwrap();
    let unreads_before = board.list_channel_unreads("user").unwrap();
    let wakes_before = board.list_pending_wakes(None).unwrap().len();
    drop(board);

    let out = build_isolated_ab_command_from_env(
        &canonical,
        // The Channels tab, then the build's channel after the four repo channels.
        &["ui", "--dump-frame", "110x32", "--keys", "3,j,j,j,j"],
        std::env::vars_os(),
        &[("AB_REPO_ROOT", canonical.as_os_str())],
    )
    .output()
    .unwrap();
    assert!(
        out.status.success(),
        "ab ui --dump-frame on real board failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let frame = String::from_utf8(out.stdout).unwrap();
    assert!(frame.contains("t-77-real-board-check"));
    assert!(frame.contains("#t-77-real-board-check"));
    assert!(frame.contains("Real board message for dump-frame"));
    assert!(!frame.contains("[FIXTURE:"));

    let board_after = Board::open(&board_db_path(&canonical)).unwrap();
    assert_eq!(
        board_after.list_channel_unreads("user").unwrap(),
        unreads_before
    );
    assert_eq!(
        board_after.list_pending_wakes(None).unwrap().len(),
        wakes_before
    );
}

#[test]
fn non_tty_behavior_for_ab_up_and_ab_ui() {
    let repo = init_temp_git_repo();
    let canonical = fs::canonicalize(repo.path()).unwrap();
    let env_root: Vec<(&str, &OsStr)> = vec![("AB_REPO_ROOT", canonical.as_os_str())];

    // 1. Default `ab up` on non-TTY: emits fallback notice and supervises headless.
    {
        let mut cmd =
            build_isolated_ab_command_from_env(&canonical, &["up"], std::env::vars_os(), &env_root);
        let mut child = ChildGuard::new(cmd.spawn().expect("spawn ab up"));
        let (rx, stderr_handle) = spawn_stderr_collector(child.take_stderr());
        wait_for_stderr_match(&mut child, &rx, Duration::from_secs(10), |line| {
            line.contains("[ab up] supervising ").then_some(())
        });
        let status = child.stop_and_wait_bounded(SUBPROCESS_SHUTDOWN_TIMEOUT);
        assert!(status.success());
        let lines = stderr_handle.join().unwrap();
        assert!(
            lines
                .iter()
                .any(|l| l.contains("falling back to headless stderr mode")),
            "expected non-TTY fallback notice, got: {lines:?}"
        );
    }

    // 2. Explicit `ab up --tui` on non-TTY: fails fast with TTY error.
    {
        let out = build_isolated_ab_command_from_env(
            &canonical,
            &["up", "--tui"],
            std::env::vars_os(),
            &env_root,
        )
        .output()
        .unwrap();
        assert!(
            !out.status.success(),
            "expected `ab up --tui` to fail on non-TTY"
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("TTY"),
            "expected TTY error message, got: {stderr}"
        );
    }

    // 3. `ab up --no-ui` on non-TTY: no fallback notice.
    {
        let mut cmd = build_isolated_ab_command_from_env(
            &canonical,
            &["up", "--no-ui"],
            std::env::vars_os(),
            &env_root,
        );
        let mut child = ChildGuard::new(cmd.spawn().expect("spawn ab up --no-ui"));
        let (rx, stderr_handle) = spawn_stderr_collector(child.take_stderr());
        wait_for_stderr_match(&mut child, &rx, Duration::from_secs(10), |line| {
            line.contains("[ab up] supervising ").then_some(())
        });
        let status = child.stop_and_wait_bounded(SUBPROCESS_SHUTDOWN_TIMEOUT);
        assert!(status.success());
        let lines = stderr_handle.join().unwrap();
        assert!(
            !lines
                .iter()
                .any(|l| l.contains("falling back to headless stderr mode")),
            "expected no fallback notice with --no-ui, got: {lines:?}"
        );
    }

    // 4. Removed Web UI flags are rejected by the CLI parser.
    for args in [&["up", "--web"][..], &["ui", "--web"]] {
        let out =
            build_isolated_ab_command_from_env(&canonical, args, std::env::vars_os(), &env_root)
                .output()
                .unwrap();
        assert!(!out.status.success(), "expected `ab {args:?}` to fail");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("unexpected argument"),
            "expected clap rejection for {args:?}, got: {stderr}"
        );
    }

    // 5. Standalone `ab ui` on non-TTY: fails fast recommending `--dump-frame`.
    {
        let out =
            build_isolated_ab_command_from_env(&canonical, &["ui"], std::env::vars_os(), &env_root)
                .output()
                .unwrap();
        assert!(!out.status.success(), "expected `ab ui` to fail on non-TTY");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains("TTY"));
        assert!(stderr.contains("--dump-frame"));
        assert!(!stderr.contains("--web"));
    }
}

/// Headless `--dump-frame` must never probe the OS clipboard, even when `ctrl+v` is scripted and
/// fake clipboard tools sit first on PATH with a graphical session advertised.
#[cfg(unix)]
#[test]
fn dump_frame_never_probes_clipboard_tools() {
    let non_git = TempDir::new().unwrap();
    let fakes = TempDir::new().unwrap();
    let marker = fakes.path().join("marker");
    for name in [
        "wl-paste",
        "xclip",
        "xsel",
        "pngpaste",
        "osascript",
        "pbpaste",
    ] {
        let path = fakes.path().join(name);
        support::write_exec(
            &path,
            format!("#!/bin/sh\necho \"$0\" >> '{}'\n", marker.display()),
        );
    }
    let mut paths = vec![fakes.path().to_path_buf()];
    if let Some(existing) = std::env::var_os("PATH") {
        paths.extend(std::env::split_paths(&existing));
    }
    let path = std::env::join_paths(paths).unwrap();
    let extra: Vec<(&str, &OsStr)> = vec![
        ("PATH", path.as_os_str()),
        ("WAYLAND_DISPLAY", OsStr::new("wayland-0")),
        ("DISPLAY", OsStr::new(":0")),
    ];
    let out = build_isolated_ab_command_from_env(
        non_git.path(),
        &[
            "ui",
            "--fixture",
            "--dump-frame",
            "120x40",
            "--keys",
            "i,ctrl+v,h,i,ctrl+v,Enter",
        ],
        std::env::vars_os(),
        &extra,
    )
    .output()
    .unwrap();
    assert!(
        out.status.success(),
        "ab ui --dump-frame failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let frame = String::from_utf8(out.stdout).unwrap();
    assert!(frame.contains("Sent to #general"), "{frame}");
    assert!(
        !marker.exists(),
        "headless render probed clipboard tools: {}",
        fs::read_to_string(&marker).unwrap_or_default()
    );
}

/// `ab msg read` and `ab inbox` text output surface resolved image attachment paths.
#[test]
fn cli_text_output_shows_resolved_image_attachment_paths() {
    let repo = init_temp_git_repo();
    let root = fs::canonicalize(repo.path()).unwrap();
    let attach_dir = root.join(".autobuild/artifacts/attachments");
    fs::create_dir_all(&attach_dir).unwrap();
    fs::write(attach_dir.join("img_cli.png"), b"\x89PNG\r\n\x1a\n").unwrap();
    let mut board = Board::open_and_init(&board_db_path(&root)).unwrap();
    board
        .post_message(
            "general",
            None,
            "user",
            "see screenshot",
            &[autobuild::board::Attachment {
                kind: "image".to_string(),
                reference: "attachments/img_cli.png".to_string(),
            }],
        )
        .unwrap();
    drop(board);
    let expected = format!("[image: {}]", attach_dir.join("img_cli.png").display());

    let user: Vec<(&str, &OsStr)> = vec![("AB_ACTOR", OsStr::new("user"))];
    let read = build_isolated_ab_command_from_env(
        &root,
        &["msg", "read", "general"],
        std::env::vars_os(),
        &user,
    )
    .output()
    .unwrap();
    assert!(
        read.status.success(),
        "{}",
        String::from_utf8_lossy(&read.stderr)
    );
    let text = String::from_utf8(read.stdout).unwrap();
    assert!(text.contains("user ("), "{text}");
    assert!(
        text.contains(&format!("{expected}:\nsee screenshot")),
        "{text}"
    );

    let inbox = build_isolated_ab_command_from_env(
        &root,
        &["inbox", "--actor", "director"],
        std::env::vars_os(),
        &user,
    )
    .output()
    .unwrap();
    assert!(
        inbox.status.success(),
        "{}",
        String::from_utf8_lossy(&inbox.stderr)
    );
    let text = String::from_utf8(inbox.stdout).unwrap();
    assert!(
        text.contains(&format!("user {expected}: see screenshot")),
        "{text}"
    );
}
