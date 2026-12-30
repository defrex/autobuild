//! Addressing external agents (ADR 019): `@external:<name>` mention routing, the wake-only
//! `ab wait` / `ab inbox`, `--ack` and `--timeout 0`, permissions, and `ab status` text.
//!
//! Every `ab` child starts from `support::ab_command` (all `AB_*` and harness detector variables
//! removed) and then sets exactly the variables each case needs.

use std::io::Read;
use std::path::PathBuf;
use std::process::{Child, Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::Value;
use tempfile::TempDir;

mod support;

const CLAUDE: &[(&str, &str)] = &[("CLAUDECODE", "1")];
const DIRECTOR: &[(&str, &str)] = &[("AB_ACTOR", "director")];

fn ab_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_ab"))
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
        // These tests exercise legacy Director addressing and actor permissions.
        std::fs::create_dir(root.join(".autobuild")).unwrap();
        std::fs::write(root.join(".autobuild/autobuild.toml"), "[director]").unwrap();
        let repo = Self { _dir: dir, root };
        let out = repo.ab(&[], &["init"]);
        assert!(out.status.success(), "init: {}", stderr(&out));
        repo
    }

    /// Gives the repository a `main` branch with one commit so builds can start.
    fn commit_main(&self) {
        for args in [
            &["checkout", "-q", "-b", "main"][..],
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                "init",
            ][..],
        ] {
            let st = Command::new("git")
                .args(args)
                .current_dir(&self.root)
                .env_remove("GIT_DIR")
                .env_remove("GIT_WORK_TREE")
                .env_remove("GIT_INDEX_FILE")
                .status()
                .unwrap();
            assert!(st.success(), "git {args:?}");
        }
    }

    fn cmd(&self, env: &[(&str, &str)]) -> Command {
        let mut cmd = support::ab_command(&ab_bin(), &self.root);
        cmd.env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE");
        for (k, v) in env {
            cmd.env(k, v);
        }
        cmd
    }

    fn ab(&self, env: &[(&str, &str)], args: &[&str]) -> Output {
        self.cmd(env).args(args).output().expect("run ab")
    }

    fn ok(&self, env: &[(&str, &str)], args: &[&str]) -> String {
        let out = self.ab(env, args);
        assert!(out.status.success(), "{args:?}: {}", stderr(&out));
        stdout(&out)
    }

    fn json(&self, env: &[(&str, &str)], args: &[&str]) -> Value {
        let mut full = vec!["--json"];
        full.extend_from_slice(args);
        serde_json::from_str(&self.ok(env, &full)).unwrap()
    }

    /// Posts and returns the new message id.
    fn post(&self, env: &[(&str, &str)], channel: &str, body: &str, extra: &[&str]) -> i64 {
        let mut args = vec!["msg", "post", channel, body];
        args.extend_from_slice(extra);
        self.json(env, &args)["id"].as_i64().unwrap()
    }

    fn spawn_wait(&self, env: &[(&str, &str)], args: &[&str]) -> Waiter {
        let child = self
            .cmd(env)
            .args(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn ab wait");
        Waiter(Some(child))
    }

    fn pending_targets(&self) -> Vec<String> {
        self.json(&[], &["status"])["pending_wakes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|w| w["target"].as_str().unwrap().to_string())
            .collect()
    }
}

/// Kills the child on drop so a failing assertion never leaks a blocked `ab wait`.
struct Waiter(Option<Child>);

impl Waiter {
    fn still_running(&mut self) -> bool {
        self.0.as_mut().unwrap().try_wait().unwrap().is_none()
    }

    /// Waits up to `limit` for exit; returns (success, stdout, stderr).
    fn finish(&mut self, limit: Duration) -> (bool, String, String) {
        let start = Instant::now();
        let mut child = self.0.take().unwrap();
        loop {
            if let Some(status) = child.try_wait().unwrap() {
                let mut out = String::new();
                let mut err = String::new();
                child
                    .stdout
                    .take()
                    .unwrap()
                    .read_to_string(&mut out)
                    .unwrap();
                child
                    .stderr
                    .take()
                    .unwrap()
                    .read_to_string(&mut err)
                    .unwrap();
                return (status.success(), out, err);
            }
            if start.elapsed() > limit {
                let _ = child.kill();
                let _ = child.wait();
                panic!("ab wait did not exit within {limit:?}");
            }
            thread::sleep(Duration::from_millis(50));
        }
    }
}

impl Drop for Waiter {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

#[test]
fn background_wait_blocks_on_history_and_fires_on_mention() {
    let repo = Repo::new();
    repo.post(&[], "general", "old human history", &[]);
    repo.post(CLAUDE, "general", "Is anyone editing the parser?", &[]);

    let mut waiter = repo.spawn_wait(CLAUDE, &["wait", "--ack", "--timeout", "0"]);
    repo.post(&[], "general", "unrelated chatter", &[]);
    repo.post(DIRECTOR, "general", "@director note to self", &[]);
    repo.post(&[], "general", "@director not for claude", &[]);
    thread::sleep(Duration::from_millis(1500));
    assert!(
        waiter.still_running(),
        "must not return on unrelated traffic"
    );

    let id = repo.post(&[], "general", "@external:claude ping", &["--as", "user"]);
    let (ok, out, err) = waiter.finish(Duration::from_secs(5));
    assert!(ok, "{err}");
    assert!(
        out.contains("Event for `external:claude`: 1 wake(s)"),
        "{out}"
    );
    assert!(out.contains("#general"), "{out}");
    assert!(
        out.contains(&format!("[#{id}] user: @external:claude ping")),
        "{out}"
    );
    assert!(out.contains("Acknowledged wake(s): #"), "{out}");
    assert!(!out.contains("unrelated chatter"), "{out}");

    let inbox = repo.json(CLAUDE, &["inbox"]);
    assert_eq!(inbox["actor"], "external:claude");
    assert!(
        inbox["pending_wakes"].as_array().unwrap().is_empty(),
        "{inbox}"
    );
    let again = repo.ok(CLAUDE, &["wait", "--ack", "--timeout", "1"]);
    assert!(
        again.contains("Timed out waiting for `external:claude`"),
        "{again}"
    );
}

#[test]
fn wake_only_wait_ignores_backlog_and_reaches_build_channels() {
    let repo = Repo::new();
    repo.post(&[], "general", "backlog", &[]);
    let out = repo.ok(&[], &["wait", "--for", "external:claude", "--timeout", "1"]);
    assert!(out.contains("Timed out"), "{out}");

    repo.commit_main();
    let ticket = repo.json(&[], &["ticket", "create", "Work", "--status", "ready"]);
    let tid = ticket["id"].as_str().unwrap().to_string();
    let build = repo.json(DIRECTOR, &["build", "start", &tid, "--slug", "work"]);
    assert_eq!(build["slug"], "work", "{build}");
    let id = repo.post(&[], "work", "@external:claude look", &[]);

    let res = repo.json(CLAUDE, &["wait", "--ack", "--timeout", "5"]);
    assert_eq!(res["timed_out"], false);
    assert_eq!(res["unread"][0]["channel_id"], "work");
    assert_eq!(res["unread"][0]["messages"][0]["id"], id);
    // The Lead still gets its normal wake for the same post.
    let lead = repo.json(DIRECTOR, &["inbox", "--actor", "lead:work"]);
    assert!(
        lead["pending_wakes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|w| w["message_id"] == id),
        "{lead}"
    );
}

#[test]
fn ack_is_exact_and_json_is_additive() {
    let repo = Repo::new();
    repo.post(&[], "general", "@external:claude one", &[]);
    repo.post(DIRECTOR, "general", "@external:claude two", &[]);

    let read = repo.json(CLAUDE, &["wait", "--timeout", "1"]);
    assert_eq!(read["wakes"].as_array().unwrap().len(), 2);
    assert!(read.get("acked_wake_ids").is_none(), "{read}");

    let acked = repo.json(CLAUDE, &["wait", "--ack", "--timeout", "1"]);
    let ids: Vec<i64> = acked["wakes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|w| w["id"].as_i64().unwrap())
        .collect();
    let acked_ids: Vec<i64> = acked["acked_wake_ids"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_i64().unwrap())
        .collect();
    assert_eq!(ids.len(), 2);
    assert_eq!(acked_ids, ids);

    let third = repo.post(&[], "general", "@external:claude three", &[]);
    let next = repo.json(CLAUDE, &["wait", "--ack", "--timeout", "1"]);
    let wakes = next["wakes"].as_array().unwrap();
    assert_eq!(wakes.len(), 1);
    assert_eq!(wakes[0]["message_id"], third);
}

#[test]
fn permissions_and_identity_resolution() {
    let repo = Repo::new();
    repo.post(&[], "general", "@external:claude ping", &[]);
    let denied = |env: &[(&str, &str)], args: &[&str]| {
        let out = repo.ab(env, args);
        assert!(!out.status.success(), "{args:?} should fail");
        stderr(&out)
    };

    let err = denied(
        &[],
        &[
            "wait",
            "--as",
            "codex",
            "--for",
            "external:claude",
            "--timeout",
            "1",
        ],
    );
    assert!(err.contains("permission denied"), "{err}");
    let err = denied(
        &[],
        &["inbox", "--as", "codex", "--actor", "external:claude"],
    );
    assert!(err.contains("permission denied"), "{err}");
    let err = denied(DIRECTOR, &["inbox", "--actor", "external:claude", "--ack"]);
    assert!(err.contains("permission denied"), "{err}");

    let read = repo.json(DIRECTOR, &["inbox", "--actor", "external:claude"]);
    assert_eq!(read["pending_wakes"].as_array().unwrap().len(), 1);

    let err = denied(&[], &["wait", "--timeout", "1"]);
    assert!(err.contains("--for"), "{err}");
    let err = denied(
        &[("AB_TURN_ID", "t"), ("AB_ACTOR", "lead:x")],
        &["wait", "--as", "claude", "--timeout", "1"],
    );
    assert!(err.contains("`--as` is not allowed"), "{err}");

    let out = repo.ok(DIRECTOR, &["wait", "--for", "director", "--timeout", "1"]);
    assert!(out.contains("Event for `director`"), "{out}");

    let acked = repo.json(
        &[],
        &[
            "inbox",
            "--as",
            "user",
            "--actor",
            "external:claude",
            "--ack",
        ],
    );
    assert_eq!(acked["pending_wakes"].as_array().unwrap().len(), 1);
    let left = repo.json(&[], &["inbox", "--as", "claude"]);
    assert_eq!(left["actor"], "external:claude");
    assert!(left["pending_wakes"].as_array().unwrap().is_empty());
}

#[test]
fn waiter_marks_external_authors() {
    let repo = Repo::new();
    repo.post(
        &[("CODEX_CI", "1")],
        "general",
        "@external:claude hello from codex",
        &[],
    );
    let out = repo.ok(&[], &["wait", "--as", "claude", "--ack", "--timeout", "2"]);
    assert!(
        out.contains("external:codex [external agent]: @external:claude hello from codex"),
        "{out}"
    );
}

#[test]
fn mention_routing_and_status_line() {
    let repo = Repo::new();
    for body in [
        "@external:my.bot hi",
        "@external:Claude hi",
        "@external: hi",
        "@external:_bad hi",
    ] {
        repo.post(DIRECTOR, "general", body, &[]);
    }
    repo.post(&[], "intake", "@director. please look", &[]);
    let mut targets = repo.pending_targets();
    targets.sort();
    assert_eq!(
        targets,
        vec!["director", "external:claude", "external:my.bot"]
    );

    let status = repo.ok(&[], &["status"]);
    assert!(status.contains("Pending wakes: 1 |"), "{status}");
    assert!(
        status.contains(
            "External agent wakes (not dispatched): external:my.bot (1), external:claude (1)"
        ),
        "{status}"
    );
    let director = repo.json(DIRECTOR, &["inbox"]);
    let wakes = director["pending_wakes"].as_array().unwrap();
    assert_eq!(wakes.len(), 1);
    assert_eq!(wakes[0]["reason"], "mention");
}

/// Runs `ab` with stdout connected to a pipe whose read end is already closed, so the first
/// write fails with EPIPE deterministically (#1579).
fn run_with_closed_stdout(repo: &Repo, env: &[(&str, &str)], args: &[&str]) -> Output {
    let (reader, writer) = std::io::pipe().expect("pipe");
    drop(reader);
    repo.cmd(env)
        .args(args)
        .stdout(writer)
        .stderr(Stdio::piped())
        .output()
        .expect("run ab")
}

fn assert_clean_write_failure(out: &Output, cmd: &str) {
    let err = stderr(out);
    assert!(!out.status.success(), "{cmd}: must exit non-zero: {err}");
    assert_eq!(out.status.code(), Some(1), "{cmd}: {err}");
    assert!(!err.contains("panicked"), "{cmd}: {err}");
    assert!(
        err.contains(&format!("could not write `{cmd}` output")),
        "{cmd}: {err}"
    );
    assert!(err.contains("no wakes were acknowledged"), "{cmd}: {err}");
}

#[test]
fn wait_ack_with_closed_stdout_keeps_wakes_pending() {
    let repo = Repo::new();
    let id = repo.post(&[], "general", "@external:claude ping", &[]);
    for json in [false, true] {
        let mut args = vec!["wait", "--ack", "--timeout", "5"];
        if json {
            args.insert(0, "--json");
        }
        let out = run_with_closed_stdout(&repo, CLAUDE, &args);
        assert_clean_write_failure(&out, "ab wait");
        assert!(
            repo.pending_targets()
                .contains(&"external:claude".to_string()),
            "json={json}: the wake must stay pending"
        );
    }
    let res = repo.json(CLAUDE, &["wait", "--ack", "--timeout", "1"]);
    assert_eq!(res["timed_out"], false);
    assert_eq!(res["wakes"][0]["message_id"], id, "{res}");
    assert!(
        !repo
            .pending_targets()
            .contains(&"external:claude".to_string())
    );
}

#[test]
fn inbox_ack_with_closed_stdout_keeps_cursor_and_wakes() {
    let repo = Repo::new();
    let id = repo.post(&[], "general", "hello @director", &[]);
    let before = repo.json(DIRECTOR, &["inbox"]);
    let wakes_before = before["pending_wakes"].as_array().unwrap().len();
    assert!(wakes_before > 0, "{before}");
    for json in [false, true] {
        let mut args = vec!["inbox", "--ack"];
        if json {
            args.insert(0, "--json");
        }
        let out = run_with_closed_stdout(&repo, DIRECTOR, &args);
        assert_clean_write_failure(&out, "ab inbox");
    }
    let after = repo.json(DIRECTOR, &["inbox"]);
    assert_eq!(
        after["pending_wakes"].as_array().unwrap().len(),
        wakes_before
    );
    assert_eq!(after["unread"][0]["channel_id"], "general", "{after}");
    assert!(
        after["unread"][0]["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["id"] == id),
        "the cursor must not move: {after}"
    );
}

#[test]
fn closed_stdout_without_ack_exits_cleanly() {
    let repo = Repo::new();
    repo.post(&[], "general", "@external:claude ping", &[]);
    for args in [&["wait", "--timeout", "1"][..], &["inbox"][..]] {
        let out = run_with_closed_stdout(&repo, CLAUDE, args);
        let err = stderr(&out);
        assert_eq!(out.status.code(), Some(1), "{args:?}: {err}");
        assert!(!err.contains("panicked"), "{args:?}: {err}");
        assert!(!err.contains("acknowledged"), "{args:?}: {err}");
    }
}

/// JSON `wakes[]` / `pending_wakes[]` report the status at read time (`pending`): output is
/// written before the ack commits. The ack shows in `acked_wake_ids` and exit 0.
#[test]
fn json_ack_reports_read_time_status() {
    let repo = Repo::new();
    repo.post(&[], "general", "@external:claude one", &[]);
    repo.post(DIRECTOR, "general", "@external:claude two", &[]);
    let res = repo.json(CLAUDE, &["wait", "--ack", "--timeout", "1"]);
    let wakes = res["wakes"].as_array().unwrap();
    assert_eq!(wakes.len(), 2, "{res}");
    assert!(wakes.iter().all(|w| w["status"] == "pending"), "{res}");
    let ids: Vec<&Value> = wakes.iter().map(|w| &w["id"]).collect();
    let acked: Vec<&Value> = res["acked_wake_ids"].as_array().unwrap().iter().collect();
    assert_eq!(acked, ids);
    assert!(
        !repo
            .pending_targets()
            .contains(&"external:claude".to_string())
    );

    repo.post(&[], "general", "@external:claude three", &[]);
    let inbox = repo.json(CLAUDE, &["inbox", "--ack"]);
    let pending = inbox["pending_wakes"].as_array().unwrap();
    assert_eq!(pending.len(), 1, "{inbox}");
    assert_eq!(pending[0]["status"], "pending", "{inbox}");
    assert!(
        !repo
            .pending_targets()
            .contains(&"external:claude".to_string())
    );
}

#[test]
fn generic_agent_inbox_and_wait_share_identity() {
    let repo = Repo::new();
    for (raw, actor) in [("amp", "external:amp"), ("true", "external")] {
        let id = repo.post(&[], "general", &format!("@{actor} generic ping"), &[]);
        let env = [("AI_AGENT", raw)];
        let inbox = repo.json(&env, &["inbox"]);
        assert!(
            inbox["pending_wakes"]
                .as_array()
                .unwrap()
                .iter()
                .any(|w| w["message_id"] == id),
            "{inbox}"
        );
        let wait = repo.json(&env, &["wait", "--ack", "--timeout", "1"]);
        assert_eq!(wait["timed_out"], false, "{wait}");
        assert_eq!(wait["unread"][0]["messages"][0]["id"], id);
    }
    let denied = repo.ab(
        &[("AI_AGENT", "amp")],
        &["inbox", "--actor", "external:other", "--ack"],
    );
    assert!(!denied.status.success());
}
