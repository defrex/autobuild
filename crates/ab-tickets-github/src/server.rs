//! The bounded stdio NDJSON JSON-RPC 2.0 server loop and method dispatch.
//!
//! Requests are served on the calling thread. `watch.start` spawns one
//! detached worker thread per watch generation that polls (see
//! [`crate::watch`]) and pushes events. Every output line, response or event,
//! is written whole under one output mutex, so lines never interleave. A
//! worker writes only while its generation is current and watching; the stop
//! path clears that under the same mutex before the `watch.stop` response is
//! written, so no event line ever follows it. No other lock is held while
//! writing, and the output mutex is never held while waiting for a worker.

use std::io::{self, BufRead, Write};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use ab_github::{
    Clock, CommandRunner, EnvSource, GitHubTransport, HttpConfig, HttpTransport, ProcessEnv,
    SystemClock, SystemCommandRunner,
};
use ab_ticket_protocol::{
    Capabilities, InitializeParams, InitializeResult, JsonRpcId, JsonRpcResponse,
    MAX_NDJSON_LINE_BYTES, METHOD_INITIALIZE, METHOD_SHUTDOWN, METHOD_TICKET_ADD_BLOCKER,
    METHOD_TICKET_CREATE, METHOD_TICKET_GET, METHOD_TICKET_LIST, METHOD_TICKET_REMOVE_BLOCKER,
    METHOD_TICKET_SEARCH, METHOD_TICKET_UPDATE, METHOD_TICKET_VALIDATE, METHOD_WATCH_START,
    METHOD_WATCH_STOP, PROTOCOL_VERSION, ShutdownResult, WatchStartResult, WatchStopResult,
    encode_ndjson_line,
};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::error::{
    AdapterError, ERR_INTERNAL, ERR_INVALID_REQUEST, ERR_METHOD_NOT_FOUND, ERR_PARSE,
};
use crate::ops::Ctx;
use crate::watch::WatchEngine;

/// The process exit code after a watch event could not be written to stdout:
/// core sees the adapter exit and restarts the watch with backoff.
pub const EXIT_STDOUT_LOST: i32 = 3;
/// How long `shutdown`/EOF waits for watch workers to finish.
pub const SHUTDOWN_WAIT: Duration = Duration::from_secs(1);

/// The fatal-exit hook (see [`Deps::on_fatal`]).
pub type OnFatal = Arc<dyn Fn(i32) + Send + Sync>;

/// Injectable side effects.
#[derive(Clone)]
pub struct Deps {
    pub env: Arc<dyn EnvSource>,
    pub runner: Arc<dyn CommandRunner>,
    pub clock: Arc<dyn Clock>,
    pub transport: Arc<dyn GitHubTransport>,
    /// Called (by a watch worker, holding the output mutex) when an event
    /// line cannot be written: stdout is gone, so the process must end
    /// without waiting for stdin. Production exits with the given code.
    pub on_fatal: OnFatal,
}

