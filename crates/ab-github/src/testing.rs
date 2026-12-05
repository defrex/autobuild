//! Test-support fakes, available in-crate under `cfg(test)` and to downstream
//! crates via the `test-support` feature.
//!
//! No primitive here waits without a bound: on timeout they panic with a
//! diagnostic, so a concurrency regression fails instead of hanging.

use std::collections::{HashMap, VecDeque};
use std::fmt::{Debug, Display};
use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::Value;

use crate::sys::{Clock, CommandOutput, CommandRunner};
use crate::transport::{GitHubTransport, Method, RawRequest, RawResponse, TransportError};

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A JSON response with the given status.
pub fn json_response(status: u16, value: Value) -> RawResponse {
    RawResponse::new(status)
        .with_header("content-type", "application/json")
        .with_body(value.to_string())
}

type Handler = Arc<dyn Fn(&RawRequest) -> RawResponse + Send + Sync>;

#[derive(Default)]
struct FakeInner {
    scripted: HashMap<(Method, String), VecDeque<Result<RawResponse, TransportError>>>,
    handler: Option<Handler>,
    requests: Vec<RawRequest>,
    statuses: Vec<Option<u16>>,
}

/// Scripted in-memory transport.
///
/// Responses are matched FIFO by `(Method, path-with-query)`, then by
/// `(Method, path)`, then fall back to the handler (if set), then to a 404.
/// The handler runs with no lock held, so it may block on a [`Gate`].
#[derive(Default)]
pub struct FakeGitHubTransport {
    inner: Mutex<FakeInner>,
}

impl FakeGitHubTransport {
    pub fn new() -> Self {
        Self::default()
    }

    /// Queues a response for `(method, path_with_query)`.
    pub fn push(&self, method: Method, path: &str, response: RawResponse) {
        lock(&self.inner)
            .scripted
            .entry((method, path.to_owned()))
            .or_default()
            .push_back(Ok(response));
    }

    /// Queues a transport error for `(method, path_with_query)`.
    pub fn push_error(&self, method: Method, path: &str, error: TransportError) {
        lock(&self.inner)
            .scripted
            .entry((method, path.to_owned()))
            .or_default()
            .push_back(Err(error));
    }

    /// Answers every unscripted request with `handler`.
    pub fn respond_with<F>(&self, handler: F)
    where
        F: Fn(&RawRequest) -> RawResponse + Send + Sync + 'static,
    {
        lock(&self.inner).handler = Some(Arc::new(handler));
    }

    /// Every request sent so far, in order.
    pub fn requests(&self) -> Vec<RawRequest> {
        lock(&self.inner).requests.clone()
    }

    pub fn request_count(&self) -> usize {
        lock(&self.inner).requests.len()
    }

    /// The status of each response, in order (`None` for transport errors).
    pub fn statuses(&self) -> Vec<Option<u16>> {
        lock(&self.inner).statuses.clone()
    }

    /// Panics if any scripted response was not consumed.
    pub fn assert_exhausted(&self) {
        let inner = lock(&self.inner);
        let left: Vec<String> = inner
            .scripted
            .iter()
            .filter(|(_, q)| !q.is_empty())
            .map(|((m, p), q)| format!("{m} {p} ({} left)", q.len()))
            .collect();
        assert!(left.is_empty(), "unconsumed scripted responses: {left:?}");
    }
}

impl GitHubTransport for FakeGitHubTransport {
    fn send(&self, req: &RawRequest) -> Result<RawResponse, TransportError> {
        enum Next {
            Scripted(Result<RawResponse, TransportError>),
            Handler(Handler),
            NotFound,
        }
        let next = {
            let mut inner = lock(&self.inner);
            inner.requests.push(req.clone());
            let full = req.path_and_query().to_owned();
            let path = full.split('?').next().unwrap_or(&full).to_owned();
            let popped = [full, path].into_iter().find_map(|key| {
                inner
                    .scripted
                    .get_mut(&(req.method, key))
                    .and_then(VecDeque::pop_front)
            });
            match (popped, &inner.handler) {
                (Some(scripted), _) => Next::Scripted(scripted),
                (None, Some(handler)) => Next::Handler(handler.clone()),
                (None, None) => Next::NotFound,
            }
        }; // unlocked: the handler may block.
        let result = match next {
            Next::Scripted(result) => result,
            Next::Handler(handler) => Ok(handler(req)),
            Next::NotFound => Ok(json_response(
                404,
                serde_json::json!({"message": "Not Found"}),
            )),
        };
        lock(&self.inner)
            .statuses
            .push(result.as_ref().ok().map(|r| r.status));
        result
    }
}

/// A manually advanced clock with a one-shot panic trigger.
pub struct ManualClock {
    now: Mutex<SystemTime>,
    panic_next: AtomicBool,
}

impl ManualClock {
    pub fn new(start: SystemTime) -> Self {
        Self {
            now: Mutex::new(start),
            panic_next: AtomicBool::new(false),
        }
    }

