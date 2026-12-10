//! The JSON-RPC session and the real server loop (`run_with_limit`),
//! including `watch.start` / `watch.stop` on a background worker.

mod support;

use std::io::{self, BufRead, Read};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use ab_tickets_linear::{Session, run_with_limit};
use serde_json::{Value, json};
use support::mock_linear::KEY;
use support::{H, SharedBuf, wait_until};

const BOUND: Duration = Duration::from_secs(10);

fn init_params(config: Value) -> Value {
    let mut config = config;
    if config.get("adapter").is_none() {
        config["adapter"] = json!({ "team_key": "ENG" });
    }
    json!({
        "protocol_version": 1,
        "repo_root": "/nonexistent/repo",
        "base_branch": "main",
        "config": config,
    })
}

struct T {
    h: H,
    session: Session,
    next_id: i64,
}

impl T {
    fn new(h: H) -> Self {
        let session = h.session();
        Self {
            h,
            session,
            next_id: 1,
        }
    }

    fn raw(&mut self, line: &[u8]) -> Option<Value> {
        self.session
            .handle_line(line)
            .map(|l| serde_json::from_str(&l).unwrap())
    }

    fn call(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        let line = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        let resp = self.raw(line.to_string().as_bytes()).expect("a response");
        assert_eq!(resp["id"], json!(id));
        resp
    }

    #[track_caller]
    fn ok(&mut self, method: &str, params: Value) -> Value {
        let resp = self.call(method, params);
        assert!(resp.get("error").is_none(), "{method}: {resp}");
        resp["result"].clone()
    }

    #[track_caller]
    fn err(&mut self, method: &str, params: Value) -> (i64, String) {
        let resp = self.call(method, params);
        let e = resp
            .get("error")
            .unwrap_or_else(|| panic!("{method}: {resp}"));
        (
            e["code"].as_i64().unwrap(),
            e["message"].as_str().unwrap().to_string(),
        )
    }
}

#[test]
fn handshake_and_capabilities() {
    let mut t = T::new(H::new());
    let r = t.ok("initialize", init_params(json!({})));
    assert_eq!(r["name"], "linear");
    assert_eq!(r["protocol_version"], 1);
    for cap in [
        "validate",
        "watch",
        "priority",
        "assignees",
        "blockers",
        "integration_tree",
        "scope",
        "search",
    ] {
        assert_eq!(r["capabilities"][cap], true, "{cap}: {r}");
    }
    assert!(r.get("authenticated_user").is_none());
    assert_eq!(
        t.h.mock.requests(),
        0,
        "initialize sends no request without `me`"
    );
}

#[test]
fn authenticated_user_only_for_me() {
    let mut t = T::new(H::new());
    let r = t.ok(
        "initialize",
        init_params(json!({ "ready_assignee": "bob" })),
    );
    assert!(r.get("authenticated_user").is_none());
    let r = t.ok("initialize", init_params(json!({ "ready_assignee": "me" })));
    assert_eq!(r["authenticated_user"], "alice");
    // Memoized: the ready listing reuses it.
    t.ok("ticket.list", json!({ "status": "ready" }));
    assert_eq!(t.h.mock.lock().count("AbViewer"), 1);

    let mut h = H::new();
    h.env.clear();
    let mut t = T::new(h);
    let r = t.ok("initialize", init_params(json!({ "ready_assignee": "me" })));
    assert!(r.get("authenticated_user").is_none());
    assert!(
        r["warnings"][0]
            .as_str()
            .unwrap()
            .contains("LINEAR_API_KEY"),
        "{r}"
    );
}

#[test]
fn initialize_reports_config_problems_as_warnings() {
    let mut t = T::new(H::new());
    let r = t.ok(
        "initialize",
        init_params(
            json!({ "adapter": { "team_key": "ENG", "typo": 1 }, "ready_labels": ["node"] }),
        ),
    );
    let w: Vec<&str> = r["warnings"]
        .as_array()
        .unwrap()
        .iter()
        .map(|w| w.as_str().unwrap())
        .collect();
    assert!(
        w.iter()
            .any(|w| w.contains("every operation fails until fixed")),
        "{w:?}"
    );
    assert!(w.iter().any(|w| w.contains("typo")), "{w:?}");
    let (code, _) = t.err("ticket.list", json!({}));
    assert_eq!(code, -32002);
    // validate still answers.
    let v = t.ok("ticket.validate", json!({}));
    assert_eq!(v["ok"], false);
    assert_eq!(t.h.mock.requests(), 0);
}

