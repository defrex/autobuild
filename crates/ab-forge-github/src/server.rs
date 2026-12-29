//! The bounded stdio NDJSON JSON-RPC 2.0 server loop, method dispatch and
//! the shared line writer.
//!
//! Every response and notification is written through one [`Output`] as a
//! whole line plus `flush`. Watch control responses (`watch.start`,
//! `watch.set_tracked`, `watch.stop`, `shutdown`) are written by
//! [`WatchShared`] under its `state` lock so they order correctly against
//! poller publications.

use std::io::{self, BufRead, Write};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use ab_forge_protocol::{
    EmptyParams, ForgeCapabilities, InitializeParams, InitializeResult, JsonRpcId, JsonRpcResponse,
    MAX_NDJSON_LINE_BYTES, METHOD_FORGE_VALIDATE, METHOD_INITIALIZE, METHOD_PR_CREATE,
    METHOD_PR_GET, METHOD_PR_MERGE, METHOD_SHUTDOWN, METHOD_WATCH_SET_TRACKED, METHOD_WATCH_START,
    METHOD_WATCH_STOP, PROTOCOL_VERSION, ShutdownResult, WatchSetTrackedParams,
    WatchSetTrackedResult, WatchStartParams, WatchStartResult, WatchStopResult, encode_ndjson_line,
};
use ab_github::{
    Clock, CommandRunner, EnvSource, GitHubTransport, HttpConfig, HttpTransport, ProcessEnv,
    SystemClock, SystemCommandRunner,
};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::ctx::Ctx;
use crate::error::{
    AdapterError, ERR_INTERNAL, ERR_INVALID_REQUEST, ERR_METHOD_NOT_FOUND, ERR_PARSE,
};
use crate::watch::engine::{WatchCtx, Watcher};
use crate::watch::shared::WatchShared;

/// Injectable side effects.
#[derive(Clone)]
pub struct Deps {
    pub env: Arc<dyn EnvSource>,
    pub runner: Arc<dyn CommandRunner>,
    pub clock: Arc<dyn Clock>,
    pub transport: Arc<dyn GitHubTransport>,
    /// Overrides `poll_interval_seconds` (in-process tests only; the binary
    /// has no such hook).
    pub poll_interval_override: Option<Duration>,
}

impl Deps {
    /// Process env, real `git`/`gh`, the system clock and the `ureq`
    /// transport.
    pub fn production() -> Self {
        Self {
            env: Arc::new(ProcessEnv),
            runner: Arc::new(SystemCommandRunner),
            clock: Arc::new(SystemClock),
            transport: Arc::new(HttpTransport::new(HttpConfig::default())),
            poll_interval_override: None,
        }
    }
}

struct OutInner {
    w: Box<dyn Write + Send>,
    failed: Option<io::ErrorKind>,
}

/// The single stdout writer. The first write/flush error is sticky: every
/// later write fails fast with the same kind.
pub struct Output {
    inner: Mutex<OutInner>,
}

impl Output {
    pub fn new(w: Box<dyn Write + Send>) -> Self {
        Self {
            inner: Mutex::new(OutInner { w, failed: None }),
        }
    }

    fn lock(&self) -> MutexGuard<'_, OutInner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Writes whole lines, then flushes.
    pub fn write_lines(&self, lines: &[&[u8]]) -> io::Result<()> {
        let mut g = self.lock();
        if let Some(kind) = g.failed {
            return Err(io::Error::new(kind, "adapter stdout failed earlier"));
        }
        let mut result = Ok(());
        for line in lines {
            result = g.w.write_all(line);
            if result.is_err() {
                break;
            }
        }
        if result.is_ok() {
            result = g.w.flush();
        }
        if let Err(e) = &result {
            g.failed = Some(e.kind());
        }
        result
    }

    pub fn failed(&self) -> Option<io::ErrorKind> {
        self.lock().failed
    }
}

fn encode_response(resp: &JsonRpcResponse) -> Vec<u8> {
    encode_ndjson_line(resp)
        .unwrap_or_else(|e| {
            let fallback = JsonRpcResponse::err(
                resp.id.clone(),
                ERR_INTERNAL,
                format!("failed to encode response: {e}"),
                None,
            );
            encode_ndjson_line(&fallback).expect("a short error always encodes")
        })
        .into_bytes()
}

fn error_line(id: Option<JsonRpcId>, code: i64, message: impl Into<String>) -> Vec<u8> {
    encode_response(&JsonRpcResponse::err(id, code, message, None))
}

