//! `watch.start` / `watch.stop` through the real server loop
//! (`run_with_limit`) on a background thread: a channel-fed stdin, a shared
//! output buffer, the in-process mock transport with request gates, and a
//! 50ms test poll interval.

mod support;

use std::collections::HashMap;
use std::io::{self, BufRead, Read};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use ab_github::EnvSource;
use ab_github::testing::{FakeCommandRunner, ManualClock, wait_until};
use ab_tickets_github::{Deps, run_with_limit};
use serde_json::{Value, json};
use support::SharedBuf;
use support::mock_github::{Ev, MockRepo, Shared, fake_transport, lock, shared};

const REPO: &str = "/repos/octo/widgets";
const BOUND: Duration = Duration::from_secs(10);

/// A `BufRead` over lines sent through a channel; EOF once the sender drops.
struct ChanReader {
    rx: Receiver<Vec<u8>>,
    buf: Vec<u8>,
    pos: usize,
}

impl Read for ChanReader {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        let n = {
            let avail = self.fill_buf()?;
            let n = avail.len().min(out.len());
            out[..n].copy_from_slice(&avail[..n]);
            n
        };
        self.consume(n);
        Ok(n)
    }
}

impl BufRead for ChanReader {
    fn fill_buf(&mut self) -> io::Result<&[u8]> {
        if self.pos == self.buf.len() {
            match self.rx.recv() {
                Ok(bytes) => {
                    self.buf = bytes;
                    self.pos = 0;
                }
                Err(_) => return Ok(&[]),
            }
        }
        Ok(&self.buf[self.pos..])
    }

    fn consume(&mut self, n: usize) {
        self.pos += n;
    }
}

struct S {
    mock: Shared,
    tx: Option<Sender<Vec<u8>>>,
    out: SharedBuf,
    fatal: Arc<Mutex<Vec<i32>>>,
    /// The requesting thread's name, per request, in order.
    threads: Arc<Mutex<Vec<(String, String, String)>>>,
    server: Option<JoinHandle<io::Result<()>>>,
    next_id: i64,
}

fn start(mock: MockRepo) -> S {
    start_with(mock, SharedBuf::new())
}

fn start_with(mock: MockRepo, out: SharedBuf) -> S {
    let mock = shared(mock);
    let threads: Arc<Mutex<Vec<(String, String, String)>>> = Arc::default();
    {
        let threads = threads.clone();
        // First, so a request is recorded on arrival, before any gate holds it.
        lock(&mock).hooks.insert(
            0,
            Arc::new(move |method: &str, path: &str| {
                let name = thread::current().name().unwrap_or("?").to_string();
                threads
                    .lock()
                    .unwrap()
                    .push((name, method.to_string(), path.to_string()));
            }),
        );
    }
    let env: HashMap<String, String> = HashMap::from([
        ("GITHUB_TOKEN".to_string(), "test-token".to_string()),
        ("AB_GITHUB_POLL_INTERVAL_MS".to_string(), "50".to_string()),
    ]);
    let env: Arc<dyn EnvSource> = Arc::new(env);
    let runner = Arc::new(FakeCommandRunner::new());
    runner.push_error(io::ErrorKind::NotFound, "no gh");
    let fatal: Arc<Mutex<Vec<i32>>> = Arc::default();
    let f = fatal.clone();
    let deps = Deps {
        env,
        runner,
        clock: Arc::new(ManualClock::at_epoch_secs(1_700_000_000)),
        transport: fake_transport(mock.clone()),
        on_fatal: Arc::new(move |code| f.lock().unwrap().push(code)),
    };
    let (tx, rx) = mpsc::channel();
    let reader = ChanReader {
        rx,
        buf: Vec::new(),
        pos: 0,
    };
    let w = out.clone();
    let server = thread::spawn(move || run_with_limit(reader, w, deps, 1 << 20));
    S {
        mock,
        tx: Some(tx),
        out,
        fatal,
        threads,
        server: Some(server),
        next_id: 1,
    }
}

