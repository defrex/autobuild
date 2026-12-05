//! The bounded stdio NDJSON JSON-RPC 2.0 server loop and method dispatch.

use std::io::{self, BufRead, Write};
use std::sync::Arc;

use ab_github::{
    Clock, CommandRunner, EnvSource, GitHubTransport, HttpConfig, HttpTransport, ProcessEnv,
    SystemClock, SystemCommandRunner,
};
use ab_ticket_protocol::{
    Capabilities, InitializeParams, InitializeResult, JsonRpcId, JsonRpcResponse,
    MAX_NDJSON_LINE_BYTES, METHOD_INITIALIZE, METHOD_SHUTDOWN, METHOD_TICKET_ADD_BLOCKER,
    METHOD_TICKET_CREATE, METHOD_TICKET_GET, METHOD_TICKET_LIST, METHOD_TICKET_REMOVE_BLOCKER,
    METHOD_TICKET_UPDATE, METHOD_TICKET_VALIDATE, METHOD_WATCH_START, METHOD_WATCH_STOP,
    PROTOCOL_VERSION, ShutdownResult, encode_ndjson_line,
};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::error::{
    AdapterError, ERR_INTERNAL, ERR_INVALID_REQUEST, ERR_METHOD_NOT_FOUND, ERR_PARSE,
};
use crate::ops::Ctx;

/// Injectable side effects.
#[derive(Clone)]
pub struct Deps {
    pub env: Arc<dyn EnvSource>,
    pub runner: Arc<dyn CommandRunner>,
    pub clock: Arc<dyn Clock>,
    pub transport: Arc<dyn GitHubTransport>,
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
        }
    }
}

/// One adapter session: `initialize`, any number of requests, `shutdown`.
pub struct Session {
    deps: Deps,
    ctx: Option<Ctx>,
    shutdown: bool,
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
    pub fn new(deps: Deps) -> Self {
        Self {
            deps,
            ctx: None,
            shutdown: false,
        }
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
        self.ctx.as_ref().ok_or_else(|| {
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
                    capabilities: Capabilities {
                        validate: true,
                        watch: false,
                        priority: true,
                        assignees: true,
                        blockers: true,
                        integration_tree: true,
                    },
                    warnings: ctx.init_warnings(),
                };
                self.ctx = Some(ctx);
                to_value(&result)
            }
            METHOD_SHUTDOWN => {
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
            METHOD_WATCH_START | METHOD_WATCH_STOP => Err(AdapterError::unsupported(
                "watch unsupported by github adapter until T-27",
            )),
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
pub fn run<R: BufRead, W: Write>(r: R, w: W, deps: Deps) -> io::Result<()> {
    run_with_limit(r, w, deps, MAX_NDJSON_LINE_BYTES)
}

/// [`run`] with an explicit line cap. A longer line is drained through its
/// `\n` without buffering it and answered with `-32700`; the loop continues.
pub fn run_with_limit<R: BufRead, W: Write>(
    mut r: R,
    mut w: W,
    deps: Deps,
    max_line: usize,
) -> io::Result<()> {
    let mut session = Session::new(deps);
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
            w.write_all(resp.as_bytes())?;
            w.flush()?;
        }
        if eof || session.is_shutdown() {
            return Ok(());
        }
    }
}
