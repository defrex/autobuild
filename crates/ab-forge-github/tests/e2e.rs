//! The real binary over loopback HTTP (`AB_GITHUB_API_BASE`) against the
//! axum-backed `MockForge`.

mod support;

use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

use ab_github::Method;
use serde_json::{Value, json};
use support::harness::tracked;
use support::mock_forge::*;
use support::server::MockServer;

const BIN: &str = env!("CARGO_BIN_EXE_ab-forge-github");
const WAIT: Duration = Duration::from_secs(15);

struct Proc {
    child: Child,
    stdin: Option<ChildStdin>,
    rx: Receiver<Value>,
    seen: Vec<Value>,
    next_id: i64,
    _path: tempfile::TempDir,
}

impl Proc {
    fn spawn(server: &MockServer) -> Self {
        let path = tempfile::tempdir().unwrap();
        let mut child = Command::new(BIN)
            .env_clear()
            .env("AB_GITHUB_API_BASE", &server.base)
            .env("GITHUB_TOKEN", "e2e-token")
            .env("PATH", path.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap();
        let stdout = child.stdout.take().unwrap();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                let v: Value = serde_json::from_str(&line).expect("every line is JSON");
                if tx.send(v).is_err() {
                    break;
                }
            }
        });
        let stdin = child.stdin.take();
        let mut p = Self {
            child,
            stdin,
            rx,
            seen: Vec::new(),
            next_id: 1,
            _path: path,
        };
        let r = p.call(
            "initialize",
            json!({"protocol_version": 1, "repo_root": "/nonexistent", "base_branch": "main",
                   "config": {"merge_policy": "director", "poll_interval_seconds": 1,
                              "adapter": {"repo": "o/r"}}}),
        );
        assert_eq!(
            r["result"]["capabilities"],
            json!({"watch": true, "merge": true, "validate": true, "create_pr": true})
        );
        p
    }

    fn send(&mut self, method: &str, params: Value) -> i64 {
        let id = self.next_id;
        self.next_id += 1;
        let line = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        let stdin = self.stdin.as_mut().unwrap();
        writeln!(stdin, "{line}").unwrap();
        stdin.flush().unwrap();
        id
    }

    fn wait_for(&mut self, pred: impl Fn(&Value) -> bool) -> Value {
        if let Some(v) = self.seen.iter().find(|v| pred(v)) {
            return v.clone();
        }
        let deadline = Instant::now() + WAIT;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let v = self
                .rx
                .recv_timeout(left)
                .unwrap_or_else(|_| panic!("timed out; seen: {:#?}", self.seen));
            self.seen.push(v.clone());
            if pred(&v) {
                return v;
            }
        }
    }

    fn call(&mut self, method: &str, params: Value) -> Value {
        let id = self.send(method, params);
        self.wait_for(|v| v["id"] == id)
    }

    fn exit_code(&mut self) -> i32 {
        let deadline = Instant::now() + WAIT;
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                return status.code().unwrap_or(-1);
            }
            assert!(Instant::now() < deadline, "adapter did not exit");
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

#[test]
fn version_and_usage() {
    let out = Command::new(BIN).arg("--version").output().unwrap();
    assert!(out.status.success());
    assert_eq!(
        String::from_utf8_lossy(&out.stdout).trim(),
        format!("ab-forge-github {}", ab_forge_github::VERSION)
    );
    let out = Command::new(BIN).arg("--bogus").output().unwrap();
    assert_eq!(out.status.code(), Some(2));
}

#[test]
fn watch_merge_get_create_validate_and_shutdown() {
    let m = MockForge::new();
    m.state().pulls.insert(1, pull(1, "ab/b", "h1"));
    m.state().pulls.insert(2, pull(2, "ab/merge-me", "h2"));
    m.state().checks.insert(
        "h1".into(),
        vec![vec![check_run(1, "ci", "completed", Some("failure"))]],
    );
    let server = MockServer::start(m);
    let mut p = Proc::spawn(&server);

    let r = p.call(
        "watch.start",
        json!({"tracked": [tracked("b", "ab/b", Some(1))]}),
    );
    assert_eq!(r["result"], json!({"watching": true}));
    let upd = p.wait_for(|v| v["method"] == "event.pr_updated");
    assert_eq!(upd["params"]["changes"], json!(["discovered"]));
    let ci = p.wait_for(|v| v["method"] == "event.ci_status");
    assert_eq!(ci["params"]["state"], "failed");
    assert_eq!(ci["params"]["failed_checks"][0]["name"], "ci");

    // A second poll (1s) is fully conditional.
    let deadline = Instant::now() + WAIT;
    while !server.mock.log().iter().any(|e| e.if_none_match.is_some()) {
        assert!(Instant::now() < deadline, "no conditional re-poll");
        std::thread::sleep(Duration::from_millis(20));
    }

    let r = p.call(
        "pr.merge",
        json!({"pr_number": 2, "head_sha": "h2", "method": "squash"}),
    );
    assert_eq!(r["result"]["status"], "merged", "{r}");
    assert_eq!(server.mock.state().deleted_refs, vec!["ab/merge-me"]);
    assert!(server.mock.log().iter().any(|e| e.method == Method::Delete));

    let r = p.call("pr.get", json!({"branch": "ab/merge-me"}));
    assert_eq!(r["result"]["pr"]["state"], "merged");

    let create = json!({"head": "ab/new", "base": "main", "title": "Upgrade", "body": "b"});
    let r = p.call("pr.create", create.clone());
    assert_eq!(r["result"]["existing"], false, "{r}");
    assert_eq!(r["result"]["state"], "open");
    let number = r["result"]["number"].as_u64().unwrap();
    let r = p.call("pr.create", create);
    assert_eq!(r["result"]["existing"], true, "{r}");
    assert_eq!(r["result"]["number"], number);
    assert_eq!(r["result"]["head_sha"], "sha-ab/new");

    let r = p.call("forge.validate", json!({}));
    assert_eq!(r["result"]["ok"], true, "{r}");
    assert!(
        r["result"]["warnings"][0]
            .as_str()
            .unwrap()
            .contains("`gh` CLI not found")
    );

    let r = p.call("shutdown", json!({}));
    assert_eq!(r["result"], json!({"ok": true}));
    assert_eq!(p.exit_code(), 0);
}

#[test]
fn stdin_close_exits_zero_while_watching() {
    let m = MockForge::new();
    m.state().pulls.insert(1, pull(1, "ab/b", "h1"));
    let server = MockServer::start(m);
    let mut p = Proc::spawn(&server);
    p.call(
        "watch.start",
        json!({"tracked": [tracked("b", "ab/b", Some(1))]}),
    );
    p.wait_for(|v| v["method"] == "event.pr_updated");
    p.stdin.take();
    assert_eq!(p.exit_code(), 0);
}