fn init_params(config: Value) -> Value {
    let mut config = config;
    config["adapter"] = json!({"repo": "octo/widgets"});
    json!({
        "protocol_version": 1,
        "repo_root": "/nonexistent/repo",
        "base_branch": "main",
        "config": config,
    })
}

impl S {
    fn send(&mut self, method: &str, params: Value) -> i64 {
        let id = self.next_id;
        self.next_id += 1;
        let line = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        self.tx
            .as_ref()
            .unwrap()
            .send(format!("{line}\n").into_bytes())
            .unwrap();
        id
    }

    /// Index of the response line for `id` (waits for it).
    fn response_index(&self, id: i64) -> usize {
        let mut found = None;
        wait_until(BOUND, || {
            found = self.out.lines().iter().position(|l| l["id"] == json!(id));
            found.is_some()
        });
        found.unwrap()
    }

    fn call(&mut self, method: &str, params: Value) -> Value {
        let id = self.send(method, params);
        let i = self.response_index(id);
        self.out.lines()[i].clone()
    }

    fn ok(&mut self, method: &str, params: Value) -> Value {
        let r = self.call(method, params);
        assert!(r.get("error").is_none(), "{method}: {r}");
        r["result"].clone()
    }

    fn init(&mut self) {
        self.ok("initialize", init_params(json!({})));
    }

    fn events(&self) -> Vec<Value> {
        self.out
            .lines()
            .into_iter()
            .filter(|l| l.get("method").is_some())
            .collect()
    }

    fn wait_events(&self, n: usize) -> Vec<Value> {
        wait_until(BOUND, || self.events().len() >= n);
        self.events()
    }

    fn requests_by(&self, thread: &str) -> Vec<(String, String)> {
        self.threads
            .lock()
            .unwrap()
            .iter()
            .filter(|(t, _, _)| t == thread)
            .map(|(_, m, p)| (m.clone(), p.clone()))
            .collect()
    }

    /// Sends `shutdown` and joins the server; returns how long that took.
    fn shutdown(&mut self) -> (Duration, io::Result<()>) {
        let t0 = Instant::now();
        self.send("shutdown", json!({}));
        self.join(t0)
    }

    fn join(&mut self, t0: Instant) -> (Duration, io::Result<()>) {
        let server = self.server.take().unwrap();
        wait_until(BOUND, || server.is_finished());
        let r = server.join().unwrap();
        (t0.elapsed(), r)
    }
}

impl Drop for S {
    fn drop(&mut self) {
        self.tx.take();
    }
}

fn reopened_fresh(m: &mut MockRepo) -> u64 {
    m.add_issue_with(
        "fresh",
        "open",
        Some("reopened"),
        &["autobuild:ready"],
        vec![
            Ev::Labeled("autobuild:ready".into()),
            Ev::Reopened,
            Ev::Labeled("autobuild:ready".into()),
        ],
    )
}

#[test]
fn watch_start_requires_initialize_and_a_valid_config_without_http() {
    let mut s = start(MockRepo::new());
    let r = s.call("watch.start", json!({}));
    assert_eq!(r["error"]["code"], -32600);
    s.ok(
        "initialize",
        init_params(json!({"ready_labels": ["autobuild:ready"]})),
    );
    let r = s.call("watch.start", json!({}));
    assert_eq!(r["error"]["code"], -32002, "{r}");
    assert!(s.threads.lock().unwrap().is_empty(), "no HTTP");
    let (elapsed, r) = s.shutdown();
    r.unwrap();
    assert!(elapsed < Duration::from_millis(500));
}