fn ok_line<R: Serialize>(id: &JsonRpcId, result: &R) -> Vec<u8> {
    match serde_json::to_value(result) {
        Ok(v) => encode_response(&JsonRpcResponse {
            jsonrpc: "2.0".into(),
            id: Some(id.clone()),
            result: Some(v),
            error: None,
        }),
        Err(e) => error_line(Some(id.clone()), ERR_INTERNAL, e.to_string()),
    }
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

/// One adapter session: `initialize`, any number of requests, `shutdown`.
pub struct Session {
    deps: Deps,
    ctx: Option<Arc<Ctx>>,
    shared: Arc<WatchShared>,
    shutdown: bool,
}

impl Session {
    pub fn new(deps: Deps, out: Arc<Output>) -> Self {
        Self {
            deps,
            ctx: None,
            shared: Arc::new(WatchShared::new(out)),
            shutdown: false,
        }
    }

    pub fn shared(&self) -> &Arc<WatchShared> {
        &self.shared
    }

    pub fn is_shutdown(&self) -> bool {
        self.shutdown
    }

    fn write(&self, line: &[u8]) -> io::Result<()> {
        self.shared.out().write_lines(&[line])
    }

    /// Handles one NDJSON line (without its `\n`), writing any response.
    pub fn handle_line(&mut self, line: &[u8]) -> io::Result<()> {
        let Ok(text) = std::str::from_utf8(line) else {
            return self.write(&error_line(None, ERR_PARSE, "parse error: invalid UTF-8"));
        };
        if text.trim().is_empty() {
            return Ok(());
        }
        let value: Value = match serde_json::from_str(text) {
            Ok(v) => v,
            Err(e) => return self.write(&error_line(None, ERR_PARSE, format!("parse error: {e}"))),
        };
        let id = extract_id(&value);
        let invalid = |id: Option<JsonRpcId>, why: &str| {
            error_line(id, ERR_INVALID_REQUEST, format!("invalid request: {why}"))
        };
        let Some(obj) = value.as_object() else {
            return self.write(&invalid(None, "expected a JSON object"));
        };
        if obj.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
            return self.write(&invalid(id, "`jsonrpc` must be \"2.0\""));
        }
        let Some(method) = obj.get("method").and_then(Value::as_str) else {
            return self.write(&invalid(id, "missing string `method`"));
        };
        if !obj.contains_key("id") {
            // A notification: no response, ever.
            return Ok(());
        }
        let Some(id) = id else {
            return self.write(&invalid(None, "`id` must be a number or string"));
        };
        let params = match obj.get("params") {
            None | Some(Value::Null) => Value::Object(Default::default()),
            Some(p) => p.clone(),
        };
        let method = method.to_owned();
        match self.dispatch(&id, &method, params) {
            Ok(Some(result)) => self.write(&encode_response(&JsonRpcResponse {
                jsonrpc: "2.0".into(),
                id: Some(id),
                result: Some(result),
                error: None,
            })),
            Ok(None) => Ok(()), // already written under the watch lock
            Err(Reply::Error(e)) => self.write(&encode_response(&JsonRpcResponse::err(
                Some(id),
                e.code,
                e.message,
                e.data,
            ))),
            Err(Reply::Io(e)) => Err(e),
        }
    }

    fn ctx(&self) -> Result<Arc<Ctx>, AdapterError> {
        self.ctx.clone().ok_or_else(|| {
            AdapterError::new(
                ERR_INVALID_REQUEST,
                "adapter not initialized: send `initialize` first",
            )
        })
    }

    /// `Ok(Some(result))` to write; `Ok(None)` when the response was already
    /// written (watch control methods).
    fn dispatch(
        &mut self,
        id: &JsonRpcId,
        method: &str,
        params: Value,
    ) -> Result<Option<Value>, Reply> {
        match method {
            METHOD_INITIALIZE => {
                let p: InitializeParams = parse_params(params)?;
                if p.protocol_version != PROTOCOL_VERSION {
                    return Err(AdapterError::invalid_params(format!(
                        "unsupported protocol_version {} (this adapter speaks {PROTOCOL_VERSION})",
                        p.protocol_version
                    ))
                    .into());
                }
                let d = &self.deps;
                let ctx = Ctx::new(
                    &p,
                    d.env.clone(),
                    d.runner.clone(),
                    d.clock.clone(),
                    d.transport.clone(),
                );
                let result = InitializeResult {
                    protocol_version: PROTOCOL_VERSION,
                    name: crate::ADAPTER_NAME.into(),
                    version: crate::VERSION.into(),
                    capabilities: ForgeCapabilities {
                        watch: true,
                        merge: true,
                        validate: true,
                        create_pr: true,
                    },
                    warnings: ctx.init_warnings(),
                };
                self.ctx = Some(Arc::new(ctx));
                Ok(Some(to_value(&result)?))
            }
            METHOD_SHUTDOWN => {
                let _: EmptyParams = parse_params(params).unwrap_or_default();
                self.shutdown = true;
                self.shared
                    .stop(Some(&ok_line(id, &ShutdownResult { ok: true })))?;
                Ok(None)
            }
            METHOD_WATCH_START => {
                let ctx = self.ctx()?;
                let p: WatchStartParams = parse_params(params)?;
                let interval = self
                    .deps
                    .poll_interval_override
                    .unwrap_or(ctx.cfg.poll_interval);
                let watch_ctx = match (&ctx.slug, &ctx.client) {
                    (Ok(slug), Ok(client)) => Ok(WatchCtx {
                        client: client.clone(),
                        slug: slug.clone(),
                        clock: ctx.clock.clone(),
                    }),
                    _ => Err(format!(
                        "github forge cannot watch: {}",
                        ctx.init_warnings().join("; ")
                    )),
                };
                let info = self.shared.start(
                    p.tracked,
                    &ok_line(id, &WatchStartResult { watching: true }),
                )?;
                let watcher = Watcher::new(watch_ctx, info.token, interval, info.initial);
                crate::watch::spawn(self.shared.clone(), watcher);
                Ok(None)
            }
            METHOD_WATCH_SET_TRACKED => {
                self.ctx()?;
                let p: WatchSetTrackedParams = parse_params(params)?;
                self.shared.set_tracked(p.tracked, |count| {
                    ok_line(
                        id,
                        &WatchSetTrackedResult {
                            tracked_count: count as u64,
                        },
                    )
                })?;
                Ok(None)
            }
            METHOD_WATCH_STOP => {
                self.ctx()?;
                self.shared
                    .stop(Some(&ok_line(id, &WatchStopResult { watching: false })))?;
                Ok(None)
            }
            METHOD_PR_GET => {
                let ctx = self.ctx()?;
                Ok(Some(to_value(&crate::pr::pr_get(
                    &ctx,
                    parse_params(params)?,
                )?)?))
            }
            METHOD_PR_CREATE => {
                let ctx = self.ctx()?;
                Ok(Some(to_value(&crate::pr::pr_create(
                    &ctx,
                    parse_params(params)?,
                )?)?))
            }
            METHOD_PR_MERGE => {
                let ctx = self.ctx()?;
                Ok(Some(to_value(&crate::pr::pr_merge(
                    &ctx,
                    parse_params(params)?,
                )?)?))
            }
            METHOD_FORGE_VALIDATE => {
                let ctx = self.ctx()?;
                Ok(Some(to_value(&crate::validate::validate(&ctx))?))
            }
            other => Err(AdapterError::new(
                ERR_METHOD_NOT_FOUND,
                format!("method `{other}` not found"),
            )
            .into()),
        }
    }
}