#[test]
fn protocol_and_method_errors() {
    let mut t = T::new(H::new());
    let (code, _) = t.err("ticket.list", json!({}));
    assert_eq!(code, -32600, "before initialize");
    let mut p = init_params(json!({}));
    p["protocol_version"] = json!(99);
    let (code, msg) = t.err("initialize", p);
    assert_eq!(code, -32602);
    assert!(msg.contains("protocol_version 99"));
    t.ok("initialize", init_params(json!({})));
    let (code, _) = t.err("ticket.frobnicate", json!({}));
    assert_eq!(code, -32601);
    let (code, _) = t.err("ticket.get", json!({ "nope": 1 }));
    assert_eq!(code, -32602);
    let (code, msg) = t.err("ticket.get", json!({ "id": "OPS-7" }));
    assert_eq!(code, -32001);
    assert!(msg.contains("belongs to team OPS"));
    assert!(
        t.raw(br#"{"jsonrpc":"2.0","method":"ticket.list","params":{}}"#)
            .is_none()
    );
    assert!(t.raw(b"   ").is_none());
    assert_eq!(t.ok("shutdown", json!({})), json!({ "ok": true }));
    assert!(t.session.is_shutdown());
}

#[test]
fn errors_never_carry_the_key() {
    let mut t = T::new(H::new());
    t.ok("initialize", init_params(json!({})));
    t.h.mock.lock().force(
        "AbTeam",
        400,
        json!({ "errors": [{ "message": format!("key {KEY} rejected"), "extensions": { "code": "AUTHENTICATION_ERROR" } }] }),
        &[],
    );
    let resp = t.call("ticket.list", json!({}));
    assert_eq!(resp["error"]["code"], -32004);
    assert!(!resp.to_string().contains(KEY), "{resp}");
}

#[test]
fn rate_limited_calls_carry_retry_after() {
    let mut t = T::new(H::new());
    t.ok("initialize", init_params(json!({})));
    let reset = t.h.mock.lock().now_ms + 30_000;
    t.h.mock.lock().force_rate_limit("AbTeam", reset);
    let resp = t.call("ticket.list", json!({}));
    assert_eq!(resp["error"]["code"], -32005);
    assert_eq!(resp["error"]["data"]["retry_after_seconds"], 30, "{resp}");
}

fn run_lines(input: &[u8], max: usize) -> Vec<Value> {
    let h = H::new();
    let out = SharedBuf::new();
    run_with_limit(input, out.clone(), h.deps(), max).unwrap();
    out.lines()
}

#[test]
fn loop_recovers_from_bad_lines() {
    let init = json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": init_params(json!({})) }).to_string();
    let mut input = Vec::new();
    input.extend_from_slice(format!("{{\"pad\":\"{}\"}}\n", "x".repeat(2000)).as_bytes());
    input.extend_from_slice(b"{not json\n");
    input.extend_from_slice(b"\xff\xfe{}\n");
    input.extend_from_slice(b"[]\n");
    input.extend_from_slice(b"{\"jsonrpc\":\"2.0\"}\n");
    input.extend_from_slice(b"{\"jsonrpc\":\"2.0\",\"id\":7}\n");
    input.extend_from_slice(b"{\"jsonrpc\":\"1.0\",\"id\":\"x\",\"method\":\"shutdown\"}\n");
    input.extend_from_slice(b"\n");
    input.extend_from_slice(init.as_bytes());
    input.push(b'\n');
    input.extend_from_slice(
        b"{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"ticket.list\",\"params\":{}}\r\n",
    );
    input.extend_from_slice(b"{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"shutdown\"}\n");
    input.extend_from_slice(b"{\"jsonrpc\":\"2.0\",\"id\":4,\"method\":\"ticket.list\"}\n");
    let out = run_lines(&input, 1024);
    let codes: Vec<(Value, Option<i64>)> = out
        .iter()
        .map(|r| (r["id"].clone(), r["error"]["code"].as_i64()))
        .collect();
    assert_eq!(
        codes,
        vec![
            (Value::Null, Some(-32700)),
            (Value::Null, Some(-32700)),
            (Value::Null, Some(-32700)),
            (Value::Null, Some(-32600)),
            (Value::Null, Some(-32600)),
            (json!(7), Some(-32600)),
            (json!("x"), Some(-32600)),
            (json!(1), None),
            (json!(2), None),
            (json!(3), None),
        ],
        "{out:#?}"
    );
    assert!(
        out[0]["error"]["message"]
            .as_str()
            .unwrap()
            .contains("1024-byte cap")
    );
}

#[test]
fn loop_exits_cleanly_on_eof_and_partial_last_line() {
    let out = run_lines(
        b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"shutdown\"}",
        1024,
    );
    assert_eq!(out.len(), 1);
    assert_eq!(out[0]["result"], json!({ "ok": true }));
    assert!(run_lines(b"", 1024).is_empty());
}

// --- watch through the server loop ---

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
    h: H,
    tx: Option<Sender<Vec<u8>>>,
    out: SharedBuf,
    fatal: Arc<Mutex<Vec<i32>>>,
    server: Option<JoinHandle<io::Result<()>>>,
    next_id: i64,
}

