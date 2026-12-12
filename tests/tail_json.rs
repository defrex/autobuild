//! `ab tail` output (#1602): with `--json` the initial `--last` window and every streamed message
//! are NDJSON (one compact `Message` object per line, the shape of an `ab --json msg read`
//! element); plain output is unchanged; a closed reader ends `ab tail` cleanly (exit 0, no panic).

use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::{Child, ChildStdout, Command, ExitStatus, Output, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde_json::Value;
use tempfile::TempDir;

use autobuild::board::Board;
use autobuild::config::board_db_path;

mod support;

const RECV: Duration = Duration::from_secs(10);

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

struct Repo {
    _dir: TempDir,
    root: PathBuf,
}

impl Repo {
    fn new() -> Self {
        let dir = TempDir::new().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let st = Command::new("git")
            .args(["init", "-q"])
            .current_dir(&root)
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .status()
            .unwrap();
        assert!(st.success());
        let repo = Self { _dir: dir, root };
        let out = repo.ab(&["init"]).output().expect("run ab init");
        assert!(out.status.success(), "init: {}", stderr(&out));
        repo
    }

    fn ab(&self, args: &[&str]) -> Command {
        let mut cmd = support::ab_command(&PathBuf::from(env!("CARGO_BIN_EXE_ab")), &self.root);
        cmd.env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .args(args);
        cmd
    }

    fn post(&self, channel: &str, body: &str) -> i64 {
        let mut board = Board::open_and_init(&board_db_path(&self.root)).unwrap();
        board
            .post_message(channel, None, "system", body, &[])
            .unwrap()
            .id
    }

    /// `ab --json msg read <channel> --limit <n>`, as an array of message objects.
    fn read_json(&self, channel: &str, limit: usize) -> Vec<Value> {
        let limit = limit.to_string();
        let out = self
            .ab(&["--json", "msg", "read", channel, "--limit", &limit])
            .output()
            .expect("run ab msg read");
        assert!(out.status.success(), "msg read: {}", stderr(&out));
        let v: Value = serde_json::from_slice(&out.stdout).unwrap();
        v.as_array().unwrap().clone()
    }

    /// Spawns a long-running `ab tail`, with stdout piped and stderr captured.
    fn spawn_tail(&self, args: &[&str]) -> ChildGuard {
        let child = self
            .ab(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn ab tail");
        ChildGuard(child)
    }
}

/// Kills and reaps the `ab tail` child however the test ends.
struct ChildGuard(Child);

impl ChildGuard {
    fn take_stdout(&mut self) -> ChildStdout {
        self.0.stdout.take().expect("piped stdout")
    }

    /// Waits up to `within` for the child to exit on its own.
    fn wait_timeout(&mut self, within: Duration) -> Option<ExitStatus> {
        let deadline = Instant::now() + within;
        loop {
            if let Some(status) = self.0.try_wait().expect("try_wait") {
                return Some(status);
            }
            if Instant::now() >= deadline {
                return None;
            }
            thread::sleep(Duration::from_millis(50));
        }
    }

    fn stderr(&mut self) -> String {
        use std::io::Read;
        let mut s = String::new();
        if let Some(mut e) = self.0.stderr.take() {
            let _ = e.read_to_string(&mut s);
        }
        s
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Forwards every stdout line over a channel until EOF (the child exits or is killed).
fn line_stream(stdout: ChildStdout) -> Receiver<String> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        for line in BufReader::new(stdout).lines() {
            let Ok(line) = line else { break };
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    rx
}

fn next_line(rx: &Receiver<String>, what: &str) -> String {
    rx.recv_timeout(RECV)
        .unwrap_or_else(|e| panic!("no `ab tail` line for {what}: {e}"))
}

fn parse_object(line: &str) -> Value {
    let v: Value =
        serde_json::from_str(line).unwrap_or_else(|e| panic!("not JSON ({e}): {line:?}"));
    assert!(v.is_object(), "not a JSON object: {line}");
    v
}

#[test]
fn json_tail_emits_last_n_then_streams_ndjson() {
    let repo = Repo::new();
    repo.post("general", "m0");
    let id1 = repo.post("general", "first line\nsecond line");
    let id2 = repo.post("general", "m2 ✓");
    repo.post("escalations", "other channel");

    let mut child = repo.spawn_tail(&["--json", "tail", "general", "--last", "2"]);
    let rx = line_stream(child.take_stdout());

    let window: Vec<Value> = (0..2)
        .map(|i| parse_object(&next_line(&rx, &format!("window entry {i}"))))
        .collect();
    let ids: Vec<i64> = window.iter().map(|m| m["id"].as_i64().unwrap()).collect();
    assert_eq!(ids, vec![id1, id2], "newest two, ascending");
    assert_eq!(window[0]["body"], "first line\nsecond line");
    assert_eq!(window[0]["author"], "system");
    // Same shape as `ab --json msg read`: each line equals the matching array element.
    assert_eq!(window, repo.read_json("general", 2));

    let id3 = repo.post("general", "live one");
    let live = parse_object(&next_line(&rx, "the streamed message"));
    assert_eq!(live["id"], id3);
    assert_eq!(live["body"], "live one");
    assert_eq!(live["channel_id"], "general");
    assert_eq!(live, repo.read_json("general", 1)[0]);
    drop(child);

    // The global flag also works after the subcommand.
    let mut child = repo.spawn_tail(&["tail", "--json", "--last", "1"]);
    let rx = line_stream(child.take_stdout());
    let first = parse_object(&next_line(&rx, "`ab tail --json` window"));
    assert_eq!(first["id"], id3);
}

#[test]
fn plain_tail_output_is_unchanged() {
    let repo = Repo::new();
    let ids: Vec<i64> = (0..3)
        .map(|i| repo.post("general", &format!("m{i}")))
        .collect();

    let mut child = repo.spawn_tail(&["tail", "general", "--last", "2"]);
    let rx = line_stream(child.take_stdout());
    for (i, id) in ids.iter().enumerate().skip(1) {
        assert_eq!(
            next_line(&rx, "window entry"),
            format!("[#{id}] #general system: m{i}")
        );
    }

    let id = repo.post("general", "live");
    let line = next_line(&rx, "the streamed message");
    assert_eq!(line, format!("[#{id}] #general system: live"));
    assert!(!line.starts_with('{'));
}

#[test]
fn tail_exits_cleanly_when_reader_closed_before_window() {
    let repo = Repo::new();
    repo.post("general", "hello");
    for json in [false, true] {
        let mut args = vec!["tail", "--last", "1"];
        if json {
            args.insert(0, "--json");
        }
        let (reader, writer) = std::io::pipe().expect("pipe");
        drop(reader);
        let child = repo
            .ab(&args)
            .stdout(writer)
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn ab tail");
        let mut child = ChildGuard(child);
        let status = child
            .wait_timeout(RECV)
            .unwrap_or_else(|| panic!("json={json}: `ab tail` kept running after EPIPE"));
        let err = child.stderr();
        assert!(status.success(), "json={json}: {status:?}: {err}");
        assert!(!err.contains("panicked"), "json={json}: {err}");
    }
}

#[test]
fn json_tail_exits_cleanly_when_reader_closes_mid_stream() {
    let repo = Repo::new();
    repo.post("general", "hello");

    let mut child = repo.spawn_tail(&["--json", "tail", "--last", "1"]);
    let stdout = child.take_stdout();
    let (tx, rx) = mpsc::channel();
    // Read exactly one line, then drop the pipe's read end when the thread returns.
    let reader: JoinHandle<()> = thread::spawn(move || {
        let mut line = String::new();
        BufReader::new(stdout).read_line(&mut line).unwrap();
        tx.send(line).unwrap();
    });
    let first = next_line(&rx, "window entry");
    parse_object(first.trim_end());
    reader.join().unwrap();

    // The next streamed write hits EPIPE.
    repo.post("general", "after close");
    let status = child
        .wait_timeout(RECV)
        .expect("`ab tail` kept running after its reader closed");
    let err = child.stderr();
    assert!(status.success(), "{status:?}: {err}");
    assert!(!err.contains("panicked"), "{err}");
}
