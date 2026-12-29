//! Offline end-to-end watch tests: the real `ab-tickets-github` binary
//! against a loopback mock GitHub (`MockServer`), driven by core's real
//! `Service` and `Supervisor` (the `ab up` watch loop). No live network:
//! the mock is bound to 127.0.0.1 and proxies are unset.
//!
//! Lives in this crate (not the workspace `tests/`) because
//! `CARGO_BIN_EXE_ab-tickets-github` and the axum mock exist only here.

#![cfg(unix)]

mod support;

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use autobuild::board::CreateTicketOptions;
use autobuild::service::Service;
use autobuild::supervisor::{Supervisor, SupervisorLogBuffer, SupervisorLogSink};
use serde_json::{Value, json};
use support::mock_github::{Logged, MockRepo, MockServer, local};
use tempfile::TempDir;

const BIN: &str = env!("CARGO_BIN_EXE_ab-tickets-github");
const BOUND: Duration = Duration::from_secs(20);
const POLL_MS: u64 = 200;
const LISTING: &str = "/repos/octo/widgets/issues";
const PROXIES: [&str; 6] = [
    "HTTPS_PROXY",
    "HTTP_PROXY",
    "ALL_PROXY",
    "https_proxy",
    "http_proxy",
    "all_proxy",
];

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

