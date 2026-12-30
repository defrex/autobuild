//! Offline end-to-end watch tests: the real `ab-tickets-linear` binary
//! against the loopback Linear mock, driven by core's real `Service` and
//! `Supervisor` (the `ab up` watch loop). No live network.

#![cfg(unix)]

mod support;

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use autobuild::service::Service;
use autobuild::supervisor::{Supervisor, SupervisorLogBuffer, SupervisorLogSink};
use serde_json::{Value, json};
use support::mock_linear::{KEY, MockLinear, MockServer, State};
use tempfile::TempDir;

const BIN: &str = env!("CARGO_BIN_EXE_ab-tickets-linear");
const BOUND: Duration = Duration::from_secs(20);
const POLL_MS: u64 = 200;
const PROXIES: [&str; 6] = [
    "HTTPS_PROXY",
    "HTTP_PROXY",
    "ALL_PROXY",
    "https_proxy",
    "http_proxy",
    "all_proxy",
];

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
}

/// The standard mock on real time (the adapter's clock is the system's).
fn state() -> State {
    let mut s = State::standard();
    s.now_ms = now_ms();
    s
}

fn git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {out:?}");
}

fn init_repo() -> TempDir {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    git(root, &["init", "-b", "main"]);
    git(root, &["config", "user.name", "Test User"]);
    git(root, &["config", "user.email", "test@example.com"]);
    fs::write(
        root.join(".gitignore"),
        ".autobuild/\n.agents/\n.claude/\nautobuild.toml\n*.sh\n*.log\n",
    )
    .unwrap();
    fs::write(root.join("README.md"), "# test\n").unwrap();
    git(root, &["add", "."]);
    git(root, &["commit", "-m", "initial"]);
    tmp
}

fn adapter_command(url: &str) -> Vec<String> {
    let mut cmd: Vec<String> = vec!["env".into()];
    for p in PROXIES {
        cmd.push("-u".into());
        cmd.push(p.into());
    }
    cmd.push(format!("AB_LINEAR_API_URL={url}"));
    cmd.push(format!("AB_LINEAR_POLL_INTERVAL_MS={POLL_MS}"));
    cmd.push(format!("LINEAR_API_KEY={KEY}"));
    cmd.push(BIN.into());
    cmd
}

fn toml_array(items: &[String]) -> String {
    let q: Vec<String> = items
        .iter()
        .map(|s| serde_json::to_string(s).unwrap())
        .collect();
    format!("[{}]", q.join(", "))
}

fn wait_until_ok(timeout: Duration, mut cond: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if cond() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

struct E {
    server: MockServer,
    _dir: TempDir,
    svc: Service,
    log: Arc<SupervisorLogBuffer>,
    sup: Supervisor,
}

impl E {
    fn mock(&self) -> MutexGuard<'_, State> {
        self.server.mock.lock()
    }

    /// Listing polls (full or delta) so far.
    fn polls(&self) -> Vec<(Instant, bool)> {
        self.mock()
            .log
            .iter()
            .filter(|l| l.op == "AbIssueList" || l.op == "AbIssueDelta")
            .map(|l| (l.at, l.forced))
            .collect()
    }

    fn wait_polls(&self, n: usize) {
        let start = self.polls().len();
        assert!(
            wait_until_ok(BOUND, || self.polls().len() >= start + n),
            "fewer than {n} more polls"
        );
    }

    fn status(&self, id: &str) -> Option<String> {
        self.svc
            .open_board()
            .unwrap()
            .get_ticket(id)
            .unwrap()
            .map(|t| t.status)
    }

    fn wait_status(&self, id: &str, status: &str) {
        assert!(
            wait_until_ok(BOUND, || self.status(id).as_deref() == Some(status)),
            "{id} never became {status}: {:?}\n{}",
            self.status(id),
            self.logs().join("\n")
        );
    }

    fn intake(&self) -> Vec<String> {
        self.svc
            .msg_read("intake", None, None, 100)
            .unwrap()
            .into_iter()
            .map(|m| {
                m.attachments
                    .first()
                    .map(|a| a.reference.clone())
                    .unwrap_or_default()
            })
            .collect()
    }

    fn logs(&self) -> Vec<String> {
        self.log.snapshot().into_iter().map(|e| e.message).collect()
    }

    fn wait_log(&self, needle: &str) {
        assert!(
            wait_until_ok(BOUND, || self.logs().iter().any(|l| l.contains(needle))),
            "no log line containing {needle:?}:\n{}",
            self.logs().join("\n")
        );
    }

    fn commit_and_verify(&self, slug: &str) {
        let detail = self.svc.build_show(Some(slug)).unwrap();
        let wt = PathBuf::from(detail.build.worktree_path.as_deref().unwrap());
        fs::write(wt.join(format!("{slug}.txt")), "change\n").unwrap();
        git(&wt, &["add", "."]);
        git(&wt, &["commit", "-m", "implement"]);
        let receipt = self.svc.verify_build(Some(slug)).unwrap();
        assert!(receipt.clean && receipt.passed);
    }
}