    /// A clock at a fixed, arbitrary epoch time.
    pub fn at_epoch_secs(secs: u64) -> Self {
        Self::new(UNIX_EPOCH + Duration::from_secs(secs))
    }

    pub fn advance(&self, d: Duration) {
        let mut now = lock(&self.now);
        *now += d;
    }

    pub fn set(&self, t: SystemTime) {
        *lock(&self.now) = t;
    }

    /// The next `now()` call panics (once).
    pub fn panic_next(&self) {
        self.panic_next.store(true, Ordering::SeqCst);
    }
}

impl Clock for ManualClock {
    fn now(&self) -> SystemTime {
        if self.panic_next.swap(false, Ordering::SeqCst) {
            panic!("ManualClock: scripted panic");
        }
        *lock(&self.now)
    }
}

/// One scripted command result.
#[derive(Clone, Debug)]
pub enum Scripted {
    Output(CommandOutput),
    Error(io::ErrorKind, String),
    Panic(String),
}

type Hook = Arc<dyn Fn() + Send + Sync>;

/// Records `(program, args, cwd)` of every invocation.
pub type Invocation = (String, Vec<String>, Option<String>);

#[derive(Default)]
struct ScriptState {
    queue: VecDeque<Scripted>,
    invocations: Vec<Invocation>,
}

impl ScriptState {
    fn record(&mut self, program: &str, args: &[&str], cwd: Option<&Path>) {
        self.invocations.push((
            program.to_owned(),
            args.iter().map(|a| (*a).to_owned()).collect(),
            cwd.map(|p| p.display().to_string()),
        ));
    }
}

fn play(scripted: Scripted) -> io::Result<CommandOutput> {
    match scripted {
        Scripted::Output(out) => Ok(out),
        Scripted::Error(kind, message) => Err(io::Error::new(kind, message)),
        Scripted::Panic(message) => panic!("{message}"),
    }
}

/// A command runner that plays back scripted results in order and panics
/// when unscripted.
#[derive(Default)]
pub struct FakeCommandRunner {
    state: Mutex<ScriptState>,
    hook: Mutex<Option<Hook>>,
}

impl FakeCommandRunner {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(&self, scripted: Scripted) {
        lock(&self.state).queue.push_back(scripted);
    }

    pub fn push_output(&self, out: CommandOutput) {
        self.push(Scripted::Output(out));
    }

    /// Exit 0 with `stdout`.
    pub fn push_stdout(&self, stdout: &str) {
        self.push_output(CommandOutput {
            code: Some(0),
            stdout: stdout.into(),
            stderr: String::new(),
        });
    }

    /// Non-zero exit.
    pub fn push_exit(&self, code: i32, stdout: &str, stderr: &str) {
        self.push_output(CommandOutput {
            code: Some(code),
            stdout: stdout.into(),
            stderr: stderr.into(),
        });
    }

    /// A spawn error (`NotFound` simulates a missing binary).
    pub fn push_error(&self, kind: io::ErrorKind, message: &str) {
        self.push(Scripted::Error(kind, message.into()));
    }

    /// Runs `hook` during every exec, before the scripted result is returned.
    pub fn set_hook(&self, hook: impl Fn() + Send + Sync + 'static) {
        *lock(&self.hook) = Some(Arc::new(hook));
    }

    pub fn calls(&self) -> usize {
        lock(&self.state).invocations.len()
    }

    pub fn invocations(&self) -> Vec<Invocation> {
        lock(&self.state).invocations.clone()
    }
}

impl CommandRunner for FakeCommandRunner {
    fn run(&self, program: &str, args: &[&str], cwd: Option<&Path>) -> io::Result<CommandOutput> {
        let next = {
            let mut st = lock(&self.state);
            st.record(program, args, cwd);
            st.queue.pop_front()
        };
        let hook = lock(&self.hook).clone();
        if let Some(hook) = hook {
            hook();
        }
        play(next.unwrap_or_else(|| panic!("FakeCommandRunner: unscripted `{program}` call")))
    }
}

/// A scripted runner whose execs (while gated) signal `entered` and then
/// block until [`GatedCommandRunner::release`] (bounded by 10s).
pub struct GatedCommandRunner {
    script: FakeCommandRunner,
    gated: AtomicBool,
    execs: AtomicUsize,
    entered: Mutex<Sender<()>>,
    release_tx: Mutex<Sender<()>>,
    release_rx: Mutex<Receiver<()>>,
    hook: Mutex<Option<Hook>>,
}

impl GatedCommandRunner {
    /// Returns the runner (gated) and the `entered` receiver.
    pub fn new() -> (Arc<Self>, Receiver<()>) {
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let runner = Arc::new(Self {
            script: FakeCommandRunner::new(),
            gated: AtomicBool::new(true),
            execs: AtomicUsize::new(0),
            entered: Mutex::new(entered_tx),
            release_tx: Mutex::new(release_tx),
            release_rx: Mutex::new(release_rx),
            hook: Mutex::new(None),
        });
        (runner, entered_rx)
    }