fn adapter_command(base: &str) -> Vec<String> {
    let mut cmd: Vec<String> = vec!["env".into()];
    for p in PROXIES {
        cmd.push("-u".into());
        cmd.push(p.into());
    }
    cmd.push(format!("AB_GITHUB_API_BASE={base}"));
    cmd.push(format!("AB_GITHUB_POLL_INTERVAL_MS={POLL_MS}"));
    cmd.push("GITHUB_TOKEN=test-token".into());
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

struct E {
    server: MockServer,
    _dir: TempDir,
    svc: Service,
    log: Arc<SupervisorLogBuffer>,
    sup: Supervisor,
}

impl E {
    fn listings(&self) -> Vec<Logged> {
        self.server
            .mock()
            .log
            .iter()
            .filter(|l| l.method == "GET" && l.path == LISTING)
            .cloned()
            .collect()
    }

    /// Waits for `n` more listing polls.
    fn wait_polls(&self, n: usize) {
        let start = self.listings().len();
        assert!(
            wait_until_ok(BOUND, || self.listings().len() >= start + n),
            "fewer than {n} more listing polls"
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
            "{id} never became {status}: {:?}",
            self.status(id)
        );
    }

    /// `#intake` posts: (author, attached reference).
    fn intake(&self) -> Vec<(String, String)> {
        self.svc
            .msg_read("intake", None, None, 100)
            .unwrap()
            .into_iter()
            .map(|m| {
                let r = m
                    .attachments
                    .first()
                    .map(|a| a.reference.clone())
                    .unwrap_or_default();
                (m.author, r)
            })
            .collect()
    }

    /// Pending director `ticket_ready` wakes, by the ticket their intake
    /// message announces.
    fn wakes(&self) -> Vec<String> {
        let board = self.svc.open_board().unwrap();
        let intake = self.svc.msg_read("intake", None, None, 100).unwrap();
        board
            .list_pending_wakes(Some("director"))
            .unwrap()
            .into_iter()
            .inspect(|w| assert_eq!(w.reason, "ticket_ready"))
            .map(|w| {
                intake
                    .iter()
                    .find(|m| Some(m.id) == w.message_id)
                    .and_then(|m| m.attachments.first())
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

    fn mock_labels(&self, n: u64) -> Vec<String> {
        self.server.mock().issue(n).labels.clone()
    }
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

fn start(mock: MockRepo) -> E {
    let server = MockServer::start(mock);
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
mode = "interactive"
runner = "cmd:{}"

[tickets]
source = "github"
command = {}
scope_label = ""
create_labels = ["autobuild"]
ready_labels = ["groomed"]
intake_wake = true

[tickets.github]
repo = "octo/widgets"

[verify]
commands = ["true"]
"#,
            director.display(),
            toml_array(&adapter_command(&server.base))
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
    // Keep the Director interactive so this startup tick cannot consume intake wakes.
    sup.tick_once().unwrap();
    E {
        server,
        _dir: dir,
        svc,
        log,
        sup,
    }
}

fn assert_cooldown_respected(e: &E, forced_at: Instant, label: &str) {
    let after: Vec<Instant> = e
        .listings()
        .into_iter()
        .map(|l| l.at)
        .filter(|at| *at > forced_at)
        .collect();
    let first = *after
        .first()
        .unwrap_or_else(|| panic!("{label}: polling never resumed"));
    assert!(
        first >= forced_at + Duration::from_secs(1),
        "{label}: a listing was sent {:?} into a 1s cooldown",
        first - forced_at
    );
    assert!(
        first < forced_at + Duration::from_secs(1) + Duration::from_millis(2 * POLL_MS + 3000),
        "{label}: resumed only after {:?}",
        first - forced_at
    );
}

/// Forces the next listing with `status`/`headers`/`body` and returns when
/// that forced response was served.
fn force_next_listing(e: &E, status: u16, headers: Vec<(String, String)>, body: Value) -> Instant {
    let seen = e.listings().len();
    {
        let mut m = e.server.mock();
        m.force_reply("GET", LISTING, 1, status, headers, body);
        m.forced.last_mut().unwrap().exact = true;
    }
    let mut at = None;
    assert!(wait_until_ok(BOUND, || {
        at = e
            .listings()
            .into_iter()
            .skip(seen)
            .find(|l| l.status == status)
            .map(|l| l.at);
        at.is_some()
    }));
    at.unwrap()
}

#[test]
fn e2e_watch_intake_lifecycle_and_rate_limits() {
    let mut m = MockRepo::new();
    let triage = m.add_open("triage", &[]); // #1
    let icebox = m.add_open("iced", &["autobuild:icebox"]); // #2
    let eligible = m.add_open("eligible", &["autobuild:ready", "groomed"]); // #3
    let blocked = m.add_open("blocked", &["autobuild:ready", "groomed"]); // #4
    m.add_blocker_edge(blocked, local(triage));
    let ungroomed = m.add_open("ungroomed", &["autobuild:ready"]); // #5
    let doing = m.add_open("doing", &["autobuild:in-progress"]); // #6
    let to_abort = m.add_open("abortable", &["autobuild:ready", "groomed", "later"]); // #7
    let mut e = start(m);

    // 1. Startup sync: every status lands; only eligible ready announces.
    for (n, st) in [
        (triage, "triage"),
        (icebox, "icebox"),
        (eligible, "ready"),
        (blocked, "ready"),
        (ungroomed, "ready"),
        (doing, "in_progress"),
        (to_abort, "ready"),
    ] {
        e.wait_status(&format!("#{n}"), st);
    }
    let blocked_row = e
        .svc
        .open_board()
        .unwrap()
        .get_ticket(&format!("#{blocked}"))
        .unwrap()
        .unwrap();
    assert!(!blocked_row.blockers_resolved);
    e.wait_polls(1);
    let mut want_intake = vec![
        ("system".to_string(), format!("#{eligible}")),
        ("system".to_string(), format!("#{to_abort}")),
    ];
    let mut got = e.intake();
    got.sort();
    assert_eq!(got, want_intake, "only eligible ready issues announce");
    let mut wakes = e.wakes();
    wakes.sort();
    assert_eq!(wakes, [format!("#{eligible}"), format!("#{to_abort}")]);

    // 2. Idle polls: every recurring GET is a 304; no points, no GraphQL.
    let (log_len, points) = {
        let m = e.server.mock();
        (m.log.len(), m.points())
    };
    e.wait_polls(2);
    {
        let m = e.server.mock();
        let idle = &m.log[log_len..];
        assert!(!idle.is_empty());
        assert!(
            idle.iter()
                .all(|l| l.status == 304 && l.if_none_match.is_some()),
            "{:#?}",
            m.request_log()[log_len..].to_vec()
        );
        assert_eq!(m.points(), points);
        assert_eq!(m.timeline_graphql_calls(), 0);
    }
    assert_eq!(e.intake().len(), 2, "no duplicate #intake posts");
    assert_eq!(e.wakes().len(), 2);

    // 3. A new ready issue upstream: pushed, announced and woken once.
    let added = e
        .server
        .mock()
        .add_open("added", &["autobuild:ready", "groomed"]); // #8
    e.wait_status(&format!("#{added}"), "ready");
    e.wait_polls(2);
    want_intake.push(("system".into(), format!("#{added}")));
    assert_eq!(e.intake().len(), 3);
    assert_eq!(e.intake()[2], want_intake[2]);
    assert_eq!(e.wakes().len(), 3);

    // 4. `ab ticket create` applies create_labels alongside explicit ones.
    let created = e
        .svc
        .ticket_create_with_options(
            "created",
            "body",
            "ready",
            None,
            CreateTicketOptions {
                labels: vec!["bug".into(), "groomed".into()],
                ..CreateTicketOptions::default()
            },
        )
        .unwrap();
    let created_n: u64 = created.id.trim_start_matches('#').parse().unwrap();
    let labels = e.mock_labels(created_n);
    for l in ["autobuild", "bug", "groomed", "autobuild:ready"] {
        assert!(labels.iter().any(|x| x == l), "{l} missing: {labels:?}");
    }
    e.wait_polls(2);
    let intake = e.intake();
    assert_eq!(intake.len(), 4, "{intake:?}");
    assert_eq!(
        intake[3].1, created.id,
        "the CLI announces; the watch adds none"
    );

    // 5. Lifecycle: start → in-progress; merge → closed completed.
    let slug = "e2e-merge";
    e.svc
        .build_start(&format!("#{eligible}"), Some(slug), None)
        .unwrap();
    assert!(
        e.mock_labels(eligible)
            .contains(&"autobuild:in-progress".to_string())
    );
    e.wait_polls(1);
    e.wait_status(&format!("#{eligible}"), "in_progress");
    e.commit_and_verify(slug);
    e.svc.merge_approve(slug, None, false).unwrap();
    {
        let m = e.server.mock();
        let i = m.issue(eligible);
        assert_eq!(i.state, "closed");
        assert_eq!(i.state_reason.as_deref(), Some("completed"));
        assert!(
            !i.labels.iter().any(|l| l.starts_with("autobuild:")),
            "{:?}",
            i.labels
        );
    }
    e.wait_polls(2);
    assert_eq!(e.status(&format!("#{eligible}")).as_deref(), Some("done"));

    //    start → abort resets to ready without a new announcement.
    let intake_before = e.intake().len();
    let wakes_before = e.wakes().len();
    let b = e
        .svc
        .build_start(&format!("#{to_abort}"), Some("e2e-abort"), None)
        .unwrap();
    e.wait_status(&format!("#{to_abort}"), "in_progress");
    e.svc.build_abort(&b.slug, Some("pausing")).unwrap();
    assert!(
        e.mock_labels(to_abort)
            .contains(&"autobuild:ready".to_string())
    );
    e.wait_status(&format!("#{to_abort}"), "ready");
    e.wait_polls(2);
    assert_eq!(e.intake().len(), intake_before, "abort never re-announces");
    assert_eq!(e.wakes().len(), wakes_before);

    // 6a. 429 + Retry-After: backoff, a diagnostic, automatic resume.
    let t0 = force_next_listing(
        &e,
        429,
        vec![("retry-after".into(), "1".into())],
        json!({"message": "too many requests"}),
    );
    e.wait_log("[tickets:github] [warn:rate_limited]");
    e.wait_polls(1);
    assert_cooldown_respected(&e, t0, "429");
    e.wait_log("[info:rate_limit_cleared]");

    // 6b. Secondary-limit 403.
    let t1 = force_next_listing(
        &e,
        403,
        vec![("retry-after".into(), "1".into())],
        json!({"message": "You have exceeded a secondary rate limit. Please wait."}),
    );
    assert!(
        wait_until_ok(BOUND, || {
            e.logs()
                .iter()
                .filter(|l| l.contains("[warn:rate_limited]"))
                .count()
                >= 2
        }),
        "{}",
        e.logs().join("\n")
    );
    e.wait_polls(1);
    assert_cooldown_respected(&e, t1, "secondary 403");
    assert!(wait_until_ok(BOUND, || {
        e.logs()
            .iter()
            .filter(|l| l.contains("[info:rate_limit_cleared]"))
            .count()
            >= 2
    }));

    // Still the same adapter process, still syncing.
    let late = e
        .server
        .mock()
        .add_open("late", &["autobuild:ready", "groomed"]);
    e.wait_status(&format!("#{late}"), "ready");
    e.wait_polls(2);
    let intake = e.intake();
    assert_eq!(
        intake
            .iter()
            .filter(|(_, r)| r == &format!("#{late}"))
            .count(),
        1
    );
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

    // Teardown is bounded (T-49).
    let t = Instant::now();
    e.sup.stop_ticket_watch();
    assert!(t.elapsed() < Duration::from_secs(5), "{:?}", t.elapsed());
}

/// With core's stdout reader gone, the next event write fails and the
/// process exits with code 3 at once, without waiting for stdin.
#[test]
fn e2e_lost_stdout_exits_3() {
    let mut mock = MockRepo::new();
    mock.add_open("one", &[]);
    let server = MockServer::start(mock);
    let mut cmd = Command::new(BIN);
    for p in PROXIES {
        cmd.env_remove(p);
    }
    let mut child = cmd
        .env("AB_GITHUB_API_BASE", &server.base)
        .env("AB_GITHUB_POLL_INTERVAL_MS", "50")
        .env("GITHUB_TOKEN", "test-token")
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
        "config": {"adapter": {"repo": "octo/widgets"}},
    });
    for (id, method, p) in [(1, "initialize", params), (2, "watch.start", json!({}))] {
        let line = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": p});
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
    // Core goes away: close our read end, then make the watch emit.
    drop(out);
    server.mock().add_open("two", &[]);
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