impl Drop for E {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            self.server.mock.assert_within_budget();
        }
    }
}

fn start(state: State) -> E {
    let server = MockServer::start(MockLinear::new(state));
    let dir = init_repo();
    let root = dir.path().to_path_buf();
    let director = root.join("fake-director.sh");
    fs::write(&director, "#!/bin/sh\ncat >/dev/null\nexit 0\n").unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&director, fs::Permissions::from_mode(0o755)).unwrap();
    }
    fs::write(
        root.join("autobuild.toml"),
        format!(
            r#"
base_branch = "main"

[director]
mode = "reactive"
runner = "cmd:{}"

[tickets]
source = "linear"
command = {}
ready_labels = ["groomed"]
intake_wake = true

[tickets.linear]
team_key = "ENG"

[verify]
commands = ["true"]
"#,
            director.display(),
            toml_array(&adapter_command(&server.url))
        ),
    )
    .unwrap();
    let svc = Service::for_repo(root.clone(), "director".into(), None)
        .unwrap()
        .with_state_home(root.join(".autobuild/test-state"));
    svc.init(false).unwrap();
    let log = Arc::new(SupervisorLogBuffer::new(2000));
    let sink = SupervisorLogSink::buffered(log.clone(), root.join("supervisor-test.log"));
    let mut sup = Supervisor::with_log_sink(root.clone(), svc.config.clone(), sink);
    sup.set_watch_backoff_for_tests(
        Duration::from_millis(50),
        Duration::from_millis(400),
        Duration::from_secs(10),
    );
    sup.tick_once().unwrap();
    E {
        server,
        _dir: dir,
        svc,
        log,
        sup,
    }
}