impl Deps {
    /// Process env, real `git`/`gh`, the system clock, the `ureq` transport
    /// and `std::process::exit` as the fatal hook.
    pub fn production() -> Self {
        Self {
            env: Arc::new(ProcessEnv),
            runner: Arc::new(SystemCommandRunner),
            clock: Arc::new(SystemClock),
            transport: Arc::new(HttpTransport::new(HttpConfig::default())),
            on_fatal: Arc::new(|code| std::process::exit(code)),
        }
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The single output stream, shared by the request loop and watch workers.
struct Out {
    w: Box<dyn Write + Send>,
    /// The current watch generation.
    watch_gen: u64,
    watching: bool,
    /// A write failed; nothing more is written.
    broken: bool,
}

type SharedOut = Arc<Mutex<Out>>;

fn write_response(out: &Mutex<Out>, line: &str) -> io::Result<()> {
    let mut o = lock(out);
    if o.broken {
        return Err(io::Error::new(
            io::ErrorKind::BrokenPipe,
            "stdout failed earlier",
        ));
    }
    let r = o.w.write_all(line.as_bytes()).and_then(|()| o.w.flush());
    if r.is_err() {
        o.broken = true;
    }
    r
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Emitted {
    Written,
    /// Not this generation's turn any more (stopped or superseded).
    Refused,
    /// The write failed; the fatal hook ran.
    Failed,
}

/// Writes one event line iff `generation` is current and watching. On a write
/// failure the fatal hook runs right away, still under the output mutex, so
/// no later application write can follow (a partial line may already have
/// been written). Nothing else (no stderr write) precedes the hook.
fn emit_event(out: &Mutex<Out>, generation: u64, line: &str, on_fatal: &OnFatal) -> Emitted {
    let mut o = lock(out);
    if !o.watching || o.watch_gen != generation || o.broken {
        return Emitted::Refused;
    }
    match o.w.write_all(line.as_bytes()).and_then(|()| o.w.flush()) {
        Ok(()) => Emitted::Written,
        Err(_) => {
            o.broken = true;
            on_fatal(EXIT_STDOUT_LOST);
            Emitted::Failed
        }
    }
}

/// One watch generation's worker state.
struct Worker {
    generation: u64,
    /// The session's current generation (`u64::MAX` while stopped).
    current: Arc<AtomicU64>,
    stop: Mutex<bool>,
    cv: Condvar,
    done: Mutex<bool>,
    done_cv: Condvar,
}

impl Worker {
    fn new(generation: u64, current: Arc<AtomicU64>) -> Self {
        Self {
            generation,
            current,
            stop: Mutex::new(false),
            cv: Condvar::new(),
            done: Mutex::new(false),
            done_cv: Condvar::new(),
        }
    }

    fn cancelled(&self) -> bool {
        *lock(&self.stop) || self.current.load(Ordering::SeqCst) != self.generation
    }

    fn signal_stop(&self) {
        *lock(&self.stop) = true;
        self.cv.notify_all();
    }

    /// Sleeps up to `d`; true if stopped meanwhile.
    fn sleep(&self, d: Duration) -> bool {
        let guard = lock(&self.stop);
        let (guard, _) = self
            .cv
            .wait_timeout_while(guard, d, |stopped| !*stopped)
            .unwrap_or_else(PoisonError::into_inner);
        *guard
    }

    fn finish(&self) {
        *lock(&self.done) = true;
        self.done_cv.notify_all();
    }

    /// Waits until `deadline` for the worker to finish.
    fn wait_done(&self, deadline: Instant) -> bool {
        let mut done = lock(&self.done);
        while !*done {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return false;
            }
            done = self
                .done_cv
                .wait_timeout(done, left)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
        true
    }
}

/// Marks the worker done however its thread ends.
struct DoneGuard(Arc<Worker>);

impl Drop for DoneGuard {
    fn drop(&mut self) {
        self.0.finish();
    }
}

fn run_worker(ctx: Arc<Ctx>, out: SharedOut, worker: Arc<Worker>, on_fatal: OnFatal) {
    let _done = DoneGuard(worker.clone());
    // Owned by value: this generation's validators and memo are private.
    let mut engine = WatchEngine::new();
    let cancelled = || worker.cancelled();
    while !cancelled() {
        let outcome = engine.poll_once(&ctx, &cancelled);
        for event in &outcome.events {
            let Ok(line) = event.to_line() else { continue };
            if emit_event(&out, worker.generation, &line, &on_fatal) != Emitted::Written {
                return;
            }
        }
        if worker.sleep(outcome.next_delay) {
            return;
        }
    }
}

/// One adapter session: `initialize`, any number of requests, `shutdown`.
pub struct Session {
    deps: Deps,
    ctx: Option<Arc<Ctx>>,
    shutdown: bool,
    /// The output stream; `None` for a bare session (no watch).
    out: Option<SharedOut>,
    current: Arc<AtomicU64>,
    /// Started by the last `watch.start`, spawned once its response is out.
    pending: Option<Arc<Worker>>,
    workers: Vec<Arc<Worker>>,
}

fn error_line(id: Option<JsonRpcId>, code: i64, message: impl Into<String>) -> String {
    encode_response(&JsonRpcResponse::err(id, code, message, None))
}

fn encode_response(resp: &JsonRpcResponse) -> String {
    encode_ndjson_line(resp).unwrap_or_else(|e| {
        let fallback = JsonRpcResponse::err(
            resp.id.clone(),
            ERR_INTERNAL,
            format!("failed to encode response: {e}"),
            None,
        );
        encode_ndjson_line(&fallback).expect("a short error always encodes")
    })
}

fn extract_id(v: &Value) -> Option<JsonRpcId> {
    match v.get("id")? {
        Value::Number(n) => n.as_i64().map(JsonRpcId::Number),
        Value::String(s) => Some(JsonRpcId::String(s.clone())),
        _ => None,
    }
}

fn parse_params<P: DeserializeOwned>(params: Value) -> Result<P, AdapterError> {
    serde_json::from_value(params)
        .map_err(|e| AdapterError::invalid_params(format!("invalid params: {e}")))
}

fn to_value<R: Serialize>(r: &R) -> Result<Value, AdapterError> {
    serde_json::to_value(r).map_err(|e| AdapterError::internal(e.to_string()))
}

impl Session {
    /// A session without an output stream: every method but `watch.*` works
    /// through [`Self::handle_line`].
    pub fn new(deps: Deps) -> Self {
        Self {
            deps,
            ctx: None,
            shutdown: false,
            out: None,
            current: Arc::new(AtomicU64::new(u64::MAX)),
            pending: None,
            workers: Vec::new(),
        }
    }

    fn with_output(deps: Deps, out: SharedOut) -> Self {
        Self {
            out: Some(out),
            ..Self::new(deps)
        }
    }

    /// Spawns the worker a `watch.start` prepared, now that its response is
    /// written.
    fn after_response(&mut self) {
        let Some(worker) = self.pending.take() else {
            return;
        };
        let (Some(ctx), Some(out)) = (self.ctx.clone(), self.out.clone()) else {
            return;
        };
        let on_fatal = self.deps.on_fatal.clone();
        let w = worker.clone();
        let spawned = std::thread::Builder::new()
            .name(format!("ab-tickets-github-watch-{}", worker.generation))
            .spawn(move || run_worker(ctx, out, w, on_fatal));
        match spawned {
            Ok(_) => self.workers.push(worker),
            Err(_) => self.stop_watch(),
        }
    }

    /// Stops the current generation: no event is written after this returns.
    fn stop_watch(&mut self) {
        if let Some(out) = &self.out {
            let mut o = lock(out);
            o.watching = false;
            self.current.store(u64::MAX, Ordering::SeqCst);
        }
        self.pending = None;
        for w in &self.workers {
            w.signal_stop();
        }
    }

    /// Stops watching and waits (bounded, without the output mutex) for the
    /// workers; an in-flight HTTP request is not waited out.
    fn finish(&mut self, wait: Duration) {
        self.stop_watch();
        let deadline = Instant::now() + wait;
        for w in self.workers.drain(..) {
            w.wait_done(deadline);
        }
    }

    fn watch_start(&mut self) -> Result<Value, AdapterError> {
        let ctx = self.ctx()?;
        // Configuration, repository and credential problems, without HTTP.
        ctx.gate()?;
        let Some(out) = &self.out else {
            return Err(AdapterError::new(
                ERR_INVALID_REQUEST,
                "watch requires the stdio server loop",
            ));
        };
        let mut o = lock(out);
        if !o.watching {
            o.watch_gen += 1;
            o.watching = true;
            self.current.store(o.watch_gen, Ordering::SeqCst);
            self.pending = Some(Arc::new(Worker::new(o.watch_gen, self.current.clone())));
        }
        drop(o);
        to_value(&WatchStartResult { watching: true })
    }

    pub fn is_shutdown(&self) -> bool {
        self.shutdown
    }

    /// Handles one NDJSON line (without its `\n`). Returns the response line
    /// (with `\n`), or `None` for blank lines and notifications.
    pub fn handle_line(&mut self, line: &[u8]) -> Option<String> {
        let Ok(text) = std::str::from_utf8(line) else {
            return Some(error_line(None, ERR_PARSE, "parse error: invalid UTF-8"));
        };
        if text.trim().is_empty() {
            return None;
        }
        let value: Value = match serde_json::from_str(text) {
            Ok(v) => v,
            Err(e) => return Some(error_line(None, ERR_PARSE, format!("parse error: {e}"))),
        };
        let id = extract_id(&value);
        let invalid = |id: Option<JsonRpcId>, why: &str| {
            Some(error_line(
                id,
                ERR_INVALID_REQUEST,
                format!("invalid request: {why}"),
            ))
        };
        let Some(obj) = value.as_object() else {
            return invalid(None, "expected a JSON object");
        };
        if obj.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
            return invalid(id, "`jsonrpc` must be \"2.0\"");
        }
        let Some(method) = obj.get("method").and_then(Value::as_str) else {
            return invalid(id, "missing string `method`");
        };
        if !obj.contains_key("id") {
            // A notification: no response, ever.
            return None;
        }
        let Some(id) = id else {
            return invalid(None, "`id` must be a number or string");
        };
        let params = match obj.get("params") {
            None | Some(Value::Null) => Value::Object(Default::default()),
            Some(p) => p.clone(),
        };
        let resp = match self.dispatch(method, params) {
            Ok(result) => JsonRpcResponse {
                jsonrpc: "2.0".into(),
                id: Some(id),
                result: Some(result),
                error: None,
            },
            Err(e) => JsonRpcResponse::err(Some(id), e.code, e.message, e.data),
        };
        Some(encode_response(&resp))
    }

    fn ctx(&self) -> Result<&Ctx, AdapterError> {
        self.ctx.as_deref().ok_or_else(|| {
            AdapterError::new(
                ERR_INVALID_REQUEST,
                "adapter not initialized: send `initialize` first",
            )
        })
    }

    fn dispatch(&mut self, method: &str, params: Value) -> Result<Value, AdapterError> {
        match method {
            METHOD_INITIALIZE => {
                let p: InitializeParams = parse_params(params)?;
                if p.protocol_version != PROTOCOL_VERSION {
                    return Err(AdapterError::invalid_params(format!(
                        "unsupported protocol_version {} (this adapter speaks {PROTOCOL_VERSION})",
                        p.protocol_version
                    )));
                }
                self.stop_watch();
                let d = &self.deps;
                let ctx = Ctx::new(
                    &p,
                    d.env.clone(),
                    d.runner.clone(),
                    d.clock.clone(),
                    d.transport.clone(),
                );
                let (authenticated_user, identity_warning) = ctx.init_identity();
                let mut warnings = ctx.init_warnings();
                warnings.extend(identity_warning);
                let result = InitializeResult {
                    protocol_version: PROTOCOL_VERSION,
                    name: crate::ADAPTER_NAME.into(),
                    version: crate::VERSION.into(),
                    capabilities: Capabilities {
                        validate: true,
                        watch: true,
                        priority: true,
                        assignees: true,
                        blockers: true,
                        integration_tree: true,
                        scope: true,
                        search: true,
                    },
                    warnings,
                    authenticated_user,
                };
                self.ctx = Some(Arc::new(ctx));
                to_value(&result)
            }
            METHOD_SHUTDOWN => {
                self.stop_watch();
                self.shutdown = true;
                to_value(&ShutdownResult { ok: true })
            }
            METHOD_TICKET_ADD_BLOCKER => {
                let ctx = self.ctx()?;
                to_value(&ctx.add_blocker(parse_params(params)?)?)
            }
            METHOD_TICKET_REMOVE_BLOCKER => {
                let ctx = self.ctx()?;
                to_value(&ctx.remove_blocker(parse_params(params)?)?)
            }
            METHOD_WATCH_START => self.watch_start(),
            METHOD_WATCH_STOP => {
                self.stop_watch();
                to_value(&WatchStopResult { watching: false })
            }
            METHOD_TICKET_LIST => {
                let ctx = self.ctx()?;
                to_value(&ctx.list(parse_params(params)?)?)
            }
            METHOD_TICKET_GET => {
                let ctx = self.ctx()?;
                to_value(&ctx.get(parse_params(params)?)?)
            }
            METHOD_TICKET_CREATE => {
                let ctx = self.ctx()?;
                to_value(&ctx.create(parse_params(params)?)?)
            }
            METHOD_TICKET_UPDATE => {
                let ctx = self.ctx()?;
                to_value(&ctx.update(parse_params(params)?)?)
            }
            METHOD_TICKET_SEARCH => {
                let ctx = self.ctx()?;
                to_value(&ctx.search(parse_params(params)?)?)
            }
            METHOD_TICKET_VALIDATE => {
                let ctx = self.ctx()?;
                to_value(&ctx.validate())
            }
            other => Err(AdapterError::new(
                ERR_METHOD_NOT_FOUND,
                format!("method `{other}` not found"),
            )),
        }
    }
}

/// Runs the server until EOF or `shutdown`.
pub fn run<R: BufRead, W: Write + Send + 'static>(r: R, w: W, deps: Deps) -> io::Result<()> {
    run_with_limit(r, w, deps, MAX_NDJSON_LINE_BYTES)
}

/// [`run`] with an explicit line cap. A longer line is drained through its
/// `\n` without buffering it and answered with `-32700`; the loop continues.
/// On `shutdown`, EOF or an error, watching stops and the workers get up to
/// [`SHUTDOWN_WAIT`] to finish.
pub fn run_with_limit<R: BufRead, W: Write + Send + 'static>(
    r: R,
    w: W,
    deps: Deps,
    max_line: usize,
) -> io::Result<()> {
    let out: SharedOut = Arc::new(Mutex::new(Out {
        w: Box::new(w),
        watch_gen: 0,
        watching: false,
        broken: false,
    }));
    let mut session = Session::with_output(deps, out.clone());
    let result = serve(r, &out, &mut session, max_line);
    session.finish(SHUTDOWN_WAIT);
    result
}