fn start(h: H) -> S {
    start_with(h, SharedBuf::new())
}

fn start_with(mut h: H, out: SharedBuf) -> S {
    h.env
        .insert("AB_LINEAR_POLL_INTERVAL_MS".into(), "50".into());
    let fatal: Arc<Mutex<Vec<i32>>> = Arc::default();
    let f = fatal.clone();
    let mut deps = h.deps();
    deps.on_fatal = Arc::new(move |code| f.lock().unwrap().push(code));
    let (tx, rx) = mpsc::channel();
    let reader = ChanReader {
        rx,
        buf: Vec::new(),
        pos: 0,
    };
    let w = out.clone();
    let server = thread::spawn(move || run_with_limit(reader, w, deps, 1 << 20));
    S {
        h,
        tx: Some(tx),
        out,
        fatal,
        server: Some(server),
        next_id: 1,
    }
}

impl S {
    fn send(&mut self, method: &str, params: Value) -> i64 {
        let id = self.next_id;
        self.next_id += 1;
        let line = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        self.tx
            .as_ref()
            .unwrap()
            .send(format!("{line}\n").into_bytes())
            .unwrap();
        id
    }

    fn response_index(&self, id: i64) -> usize {
        let mut found = None;
        wait_until(BOUND, || {
            found = self.out.lines().iter().position(|l| l["id"] == json!(id));
            found.is_some()
        });
        found.unwrap()
    }

    fn ok(&mut self, method: &str, params: Value) -> Value {
        let id = self.send(method, params);
        let i = self.response_index(id);
        let r = self.out.lines()[i].clone();
        assert!(r.get("error").is_none(), "{method}: {r}");
        r["result"].clone()
    }