    pub fn push(&self, scripted: Scripted) {
        self.script.push(scripted);
    }

    pub fn push_stdout(&self, stdout: &str) {
        self.script.push_stdout(stdout);
    }

    pub fn push_exit(&self, code: i32) {
        self.script.push_exit(code, "", "");
    }

    /// When ungated, execs neither signal nor block.
    pub fn set_gated(&self, gated: bool) {
        self.gated.store(gated, Ordering::SeqCst);
    }

    /// Runs after the release gate returns, before the scripted result.
    pub fn set_hook(&self, hook: impl Fn() + Send + Sync + 'static) {
        *lock(&self.hook) = Some(Arc::new(hook));
    }

    /// Releases one gated exec.
    pub fn release(&self) {
        let _ = lock(&self.release_tx).send(());
    }

    pub fn execs(&self) -> usize {
        self.execs.load(Ordering::SeqCst)
    }
}

impl CommandRunner for GatedCommandRunner {
    fn run(&self, program: &str, args: &[&str], cwd: Option<&Path>) -> io::Result<CommandOutput> {
        self.execs.fetch_add(1, Ordering::SeqCst);
        if self.gated.load(Ordering::SeqCst) {
            let _ = lock(&self.entered).send(());
            let rx = lock(&self.release_rx);
            if rx.recv_timeout(Duration::from_secs(10)).is_err() {
                panic!("GatedCommandRunner: not released within 10s");
            }
        }
        let hook = lock(&self.hook).clone();
        if let Some(hook) = hook {
            hook();
        }
        let next = {
            let mut st = lock(&self.script.state);
            st.record(program, args, cwd);
            st.queue.pop_front()
        };
        play(next.unwrap_or_else(|| panic!("GatedCommandRunner: unscripted `{program}` call")))
    }
}

/// A reusable-once barrier for `n` parties with a bounded wait.
pub struct Gate {
    n: usize,
    arrived: Mutex<usize>,
    cv: Condvar,
}

impl Gate {
    pub fn new(n: usize) -> Self {
        Self {
            n,
            arrived: Mutex::new(0),
            cv: Condvar::new(),
        }
    }

    /// Blocks until `n` parties have arrived; panics after `timeout`.
    pub fn arrive_and_wait(&self, timeout: Duration) {
        let mut arrived = lock(&self.arrived);
        *arrived += 1;
        self.cv.notify_all();
        let (arrived, result) = self
            .cv
            .wait_timeout_while(arrived, timeout, |a| *a < self.n)
            .unwrap_or_else(PoisonError::into_inner);
        if result.timed_out() && *arrived < self.n {
            panic!("gate: {} of {} arrived", *arrived, self.n);
        }
    }
}

/// Spins (yielding) until `cond` holds; panics after `timeout`.
pub fn wait_until(timeout: Duration, mut cond: impl FnMut() -> bool) {
    let deadline = Instant::now() + timeout;
    while !cond() {
        if Instant::now() >= deadline {
            panic!("wait_until: condition not met within {timeout:?}");
        }
        std::thread::sleep(Duration::from_millis(1));
    }
}

fn assert_text_clean(label: &str, text: &str, secrets: &[&str]) {
    let lower = text.to_ascii_lowercase();
    for secret in secrets.iter().filter(|s| !s.is_empty()) {
        assert!(
            !lower.contains(&secret.to_ascii_lowercase()),
            "secret leaked (ASCII case-insensitive) in {label}: {text}"
        );
    }
}

/// Asserts `{}` and `{:?}` of every level of the `source()` chain contain
/// none of `secrets` (ASCII case-insensitive).
pub fn assert_no_secret(err: &(dyn std::error::Error + 'static), secrets: &[&str]) {
    let mut current: Option<&(dyn std::error::Error + 'static)> = Some(err);
    let mut depth = 0;
    while let Some(e) = current {
        assert_text_clean(&format!("Display (depth {depth})"), &e.to_string(), secrets);
        assert_text_clean(
            &format!("Debug (depth {depth})"),
            &format!("{e:?}"),
            secrets,
        );
        current = e.source();
        depth += 1;
    }
}

/// Asserts `{:?}` of `value` contains none of `secrets`.
pub fn assert_no_secret_debug<T: Debug + ?Sized>(value: &T, secrets: &[&str]) {
    assert_text_clean("Debug", &format!("{value:?}"), secrets);
}

/// Asserts `{}` and `{:?}` of `value` contain none of `secrets`.
pub fn assert_no_secret_fmt<T: Debug + Display + ?Sized>(value: &T, secrets: &[&str]) {
    assert_text_clean("Display", &value.to_string(), secrets);
    assert_text_clean("Debug", &format!("{value:?}"), secrets);
}