#[test]
fn snapshot_upserts_idempotent_start_and_nothing_after_stop() {
    let mut m = MockRepo::new();
    m.add_open("one", &["autobuild:ready"]);
    let mut s = start(m);
    s.init();
    assert_eq!(s.ok("watch.start", json!({})), json!({"watching": true}));
    let ev = s.wait_events(1);
    assert_eq!(ev[0]["method"], "event.snapshot");
    assert_eq!(ev[0]["params"]["tickets"][0]["id"], "#1");
    // Idempotent while watching: still one worker.
    assert_eq!(s.ok("watch.start", json!({})), json!({"watching": true}));

    lock(&s.mock).add_open("two", &[]);
    let ev = s.wait_events(2);
    assert_eq!(ev[1]["method"], "event.ticket_upserted");
    assert_eq!(ev[1]["params"]["ticket"]["id"], "#2");

    let workers: Vec<String> = {
        let t = s.threads.lock().unwrap();
        let mut names: Vec<String> = t.iter().map(|(n, _, _)| n.clone()).collect();
        names.dedup();
        names.sort();
        names.dedup();
        names
    };
    assert_eq!(workers, ["ab-tickets-github-watch-1"]);

    // Stop, then a change that a live watch would report.
    let stop_id = s.send("watch.stop", json!({}));
    let stop_at = s.response_index(stop_id);
    assert_eq!(s.out.lines()[stop_at]["result"], json!({"watching": false}));
    lock(&s.mock).add_open("three", &[]);
    thread::sleep(Duration::from_millis(300));
    let lines = s.out.lines();
    assert!(
        lines[stop_at + 1..]
            .iter()
            .all(|l| l.get("method").is_none()),
        "an event followed the watch.stop response: {lines:#?}"
    );
    let (_, r) = s.shutdown();
    r.unwrap();
}

#[test]
fn requests_are_served_while_a_poll_is_blocked_and_shutdown_is_bounded() {
    let mut m = MockRepo::new();
    m.add_open("one", &[]);
    let gate = m.add_gate("GET", &format!("{REPO}/issues"));
    let mut s = start(m);
    s.init();
    s.ok("watch.start", json!({}));
    assert!(gate.wait_held(BOUND));
    // The poll is stuck in its listing request; requests still flow.
    let r = s.ok("ticket.get", json!({"id": "#1"}));
    assert_eq!(r["ticket"]["id"], "#1");
    let (elapsed, r) = s.shutdown();
    r.unwrap();
    assert!(
        elapsed < Duration::from_millis(1500),
        "shutdown took {elapsed:?}"
    );
    gate.release();
}

#[test]
fn eof_is_bounded_while_a_poll_is_blocked() {
    let mut m = MockRepo::new();
    m.add_open("one", &[]);
    let gate = m.add_gate("GET", &format!("{REPO}/issues"));
    let mut s = start(m);
    s.init();
    s.ok("watch.start", json!({}));
    assert!(gate.wait_held(BOUND));
    let t0 = Instant::now();
    s.tx.take();
    let (elapsed, r) = s.join(t0);
    r.unwrap();
    assert!(
        elapsed < Duration::from_millis(1500),
        "EOF took {elapsed:?}"
    );
    gate.release();
}

