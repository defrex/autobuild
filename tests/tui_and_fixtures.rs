use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{BufRead, BufReader};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{OnceLock, mpsc as std_mpsc};
use std::thread;
use std::time::{Duration, Instant};

use autobuild::board::Board;
use autobuild::config::{Config, board_db_path, state_dir};
use serde_json::Value;
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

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
                fs::write(
                    &path,
                    "#!/bin/sh\necho \"ERROR: real CLI runner '$0' invoked unexpectedly during isolated test\" >&2\nexit 97\n",
                )
                .expect("write failing runner stub");
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let mut perms = fs::metadata(&path).unwrap().permissions();
                    perms.set_mode(0o755);
                    fs::set_permissions(&path, perms).unwrap();
                }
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

fn parse_listening_addr(line: &str, prefix: &str) -> Option<SocketAddr> {
    let rest = line.split(prefix).nth(1)?.trim();
    let url = rest.strip_prefix("http://")?;
    url.parse::<SocketAddr>().ok()
}

struct HttpResp {
    status: u16,
    body: Vec<u8>,
}

impl HttpResp {
    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or_else(|e| {
            panic!(
                "invalid JSON (status {}): {e}; body={:?}",
                self.status,
                String::from_utf8_lossy(&self.body)
            )
        })
    }
}

async fn http_get(addr: SocketAddr, path: &str) -> HttpResp {
    let mut stream = TcpStream::connect(addr).await.expect("connect http");
    let req = format!("GET {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n");
    stream.write_all(req.as_bytes()).await.unwrap();
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).await.unwrap();

    let header_end = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("http header separator");
    let header_str = String::from_utf8_lossy(&raw[..header_end]);
    let status: u16 = header_str
        .lines()
        .next()
        .unwrap()
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    let raw_body = &raw[header_end + 4..];
    let is_chunked = header_str.lines().any(|l| {
        l.to_ascii_lowercase()
            .contains("transfer-encoding: chunked")
    });
    let body = if is_chunked {
        decode_chunked(raw_body)
    } else {
        raw_body.to_vec()
    };
    HttpResp { status, body }
}