enum Reply {
    Error(AdapterError),
    Io(io::Error),
}

impl From<AdapterError> for Reply {
    fn from(e: AdapterError) -> Self {
        Self::Error(e)
    }
}

impl From<io::Error> for Reply {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

/// Runs the server until EOF or `shutdown`.
pub fn run<R: BufRead, W: Write + Send + 'static>(r: R, w: W, deps: Deps) -> io::Result<()> {
    run_with_limit(r, w, deps, MAX_NDJSON_LINE_BYTES)
}

/// [`run`] with an explicit line cap. A longer line is drained through its
/// `\n` without buffering it and answered with `-32700`; the loop continues.
///
/// A closed stdout (`BrokenPipe`, including one first hit by the poller) is
/// a normal end of session and returns `Ok(())`; other IO errors return
/// `Err`. EOF and `shutdown` cancel any watch session first.
pub fn run_with_limit<R: BufRead, W: Write + Send + 'static>(
    r: R,
    w: W,
    deps: Deps,
    max_line: usize,
) -> io::Result<()> {
    let out = Arc::new(Output::new(Box::new(w)));
    let mut session = Session::new(deps, out);
    let result = serve(r, &mut session, max_line);
    // Whatever ended the loop, no poller may write after `run` returns.
    let _ = session.shared().stop(None);
    match result {
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => Ok(()),
        other => other,
    }
}

fn serve<R: BufRead>(mut r: R, session: &mut Session, max_line: usize) -> io::Result<()> {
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
        if overflow {
            session.write(&error_line(
                None,
                ERR_PARSE,
                format!("parse error: NDJSON line exceeds the {max_line}-byte cap"),
            ))?;
        } else if !line.is_empty() {
            session.handle_line(&line)?;
        }
        if eof || session.is_shutdown() {
            return Ok(());
        }
    }
}