fn serve<R: BufRead>(
    mut r: R,
    out: &Mutex<Out>,
    session: &mut Session,
    max_line: usize,
) -> io::Result<()> {
    loop {
        let mut line = Vec::new();
        let mut overflow = false;
        let mut eof = false;
        loop {
            let buf = match r.fill_buf() {
                Ok(b) => b,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            };
            if buf.is_empty() {
                eof = true;
                break;
            }
            let (chunk, consumed, done) = match buf.iter().position(|b| *b == b'\n') {
                Some(i) => (&buf[..i], i + 1, true),
                None => (buf, buf.len(), false),
            };
            if !overflow {
                if line.len() + chunk.len() > max_line {
                    overflow = true;
                    line = Vec::new();
                } else {
                    line.extend_from_slice(chunk);
                }
            }
            r.consume(consumed);
            if done {
                break;
            }
        }
        let response = if overflow {
            Some(error_line(
                None,
                ERR_PARSE,
                format!("parse error: NDJSON line exceeds the {max_line}-byte cap"),
            ))
        } else if line.is_empty() {
            None
        } else {
            session.handle_line(&line)
        };
        if let Some(resp) = response {
            write_response(out, &resp)?;
        }
        session.after_response();
        if eof || session.is_shutdown() {
            return Ok(());
        }
    }
}