/// A stopped generation finishing its in-flight reopen-timeline request
/// after a restart can neither emit, send another request, nor touch the new
/// generation's reopen memo.
#[test]
fn stale_generation_late_timeline_response_is_inert() {
    let mut m = MockRepo::new();
    let n = reopened_fresh(&mut m);
    let gate = m.add_gate("POST", "/graphql");
    let detail = format!("{REPO}/issues/{n}");
    let tag_a = m.issue_etag(n);
    let mut s = start(m);
    s.init();
    s.ok("watch.start", json!({}));
    assert!(
        gate.wait_held(BOUND),
        "gen 1 is held in its timeline request"
    );

    // The detail revision changes (A -> B) before generation 2 starts.
    lock(&s.mock).bump_etag(&detail);
    let tag_b = lock(&s.mock).issue_etag(n);
    assert_ne!(tag_a, tag_b);
    s.ok("watch.stop", json!({}));
    let start2 = s.send("watch.start", json!({}));
    let start2_at = s.response_index(start2);
    let ev = s.wait_events(1);
    assert_eq!(ev[0]["method"], "event.snapshot");
    assert_eq!(ev[0]["params"]["tickets"][0]["status"], "ready");
    assert_eq!(
        lock(&s.mock).timeline_graphql_calls(),
        1,
        "gen 2's own check"
    );

    let gen1 = "ab-tickets-github-watch-1";
    let gen2 = "ab-tickets-github-watch-2";
    let gen1_before = s.requests_by(gen1);
    assert_eq!(
        gen1_before.last().unwrap(),
        &("POST".to_string(), "/graphql".to_string())
    );
    let log_at_release = lock(&s.mock).log.len();
    gate.release();

    // Gen 1's response lands (Fresh for validator A), then gen 2 polls on.
    wait_until(BOUND, || lock(&s.mock).timeline_graphql_calls() == 2);
    let gen2_listings_at_release = s
        .requests_by(gen2)
        .iter()
        .filter(|(_, p)| p == &format!("{REPO}/issues"))
        .count();
    wait_until(BOUND, || {
        s.requests_by(gen2)
            .iter()
            .filter(|(_, p)| p == &format!("{REPO}/issues"))
            .count()
            >= gen2_listings_at_release + 3
    });
    // Gen 1 sent nothing after its held request.
    assert_eq!(s.requests_by(gen1), gen1_before);
    {
        let m = lock(&s.mock);
        assert_eq!(
            m.timeline_graphql_calls(),
            2,
            "gen 2's idle polls never re-check"
        );
        let details: Vec<_> = m.log[log_at_release..]
            .iter()
            .filter(|l| l.path == detail)
            .collect();
        assert!(!details.is_empty());
        assert!(
            details
                .iter()
                .all(|l| l.status == 304 && l.if_none_match.as_deref() == Some(tag_b.as_str())),
            "gen 2's memo still maps {n} -> B: {details:#?}"
        );
    }
    // Only gen 2's snapshot follows its start response: idle, and nothing
    // from gen 1.
    let lines = s.out.lines();
    let after: Vec<&Value> = lines[start2_at + 1..]
        .iter()
        .filter(|l| l.get("method").is_some())
        .collect();
    assert_eq!(after.len(), 1, "{after:#?}");

    // The memo is validator-keyed: a timeline change without a new detail
    // revision is not re-checked.
    lock(&s.mock).issue_mut(n).timeline.push(Ev::Reopened);
    // Two more gen-2 polls (listing, dependency list, detail each).
    let sent = s.requests_by(gen2).len();
    wait_until(BOUND, || s.requests_by(gen2).len() >= sent + 6);
    assert_eq!(lock(&s.mock).timeline_graphql_calls(), 2);

    // Both workers are done: shutdown does not wait out its bound.
    let (elapsed, r) = s.shutdown();
    r.unwrap();
    assert!(elapsed < Duration::from_millis(500), "{elapsed:?}");
}

#[test]
fn event_write_failure_runs_the_fatal_hook_once_and_writes_nothing_more() {
    let mut m = MockRepo::new();
    m.add_open("one", &[]);
    let out = SharedBuf::new();
    // `initialize` and `watch.start` responses succeed; the snapshot fails.
    out.fail_writes_after(2);
    let mut s = start_with(m, out);
    s.init();
    s.ok("watch.start", json!({}));
    wait_until(BOUND, || !s.fatal.lock().unwrap().is_empty());
    assert_eq!(*s.fatal.lock().unwrap(), [3]);
    lock(&s.mock).add_open("two", &[]);
    let requests = s.threads.lock().unwrap().len();
    thread::sleep(Duration::from_millis(300));
    assert_eq!(
        s.threads.lock().unwrap().len(),
        requests,
        "the worker stopped polling"
    );
    assert_eq!(s.out.failed_writes(), 1, "no write after the failing one");
    assert_eq!(s.out.lines().len(), 2);
    assert_eq!(*s.fatal.lock().unwrap(), [3]);

    // The next response cannot be written either: the loop ends with an
    // error, promptly (the worker is already done).
    let t0 = Instant::now();
    s.send("ticket.validate", json!({}));
    let (elapsed, r) = s.join(t0);
    assert_eq!(r.unwrap_err().kind(), io::ErrorKind::BrokenPipe);
    assert!(elapsed < Duration::from_millis(500), "{elapsed:?}");
    assert_eq!(s.out.failed_writes(), 1);
}