#[test]
fn e2e_watch_intake_lifecycle_and_rate_limits() {
    let mut m = state();
    m.add("ENG", "triage", "Triage", &[]); // ENG-1
    m.add("ENG", "iced", "Backlog", &[]); // ENG-2
    m.add("ENG", "eligible", "Todo", &["groomed"]); // ENG-3
    m.add("ENG", "blocked", "Todo", &["groomed"]); // ENG-4
    m.block("ENG-1", "ENG-4");
    m.add("ENG", "ungroomed", "Todo", &[]); // ENG-5
    m.add("ENG", "doing", "In Progress", &[]); // ENG-6
    m.add("ENG", "abortable", "Todo", &["groomed"]); // ENG-7
    m.add("OPS", "elsewhere", "Todo", &["groomed"]);
    let mut e = start(m);

    // 1. Startup sync: every status lands; only eligible ready announces.
    for (id, st) in [
        ("ENG-1", "triage"),
        ("ENG-2", "icebox"),
        ("ENG-3", "ready"),
        ("ENG-4", "ready"),
        ("ENG-5", "ready"),
        ("ENG-6", "in_progress"),
        ("ENG-7", "ready"),
    ] {
        e.wait_status(id, st);
    }
    assert!(e.status("OPS-1").is_none());
    e.wait_polls(2);
    let mut got = e.intake();
    got.sort();
    assert_eq!(
        got,
        ["ENG-3", "ENG-7"],
        "only eligible ready issues announce"
    );

    // 2. A new ready issue upstream is announced once.
    e.mock().add("ENG", "added", "Todo", &["groomed"]); // ENG-8
    e.wait_status("ENG-8", "ready");
    e.wait_polls(3);
    assert_eq!(e.intake().iter().filter(|r| *r == "ENG-8").count(), 1);

    // 3. Completing the blocker unblocks ENG-4 within a delta poll.
    e.mock().set_state("ENG-1", "Done");
    e.wait_status("ENG-1", "done");
    assert!(
        wait_until_ok(BOUND, || e.intake().iter().any(|r| r == "ENG-4")),
        "{:?}",
        e.intake()
    );

    // 4. Lifecycle: start → In Progress; merge → Done.
    let slug = "e2e-merge";
    e.svc.build_start("ENG-3", Some(slug), None).unwrap();
    assert_eq!(e.mock().issue("ENG-3").state_id, "eng-progress");
    e.wait_status("ENG-3", "in_progress");
    e.commit_and_verify(slug);
    e.svc.merge_approve(slug, None, false).unwrap();
    assert_eq!(e.mock().issue("ENG-3").state_id, "eng-done");
    e.wait_polls(2);
    assert_eq!(e.status("ENG-3").as_deref(), Some("done"));

    //    start → abort resets to ready without a new announcement.
    let before = e.intake().len();
    let b = e.svc.build_start("ENG-7", Some("e2e-abort"), None).unwrap();
    e.wait_status("ENG-7", "in_progress");
    e.svc.build_abort(&b.slug, Some("pausing")).unwrap();
    assert_eq!(e.mock().issue("ENG-7").state_id, "eng-todo");
    e.wait_status("ENG-7", "ready");
    e.wait_polls(2);
    assert_eq!(e.intake().len(), before, "abort never re-announces");

    // 5. Removal: archiving an open issue removes it from the mirror.
    e.mock().issue_mut("ENG-5").archived = true;
    assert!(
        wait_until_ok(BOUND, || e.status("ENG-5").is_none_or(|s| s != "ready")),
        "{:?}",
        e.status("ENG-5")
    );

    // 6. RATELIMITED with a reset 1 s out: a diagnostic, a pause, a resume.
    let seen = e.polls().len();
    {
        let mut m = e.mock();
        m.force_live_rate_limit("AbIssueDelta", Duration::from_secs(1));
        m.force_live_rate_limit("AbIssueList", Duration::from_secs(1));
    }
    assert!(wait_until_ok(BOUND, || e
        .polls()
        .iter()
        .skip(seen)
        .any(|(_, f)| *f)));
    let forced_at = e.polls().iter().skip(seen).find(|(_, f)| *f).unwrap().0;
    e.wait_log("[tickets:linear] [warn:rate_limited]");
    e.wait_log("[info:rate_limit_cleared]");
    e.wait_polls(1);
    let next = e
        .polls()
        .iter()
        .filter(|(at, f)| *at > forced_at && !*f)
        .map(|(at, _)| *at)
        .next()
        .expect("polling resumed");
    assert!(
        next >= forced_at + Duration::from_millis(500),
        "a poll was sent {:?} into the cooldown",
        next - forced_at
    );

    // Still the same adapter process, still syncing.
    e.mock().add("ENG", "late", "Todo", &["groomed"]);
    e.wait_status("ENG-9", "ready");
    let logs = e.logs();
    assert!(
        !logs
            .iter()
            .any(|l| l.contains("exited unexpectedly") || l.contains("disconnected")),
        "{}",
        logs.join("\n")
    );
    assert_eq!(
        logs.iter()
            .filter(|l| l.contains("ticket adapter watch connected"))
            .count(),
        1,
        "the adapter was never restarted"
    );
    let t = Instant::now();
    e.sup.stop_ticket_watch();
    assert!(t.elapsed() < Duration::from_secs(5), "{:?}", t.elapsed());
}

/// With core's stdout reader gone, the next event write fails and the
/// process exits with code 3 at once, without waiting for stdin.
#[test]
fn e2e_lost_stdout_exits_3() {
    let mut m = state();
    m.add("ENG", "one", "Todo", &[]);
    let server = MockServer::start(MockLinear::new(m));
    let mut cmd = Command::new(BIN);
    for p in PROXIES {
        cmd.env_remove(p);
    }
    let mut child = cmd
        .env("AB_LINEAR_API_URL", &server.url)
        .env("AB_LINEAR_POLL_INTERVAL_MS", "50")
        .env("LINEAR_API_KEY", KEY)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let params = json!({
        "protocol_version": 1,
        "repo_root": "/nonexistent/repo",
        "base_branch": "main",
        "config": { "adapter": { "team_key": "ENG" } },
    });
    for (id, method, p) in [(1, "initialize", params), (2, "watch.start", json!({}))] {
        let line = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": p });
        writeln!(stdin, "{line}").unwrap();
    }
    stdin.flush().unwrap();
    let mut out = BufReader::new(child.stdout.take().unwrap());
    let mut methods = Vec::new();
    while !methods.iter().any(|m: &Value| m == "event.snapshot") {
        let mut line = String::new();
        assert!(out.read_line(&mut line).unwrap() > 0, "stdout closed early");
        let v: Value = serde_json::from_str(&line).unwrap();
        methods.push(v.get("method").cloned().unwrap_or(Value::Null));
    }
    drop(out);
    server.mock.lock().add("ENG", "two", "Todo", &[]);
    let mut status = None;
    assert!(
        wait_until_ok(BOUND, || {
            status = child.try_wait().unwrap();
            status.is_some()
        }),
        "the adapter kept running without stdout"
    );
    assert_eq!(status.unwrap().code(), Some(3));
    drop(stdin);
}
