//! In-process adapter over pipes: `run(...)` on its own thread with a
//! `FakeGitHubTransport` backed by [`MockForge`].

#![allow(dead_code)]

use std::collections::HashMap;
use std::io::{self, BufRead, Read, Write};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use ab_forge_github::{Deps, run};
use ab_github::testing::{FakeCommandRunner, FakeGitHubTransport};
use ab_github::{EnvSource, SystemClock};
use serde_json::{Value, json};

use super::mock_forge::MockForge;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// stdin: a channel of byte chunks; dropping the sender is EOF.
pub struct ChanReader {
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
        if self.pos >= self.buf.len() {
            match self.rx.recv() {
                Ok(chunk) => {
                    self.buf = chunk;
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

/// How the stdout writer behaves.
#[derive(Default)]
pub struct WriterCtl {
    /// Block inside the next `write` until released (signals `blocked`).
    pub block_next: bool,
    pub blocked: bool,
    pub released: bool,
    /// Fail every write with `BrokenPipe` from now on.
    pub broken: bool,
}

#[derive(Default)]
pub struct Stdout {
    pub bytes: Mutex<Vec<u8>>,
    pub ctl: Mutex<WriterCtl>,
    pub cv: Condvar,
}

#[derive(Clone)]
pub struct Writer(pub Arc<Stdout>);

impl Write for Writer {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        {
            let mut ctl = lock(&self.0.ctl);
            if ctl.broken {
                return Err(io::Error::new(io::ErrorKind::BrokenPipe, "closed"));
            }
            if ctl.block_next {
                ctl.block_next = false;
                ctl.blocked = true;
                self.0.cv.notify_all();
                let (mut ctl, r) = self
                    .0
                    .cv
                    .wait_timeout_while(ctl, Duration::from_secs(20), |c| !c.released)
                    .unwrap_or_else(PoisonError::into_inner);
                assert!(!r.timed_out() || ctl.released, "writer never released");
                ctl.blocked = false;
                if ctl.broken {
                    return Err(io::Error::new(io::ErrorKind::BrokenPipe, "closed"));
                }
            }
        }
        lock(&self.0.bytes).extend_from_slice(b);
        self.0.cv.notify_all();
        Ok(b.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub struct Opts {
    pub config: Value,
    pub poll: Option<Duration>,
    pub env: HashMap<String, String>,
}

impl Default for Opts {
    fn default() -> Self {
        let mut env = HashMap::new();
        env.insert("GITHUB_TOKEN".into(), "test-token".into());
        Self {
            config: json!({"merge_policy": "director", "poll_interval_seconds": 30,
                           "adapter": {"repo": "o/r"}}),
            poll: Some(Duration::from_secs(60)),
            env,
        }
    }
}

pub struct Adapter {
    pub mock: Arc<MockForge>,
    pub transport: Arc<FakeGitHubTransport>,
    pub stdout: Arc<Stdout>,
    tx: Option<Sender<Vec<u8>>>,
    handle: Option<JoinHandle<io::Result<()>>>,
    next_id: i64,
}

pub const WAIT: Duration = Duration::from_secs(10);

impl Adapter {
    pub fn start(mock: MockForge, opts: Opts) -> Self {
        let mock = Arc::new(mock);
        let transport = Arc::new(FakeGitHubTransport::new());
        let m = mock.clone();
        transport.respond_with(move |req| m.handle(req));
        let (tx, rx) = mpsc::channel();
        let stdout = Arc::new(Stdout::default());
        let env: Arc<dyn EnvSource> = Arc::new(opts.env);
        // `gh` is never on the fake PATH: every exec fails as not found.
        let runner = Arc::new(FakeCommandRunner::new());
        for _ in 0..32 {
            runner.push_error(io::ErrorKind::NotFound, "gh not found");
        }
        let deps = Deps {
            env,
            runner,
            clock: Arc::new(SystemClock),
            transport: transport.clone(),
            poll_interval_override: opts.poll,
        };
        let reader = ChanReader {
            rx,
            buf: Vec::new(),
            pos: 0,
        };
        let writer = Writer(stdout.clone());
        let handle = std::thread::spawn(move || run(reader, writer, deps));
        let mut a = Self {
            mock,
            transport,
            stdout,
            tx: Some(tx),
            handle: Some(handle),
            next_id: 1,
        };
        let init = a.call(
            "initialize",
            json!({"protocol_version": 1, "repo_root": "/nonexistent", "base_branch": "main",
                   "config": opts.config}),
        );
        assert!(init.get("result").is_some(), "{init}");
        a
    }

    pub fn send_raw(&self, line: &str) {
        let _ = self
            .tx
            .as_ref()
            .expect("stdin open")
            .send(format!("{line}\n").into_bytes());
    }

    /// Sends a request; returns its id without waiting.
    pub fn send(&mut self, method: &str, params: Value) -> i64 {
        let id = self.next_id;
        self.next_id += 1;
        self.send_raw(
            &json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}).to_string(),
        );
        id
    }

    pub fn call(&mut self, method: &str, params: Value) -> Value {
        let id = self.send(method, params);
        self.wait_response(id, WAIT)
    }

    pub fn result(&mut self, method: &str, params: Value) -> Value {
        let v = self.call(method, params);
        v.get("result")
            .cloned()
            .unwrap_or_else(|| panic!("{method}: {v}"))
    }

    pub fn error(&mut self, method: &str, params: Value) -> Value {
        let v = self.call(method, params);
        v.get("error")
            .cloned()
            .unwrap_or_else(|| panic!("{method}: expected an error: {v}"))
    }

    /// Every complete stdout line, parsed, in order.
    pub fn lines(&self) -> Vec<Value> {
        let bytes = lock(&self.stdout.bytes).clone();
        let text = String::from_utf8(bytes).expect("utf-8 stdout");
        let complete = match text.rfind('\n') {
            Some(i) => &text[..=i],
            None => "",
        };
        complete
            .lines()
            .map(|l| serde_json::from_str(l).unwrap_or_else(|e| panic!("bad line {l:?}: {e}")))
            .collect()
    }

    pub fn wait_until(&self, timeout: Duration, mut f: impl FnMut(&[Value]) -> bool) -> Vec<Value> {
        let deadline = Instant::now() + timeout;
        loop {
            let lines = self.lines();
            if f(&lines) {
                return lines;
            }
            assert!(
                Instant::now() < deadline,
                "timed out; stdout so far: {lines:#?}"
            );
            let g = lock(&self.stdout.bytes);
            let _ = self.stdout.cv.wait_timeout(g, Duration::from_millis(20));
        }
    }

    pub fn wait_response(&self, id: i64, timeout: Duration) -> Value {
        let lines = self.wait_until(timeout, |l| l.iter().any(|v| v["id"] == id));
        lines.into_iter().find(|v| v["id"] == id).unwrap()
    }

    /// The index of the response line for `id`.
    pub fn position_of(&self, id: i64) -> Option<usize> {
        self.lines().iter().position(|v| v["id"] == id)
    }

    pub fn events(&self) -> Vec<Value> {
        self.lines()
            .into_iter()
            .filter(|v| v.get("method").is_some())
            .collect()
    }

    /// Closes stdin and joins the server thread.
    pub fn close(&mut self) -> io::Result<()> {
        self.tx.take();
        let handle = self.handle.take().expect("running");
        let deadline = Instant::now() + WAIT;
        while !handle.is_finished() {
            assert!(Instant::now() < deadline, "run did not exit after EOF");
            std::thread::sleep(Duration::from_millis(5));
        }
        handle.join().expect("server thread")
    }

    pub fn is_finished(&self) -> bool {
        self.handle.as_ref().is_none_or(|h| h.is_finished())
    }

    pub fn join(&mut self) -> io::Result<()> {
        let handle = self.handle.take().expect("running");
        let deadline = Instant::now() + WAIT;
        while !handle.is_finished() {
            assert!(Instant::now() < deadline, "run did not exit");
            std::thread::sleep(Duration::from_millis(5));
        }
        handle.join().expect("server thread")
    }
}

pub fn tracked(id: &str, branch: &str, pr: Option<u64>) -> Value {
    json!({"build_id": id, "slug": id, "branch": branch, "target_branch": "main",
           "pr_number": pr, "pr_url": pr.map(|n| format!("https://github.com/o/r/pull/{n}"))})
}