fn decode_chunked(mut input: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    while let Some(pos) = input.windows(2).position(|w| w == b"\r\n") {
        let size_str = std::str::from_utf8(&input[..pos])
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .trim();
        let size = usize::from_str_radix(size_str, 16).unwrap();
        input = &input[pos + 2..];
        if size == 0 {
            break;
        }
        out.extend_from_slice(&input[..size]);
        input = &input[size + 2..];
    }
    out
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
    assert!(frame_120.contains("Autobuild 2.0"));
    assert!(frame_120.contains("[FIXTURE: showcase]"));
    assert!(frame_120.contains(" Builds "));
    assert!(!frame_120.contains("Builds ("));
    assert!(!frame_120.contains("window:"));
    assert!(!frame_120.contains("[*] "));
    // BUILD column renders `<ticket_id> <title>` (truncated to the column) instead of raw slugs.
    let builds_line = |needle: &str| {
        frame_120
            .lines()
            .find(|l| l.contains(needle))
            .unwrap_or_else(|| panic!("missing BUILD row {needle:?}:\n{frame_120}"))
            .to_string()
    };
    let parent_row = builds_line("◈ T-1 Observability v2");
    assert!(parent_row.contains("(1/3)"), "{parent_row}");
    assert!(parent_row.contains("COLLECTING"), "{parent_row}");
    let child_row = builds_line("├─T-4 Incremental transcript");
    assert!(child_row.contains('…'), "{child_row}");
    assert!(!frame_120.contains("t-102-streaming-log-tailer"));
    assert!(frame_120.contains("Briefing"));
    assert!(frame_120.contains("NEEDS YOUR INPUT"));
    // Presence sits on the chat pane's bottom-left border (active in showcase); Briefing has plain title.
    assert!(frame_120.contains("┌ Briefing ─"));
    assert!(frame_120.contains("Updated "));
    assert!(frame_120.contains("┌ @director ─"));
    assert!(!frame_120.contains("@director · ○"));
    assert!(!frame_120.contains("@director · ●"));
    assert!(frame_120.contains("└ ● working ─"));
    assert!(!frame_120.contains("last seen"));
    assert!(!frame_120.contains("@director ("));

    // Scripted keys at 80x24: `j,Tab` changes build selection and moves focus to Briefing (stacked vertically on narrow width).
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
    assert!(frame_80.contains(" Briefing"));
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
    assert!(frame_empty.contains(" Builds "));
    assert!(!frame_empty.contains("Builds ("));
    assert!(!frame_empty.contains("[*] "));
    assert!(frame_empty.contains("(no active builds"));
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
/// zoom/pan key replay, and asserts fixed-time evidence rather than mere equality.
#[test]
fn fixture_dump_frame_is_byte_identical_across_processes() {
    let workdir = TempDir::new().unwrap();
    let env: Vec<(&str, &OsStr)> = vec![("TZ", OsStr::new("UTC"))];
    let dump = |keys: Option<&str>| -> String {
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
    let assert_identical = |keys: Option<&str>| -> String {
        let a = dump(keys);
        let b = dump(keys);
        assert_eq!(
            a, b,
            "separate-process dumps differ for keys {keys:?}:\n--- a ---\n{a}\n--- b ---\n{b}"
        );
        a
    };

    // Default frame: Briefing pinned summary and chat lines render at the fixed clock
    // (FIXTURE_FIXED_NOW = 2026-01-15T12:00:30Z, TZ=UTC).
    let home = assert_identical(None);
    assert!(home.contains("[FIXTURE: showcase]"), "{home}");
    assert!(home.contains("Updated 12:00"), "{home}");
    assert!(home.contains("11:46 director"), "{home}");
    assert!(home.contains("-15m"), "{home}");

    // Agent feed for the live coder turn (first AGENTS entry after 17 channels).
    let agent_keys = format!("f{}", ",j".repeat(17));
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

    // Clock-sensitive key replay: zoom in to 5m then pan left twice (window -7m..-2m).
    let zoomed = assert_identical(Some("[,Left,Left"));
    let header = zoomed
        .lines()
        .find(|l| l.contains("BUILD") && l.contains("STATUS"))
        .unwrap_or_else(|| panic!("missing Gantt header:\n{zoomed}"));
    assert!(
        header.contains("-7m") && header.trim_end().ends_with("-2m│"),
        "{header}"
    );
    let zoomed_out = assert_identical(Some("]"));
    assert!(zoomed_out.contains("-30m"), "{zoomed_out}");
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
            "build-t-77-real-board-check",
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
        &["ui", "--dump-frame", "110x32", "--keys", "Enter"],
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
    assert!(frame.contains("#build-t-77-real-board-check"));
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

#[tokio::test]
async fn web_ui_with_fixture_serves_all_endpoints_and_isolates_decoy_repo() {
    let non_git = TempDir::new().unwrap();
    let decoy_repo = init_temp_git_repo();
    let decoy_canonical = fs::canonicalize(decoy_repo.path()).unwrap();

    let mut cmd = build_isolated_ab_command_from_env(
        non_git.path(),
        &["ui", "--web", "--fixture", "--no-sim", "--port", "0"],
        std::env::vars_os(),
        &[
            ("AB_REPO_ROOT", decoy_canonical.as_os_str()),
            ("AB_ACTOR", OsStr::new("director")),
            ("AB_BUILD", OsStr::new("decoy-build")),
        ],
    );
    let mut child = ChildGuard::new(cmd.spawn().expect("spawn ab ui --web --fixture"));
    let (rx, stderr_handle) = spawn_stderr_collector(child.take_stderr());
    let addr = wait_for_stderr_match(&mut child, &rx, Duration::from_secs(10), |line| {
        parse_listening_addr(line, "[ab ui] web UI listening on ")
    });

    // GET /api/overview
    let ov_resp = http_get(addr, "/api/overview").await;
    assert_eq!(ov_resp.status, 200);
    let ov = ov_resp.json();
    assert_eq!(ov["builds"].as_array().unwrap().len(), 14);
    assert_eq!(ov["active_turn_runs"].as_array().unwrap().len(), 9);
    let active_turn_id = ov["active_turn_runs"][0]["id"]
        .as_str()
        .unwrap()
        .to_string();

    // GET /api/builds/t-104-sqlite-wal-checkpoint
    let build_resp = http_get(addr, "/api/builds/t-104-sqlite-wal-checkpoint").await;
    assert_eq!(build_resp.status, 200);
    let build_json = build_resp.json();
    assert_eq!(build_json["build"]["status"], "ready_to_merge");
    let receipt_id = build_json["verify_receipts"][0]["id"]
        .as_str()
        .unwrap()
        .to_string();

    // GET /api/channels/escalations/messages
    let esc_resp = http_get(addr, "/api/channels/escalations/messages").await;
    assert_eq!(esc_resp.status, 200);
    let esc_json = esc_resp.json();
    assert!(!esc_json["messages"].as_array().unwrap().is_empty());

    // GET /api/receipts/<receipt_id>
    let rcpt_resp = http_get(addr, &format!("/api/receipts/{receipt_id}")).await;
    assert_eq!(rcpt_resp.status, 200);
    let rcpt_json = rcpt_resp.json();
    assert_eq!(rcpt_json["log_available"], true);
    assert!(
        rcpt_json["log"]
            .as_str()
            .unwrap()
            .contains("Autobuild Verify Log")
    );

    // GET /api/runs/<active_turn_id>
    let run_resp = http_get(addr, &format!("/api/runs/{active_turn_id}")).await;
    assert_eq!(run_resp.status, 200);
    let run_json = run_resp.json();
    assert_eq!(run_json["transcript_available"], true);
    assert!(!run_json["events"].as_array().unwrap().is_empty());

    let status = child.stop_and_wait_bounded(SUBPROCESS_SHUTDOWN_TIMEOUT);
    assert!(
        status.success(),
        "ab ui --web --fixture should exit cleanly on SIGINT: {status}"
    );
    let _ = stderr_handle.join();

    // Neither cwd nor decoy repo was mutated.
    assert!(!state_dir(non_git.path()).exists());
    assert!(!state_dir(&decoy_canonical).exists());
}

#[tokio::test]
async fn non_tty_behavior_for_ab_up_and_ab_ui() {
    let repo = init_temp_git_repo();
    let canonical = fs::canonicalize(repo.path()).unwrap();
    let env_root: Vec<(&str, &OsStr)> = vec![("AB_REPO_ROOT", canonical.as_os_str())];

    // 1. Default `ab up` on non-TTY: emits fallback notice, supervises, does NOT start web server.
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
        assert!(
            !lines.iter().any(|l| l.contains("web UI listening")),
            "default ab up must not start web UI, got: {lines:?}"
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

    // 3. `ab up --no-ui` on non-TTY: no fallback notice, no web UI.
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
        assert!(!lines.iter().any(|l| l.contains("web UI listening")));
    }

    // 4. `ab up --no-tui --web --ui-port 0` on non-TTY: no fallback notice, starts web server.
    {
        let mut cmd = build_isolated_ab_command_from_env(
            &canonical,
            &["up", "--no-tui", "--web", "--ui-port", "0"],
            std::env::vars_os(),
            &env_root,
        );
        let mut child = ChildGuard::new(cmd.spawn().expect("spawn ab up --no-tui --web"));
        let (rx, stderr_handle) = spawn_stderr_collector(child.take_stderr());
        let addr = wait_for_stderr_match(&mut child, &rx, Duration::from_secs(10), |line| {
            parse_listening_addr(line, "[ab up] web UI listening on ")
        });
        let ov = http_get(addr, "/api/overview").await;
        assert_eq!(ov.status, 200);
        let status = child.stop_and_wait_bounded(SUBPROCESS_SHUTDOWN_TIMEOUT);
        assert!(status.success());
        let lines = stderr_handle.join().unwrap();
        assert!(
            !lines
                .iter()
                .any(|l| l.contains("falling back to headless stderr mode")),
            "expected no fallback notice with --no-tui, got: {lines:?}"
        );
    }

    // 5. `ab up --no-tui --ui-port 5555` (web disabled): emits ignored-bind warning.
    {
        let mut cmd = build_isolated_ab_command_from_env(
            &canonical,
            &["up", "--no-tui", "--ui-port", "5555"],
            std::env::vars_os(),
            &env_root,
        );
        let mut child = ChildGuard::new(cmd.spawn().expect("spawn ab up --no-tui --ui-port"));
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
                .any(|l| l.contains("--ui-host/--ui-port ignored")),
            "expected warning for unused --ui-port, got: {lines:?}"
        );
    }

    // 6. Standalone `ab ui` on non-TTY: fails fast recommending `--dump-frame` or `--web`.
    {
        let out =
            build_isolated_ab_command_from_env(&canonical, &["ui"], std::env::vars_os(), &env_root)
                .output()
                .unwrap();
        assert!(!out.status.success(), "expected `ab ui` to fail on non-TTY");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains("TTY"));
        assert!(stderr.contains("--dump-frame"));
        assert!(stderr.contains("--web"));
    }
}

/// Headless `--dump-frame` must never probe the OS clipboard, even when `ctrl+v` is scripted and
/// fake clipboard tools sit first on PATH with a graphical session advertised.
#[cfg(unix)]
#[test]
fn dump_frame_never_probes_clipboard_tools() {
    use std::os::unix::fs::PermissionsExt;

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
        fs::write(
            &path,
            format!("#!/bin/sh\necho \"$0\" >> '{}'\n", marker.display()),
        )
        .unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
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
    assert!(frame.contains("Sent to @director"), "{frame}");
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