    fn call(&mut self, method: &str, params: Value) -> Value {
        let id = self.send(method, params);
        let i = self.response_index(id);
        self.out.lines()[i].clone()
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

#[test]
fn watch_start_requires_initialize_and_a_valid_config_without_http() {
    let mut s = start(H::new());
    assert_eq!(s.call("watch.start", json!({}))["error"]["code"], -32600);
    s.ok(
        "initialize",
        init_params(json!({ "ready_labels": ["node"] })),
    );
    assert_eq!(s.call("watch.start", json!({}))["error"]["code"], -32002);
    assert_eq!(s.h.mock.requests(), 0);
    let (elapsed, r) = s.shutdown();
    r.unwrap();
    assert!(elapsed < Duration::from_millis(500));
}

#[test]
fn snapshot_upserts_idempotent_start_and_nothing_after_stop() {
    let h = H::new();
    h.mock.lock().add("ENG", "one", "Todo", &[]);
    let mut s = start(h);
    s.init();
    assert_eq!(s.ok("watch.start", json!({})), json!({ "watching": true }));
    let ev = s.wait_events(1);
    assert_eq!(ev[0]["method"], "event.snapshot");
    assert_eq!(ev[0]["params"]["tickets"][0]["id"], "ENG-1");
    assert_eq!(s.ok("watch.start", json!({})), json!({ "watching": true }));

    s.h.mock.lock().add("ENG", "two", "Todo", &[]);
    let ev = s.wait_events(2);
    assert_eq!(ev[1]["method"], "event.ticket_upserted");
    assert_eq!(ev[1]["params"]["ticket"]["id"], "ENG-2");

    let mut workers: Vec<String> =
        s.h.mock
            .threads
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, op)| op == "AbIssueList" || op == "AbIssueDelta")
            .map(|(n, _)| n.clone())
            .collect();
    workers.sort();
    workers.dedup();
    assert_eq!(workers, ["ab-tickets-linear-watch-1"]);

    let stop_id = s.send("watch.stop", json!({}));
    let stop_at = s.response_index(stop_id);
    assert_eq!(
        s.out.lines()[stop_at]["result"],
        json!({ "watching": false })
    );
    s.h.mock.lock().add("ENG", "three", "Todo", &[]);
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
    let h = H::new();
    h.mock.lock().add("ENG", "one", "Todo", &[]);
    let gate = h.mock.gate("AbIssueList");
    let mut s = start(h);
    s.init();
    s.ok("watch.start", json!({}));
    assert!(gate.wait_held(BOUND));
    let r = s.ok("ticket.get", json!({ "id": "ENG-1" }));
    assert_eq!(r["ticket"]["id"], "ENG-1");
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
    let h = H::new();
    let gate = h.mock.gate("AbIssueList");
    let mut s = start(h);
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

#[test]
fn a_stopped_generation_emits_nothing_after_restart() {
    let h = H::new();
    h.mock.lock().add("ENG", "one", "Todo", &[]);
    let gate = h.mock.gate("AbIssueList");
    let mut s = start(h);
    s.init();
    s.ok("watch.start", json!({}));
    assert!(gate.wait_held(BOUND));
    // Stop and restart while generation 1 is stuck mid-poll.
    s.ok("watch.stop", json!({}));
    gate.release();
    thread::sleep(Duration::from_millis(200));
    assert!(s.events().is_empty(), "{:?}", s.events());
    s.ok("watch.start", json!({}));
    let ev = s.wait_events(1);
    assert_eq!(ev.len(), 1, "{ev:?}");
    assert_eq!(ev[0]["method"], "event.snapshot");
    let (_, r) = s.shutdown();
    r.unwrap();
}

#[test]
fn event_write_failure_runs_the_fatal_hook_once_and_writes_nothing_more() {
    let h = H::new();
    h.mock.lock().add("ENG", "one", "Todo", &[]);
    let out = SharedBuf::new();
    // `initialize` and `watch.start` responses succeed; the snapshot fails.
    out.fail_writes_after(2);
    let mut s = start_with(h, out);
    s.init();
    s.ok("watch.start", json!({}));
    wait_until(BOUND, || !s.fatal.lock().unwrap().is_empty());
    assert_eq!(*s.fatal.lock().unwrap(), [3]);
    s.h.mock.lock().add("ENG", "two", "Todo", &[]);
    let requests = s.h.mock.requests();
    thread::sleep(Duration::from_millis(300));
    assert_eq!(s.h.mock.requests(), requests, "the worker stopped polling");
    assert_eq!(s.out.failed_writes(), 1, "no write after the failing one");
    assert_eq!(s.out.lines().len(), 2);
    assert_eq!(*s.fatal.lock().unwrap(), [3]);
    let t0 = Instant::now();
    s.send("ticket.validate", json!({}));
    let (elapsed, r) = s.join(t0);
    assert_eq!(r.unwrap_err().kind(), io::ErrorKind::BrokenPipe);
    assert!(elapsed < Duration::from_millis(500), "{elapsed:?}");
}
