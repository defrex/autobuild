//! Runner-aware turn transcript stream parser, token usage extractor, and
//! stateless offset-based transcript reader.
//!
//! ## Transcript Format v2
//! Live transcripts written by [`crate::runner::run_headless_turn`] use an
//! unambiguous line-framed format between `=== STREAM ===` and `=== FOOTER ===`:
//! - `out| <bytes>\n`: complete stdout line, or final chunk completing an open
//!   partial stdout line.
//! - `out+ <bytes>\n`: partial no-newline stdout chunk; the logical line
//!   continues in subsequent `out+ ` / `out| ` records.
//! - `err| <bytes>\n`: complete stderr line, or final chunk completing an open
//!   partial stderr line.
//! - `err+ <bytes>\n`: partial no-newline stderr chunk; the logical line
//!   continues in subsequent `err+ ` / `err| ` records.
//!
//! Legacy v1 transcripts (`=== STDOUT ===` / `=== STDERR ===`) and headerless
//! raw JSONL files are also supported transparently.
//!
//! ## Performance & Memory Tradeoffs (T-6 -> T-7 Note)
//! [`read_transcript_events_from_offset`] keeps its public API stateless by
//! performing a lightweight, zero-JSON-parse sequential prefix scan of
//! `0..offset` to reconstruct exact framing state (`Header` / `StreamV2` /
//! `Footer` / `LegacyStdout` / `LegacyStderr` / open partial chunks). That
//! makes each poll `O(total transcript bytes)` in I/O scan time — an
//! intentional correctness-first T-6 tradeoff; future consumers may layer a
//! stateful cursor if large-transcript polling ever warrants it. Both the
//! prefix scan and newly appended suffix scan stream incrementally via
//! [`std::io::BufReader`] with per-line buffers bounded by
//! `O(MAX_LINE_PARSE_BYTES)`, while the returned `Vec<TurnStreamEvent>` scales
//! with the events parsed from the newly appended suffix.

use std::collections::HashMap;
use std::fs::File;
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::Path;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::board::TurnUsage;
use crate::board::lifecycle::{Classified, OutcomeCause, TurnOutcome};

pub const TRANSCRIPT_HEADER_PREFIX: &str = "# Autobuild Turn Transcript";
pub const TRANSCRIPT_FORMAT_V2: &str = "format: v2";
pub const STREAM_MARKER: &str = "=== STREAM ===";
pub const FOOTER_MARKER: &str = "=== FOOTER ===";
pub const STDOUT_LINE_PREFIX: &str = "out| ";
pub const STDOUT_CHUNK_PREFIX: &str = "out+ ";
pub const STDERR_LINE_PREFIX: &str = "err| ";
pub const STDERR_CHUNK_PREFIX: &str = "err+ ";
pub const LEGACY_STDOUT_MARKER: &str = "=== STDOUT ===";
pub const LEGACY_STDERR_MARKER: &str = "=== STDERR ===";

/// Maximum in-memory logical line size parsed for structured JSON events (4 MiB).
pub const MAX_LINE_PARSE_BYTES: usize = 4 * 1024 * 1024;

const RECORD_SCAN_LIMIT: usize = MAX_LINE_PARSE_BYTES + 16;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TurnStreamEvent {
    Init {
        runner: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        session_id: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        model: Option<String>,
    },
    Thinking {
        text: String,
        /// True for streamed thinking fragments (agy `thinking_delta`, or `text_delta` under a
        /// `thinking` step) that continue the previous fragment; false for complete blocks.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        delta: bool,
    },
    Text {
        text: String,
        delta: bool,
    },
    ToolCall {
        name: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        call_id: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        input: Option<Value>,
        #[serde(skip_serializing_if = "Option::is_none")]
        summary: Option<String>,
    },
    ToolResult {
        #[serde(skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        call_id: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        output: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        exit_code: Option<i32>,
        is_error: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        duration_ms: Option<i64>,
    },
    Usage {
        usage: TurnUsage,
        /// True for authoritative cumulative totals (e.g. `agy`/`claude` `result.usage`),
        /// false for per-step/per-turn increments.
        final_total: bool,
        /// Runner message id (Claude `assistant.message.id`). Increments sharing an id are
        /// repeated snapshots of one message's cumulative usage and are deduplicated, not summed.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message_id: Option<String>,
    },
    Result {
        #[serde(skip_serializing_if = "Option::is_none")]
        status: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        text: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        duration_ms: Option<i64>,
        is_error: bool,
    },
    Stderr {
        text: String,
    },
    Raw {
        text: String,
    },
}

/// Parses a single logical stdout line emitted by `runner` into zero or more
/// structured [`TurnStreamEvent`]s.
///
/// Every [`TurnStreamEvent::ToolCall`] without a (non-blank) wire summary gets one derived from
/// its `name` and `input` (runtime.md §2), whichever runner produced it.
pub fn parse_stdout_line(runner: &str, line: &str) -> Vec<TurnStreamEvent> {
    let mut events = parse_stdout_line_events(runner, line);
    tool_summary::fill_tool_call_summaries(&mut events);
    events
}

fn parse_stdout_line_events(runner: &str, line: &str) -> Vec<TurnStreamEvent> {
    let line = line.strip_suffix('\r').unwrap_or(line);
    if line.is_empty() {
        return Vec::new();
    }

    match runner {
        "agy" => parse_agy_line(line),
        "codex" => parse_codex_line(line),
        "claude" => parse_claude_line(line),
        _ => {
            if is_shell_runner(runner)
                && let Some(events) = parse_custom_runner_event(runner, line)
            {
                return events;
            }
            if is_shell_runner(runner)
                && let Some(id) = line.strip_prefix(SHELL_SESSION_ID_PREFIX)
                && !id.trim().is_empty()
            {
                return vec![TurnStreamEvent::Init {
                    runner: runner.to_string(),
                    session_id: Some(id.trim().to_string()),
                    model: None,
                }];
            }
            vec![TurnStreamEvent::Raw {
                text: line.to_string(),
            }]
        }
    }
}

/// Legacy stdout line prefix through which custom `sh*:`/`cmd*:` runners may report a session ID
/// (parsed as [`TurnStreamEvent::Init`]); `{"ab_event":"init",...}` is the structured form.
pub const SHELL_SESSION_ID_PREFIX: &str = "ab-session-id: ";

/// Whether `runner` is a custom runner (`sh:`, `cmd:`, `sh+resume:`, `cmd+resume:`).
pub fn is_shell_runner(runner: &str) -> bool {
    crate::config::SHELL_RUNNER_PREFIXES
        .iter()
        .any(|p| runner.starts_with(p))
}

/// Decodes one custom-runner `{"ab_event": ...}` NDJSON line (runtime.md §2 "Custom Runner
/// Adapters").
///
/// Returns `None` when the line is not a well-formed envelope: not a JSON object, a missing,
/// non-string or unknown `ab_event`, or a known event missing (or mistyping) a required field.
/// The caller then keeps the line verbatim (legacy `ab-session-id:` marker, else `Raw`), so a
/// malformed line is never dropped. JSON `null` optional fields count as absent.
fn parse_custom_runner_event(runner: &str, line: &str) -> Option<Vec<TurnStreamEvent>> {
    if !line.trim_start().starts_with('{') {
        return None;
    }
    let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(line) else {
        return None;
    };
    let field = |key: &str| obj.get(key).filter(|v| !v.is_null());
    let opt_str = |key: &str| -> Option<Option<String>> {
        match field(key) {
            None => Some(None),
            Some(Value::String(s)) => Some(Some(s.clone())),
            Some(_) => None,
        }
    };
    let opt_bool = |key: &str| -> Option<bool> {
        match field(key) {
            None => Some(false),
            Some(Value::Bool(b)) => Some(*b),
            Some(_) => None,
        }
    };
    match obj.get("ab_event").and_then(Value::as_str)? {
        "init" => {
            let session_id = field("session_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())?;
            Some(vec![TurnStreamEvent::Init {
                runner: runner.to_string(),
                session_id: Some(session_id.to_string()),
                model: opt_str("model")?,
            }])
        }
        "text" => {
            let text = field("text").and_then(Value::as_str)?;
            let delta = opt_bool("delta")?;
            if text.is_empty() {
                return Some(Vec::new());
            }
            Some(vec![TurnStreamEvent::Text {
                text: text.to_string(),
                delta,
            }])
        }
        "tool_use" => {
            let name = field("name")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())?;
            Some(vec![TurnStreamEvent::ToolCall {
                name: name.to_string(),
                call_id: opt_str("id")?,
                input: field("input").cloned(),
                summary: opt_str("summary")?,
            }])
        }
        "tool_result" => {
            let exit_code = match field("exit_code") {
                None => None,
                Some(v) => Some(v.as_i64().and_then(|c| i32::try_from(c).ok())?),
            };
            let duration_ms = match field("duration_ms") {
                None => None,
                Some(v) => Some(v.as_i64().filter(|ms| *ms >= 0)?),
            };
            Some(vec![TurnStreamEvent::ToolResult {
                name: opt_str("name")?,
                call_id: opt_str("id")?,
                output: field("output").map(value_to_string_or_json),
                exit_code,
                is_error: opt_bool("is_error")?,
                duration_ms,
            }])
        }
        "usage" => {
            let mut usage = parse_usage_value(&Value::Object(obj.clone()))?;
            backfill_total_tokens(&mut usage);
            Some(vec![TurnStreamEvent::Usage {
                usage,
                final_total: opt_bool("final")?,
                message_id: None,
            }])
        }
        _ => None,
    }
}

fn parse_agy_line(line: &str) -> Vec<TurnStreamEvent> {
    let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(line) else {
        return vec![TurnStreamEvent::Raw {
            text: line.to_string(),
        }];
    };

    let Some(event_name) = obj.get("event").and_then(Value::as_str) else {
        return vec![TurnStreamEvent::Raw {
            text: line.to_string(),
        }];
    };

    match event_name {
        "init" => {
            let init_obj = obj.get("init").and_then(Value::as_object);
            let session_id = obj
                .get("conversation_id")
                .and_then(Value::as_str)
                .or_else(|| {
                    init_obj
                        .and_then(|m| m.get("conversation_id"))
                        .and_then(Value::as_str)
                })
                .map(str::to_string);
            let model = init_obj
                .and_then(|m| m.get("model"))
                .and_then(Value::as_str)
                .or_else(|| obj.get("model").and_then(Value::as_str))
                .map(str::to_string);
            vec![TurnStreamEvent::Init {
                runner: "agy".to_string(),
                session_id,
                model,
            }]
        }
        "step_update" => {
            let Some(su) = obj.get("step_update").and_then(Value::as_object) else {
                return vec![TurnStreamEvent::Raw {
                    text: line.to_string(),
                }];
            };
            let mut events = Vec::new();
            let step_type = su.get("step_type").and_then(Value::as_str).unwrap_or("");
            let state = su.get("state").and_then(Value::as_str).unwrap_or("");
            let call_id = su
                .get("step_index")
                .and_then(Value::as_i64)
                .map(|idx| format!("step_{idx}"));

            // Thinking content can appear as `thinking_delta`, `thinking`, or `step_type == "thinking"`.
            // Only the `*_delta` forms are fragments of a longer block (`delta: true`).
            let thinking_text = su
                .get("thinking_delta")
                .and_then(Value::as_str)
                .map(|t| (t, true))
                .or_else(|| {
                    su.get("thinking")
                        .and_then(Value::as_str)
                        .map(|t| (t, false))
                })
                .or_else(|| {
                    if step_type == "thinking" {
                        su.get("text_delta")
                            .and_then(Value::as_str)
                            .map(|t| (t, true))
                            .or_else(|| su.get("text").and_then(Value::as_str).map(|t| (t, false)))
                    } else {
                        None
                    }
                });
            if let Some((thinking, delta)) = thinking_text
                && !thinking.is_empty()
            {
                events.push(TurnStreamEvent::Thinking {
                    text: thinking.to_string(),
                    delta,
                });
            }

            let mut recognized_step = true;
            match step_type {
                "agent_response" => {
                    // Assistant text comes only from `text_delta`. A full `text` field (never
                    // observed from agy) is deliberately ignored: this per-line parser is
                    // stateless, so it cannot tell a standalone answer from a recap of deltas
                    // already streamed, and the final answer also arrives in `result.response`.
                    if let Some(delta) = su.get("text_delta").and_then(Value::as_str)
                        && !delta.is_empty()
                    {
                        events.push(TurnStreamEvent::Text {
                            text: delta.to_string(),
                            delta: true,
                        });
                    }
                }
                "tool" => {
                    let tool_info = su.get("tool_info").and_then(Value::as_object);
                    let tool_name = su
                        .get("tool_name")
                        .and_then(Value::as_str)
                        .or_else(|| {
                            tool_info
                                .and_then(|ti| ti.get("name"))
                                .and_then(Value::as_str)
                        })
                        .unwrap_or("tool")
                        .to_string();
                    if state == "ACTIVE" {
                        let input = tool_info.and_then(|ti| ti.get("parameters")).cloned();
                        let summary = tool_info
                            .and_then(|ti| ti.get("summary"))
                            .and_then(Value::as_str)
                            .map(str::to_string);
                        events.push(TurnStreamEvent::ToolCall {
                            name: tool_name,
                            call_id,
                            input,
                            summary,
                        });
                    } else if matches!(state, "DONE" | "ERROR") {
                        let err_val =
                            tool_info.and_then(|ti| ti.get("error").filter(|v| !v.is_null()));
                        let out_val =
                            tool_info.and_then(|ti| ti.get("output").filter(|v| !v.is_null()));
                        let is_error = state == "ERROR" || err_val.is_some();
                        let output = err_val.or(out_val).map(value_to_string_or_json);
                        let duration_ms = duration_ms_from_map(su);
                        events.push(TurnStreamEvent::ToolResult {
                            name: Some(tool_name),
                            call_id,
                            output,
                            exit_code: None,
                            is_error,
                            duration_ms,
                        });
                    }
                }
                "user_input" | "system_message" | "thinking" => {}
                _ => {
                    recognized_step = false;
                }
            }

            if let Some(usage) = su.get("usage").and_then(parse_usage_value) {
                events.push(TurnStreamEvent::Usage {
                    usage,
                    final_total: false,
                    message_id: None,
                });
            }

            if !recognized_step && events.is_empty() {
                events.push(TurnStreamEvent::Raw {
                    text: line.to_string(),
                });
            }
            events
        }
        "result" => {
            let Some(res) = obj.get("result").and_then(Value::as_object) else {
                return vec![TurnStreamEvent::Raw {
                    text: line.to_string(),
                }];
            };
            let mut events = Vec::new();
            if let Some(usage) = res.get("usage").and_then(parse_usage_value) {
                events.push(TurnStreamEvent::Usage {
                    usage,
                    final_total: true,
                    message_id: None,
                });
            }
            let status = res
                .get("status")
                .and_then(Value::as_str)
                .map(str::to_string);
            let text = res
                .get("response")
                .and_then(Value::as_str)
                .or_else(|| res.get("error").and_then(Value::as_str))
                .map(str::to_string);
            let duration_ms = duration_ms_from_map(res);
            let is_error = status
                .as_deref()
                .is_some_and(|s| !s.eq_ignore_ascii_case("SUCCESS"));
            events.push(TurnStreamEvent::Result {
                status,
                text,
                duration_ms,
                is_error,
            });
            events
        }
        _ => vec![TurnStreamEvent::Raw {
            text: line.to_string(),
        }],
    }
}

fn parse_codex_line(line: &str) -> Vec<TurnStreamEvent> {
    let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(line) else {
        return vec![TurnStreamEvent::Raw {
            text: line.to_string(),
        }];
    };

    let Some(ev_type) = obj.get("type").and_then(Value::as_str) else {
        return vec![TurnStreamEvent::Raw {
            text: line.to_string(),
        }];
    };

    match ev_type {
        "thread.started" => {
            let session_id = obj
                .get("thread_id")
                .and_then(Value::as_str)
                .map(str::to_string);
            let model = obj.get("model").and_then(Value::as_str).map(str::to_string);
            vec![TurnStreamEvent::Init {
                runner: "codex".to_string(),
                session_id,
                model,
            }]
        }
        "turn.started" => Vec::new(),
        "item.started" | "item.updated" | "item.completed" => {
            let Some(item) = obj.get("item").and_then(Value::as_object) else {
                return vec![TurnStreamEvent::Raw {
                    text: line.to_string(),
                }];
            };
            let item_type = item.get("type").and_then(Value::as_str).unwrap_or("");
            let call_id = item.get("id").and_then(Value::as_str).map(str::to_string);

            match item_type {
                "agent_message" => {
                    if let Some(text) = item.get("text").and_then(Value::as_str)
                        && !text.is_empty()
                    {
                        vec![TurnStreamEvent::Text {
                            text: text.to_string(),
                            delta: false,
                        }]
                    } else {
                        Vec::new()
                    }
                }
                "reasoning" => {
                    let text = item
                        .get("text")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                        .or_else(|| {
                            item.get("summary").and_then(Value::as_array).map(|arr| {
                                arr.iter()
                                    .filter_map(|v| {
                                        v.as_str().or_else(|| v.get("text").and_then(Value::as_str))
                                    })
                                    .collect::<Vec<_>>()
                                    .join("\n")
                            })
                        });
                    match text {
                        Some(t) if !t.is_empty() => vec![TurnStreamEvent::Thinking {
                            text: t,
                            delta: false,
                        }],
                        _ => Vec::new(),
                    }
                }
                "command_execution" => {
                    let command = item.get("command").and_then(Value::as_str);
                    if ev_type == "item.started" {
                        vec![TurnStreamEvent::ToolCall {
                            name: "command_execution".to_string(),
                            call_id,
                            input: command.map(|c| serde_json::json!({ "command": c })),
                            summary: command.map(str::to_string),
                        }]
                    } else if ev_type == "item.completed" {
                        let output = item
                            .get("aggregated_output")
                            .and_then(Value::as_str)
                            .map(str::to_string);
                        let exit_code = item
                            .get("exit_code")
                            .and_then(Value::as_i64)
                            .and_then(|v| i32::try_from(v).ok());
                        let status = item.get("status").and_then(Value::as_str);
                        let is_error =
                            status == Some("failed") || exit_code.is_some_and(|c| c != 0);
                        vec![TurnStreamEvent::ToolResult {
                            name: Some("command_execution".to_string()),
                            call_id,
                            output,
                            exit_code,
                            is_error,
                            duration_ms: duration_ms_from_map(item),
                        }]
                    } else {
                        Vec::new()
                    }
                }
                "mcp_tool_call" => {
                    let name = item
                        .get("tool")
                        .and_then(Value::as_str)
                        .or_else(|| item.get("name").and_then(Value::as_str))
                        .unwrap_or("mcp_tool_call")
                        .to_string();
                    if ev_type == "item.started" {
                        let summary = item
                            .get("server")
                            .and_then(Value::as_str)
                            .map(|s| format!("{s}:{name}"));
                        vec![TurnStreamEvent::ToolCall {
                            name,
                            call_id,
                            input: item.get("arguments").cloned(),
                            summary,
                        }]
                    } else if ev_type == "item.completed" {
                        let err_val = item.get("error").filter(|v| !v.is_null());
                        let res_val = item.get("result").filter(|v| !v.is_null());
                        let is_error = item.get("status").and_then(Value::as_str) == Some("failed")
                            || err_val.is_some();
                        vec![TurnStreamEvent::ToolResult {
                            name: Some(name),
                            call_id,
                            output: err_val.or(res_val).map(value_to_string_or_json),
                            exit_code: None,
                            is_error,
                            duration_ms: duration_ms_from_map(item),
                        }]
                    } else {
                        Vec::new()
                    }
                }
                "file_change" => {
                    if ev_type == "item.started" {
                        vec![TurnStreamEvent::ToolCall {
                            name: "file_change".to_string(),
                            call_id,
                            input: item.get("changes").cloned(),
                            summary: None,
                        }]
                    } else if ev_type == "item.completed" {
                        let is_error = item.get("status").and_then(Value::as_str) == Some("failed");
                        vec![TurnStreamEvent::ToolResult {
                            name: Some("file_change".to_string()),
                            call_id,
                            output: item.get("changes").map(value_to_string_or_json),
                            exit_code: None,
                            is_error,
                            duration_ms: None,
                        }]
                    } else {
                        Vec::new()
                    }
                }
                "error" => {
                    let text = item
                        .get("message")
                        .and_then(Value::as_str)
                        .map(str::to_string);
                    vec![TurnStreamEvent::Result {
                        status: Some("error".to_string()),
                        text,
                        duration_ms: None,
                        is_error: true,
                    }]
                }
                _ => vec![TurnStreamEvent::Raw {
                    text: line.to_string(),
                }],
            }
        }
        "turn.completed" => {
            let mut events = Vec::new();
            if let Some(mut usage) = obj.get("usage").and_then(parse_usage_value) {
                backfill_total_tokens(&mut usage);
                events.push(TurnStreamEvent::Usage {
                    usage,
                    final_total: false,
                    message_id: None,
                });
            }
            events.push(TurnStreamEvent::Result {
                status: Some("completed".to_string()),
                text: None,
                duration_ms: duration_ms_from_map(&obj),
                is_error: false,
            });
            events
        }
        "turn.failed" | "error" => {
            let text = obj
                .get("error")
                .and_then(|e| {
                    e.get("message")
                        .and_then(Value::as_str)
                        .or_else(|| e.as_str())
                })
                .or_else(|| obj.get("message").and_then(Value::as_str))
                .map(str::to_string);
            vec![TurnStreamEvent::Result {
                status: Some("failed".to_string()),
                text,
                duration_ms: duration_ms_from_map(&obj),
                is_error: true,
            }]
        }
        _ => vec![TurnStreamEvent::Raw {
            text: line.to_string(),
        }],
    }
}

fn parse_claude_line(line: &str) -> Vec<TurnStreamEvent> {
    let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(line) else {
        return vec![TurnStreamEvent::Raw {
            text: line.to_string(),
        }];
    };

    let Some(ev_type) = obj.get("type").and_then(Value::as_str) else {
        return vec![TurnStreamEvent::Raw {
            text: line.to_string(),
        }];
    };

    match ev_type {
        "system" => {
            if obj.get("subtype").and_then(Value::as_str) == Some("init") {
                vec![TurnStreamEvent::Init {
                    runner: "claude".to_string(),
                    session_id: obj
                        .get("session_id")
                        .and_then(Value::as_str)
                        .map(str::to_string),
                    model: obj.get("model").and_then(Value::as_str).map(str::to_string),
                }]
            } else {
                // Every other `system` subtype (`hook_started`, `hook_response`, `status`,
                // `task_*`, ...) is control/status chatter, not turn content.
                Vec::new()
            }
        }
        // Benign rate-limit status; failures surface through `result` or stderr.
        "rate_limit_event" => Vec::new(),
        "assistant" => {
            let mut events = Vec::new();
            let message = obj.get("message").and_then(Value::as_object);
            if let Some(content) = message
                .and_then(|m| m.get("content"))
                .and_then(Value::as_array)
            {
                for block in content {
                    let Some(b) = block.as_object() else {
                        continue;
                    };
                    match b.get("type").and_then(Value::as_str).unwrap_or("") {
                        "thinking" => {
                            if let Some(t) = b.get("thinking").and_then(Value::as_str)
                                && !t.is_empty()
                            {
                                events.push(TurnStreamEvent::Thinking {
                                    text: t.to_string(),
                                    delta: false,
                                });
                            }
                        }
                        "text" => {
                            if let Some(t) = b.get("text").and_then(Value::as_str)
                                && !t.is_empty()
                            {
                                events.push(TurnStreamEvent::Text {
                                    text: t.to_string(),
                                    delta: false,
                                });
                            }
                        }
                        "tool_use" => {
                            let name = b
                                .get("name")
                                .and_then(Value::as_str)
                                .unwrap_or("tool")
                                .to_string();
                            let call_id = b.get("id").and_then(Value::as_str).map(str::to_string);
                            let input = b.get("input").cloned();
                            events.push(TurnStreamEvent::ToolCall {
                                name,
                                call_id,
                                input,
                                summary: None,
                            });
                        }
                        _ => {}
                    }
                }
            }

            if let Some(usage) = message
                .and_then(|m| m.get("usage"))
                .or_else(|| obj.get("usage"))
                .and_then(parse_usage_value)
            {
                // Claude repeats the same `message.id` and `message.usage` on every
                // per-content-block `assistant` frame; the id lets `UsageAccumulator` count each
                // message once. A blank id is treated as absent.
                let message_id = message
                    .and_then(|m| m.get("id"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|id| !id.is_empty())
                    .map(str::to_string);
                events.push(TurnStreamEvent::Usage {
                    usage,
                    final_total: false,
                    message_id,
                });
            }

            if events.is_empty() {
                events.push(TurnStreamEvent::Raw {
                    text: line.to_string(),
                });
            }
            events
        }
        "user" => {
            let mut events = Vec::new();
            if let Some(content) = obj
                .get("message")
                .and_then(|m| m.get("content"))
                .and_then(Value::as_array)
            {
                for block in content {
                    let Some(b) = block.as_object() else {
                        continue;
                    };
                    if b.get("type").and_then(Value::as_str) == Some("tool_result") {
                        let call_id = b
                            .get("tool_use_id")
                            .and_then(Value::as_str)
                            .map(str::to_string);
                        let is_error = b.get("is_error").and_then(Value::as_bool).unwrap_or(false);
                        let output = b.get("content").map(claude_content_to_string);
                        events.push(TurnStreamEvent::ToolResult {
                            name: None,
                            call_id,
                            output,
                            exit_code: None,
                            is_error,
                            duration_ms: None,
                        });
                    }
                }
            }
            events
        }
        "result" => {
            let mut events = Vec::new();
            if let Some(usage) = obj.get("usage").and_then(parse_usage_value) {
                events.push(TurnStreamEvent::Usage {
                    usage,
                    final_total: true,
                    message_id: None,
                });
            }
            let status = obj
                .get("subtype")
                .and_then(Value::as_str)
                .map(str::to_string);
            let text = obj
                .get("result")
                .and_then(Value::as_str)
                .map(str::to_string);
            let duration_ms = duration_ms_from_map(&obj);
            let is_error = obj
                .get("is_error")
                .and_then(Value::as_bool)
                .unwrap_or_else(|| status.as_deref().is_some_and(|s| s.contains("error")));
            events.push(TurnStreamEvent::Result {
                status,
                text,
                duration_ms,
                is_error,
            });
            events
        }
        _ => vec![TurnStreamEvent::Raw {
            text: line.to_string(),
        }],
    }
}

fn claude_content_to_string(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Array(arr) => {
            let parts: Vec<String> = arr
                .iter()
                .map(|item| {
                    item.get("text")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                        .unwrap_or_else(|| value_to_string_or_json(item))
                })
                .collect();
            parts.join("\n")
        }
        other => value_to_string_or_json(other),
    }
}

fn value_to_string_or_json(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

fn duration_ms_from_map(map: &Map<String, Value>) -> Option<i64> {
    if let Some(ms) = map.get("duration_ms").and_then(Value::as_i64) {
        return Some(ms);
    }
    seconds_to_ms(map.get("duration_seconds"))
}

fn seconds_to_ms(val: Option<&Value>) -> Option<i64> {
    let secs = val?.as_f64()?;
    if !secs.is_finite() || secs < 0.0 {
        return None;
    }
    let ms = (secs * 1000.0).round();
    if !ms.is_finite() {
        return None;
    }
    if ms >= i64::MAX as f64 {
        Some(i64::MAX)
    } else {
        Some(ms as i64)
    }
}

fn parse_usage_value(val: &Value) -> Option<TurnUsage> {
    let obj = val.as_object()?;
    let input_tokens = obj.get("input_tokens").and_then(Value::as_i64);
    let output_tokens = obj.get("output_tokens").and_then(Value::as_i64);
    let cached_tokens = obj
        .get("cached_tokens")
        .and_then(Value::as_i64)
        .or_else(|| obj.get("cache_read_tokens").and_then(Value::as_i64))
        .or_else(|| obj.get("cached_input_tokens").and_then(Value::as_i64))
        .or_else(|| obj.get("cache_read_input_tokens").and_then(Value::as_i64));
    let total_tokens = obj.get("total_tokens").and_then(Value::as_i64);
    let usage = TurnUsage {
        input_tokens,
        output_tokens,
        cached_tokens,
        total_tokens,
    };
    if usage.is_empty() { None } else { Some(usage) }
}

fn backfill_total_tokens(usage: &mut TurnUsage) {
    if usage.total_tokens.is_none()
        && (usage.input_tokens.is_some() || usage.output_tokens.is_some())
    {
        usage.total_tokens = Some(
            usage
                .input_tokens
                .unwrap_or(0)
                .saturating_add(usage.output_tokens.unwrap_or(0)),
        );
    }
}

fn add_opt_i64(dst: &mut Option<i64>, src: Option<i64>) {
    if let Some(v) = src {
        *dst = Some(dst.unwrap_or(0).saturating_add(v));
    }
}

/// Raises `seen` (one message's running field-wise max) to `incoming` and adds the growth
/// to `dst`. A `None` incoming value changes nothing, so absent fields stay `None`.
fn add_max_delta(dst: &mut Option<i64>, seen: &mut Option<i64>, incoming: Option<i64>) {
    let Some(v) = incoming else {
        return;
    };
    match *seen {
        None => {
            *seen = Some(v);
            add_opt_i64(dst, Some(v));
        }
        Some(prev) if v > prev => {
            *seen = Some(v);
            add_opt_i64(dst, Some(v.saturating_sub(prev)));
        }
        Some(_) => {}
    }
}

/// Streaming token-usage accumulator that prevents double-counting intermediate
/// per-step/per-message usage against authoritative final `result.usage`
/// totals, while retaining summed incremental totals if a turn times out or
/// crashes before emitting a final result.
///
/// - `final_total: true` usage replaces every increment in [`Self::finish`].
/// - Increments carrying a `message_id` are cumulative snapshots of one runner message
///   (Claude repeats `message.usage` on each per-content-block `assistant` frame). They are
///   deduplicated per id by field-wise max, and distinct ids are summed.
/// - Increments without a `message_id` are summed as-is.
#[derive(Debug, Clone, Default)]
pub struct UsageAccumulator {
    final_usage: Option<TurnUsage>,
    incremental_usage: TurnUsage,
    /// Field-wise max usage seen so far for each keyed message. `incremental_usage` already
    /// includes these maxima, so `finish()` stays O(1).
    per_message: HashMap<String, TurnUsage>,
}

impl UsageAccumulator {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn ingest_event(&mut self, event: &TurnStreamEvent) {
        let TurnStreamEvent::Usage {
            usage,
            final_total,
            message_id,
        } = event
        else {
            return;
        };
        if *final_total {
            self.final_usage = Some(usage.clone());
            return;
        }
        let inc = &mut self.incremental_usage;
        match message_id
            .as_deref()
            .map(str::trim)
            .filter(|id| !id.is_empty())
        {
            Some(id) => {
                let seen = self.per_message.entry(id.to_string()).or_default();
                add_max_delta(
                    &mut inc.input_tokens,
                    &mut seen.input_tokens,
                    usage.input_tokens,
                );
                add_max_delta(
                    &mut inc.output_tokens,
                    &mut seen.output_tokens,
                    usage.output_tokens,
                );
                add_max_delta(
                    &mut inc.cached_tokens,
                    &mut seen.cached_tokens,
                    usage.cached_tokens,
                );
                add_max_delta(
                    &mut inc.total_tokens,
                    &mut seen.total_tokens,
                    usage.total_tokens,
                );
            }
            None => {
                add_opt_i64(&mut inc.input_tokens, usage.input_tokens);
                add_opt_i64(&mut inc.output_tokens, usage.output_tokens);
                add_opt_i64(&mut inc.cached_tokens, usage.cached_tokens);
                add_opt_i64(&mut inc.total_tokens, usage.total_tokens);
            }
        }
    }

    pub fn ingest_stdout_line(&mut self, runner: &str, line: &str) {
        for ev in parse_stdout_line(runner, line) {
            self.ingest_event(&ev);
        }
    }

    pub fn finish(&self) -> TurnUsage {
        let mut usage = self
            .final_usage
            .clone()
            .unwrap_or_else(|| self.incremental_usage.clone());
        backfill_total_tokens(&mut usage);
        usage
    }
}

pub fn extract_usage_from_events(events: &[TurnStreamEvent]) -> TurnUsage {
    let mut acc = UsageAccumulator::new();
    for ev in events {
        acc.ingest_event(ev);
    }
    acc.finish()
}

pub fn extract_usage_from_lines<'a>(
    runner: &str,
    lines: impl IntoIterator<Item = &'a str>,
) -> TurnUsage {
    let mut acc = UsageAccumulator::new();
    for line in lines {
        acc.ingest_stdout_line(runner, line);
    }
    acc.finish()
}

pub fn extract_usage_from_transcript(path: &Path, runner: &str) -> Result<TurnUsage> {
    let file = File::open(path)
        .with_context(|| format!("failed to open transcript {}", path.display()))?;
    let mut reader = BufReader::new(file);
    let mut state = TranscriptState::default();
    let mut rec_buf = Vec::new();
    let mut acc = UsageAccumulator::new();
    let mut events = Vec::new();

    loop {
        let (n, has_nl, truncated) =
            read_bounded_record(&mut reader, &mut rec_buf, RECORD_SCAN_LIMIT)?;
        if n == 0 {
            break;
        }
        if !has_nl {
            // Completed legacy v1 and raw JSONL transcripts may legitimately end
            // without a trailing newline; parse that final logical record at EOF.
            // Incomplete v2 framed records, headers, footers, and stderr are skipped.
            if state.accepts_eof_record() {
                events.clear();
                state.feed_record(&rec_buf, truncated, runner, Some(&mut events));
                for ev in &events {
                    acc.ingest_event(ev);
                }
            }
            break;
        }
        events.clear();
        state.feed_record(&rec_buf, truncated, runner, Some(&mut events));
        for ev in &events {
            acc.ingest_event(ev);
        }
    }

    Ok(acc.finish())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum TranscriptFormat {
    #[default]
    Unknown,
    V2,
    LegacyV1,
    RawJsonl,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum TranscriptSection {
    #[default]
    Start,
    Header,
    StreamV2,
    LegacyStdout,
    LegacyStderr,
    Footer,
    RawStdout,
}

#[derive(Debug, Default)]
struct TranscriptState {
    format: TranscriptFormat,
    section: TranscriptSection,
    pending_stdout: Vec<u8>,
    stdout_overflowed: bool,
    pending_stderr: Vec<u8>,
    stderr_overflowed: bool,
}

impl TranscriptState {
    /// Whether an EOF-terminated record (without a trailing `\n`) can be a
    /// complete logical stdout record during an offline whole-file scan.
    ///
    /// Legacy v1 (`=== STDOUT ===`) and headerless raw JSONL transcripts can
    /// legitimately end without a trailing newline, whereas v2 framed streams
    /// always terminate every record with `\n` (so a missing newline indicates
    /// incomplete v2 framing).
    fn accepts_eof_record(&self) -> bool {
        matches!(
            self.section,
            TranscriptSection::Start
                | TranscriptSection::LegacyStdout
                | TranscriptSection::RawStdout
        )
    }

    fn append_bounded(buf: &mut Vec<u8>, overflowed: &mut bool, bytes: &[u8]) {
        if *overflowed {
            return;
        }
        if buf.len().saturating_add(bytes.len()) > MAX_LINE_PARSE_BYTES {
            let remaining = MAX_LINE_PARSE_BYTES.saturating_sub(buf.len());
            buf.extend_from_slice(&bytes[..remaining.min(bytes.len())]);
            *overflowed = true;
        } else {
            buf.extend_from_slice(bytes);
        }
    }

    fn feed_record(
        &mut self,
        record: &[u8],
        record_truncated: bool,
        runner: &str,
        emit: Option<&mut Vec<TurnStreamEvent>>,
    ) {
        if self.section == TranscriptSection::Start {
            let text = std::str::from_utf8(record)
                .map(|s| s.strip_suffix('\r').unwrap_or(s))
                .ok();
            if text == Some(TRANSCRIPT_HEADER_PREFIX) {
                self.format = TranscriptFormat::LegacyV1;
                self.section = TranscriptSection::Header;
                return;
            }
            self.format = TranscriptFormat::RawJsonl;
            self.section = TranscriptSection::RawStdout;
            // Fall through to parse this first line as RawStdout.
        }

        match self.section {
            TranscriptSection::Start => unreachable!(),
            TranscriptSection::Header => {
                if let Ok(raw) = std::str::from_utf8(record) {
                    let s = raw.strip_suffix('\r').unwrap_or(raw);
                    if s == TRANSCRIPT_FORMAT_V2 {
                        self.format = TranscriptFormat::V2;
                    } else if s == STREAM_MARKER {
                        self.format = TranscriptFormat::V2;
                        self.section = TranscriptSection::StreamV2;
                    } else if s == LEGACY_STDOUT_MARKER {
                        self.format = TranscriptFormat::LegacyV1;
                        self.section = TranscriptSection::LegacyStdout;
                    }
                }
            }
            TranscriptSection::StreamV2 => {
                if record == FOOTER_MARKER.as_bytes()
                    || record.strip_suffix(b"\r") == Some(FOOTER_MARKER.as_bytes())
                {
                    self.section = TranscriptSection::Footer;
                    self.pending_stdout.clear();
                    self.stdout_overflowed = false;
                    self.pending_stderr.clear();
                    self.stderr_overflowed = false;
                    return;
                }

                if let Some(payload) = record.strip_prefix(STDOUT_CHUNK_PREFIX.as_bytes()) {
                    Self::append_bounded(
                        &mut self.pending_stdout,
                        &mut self.stdout_overflowed,
                        payload,
                    );
                    if record_truncated {
                        self.stdout_overflowed = true;
                    }
                } else if let Some(payload) = record.strip_prefix(STDOUT_LINE_PREFIX.as_bytes()) {
                    Self::append_bounded(
                        &mut self.pending_stdout,
                        &mut self.stdout_overflowed,
                        payload,
                    );
                    if record_truncated {
                        self.stdout_overflowed = true;
                    }
                    let line_bytes = std::mem::take(&mut self.pending_stdout);
                    let overflowed = std::mem::take(&mut self.stdout_overflowed);
                    if let Some(out) = emit {
                        if overflowed {
                            let preview =
                                String::from_utf8_lossy(&line_bytes[..line_bytes.len().min(512)]);
                            out.push(TurnStreamEvent::Raw {
                                text: format!(
                                    "[truncated stdout line exceeding {MAX_LINE_PARSE_BYTES} bytes]: {preview}..."
                                ),
                            });
                        } else if !line_bytes.is_empty() {
                            let decoded = String::from_utf8_lossy(&line_bytes);
                            out.extend(parse_stdout_line(runner, &decoded));
                        }
                    }
                } else if let Some(payload) = record.strip_prefix(STDERR_CHUNK_PREFIX.as_bytes()) {
                    Self::append_bounded(
                        &mut self.pending_stderr,
                        &mut self.stderr_overflowed,
                        payload,
                    );
                    if record_truncated {
                        self.stderr_overflowed = true;
                    }
                } else if let Some(payload) = record.strip_prefix(STDERR_LINE_PREFIX.as_bytes()) {
                    Self::append_bounded(
                        &mut self.pending_stderr,
                        &mut self.stderr_overflowed,
                        payload,
                    );
                    if record_truncated {
                        self.stderr_overflowed = true;
                    }
                    let line_bytes = std::mem::take(&mut self.pending_stderr);
                    let overflowed = std::mem::take(&mut self.stderr_overflowed);
                    if let Some(out) = emit {
                        if overflowed {
                            let preview =
                                String::from_utf8_lossy(&line_bytes[..line_bytes.len().min(512)]);
                            out.push(TurnStreamEvent::Stderr {
                                text: format!(
                                    "[truncated stderr line exceeding {MAX_LINE_PARSE_BYTES} bytes]: {preview}..."
                                ),
                            });
                        } else {
                            let decoded = String::from_utf8_lossy(&line_bytes);
                            let trimmed = decoded.strip_suffix('\r').unwrap_or(&decoded);
                            if !trimmed.is_empty() {
                                out.push(TurnStreamEvent::Stderr {
                                    text: trimmed.to_string(),
                                });
                            }
                        }
                    }
                }
            }
            TranscriptSection::Footer => {}
            TranscriptSection::LegacyStdout => {
                if record == LEGACY_STDERR_MARKER.as_bytes()
                    || record.strip_suffix(b"\r") == Some(LEGACY_STDERR_MARKER.as_bytes())
                {
                    self.section = TranscriptSection::LegacyStderr;
                    return;
                }
                if let Some(out) = emit {
                    if record_truncated {
                        let preview = String::from_utf8_lossy(&record[..record.len().min(512)]);
                        out.push(TurnStreamEvent::Raw {
                            text: format!(
                                "[truncated stdout line exceeding {MAX_LINE_PARSE_BYTES} bytes]: {preview}..."
                            ),
                        });
                    } else if !record.is_empty() {
                        let decoded = String::from_utf8_lossy(record);
                        out.extend(parse_stdout_line(runner, &decoded));
                    }
                }
            }
            TranscriptSection::LegacyStderr => {
                if let Some(out) = emit {
                    if record_truncated {
                        let preview = String::from_utf8_lossy(&record[..record.len().min(512)]);
                        out.push(TurnStreamEvent::Stderr {
                            text: format!(
                                "[truncated stderr line exceeding {MAX_LINE_PARSE_BYTES} bytes]: {preview}..."
                            ),
                        });
                    } else if !record.is_empty() {
                        let decoded = String::from_utf8_lossy(record);
                        let trimmed = decoded.strip_suffix('\r').unwrap_or(&decoded);
                        if !trimmed.is_empty() {
                            out.push(TurnStreamEvent::Stderr {
                                text: trimmed.to_string(),
                            });
                        }
                    }
                }
            }
            TranscriptSection::RawStdout => {
                if let Some(out) = emit {
                    if record_truncated {
                        let preview = String::from_utf8_lossy(&record[..record.len().min(512)]);
                        out.push(TurnStreamEvent::Raw {
                            text: format!(
                                "[truncated stdout line exceeding {MAX_LINE_PARSE_BYTES} bytes]: {preview}..."
                            ),
                        });
                    } else if !record.is_empty() {
                        let decoded = String::from_utf8_lossy(record);
                        out.extend(parse_stdout_line(runner, &decoded));
                    }
                }
            }
        }
    }
}

/// Reads a single `\n`-delimited record from `reader` into `out` (excluding the
/// trailing `\n`) without allocating more than `max_bytes` even if the physical
/// record is arbitrarily large.
///
/// Returns `(total_bytes_consumed, terminated_by_newline, was_truncated)`.
fn read_bounded_record<R: BufRead>(
    reader: &mut R,
    out: &mut Vec<u8>,
    max_bytes: usize,
) -> io::Result<(usize, bool, bool)> {
    out.clear();
    let mut consumed = 0usize;
    let mut truncated = false;

    loop {
        let buf = match reader.fill_buf() {
            Ok(b) => b,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        if buf.is_empty() {
            return Ok((consumed, false, truncated));
        }
        if let Some(nl_idx) = buf.iter().position(|&b| b == b'\n') {
            append_up_to(out, &mut truncated, &buf[..nl_idx], max_bytes);
            let step = nl_idx + 1;
            reader.consume(step);
            consumed += step;
            return Ok((consumed, true, truncated));
        }
        let len = buf.len();
        append_up_to(out, &mut truncated, buf, max_bytes);
        reader.consume(len);
        consumed += len;
    }
}

fn append_up_to(out: &mut Vec<u8>, truncated: &mut bool, src: &[u8], max_bytes: usize) {
    if *truncated {
        return;
    }
    if out.len().saturating_add(src.len()) > max_bytes {
        let rem = max_bytes.saturating_sub(out.len());
        out.extend_from_slice(&src[..rem.min(src.len())]);
        *truncated = true;
    } else {
        out.extend_from_slice(src);
    }
}

/// Reads and parses complete transcript events starting from byte `offset`,
/// returning `(events, next_offset)` without breaking on partially-written
/// trailing lines.
///
/// Reconstructs framing state (`Header` / `StreamV2` / `Footer` /
/// `LegacyStdout` / `LegacyStderr` / open partial chunks) from `0..offset`
/// without parsing JSON (`O(offset)` sequential scan; see module docs), then
/// streams the newly appended suffix incrementally via [`BufReader`].
pub fn read_transcript_events_from_offset(
    path: &Path,
    runner: &str,
    offset: u64,
) -> Result<(Vec<TurnStreamEvent>, u64)> {
    let mut file = File::open(path)
        .with_context(|| format!("failed to open transcript {}", path.display()))?;
    let file_len = file
        .metadata()
        .with_context(|| format!("failed to stat transcript {}", path.display()))?
        .len();
    if offset >= file_len {
        return Ok((Vec::new(), file_len));
    }

    let mut state = TranscriptState::default();
    let mut rec_buf = Vec::new();
    let mut aligned_start = 0u64;

    if offset > 0 {
        let mut prefix_reader = BufReader::new(file.by_ref().take(offset));
        let mut pos = 0u64;
        loop {
            let (n, has_nl, truncated) =
                read_bounded_record(&mut prefix_reader, &mut rec_buf, RECORD_SCAN_LIMIT)?;
            if n == 0 {
                break;
            }
            if has_nl {
                state.feed_record(&rec_buf, truncated, runner, None);
                pos += n as u64;
                aligned_start = pos;
            } else {
                // Caller passed an unaligned mid-line offset; replay from aligned_start in tail.
                break;
            }
        }
    }

    file.seek(SeekFrom::Start(aligned_start))
        .with_context(|| format!("failed to seek transcript {}", path.display()))?;
    let remaining_len = file_len.saturating_sub(aligned_start);
    let mut tail_reader = BufReader::new(file.take(remaining_len));

    let mut events = Vec::new();
    let mut pos = aligned_start;
    let mut next_offset = offset;

    loop {
        let (n, has_nl, truncated) =
            read_bounded_record(&mut tail_reader, &mut rec_buf, RECORD_SCAN_LIMIT)?;
        if n == 0 {
            break;
        }
        if !has_nl {
            // Incomplete trailing record at EOF: defer emission and do not advance next_offset.
            break;
        }
        let end_pos = pos + n as u64;
        state.feed_record(&rec_buf, truncated, runner, Some(&mut events));
        pos = end_pos;
        next_offset = end_pos;
    }

    Ok((events, next_offset))
}

/// Maximum bytes of a failure snippet quoted in escalations and Director failover notices.
pub const FAILURE_TAIL_MAX_BYTES: usize = 4096;
/// How far back from the end of a transcript the failure-tail decoder reads.
const FAILURE_TAIL_WINDOW_BYTES: u64 = 64 * 1024;
/// Physical record cap for the failure-tail decoder (runner framing writes <= 8 KiB + prefix).
const FAILURE_TAIL_RECORD_CAP: usize = 16 * 1024;
/// Maximum bytes of launch-error text included in a failure snippet.
const FAILURE_LAUNCH_ERROR_MAX_BYTES: usize = 1024;

/// Returns the last `<= max_bytes` bytes of a v2 transcript's interleaved stdout/stderr stream,
/// with the `out| ` / `out+ ` / `err| ` / `err+ ` framing removed.
///
/// Reads only the final 64 KiB. When seeking into the file it discards the partial leading
/// record, recognizes only *unprefixed* exact `=== STREAM ===` / `=== FOOTER ===` records (runner
/// output is always framed behind a prefix, so it cannot spoof the markers), and truncates on a
/// UTF-8 character boundary. Missing/unreadable files, legacy transcripts without a stream
/// section, and windows with no record boundary return an empty string.
pub fn transcript_failure_tail(path: &Path, max_bytes: usize) -> String {
    transcript_failure_tail_inner(path, max_bytes).unwrap_or_default()
}

fn transcript_failure_tail_inner(path: &Path, max_bytes: usize) -> io::Result<String> {
    if max_bytes == 0 {
        return Ok(String::new());
    }
    let mut file = File::open(path)?;
    let len = file.metadata()?.len();
    let start = len.saturating_sub(FAILURE_TAIL_WINDOW_BYTES);
    let mut reader;
    let mut in_stream;
    let mut record = Vec::with_capacity(1024);
    if start > 0 {
        file.seek(SeekFrom::Start(start - 1))?;
        reader = BufReader::new(file);
        // Discard through the first newline: drops a partial leading record and is correct even
        // when `start` falls exactly on a record boundary (the byte at `start - 1` is `\n`).
        let (_, found_newline, _) = read_bounded_record(&mut reader, &mut record, 0)?;
        if !found_newline {
            return Ok(String::new());
        }
        in_stream = true;
    } else {
        reader = BufReader::new(file);
        in_stream = false;
    }

    let cap = max_bytes.saturating_mul(2).max(max_bytes);
    let mut buf: Vec<u8> = Vec::new();
    // Which stream (b'o' / b'e') currently has an open, newline-less partial line.
    let mut open_partial: Option<u8> = None;
    loop {
        let (consumed, _nl, truncated) =
            read_bounded_record(&mut reader, &mut record, FAILURE_TAIL_RECORD_CAP)?;
        if consumed == 0 {
            break;
        }
        if truncated {
            // Hand-crafted oversize record: never produced by runner framing; skip it.
            continue;
        }
        let rec = record.as_slice();
        if rec == STREAM_MARKER.as_bytes() {
            buf.clear();
            open_partial = None;
            in_stream = true;
            continue;
        }
        if !in_stream {
            continue;
        }
        if rec == FOOTER_MARKER.as_bytes() {
            break;
        }
        let (stream, payload, line_end) =
            if let Some(p) = rec.strip_prefix(STDOUT_LINE_PREFIX.as_bytes()) {
                (b'o', p, true)
            } else if let Some(p) = rec.strip_prefix(STDOUT_CHUNK_PREFIX.as_bytes()) {
                (b'o', p, false)
            } else if let Some(p) = rec.strip_prefix(STDERR_LINE_PREFIX.as_bytes()) {
                (b'e', p, true)
            } else if let Some(p) = rec.strip_prefix(STDERR_CHUNK_PREFIX.as_bytes()) {
                (b'e', p, false)
            } else {
                // Unprefixed non-marker lines (header lines after a seek) are ignored.
                continue;
            };
        if let Some(open) = open_partial
            && open != stream
        {
            buf.push(b'\n');
        }
        buf.extend_from_slice(payload);
        if line_end {
            buf.push(b'\n');
            open_partial = None;
        } else {
            open_partial = Some(stream);
        }
        if buf.len() > cap.saturating_mul(2) {
            let excess = buf.len() - cap;
            buf.drain(..excess);
        }
    }
    while buf.last() == Some(&b'\n') {
        buf.pop();
    }
    Ok(utf8_tail(&buf, max_bytes))
}

/// Returns the last `<= max_bytes` bytes of `bytes` decoded lossily, starting on a UTF-8
/// character boundary.
fn utf8_tail(bytes: &[u8], max_bytes: usize) -> String {
    let mut start = bytes.len().saturating_sub(max_bytes);
    while start < bytes.len() && (bytes[start] & 0b1100_0000) == 0b1000_0000 {
        start += 1;
    }
    let mut s = String::from_utf8_lossy(&bytes[start..]).into_owned();
    while s.len() > max_bytes {
        let mut cut = 1;
        while !s.is_char_boundary(cut) {
            cut += 1;
        }
        s.drain(..cut);
    }
    s
}

/// Returns the last `<= max_bytes` bytes of `s` on a character boundary.
pub fn str_tail(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut start = s.len() - max_bytes;
    while !s.is_char_boundary(start) {
        start += 1;
    }
    &s[start..]
}

/// Returns the first `<= max_bytes` bytes of `s` on a character boundary.
pub fn str_head(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// Builds a failure snippet bounded to [`FAILURE_TAIL_MAX_BYTES`]: optional launch-error text
/// (capped at 1 KiB) followed by as much of the transcript tail as fits.
pub fn failure_snippet(launch_err: Option<&str>, tail: &str) -> String {
    let mut out = String::new();
    if let Some(err) = launch_err {
        out.push_str(str_head(err.trim(), FAILURE_LAUNCH_ERROR_MAX_BYTES));
    }
    let tail = tail.trim_end();
    if !tail.is_empty() {
        let sep = usize::from(!out.is_empty());
        let budget = FAILURE_TAIL_MAX_BYTES.saturating_sub(out.len() + sep);
        if budget > 0 {
            if sep == 1 {
                out.push('\n');
            }
            out.push_str(str_tail(tail, budget));
        }
    }
    out
}

/// Wraps `text` in a Markdown code fence longer than any backtick run inside it.
pub fn fenced_block(text: &str) -> String {
    let mut longest = 0usize;
    let mut run = 0usize;
    for c in text.chars() {
        if c == '`' {
            run += 1;
            longest = longest.max(run);
        } else {
            run = 0;
        }
    }
    let fence = "`".repeat((longest + 1).max(3));
    format!("{fence}\n{text}\n{fence}")
}

/// A transcript footer block (grammar v2; v1 footers are the subset without the optional
/// `spawn_error:`/`interrupted:`/`cancel:` lines):
///
/// ```text
/// === FOOTER ===
/// [spawn_error: <text>]
/// [interrupted: shutdown|lease-lost|orphaned|assumed-dead (manual: <actor>)]
/// [cancel: liveness|timeout]
/// exit_code: <i32> timed_out=<bool> duration_ms=<u64>[ pipe_drain_timeout=true[ shutdown=true]]
/// ended: <rfc3339>
/// ```
///
/// The optional `pipe_drain_timeout=true` (and `shutdown=true`) attributes on the exit line record
/// that the bounded pipe drain was cut (by supervisor shutdown) while a descendant that escaped
/// the process group still held a pipe (runtime.md §5 "Bounded teardown"). They are informational
/// and do not affect classification.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TurnFooter {
    pub spawn_error: Option<String>,
    pub interrupted: Option<String>,
    pub cancel: Option<String>,
    pub exit_code: i32,
    pub timed_out: bool,
    pub duration_ms: u64,
    /// The bounded pipe drain was cut before every reader reached EOF.
    pub pipe_drain_timeout: bool,
    /// That cut came from supervisor shutdown (only meaningful with `pipe_drain_timeout`).
    pub shutdown_drain: bool,
    pub ended: String,
}

/// Bytes read from the end of a transcript when looking for its authoritative footer.
const FOOTER_TAIL_BYTES: u64 = 64 * 1024;

impl TurnFooter {
    /// Renders the complete block (marker included). Callers write it with one `write_all` +
    /// `flush`. Newlines inside free-text values are flattened so the block stays parseable.
    pub fn render(&self) -> String {
        fn one_line(s: &str) -> String {
            s.replace(['\r', '\n'], " ")
        }
        let mut out = format!("{FOOTER_MARKER}\n");
        if let Some(e) = &self.spawn_error {
            out.push_str(&format!("spawn_error: {}\n", one_line(e)));
        }
        if let Some(i) = &self.interrupted {
            out.push_str(&format!("interrupted: {}\n", one_line(i)));
        }
        if let Some(c) = &self.cancel {
            out.push_str(&format!("cancel: {}\n", one_line(c)));
        }
        let drain_note = match (self.pipe_drain_timeout, self.shutdown_drain) {
            (true, true) => " pipe_drain_timeout=true shutdown=true",
            (true, false) => " pipe_drain_timeout=true",
            _ => "",
        };
        out.push_str(&format!(
            "exit_code: {} timed_out={} duration_ms={}{drain_note}\nended: {}\n",
            self.exit_code, self.timed_out, self.duration_ms, self.ended
        ));
        out
    }

    /// Outcome precedence shared by live workers and reconciliation: `interrupted:` >
    /// `timed_out=true` > (`spawn_error:` or non-zero exit) > succeeded.
    pub fn classify(&self) -> Classified {
        let exit_code = Some(self.exit_code);
        if let Some(value) = &self.interrupted {
            let word = value
                .split(|c: char| c.is_whitespace() || c == '(')
                .next()
                .unwrap_or_default();
            return Classified::new(
                TurnOutcome::Interrupted,
                OutcomeCause::parse(word),
                exit_code,
            );
        }
        if self.timed_out {
            let cause = self
                .cancel
                .as_deref()
                .and_then(|c| OutcomeCause::parse(c.trim()))
                .unwrap_or(OutcomeCause::Timeout);
            return Classified::new(TurnOutcome::TimedOut, Some(cause), exit_code);
        }
        if self.spawn_error.is_some() || self.exit_code != 0 {
            return Classified::new(TurnOutcome::Failed, None, exit_code);
        }
        Classified::new(TurnOutcome::Succeeded, None, exit_code)
    }
}

/// Parses one footer block body (the text after the marker line, up to the next marker or EOF).
/// Returns `None` unless the block is complete: known keys in grammar order, exactly one
/// `exit_code:` and one valid `ended:` line, `ended:` last, and a trailing `\n` with nothing after.
fn parse_footer_block(body: &str) -> Option<TurnFooter> {
    let lines = body.strip_suffix('\n')?;
    let mut footer = TurnFooter::default();
    // Grammar order: spawn_error(0) interrupted(1) cancel(2) exit_code(3) ended(4).
    let mut last_rank: Option<u8> = None;
    let mut saw_exit = false;
    let mut saw_ended = false;
    for line in lines.split('\n') {
        if saw_ended {
            return None; // bytes after `ended:`
        }
        let line = line.strip_suffix('\r').unwrap_or(line);
        let (key, value) = line.split_once(": ")?;
        let rank = match key {
            "spawn_error" => 0,
            "interrupted" => 1,
            "cancel" => 2,
            "exit_code" => 3,
            "ended" => 4,
            _ => return None,
        };
        if last_rank.is_some_and(|r| rank <= r) {
            return None;
        }
        last_rank = Some(rank);
        match rank {
            0 => footer.spawn_error = Some(value.to_string()),
            1 => footer.interrupted = Some(value.to_string()),
            2 => footer.cancel = Some(value.to_string()),
            3 => {
                let mut parts = value.split_whitespace();
                footer.exit_code = parts.next()?.parse().ok()?;
                let mut saw_timed_out = false;
                for part in parts {
                    let (k, v) = part.split_once('=')?;
                    match k {
                        "timed_out" => {
                            footer.timed_out = v.parse().ok()?;
                            saw_timed_out = true;
                        }
                        "duration_ms" => footer.duration_ms = v.parse().ok()?,
                        "pipe_drain_timeout" => footer.pipe_drain_timeout = v.parse().ok()?,
                        "shutdown" => footer.shutdown_drain = v.parse().ok()?,
                        _ => return None,
                    }
                }
                if !saw_timed_out {
                    return None;
                }
                saw_exit = true;
            }
            _ => {
                chrono::DateTime::parse_from_rfc3339(value.trim()).ok()?;
                footer.ended = value.trim().to_string();
                saw_ended = true;
            }
        }
    }
    (saw_exit && saw_ended).then_some(footer)
}

/// Returns the authoritative footer of a transcript: the **last** complete `=== FOOTER ===`
/// block. Truncated or garbled blocks are ignored; `None` means the turn has no footer.
pub fn parse_authoritative_footer(transcript: &str) -> Option<TurnFooter> {
    let marker_line = format!("{FOOTER_MARKER}\n");
    let mut starts: Vec<usize> = Vec::new();
    if transcript.starts_with(&marker_line) {
        starts.push(0);
    }
    let needle = format!("\n{marker_line}");
    let mut from = 0;
    while let Some(pos) = transcript[from..].find(&needle) {
        starts.push(from + pos + 1);
        from = from + pos + 1;
    }
    for (idx, &start) in starts.iter().enumerate().rev() {
        let body_start = start + marker_line.len();
        let body_end = starts.get(idx + 1).copied().unwrap_or(transcript.len());
        if let Some(footer) = parse_footer_block(&transcript[body_start..body_end]) {
            return Some(footer);
        }
    }
    None
}

/// Classifies a transcript by its authoritative footer (see [`TurnFooter::classify`]).
pub fn parse_footer_outcome(transcript: &str) -> Option<(TurnOutcome, Option<OutcomeCause>)> {
    parse_authoritative_footer(transcript).map(|f| {
        let c = f.classify();
        (c.outcome, c.cause)
    })
}

/// Reads the authoritative footer from the tail of a transcript file. `Ok(None)` when the file
/// has no complete footer.
pub fn read_authoritative_footer(path: &Path) -> Result<Option<TurnFooter>> {
    let mut file = File::open(path)
        .with_context(|| format!("failed to open transcript {}", path.display()))?;
    let len = file.metadata()?.len();
    let start = len.saturating_sub(FOOTER_TAIL_BYTES);
    file.seek(SeekFrom::Start(start))?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    let text = String::from_utf8_lossy(&bytes);
    // A window that starts mid-line must not let a partial line pose as a marker.
    let text = if start > 0 {
        match text.find('\n') {
            Some(nl) => &text[nl..],
            None => return Ok(None),
        }
    } else {
        &text[..]
    };
    Ok(parse_authoritative_footer(text))
}

/// Extracts the `session_id:` and `resumed_from:` header keys of a v2 transcript (both optional;
/// headers written before T-41 carry neither).
pub fn parse_transcript_header_session(transcript: &str) -> (Option<String>, Option<String>) {
    let mut session = None;
    let mut resumed_from = None;
    if !transcript.starts_with(TRANSCRIPT_HEADER_PREFIX) {
        return (None, None);
    }
    for line in transcript.lines() {
        if line == STREAM_MARKER {
            break;
        }
        if let Some(v) = line.strip_prefix("session_id: ") {
            session = Some(v.trim().to_string());
        } else if let Some(v) = line.strip_prefix("resumed_from: ") {
            resumed_from = Some(v.trim().to_string());
        }
    }
    (session, resumed_from)
}

/// The last non-empty session ID a transcript reveals: the latest stream `Init` record, else
/// the header's `session_id:` (used by reconciliation to backfill `turn_runs.runner_session_id`).
pub fn read_transcript_session_id(path: &Path, runner: &str) -> Result<Option<String>> {
    let (observed, header) = read_transcript_sessions(path, runner)?;
    Ok(observed.or(header))
}

/// `(latest Init-record session, header session_id:)` of a transcript, each non-empty or `None`.
pub fn read_transcript_sessions(
    path: &Path,
    runner: &str,
) -> Result<(Option<String>, Option<String>)> {
    let mut head = String::new();
    File::open(path)
        .with_context(|| format!("failed to open transcript {}", path.display()))?
        .take(8 * 1024)
        .read_to_string(&mut head)
        .ok();
    let (header_session, _) = parse_transcript_header_session(&head);
    let (events, _) = read_transcript_events_from_offset(path, runner, 0)?;
    let observed = events.iter().rev().find_map(|ev| match ev {
        TurnStreamEvent::Init {
            session_id: Some(id),
            ..
        } if !id.trim().is_empty() => Some(id.trim().to_string()),
        _ => None,
    });
    Ok((observed, header_session.filter(|s| !s.is_empty())))
}

mod tool_summary;
pub(crate) use tool_summary::derive_tool_summary;

#[cfg(test)]
mod custom_runner_tests;
#[cfg(test)]
mod footer_tests;

#[cfg(test)]
mod tests {
    use std::fs::{self, OpenOptions};
    use std::io::Write;

    use tempfile::TempDir;

    use super::*;

    #[test]
    fn agy_thinking_delta_flag_marks_only_streamed_fragments() {
        let thinking = |line: &str| -> Vec<(String, bool)> {
            parse_stdout_line("agy", line)
                .into_iter()
                .filter_map(|e| match e {
                    TurnStreamEvent::Thinking { text, delta } => Some((text, delta)),
                    _ => None,
                })
                .collect()
        };
        let step = |fields: &str| {
            format!(
                r#"{{"event":"step_update","step_update":{{"step_index":1,"state":"ACTIVE",{fields}}}}}"#
            )
        };
        assert_eq!(
            thinking(&step(r#""step_type":"thinking","thinking_delta":"a""#)),
            vec![("a".to_string(), true)]
        );
        assert_eq!(
            thinking(&step(r#""step_type":"thinking","text_delta":"b""#)),
            vec![("b".to_string(), true)]
        );
        assert_eq!(
            thinking(&step(r#""step_type":"thinking","thinking":"c""#)),
            vec![("c".to_string(), false)]
        );
        assert_eq!(
            thinking(&step(r#""step_type":"thinking","text":"d""#)),
            vec![("d".to_string(), false)]
        );
        // Additive wire form: `delta` is omitted when false and defaults to false.
        let full = TurnStreamEvent::Thinking {
            text: "x".to_string(),
            delta: false,
        };
        let json = serde_json::to_string(&full).unwrap();
        assert_eq!(json, r#"{"kind":"thinking","text":"x"}"#);
        assert_eq!(
            serde_json::from_str::<TurnStreamEvent>(&json).unwrap(),
            full
        );
        let frag = TurnStreamEvent::Thinking {
            text: "x".to_string(),
            delta: true,
        };
        let json = serde_json::to_string(&frag).unwrap();
        assert_eq!(json, r#"{"kind":"thinking","text":"x","delta":true}"#);
        assert_eq!(
            serde_json::from_str::<TurnStreamEvent>(&json).unwrap(),
            frag
        );
    }

    #[test]
    fn agy_agent_response_full_text_is_ignored_but_its_usage_is_kept() {
        let line = r#"{"event":"step_update","step_update":{"conversation_id":"c","step_index":4,"state":"DONE","step_type":"agent_response","text":"The whole answer","usage":{"input_tokens":10,"output_tokens":2}}}"#;
        let events = parse_stdout_line("agy", line);
        assert_eq!(events.len(), 1, "{events:?}");
        assert!(matches!(
            &events[0],
            TurnStreamEvent::Usage { usage, final_total: false, .. }
                if usage.input_tokens == Some(10) && usage.output_tokens == Some(2)
        ));
        // Without usage the frame yields nothing (and never falls back to `Raw`).
        let bare = r#"{"event":"step_update","step_update":{"step_index":4,"state":"DONE","step_type":"agent_response","text":"The whole answer"}}"#;
        assert!(parse_stdout_line("agy", bare).is_empty());
    }

    #[test]
    fn parses_agy_stream_json_with_duration_seconds_and_non_double_counted_usage() {
        let lines = [
            r#"{"event":"init","conversation_id":"conv-123","init":{"model":"gemini-2.5-pro","cwd":"/tmp"}}"#,
            r#"{"event":"step_update","step_update":{"conversation_id":"conv-123","step_index":0,"state":"DONE","step_type":"user_input"}}"#,
            r#"{"event":"step_update","step_update":{"conversation_id":"conv-123","step_index":1,"state":"ACTIVE","step_type":"thinking","thinking_delta":"Checking files..."}}"#,
            r#"{"event":"step_update","step_update":{"conversation_id":"conv-123","step_index":2,"state":"ACTIVE","step_type":"tool","tool_name":"run_command","tool_info":{"name":"run_command","parameters":{"CommandLine":"cargo test"}}}}"#,
            r#"{"event":"step_update","step_update":{"conversation_id":"conv-123","step_index":2,"state":"DONE","step_type":"tool","tool_name":"run_command","duration_seconds":0.7699,"tool_info":{"name":"run_command","output":"ok"}}}"#,
            r#"{"event":"step_update","step_update":{"conversation_id":"conv-123","step_index":3,"state":"ERROR","step_type":"tool","tool_name":"read_file","duration_seconds":0.012,"tool_info":{"name":"read_file","error":"not found"}}}"#,
            r#"{"event":"step_update","step_update":{"conversation_id":"conv-123","step_index":4,"state":"ACTIVE","step_type":"agent_response","text_delta":"Hello "}}"#,
            r#"{"event":"step_update","step_update":{"conversation_id":"conv-123","step_index":4,"state":"DONE","step_type":"agent_response","text_delta":"world","usage":{"input_tokens":1000,"output_tokens":200,"cache_read_tokens":500,"total_tokens":1200}}}"#,
            r#"{"event":"step_update","step_update":{"conversation_id":"conv-123","step_index":5,"state":"DONE","step_type":"agent_response","usage":{"input_tokens":400,"output_tokens":100,"cache_read_tokens":300,"total_tokens":500}}}"#,
            r#"{"event":"result","result":{"conversation_id":"conv-123","status":"SUCCESS","response":"Hello world","duration_seconds":72.0126,"usage":{"input_tokens":1400,"output_tokens":300,"cache_read_tokens":800,"total_tokens":1700}}}"#,
        ];

        let mut events = Vec::new();
        for l in &lines {
            events.extend(parse_stdout_line("agy", l));
        }

        assert!(matches!(
            &events[0],
            TurnStreamEvent::Init { runner, session_id, model }
                if runner == "agy"
                && session_id.as_deref() == Some("conv-123")
                && model.as_deref() == Some("gemini-2.5-pro")
        ));
        assert!(events.iter().any(|e| matches!(
            e,
            TurnStreamEvent::Thinking { text, delta: true } if text == "Checking files..."
        )));
        assert!(events.iter().any(|e| matches!(
            e,
            TurnStreamEvent::ToolCall { name, call_id, .. }
                if name == "run_command" && call_id.as_deref() == Some("step_2")
        )));
        assert!(events.iter().any(|e| matches!(
            e,
            TurnStreamEvent::ToolResult { name, call_id, output, is_error, duration_ms, .. }
                if name.as_deref() == Some("run_command")
                && call_id.as_deref() == Some("step_2")
                && output.as_deref() == Some("ok")
                && !*is_error
                && *duration_ms == Some(770)
        )));
        assert!(events.iter().any(|e| matches!(
            e,
            TurnStreamEvent::ToolResult { name, is_error, output, duration_ms, .. }
                if name.as_deref() == Some("read_file")
                && *is_error
                && output.as_deref() == Some("not found")
                && *duration_ms == Some(12)
        )));
        assert!(events.iter().any(|e| matches!(
            e,
            TurnStreamEvent::Result { status, text, duration_ms, is_error }
                if status.as_deref() == Some("SUCCESS")
                && text.as_deref() == Some("Hello world")
                && *duration_ms == Some(72013)
                && !*is_error
        )));

        // Final `result.usage` must NOT double-count with step_update usage.
        let usage = extract_usage_from_events(&events);
        assert_eq!(
            usage,
            TurnUsage {
                input_tokens: Some(1400),
                output_tokens: Some(300),
                cached_tokens: Some(800),
                total_tokens: Some(1700),
            }
        );

        // If `result` is missing (e.g. turn timed out), summed step_update usages are preserved.
        let partial_usage =
            extract_usage_from_lines("agy", lines[..lines.len() - 1].iter().copied());
        assert_eq!(
            partial_usage,
            TurnUsage {
                input_tokens: Some(1400),
                output_tokens: Some(300),
                cached_tokens: Some(800),
                total_tokens: Some(1700),
            }
        );
    }

    #[test]
    fn parses_codex_json_events_and_computes_total_tokens() {
        let lines = [
            r#"{"type":"thread.started","thread_id":"thr_abc"}"#,
            r#"{"type":"turn.started"}"#,
            r#"{"type":"item.completed","item":{"id":"item_r","type":"reasoning","summary":[{"text":"Plan step 1"},{"text":"Plan step 2"}]}}"#,
            r#"{"type":"item.started","item":{"id":"item_1","type":"command_execution","command":"cargo test","aggregated_output":"","exit_code":null,"status":"in_progress"}}"#,
            r#"{"type":"item.completed","item":{"id":"item_1","type":"command_execution","command":"cargo test","aggregated_output":"passed","exit_code":0,"status":"completed"}}"#,
            r#"{"type":"item.completed","item":{"id":"item_2","type":"command_execution","command":"false","aggregated_output":"boom","exit_code":1,"status":"completed"}}"#,
            r#"{"type":"item.completed","item":{"id":"item_3","type":"agent_message","text":"All done."}}"#,
            r#"{"type":"turn.completed","usage":{"input_tokens":2000,"cached_input_tokens":1500,"output_tokens":350}}"#,
            r#"{"type":"turn.failed","error":{"message":"rate limit"}}"#,
        ];

        let mut events = Vec::new();
        for l in &lines {
            events.extend(parse_stdout_line("codex", l));
        }

        assert!(matches!(
            &events[0],
            TurnStreamEvent::Init { runner, session_id, .. }
                if runner == "codex" && session_id.as_deref() == Some("thr_abc")
        ));
        assert!(events.iter().any(|e| matches!(
            e,
            TurnStreamEvent::Thinking { text, .. } if text == "Plan step 1\nPlan step 2"
        )));
        assert!(events.iter().any(|e| matches!(
            e,
            TurnStreamEvent::ToolCall { name, call_id, summary, .. }
                if name == "command_execution"
                && call_id.as_deref() == Some("item_1")
                && summary.as_deref() == Some("cargo test")
        )));
        assert!(events.iter().any(|e| matches!(
            e,
            TurnStreamEvent::ToolResult { call_id, exit_code, is_error, .. }
                if call_id.as_deref() == Some("item_1") && *exit_code == Some(0) && !*is_error
        )));
        assert!(events.iter().any(|e| matches!(
            e,
            TurnStreamEvent::ToolResult { call_id, exit_code, is_error, .. }
                if call_id.as_deref() == Some("item_2") && *exit_code == Some(1) && *is_error
        )));
        assert!(events.iter().any(|e| matches!(
            e,
            TurnStreamEvent::Text { text, delta } if text == "All done." && !*delta
        )));
        assert!(events.iter().any(|e| matches!(
            e,
            TurnStreamEvent::Result { status, text, is_error, .. }
                if status.as_deref() == Some("failed")
                && text.as_deref() == Some("rate limit")
                && *is_error
        )));

        let usage = extract_usage_from_events(&events);
        assert_eq!(
            usage,
            TurnUsage {
                input_tokens: Some(2000),
                output_tokens: Some(350),
                cached_tokens: Some(1500),
                total_tokens: Some(2350),
            }
        );
    }

    #[test]
    fn parses_claude_stream_json_and_plain_text_fallback() {
        let lines = [
            r#"{"type":"system","subtype":"init","session_id":"cl_1","model":"claude-sonnet-4"}"#,
            r#"{"type":"assistant","message":{"content":[{"type":"thinking","thinking":"Let me check"},{"type":"text","text":"Working..."},{"type":"tool_use","id":"tu_1","name":"Bash","input":{"cmd":"ls"}}],"usage":{"input_tokens":500,"output_tokens":80,"cache_read_input_tokens":200}}}"#,
            r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"tu_1","content":"file.rs","is_error":false}]}}"#,
            r#"{"type":"result","subtype":"success","result":"Finished","duration_ms":3210,"is_error":false,"usage":{"input_tokens":500,"output_tokens":80,"cache_read_input_tokens":200,"total_tokens":580}}"#,
            "plain text line from claude",
        ];

        let mut events = Vec::new();
        for l in &lines {
            events.extend(parse_stdout_line("claude", l));
        }

        assert!(events.iter().any(|e| matches!(
            e,
            TurnStreamEvent::Init { runner, session_id, model }
                if runner == "claude"
                && session_id.as_deref() == Some("cl_1")
                && model.as_deref() == Some("claude-sonnet-4")
        )));
        assert!(events.iter().any(|e| matches!(
            e,
            TurnStreamEvent::Thinking { text, .. } if text == "Let me check"
        )));
        assert!(events.iter().any(|e| matches!(
            e,
            TurnStreamEvent::Text { text, delta } if text == "Working..." && !*delta
        )));
        assert!(events.iter().any(|e| matches!(
            e,
            TurnStreamEvent::ToolCall { name, call_id, summary, .. }
                if name == "Bash"
                && call_id.as_deref() == Some("tu_1")
                && summary.as_deref() == Some("ls")
        )));
        assert!(events.iter().any(|e| matches!(
            e,
            TurnStreamEvent::ToolResult { call_id, output, is_error, .. }
                if call_id.as_deref() == Some("tu_1")
                && output.as_deref() == Some("file.rs")
                && !*is_error
        )));
        assert!(events.iter().any(|e| matches!(
            e,
            TurnStreamEvent::Raw { text } if text == "plain text line from claude"
        )));

        // Final result.usage must not double-count with assistant message.usage.
        let usage = extract_usage_from_events(&events);
        assert_eq!(
            usage,
            TurnUsage {
                input_tokens: Some(500),
                output_tokens: Some(80),
                cached_tokens: Some(200),
                total_tokens: Some(580),
            }
        );
    }

    #[test]
    fn claude_control_frames_are_ignored() {
        let ignored = [
            r#"{"type":"system","subtype":"hook_started","hook_name":"SessionStart","session_id":"s"}"#,
            r#"{"type":"system","subtype":"hook_response","hook_name":"SessionStart","output":"ok"}"#,
            r#"{"type":"system","subtype":"status","status":"compacting"}"#,
            r#"{"type":"system","subtype":"task_started","task_id":"t1"}"#,
            r#"{"type":"system","subtype":"task_progress","task_id":"t1"}"#,
            r#"{"type":"system","subtype":"task_notification","task_id":"t1"}"#,
            r#"{"type":"system"}"#,
            r#"{"type":"rate_limit_event","rate_limit_info":{"status":"allowed","resetsAt":1}}"#,
            r#"{"type":"user","message":{"role":"user","content":[{"type":"text","text":"hi"}]}}"#,
            r#"{"type":"user","message":{"role":"user","content":"plain"}}"#,
        ];
        for line in ignored {
            assert_eq!(parse_stdout_line("claude", line), Vec::new(), "{line}");
        }

        assert_eq!(
            parse_stdout_line(
                "claude",
                r#"{"type":"system","subtype":"init","session_id":"s1","model":"m"}"#
            ),
            vec![TurnStreamEvent::Init {
                runner: "claude".to_string(),
                session_id: Some("s1".to_string()),
                model: Some("m".to_string()),
            }]
        );
        for raw in [
            "plain text reply",
            r#"{"no_type":1}"#,
            r#"{"type":"brand_new_frame"}"#,
        ] {
            assert_eq!(
                parse_stdout_line("claude", raw),
                vec![TurnStreamEvent::Raw {
                    text: raw.to_string()
                }],
                "{raw}"
            );
        }
    }

    /// One Claude `stream-json` `assistant` frame carrying a single content block.
    fn claude_frame(id: Option<&str>, block: &str, usage: &str) -> String {
        let id = id.map(|id| format!(r#""id":"{id}","#)).unwrap_or_default();
        format!(r#"{{"type":"assistant","message":{{{id}"content":[{block}],"usage":{usage}}}}}"#)
    }

    fn tokens(input: i64, output: i64, cached: Option<i64>, total: i64) -> TurnUsage {
        TurnUsage {
            input_tokens: Some(input),
            output_tokens: Some(output),
            cached_tokens: cached,
            total_tokens: Some(total),
        }
    }

    const THINKING: &str = r#"{"type":"thinking","thinking":"plan"}"#;
    const TEXT: &str = r#"{"type":"text","text":"Working."}"#;
    const TOOL_RESULT: &str = r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"tu_1","content":"ok"}]}}"#;

    fn tool_use(n: u32) -> String {
        format!(r#"{{"type":"tool_use","id":"tu_{n}","name":"Bash","input":{{"command":"ls"}}}}"#)
    }

    /// The interrupted multi-message turn shared by the stream and transcript tests:
    /// `msg_1` ×3 (1200/300/800), a tool result, then `msg_2` ×2 with output growing 50 → 100,
    /// then a non-consecutive `msg_1` repeat. No `result` frame.
    fn interrupted_multi_message_lines() -> Vec<String> {
        let u1 = r#"{"input_tokens":1200,"output_tokens":300,"cache_read_input_tokens":800}"#;
        vec![
            r#"{"type":"system","subtype":"init","session_id":"cl_1","model":"claude-x"}"#
                .to_string(),
            claude_frame(Some("msg_1"), THINKING, u1),
            claude_frame(Some("msg_1"), TEXT, u1),
            claude_frame(Some("msg_1"), &tool_use(1), u1),
            TOOL_RESULT.to_string(),
            claude_frame(
                Some("msg_2"),
                THINKING,
                r#"{"input_tokens":400,"output_tokens":50,"cache_read_input_tokens":1500}"#,
            ),
            claude_frame(
                Some("msg_2"),
                TEXT,
                r#"{"input_tokens":400,"output_tokens":100,"cache_read_input_tokens":1500}"#,
            ),
            claude_frame(Some("msg_1"), &tool_use(2), u1),
        ]
    }

    #[test]
    fn claude_interrupted_turn_dedups_repeated_message_usage() {
        // thinking, text and three `tool_use` blocks of one API message, then the turn is
        // interrupted before `result`. Summing frames would give 6000/1500/4000/7500.
        let u = r#"{"input_tokens":1200,"output_tokens":300,"cache_read_input_tokens":800}"#;
        let lines = [
            claude_frame(Some("msg_1"), THINKING, u),
            claude_frame(Some("msg_1"), TEXT, u),
            claude_frame(Some("msg_1"), &tool_use(1), u),
            claude_frame(Some("msg_1"), &tool_use(2), u),
            claude_frame(Some("msg_1"), &tool_use(3), u),
        ];
        assert_eq!(
            extract_usage_from_lines("claude", lines.iter().map(String::as_str)),
            tokens(1200, 300, Some(800), 1500)
        );
    }

    #[test]
    fn claude_interrupted_multi_message_turn_sums_distinct_ids() {
        let lines = interrupted_multi_message_lines();
        assert_eq!(
            extract_usage_from_lines("claude", lines.iter().map(String::as_str)),
            tokens(1600, 400, Some(2300), 2000)
        );
    }

    #[test]
    fn claude_completed_turn_still_uses_result_usage() {
        let mut lines = interrupted_multi_message_lines();
        lines.push(
            r#"{"type":"result","subtype":"success","is_error":false,"result":"Done.","usage":{"input_tokens":5000,"output_tokens":700,"cache_read_input_tokens":2000}}"#
                .to_string(),
        );
        assert_eq!(
            extract_usage_from_lines("claude", lines.iter().map(String::as_str)),
            tokens(5000, 700, Some(2000), 5700)
        );
    }

    #[test]
    fn claude_assistant_frames_without_message_id_are_summed() {
        // Documented edge case: with no `message.id` there is nothing to deduplicate on, so
        // id-less frames (including a blank id) are summed as separate increments.
        let u = r#"{"input_tokens":100,"output_tokens":10}"#;
        let blank_id = format!(
            r#"{{"type":"assistant","message":{{"id":"  ","content":[{TEXT}],"usage":{u}}}}}"#
        );
        let lines = [claude_frame(None, THINKING, u), blank_id];
        assert_eq!(
            extract_usage_from_lines("claude", lines.iter().map(String::as_str)),
            tokens(200, 20, None, 220)
        );
    }

    #[test]
    fn usage_events_carry_message_id_only_for_claude_assistant_frames() {
        let u = r#"{"input_tokens":1,"output_tokens":2}"#;
        let usage_ids = |runner: &str, line: &str| -> Vec<(bool, Option<String>)> {
            parse_stdout_line(runner, line)
                .into_iter()
                .filter_map(|e| match e {
                    TurnStreamEvent::Usage {
                        final_total,
                        message_id,
                        ..
                    } => Some((final_total, message_id)),
                    _ => None,
                })
                .collect()
        };
        assert_eq!(
            usage_ids("claude", &claude_frame(Some(" msg_1 "), TEXT, u)),
            vec![(false, Some("msg_1".to_string()))]
        );
        assert_eq!(
            usage_ids("claude", &claude_frame(Some(""), TEXT, u)),
            vec![(false, None)]
        );
        // Top-level `usage` fallback still picks up `message.id`.
        assert_eq!(
            usage_ids(
                "claude",
                &format!(
                    r#"{{"type":"assistant","message":{{"id":"msg_9","content":[{TEXT}]}},"usage":{u}}}"#
                )
            ),
            vec![(false, Some("msg_9".to_string()))]
        );
        assert_eq!(
            usage_ids(
                "claude",
                &format!(r#"{{"type":"result","subtype":"success","id":"msg_1","usage":{u}}}"#)
            ),
            vec![(true, None)]
        );
        assert_eq!(
            usage_ids(
                "codex",
                &format!(r#"{{"type":"turn.completed","id":"msg_1","usage":{u}}}"#)
            ),
            vec![(false, None)]
        );
        assert_eq!(
            usage_ids(
                "agy",
                &format!(
                    r#"{{"event":"step_update","step_update":{{"step_index":4,"state":"DONE","step_type":"agent_response","usage":{u}}}}}"#
                )
            ),
            vec![(false, None)]
        );
        assert_eq!(
            usage_ids(
                "agy",
                &format!(r#"{{"event":"result","result":{{"status":"SUCCESS","usage":{u}}}}}"#)
            ),
            vec![(true, None)]
        );
        assert_eq!(
            usage_ids(
                "sh:pi",
                r#"{"ab_event":"usage","input_tokens":1,"output_tokens":2,"message_id":"msg_1"}"#
            ),
            vec![(false, None)]
        );
    }

    #[test]
    fn usage_accumulator_dedups_keyed_and_sums_unkeyed_increments() {
        let ev = |input: i64, output: Option<i64>, id: Option<&str>, final_total: bool| {
            TurnStreamEvent::Usage {
                usage: TurnUsage {
                    input_tokens: Some(input),
                    output_tokens: output,
                    ..Default::default()
                },
                final_total,
                message_id: id.map(str::to_string),
            }
        };
        let mut acc = UsageAccumulator::new();
        acc.ingest_event(&ev(10, Some(1), Some("a"), false));
        acc.ingest_event(&ev(7, Some(2), None, false));
        // A later frame for `a` with a missing field and a smaller input keeps the maxima.
        acc.ingest_event(&ev(5, None, Some("a"), false));
        acc.ingest_event(&ev(10, Some(4), Some("a"), false));
        acc.ingest_event(&ev(3, Some(3), Some("b"), false));
        acc.ingest_event(&ev(7, Some(2), None, false));
        // Whitespace-only ids are treated as absent and summed.
        acc.ingest_event(&ev(1, Some(1), Some(" "), false));
        let partial = acc.finish();
        assert_eq!(
            partial,
            TurnUsage {
                // a: 10, b: 3, unkeyed: 7 + 7 + 1.
                input_tokens: Some(28),
                // a: 4, b: 3, unkeyed: 2 + 2 + 1.
                output_tokens: Some(12),
                // No event carried cached tokens: still absent, never `Some(0)`.
                cached_tokens: None,
                // No event carried a total: backfilled from input + output.
                total_tokens: Some(40),
            }
        );

        acc.ingest_event(&ev(900, Some(100), None, true));
        assert_eq!(
            acc.finish(),
            TurnUsage {
                input_tokens: Some(900),
                output_tokens: Some(100),
                cached_tokens: None,
                total_tokens: Some(1000),
            }
        );
        // Increments after the final total are still overridden by it.
        acc.ingest_event(&ev(50, Some(50), Some("c"), false));
        assert_eq!(acc.finish().input_tokens, Some(900));
    }

    #[test]
    fn usage_message_id_serde_is_additive() {
        let without = TurnStreamEvent::Usage {
            usage: tokens(1, 2, None, 3),
            final_total: false,
            message_id: None,
        };
        let json = serde_json::to_value(&without).unwrap();
        assert!(!json.to_string().contains("message_id"), "{json}");
        // JSON written before the field existed still deserializes.
        assert_eq!(
            serde_json::from_value::<TurnStreamEvent>(json).unwrap(),
            without
        );

        let with = TurnStreamEvent::Usage {
            usage: tokens(1, 2, None, 3),
            final_total: false,
            message_id: Some("msg_1".to_string()),
        };
        let json = serde_json::to_value(&with).unwrap();
        assert_eq!(json["message_id"], "msg_1");
        assert_eq!(
            serde_json::from_value::<TurnStreamEvent>(json).unwrap(),
            with
        );
    }

    #[test]
    fn extract_usage_from_transcript_dedups_interrupted_claude_messages() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("interrupted.jsonl");
        let mut content = interrupted_multi_message_lines().join("\n");
        content.push('\n');
        fs::write(&path, content).unwrap();
        assert_eq!(
            extract_usage_from_transcript(&path, "claude").unwrap(),
            tokens(1600, 400, Some(2300), 2000)
        );
    }

    #[test]
    fn claude_stream_json_realistic_turn_usage_not_double_counted() {
        // `claude -p --output-format stream-json --verbose` emits one `assistant` frame per
        // content block, each repeating the message's cumulative `usage`.
        let usage = r#"{"input_tokens":1200,"output_tokens":300,"cache_read_input_tokens":800}"#;
        let lines = [
            r#"{"type":"system","subtype":"hook_started","hook_name":"SessionStart"}"#.to_string(),
            r#"{"type":"system","subtype":"init","session_id":"cl_9","model":"claude-x","tools":["Bash"]}"#.to_string(),
            r#"{"type":"system","subtype":"hook_response","hook_name":"SessionStart","output":""}"#.to_string(),
            format!(
                r#"{{"type":"assistant","message":{{"id":"msg_1","content":[{{"type":"thinking","thinking":"plan"}}],"usage":{usage}}}}}"#
            ),
            format!(
                r#"{{"type":"assistant","message":{{"id":"msg_1","content":[{{"type":"tool_use","id":"tu_1","name":"Bash","input":{{"command":"cargo test"}}}}],"usage":{usage}}}}}"#
            ),
            r#"{"type":"rate_limit_event","rate_limit_info":{"status":"allowed"}}"#.to_string(),
            r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"tu_1","content":[{"type":"text","text":"ok"}]}]}}"#.to_string(),
            format!(
                r#"{{"type":"assistant","message":{{"id":"msg_2","content":[{{"type":"text","text":"Done."}}],"usage":{usage}}}}}"#
            ),
            format!(
                r#"{{"type":"result","subtype":"success","is_error":false,"duration_ms":42,"result":"Done.","session_id":"cl_9","usage":{usage}}}"#
            ),
        ];
        let events: Vec<TurnStreamEvent> = lines
            .iter()
            .flat_map(|l| parse_stdout_line("claude", l))
            .collect();
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, TurnStreamEvent::Raw { .. })),
            "{events:?}"
        );
        let kinds: Vec<&str> = events
            .iter()
            .filter_map(|e| match e {
                TurnStreamEvent::Init { .. } => Some("init"),
                TurnStreamEvent::Thinking { .. } => Some("thinking"),
                TurnStreamEvent::ToolCall { .. } => Some("tool_call"),
                TurnStreamEvent::ToolResult { .. } => Some("tool_result"),
                TurnStreamEvent::Text { .. } => Some("text"),
                TurnStreamEvent::Result { .. } => Some("result"),
                _ => None,
            })
            .collect();
        assert_eq!(
            kinds,
            [
                "init",
                "thinking",
                "tool_call",
                "tool_result",
                "text",
                "result"
            ]
        );
        assert!(events.iter().any(|e| matches!(
            e,
            TurnStreamEvent::ToolCall { summary, .. } if summary.as_deref() == Some("cargo test")
        )));
        let expected = TurnUsage {
            input_tokens: Some(1200),
            output_tokens: Some(300),
            cached_tokens: Some(800),
            total_tokens: Some(1500),
        };
        assert_eq!(
            extract_usage_from_lines("claude", lines.iter().map(String::as_str)),
            expected
        );

        // `--output-format json` override: a single `result` object.
        let json_line = format!(
            r#"{{"type":"result","subtype":"success","is_error":false,"result":"Done.","usage":{usage}}}"#
        );
        let events = parse_stdout_line("claude", &json_line);
        assert!(matches!(
            events.as_slice(),
            [
                TurnStreamEvent::Usage {
                    final_total: true,
                    ..
                },
                TurnStreamEvent::Result {
                    is_error: false,
                    ..
                }
            ]
        ));
        assert_eq!(
            extract_usage_from_lines("claude", [json_line.as_str()]),
            expected
        );
    }

    #[test]
    fn offset_reader_preserves_section_state_at_every_line_boundary() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("v2.log");

        let content = concat!(
            "# Autobuild Turn Transcript\n",
            "format: v2\n",
            "turn_id: trn_boundary\n",
            "actor: coder:test\n",
            "runner: sh:echo\n",
            "started: 2026-01-01T00:00:00Z\n",
            "=== STREAM ===\n",
            "out| hello world\n",
            "err| warning msg\n",
            "=== FOOTER ===\n",
            "exit_code: 0 timed_out=false duration_ms=10\n",
            "ended: 2026-01-01T00:00:01Z\n",
        );

        // Write line-by-line, polling after EVERY single line boundary to ensure zero
        // header or footer metadata ever leaks as Raw.
        let mut collected = Vec::new();
        let mut offset = 0u64;
        fs::write(&path, "").unwrap();

        for line in content.split_inclusive('\n') {
            let mut f = OpenOptions::new().append(true).open(&path).unwrap();
            f.write_all(line.as_bytes()).unwrap();
            f.flush().unwrap();

            let (ev, next) = read_transcript_events_from_offset(&path, "sh:echo", offset).unwrap();
            collected.extend(ev);
            assert_eq!(next, offset + line.len() as u64);
            offset = next;
        }

        assert_eq!(
            collected,
            vec![
                TurnStreamEvent::Raw {
                    text: "hello world".to_string()
                },
                TurnStreamEvent::Stderr {
                    text: "warning msg".to_string()
                },
            ]
        );
    }

    #[test]
    fn offset_reader_resumes_inside_legacy_stderr_without_misclassifying_as_stdout() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("legacy.log");

        let part1 = concat!(
            "# Autobuild Turn Transcript\n",
            "turn_id: trn_leg\n",
            "actor: lead:test\n",
            "runner: agy\n",
            "exit_code: 0 timed_out=false duration_ms=5\n",
            "\n",
            "=== STDOUT ===\n",
            "{\"event\":\"init\",\"conversation_id\":\"c1\"}\n",
            "\n",
            "=== STDERR ===\n",
            "first stderr line\n",
        );
        let part2 = "{\"event\":\"result\",\"result\":{\"status\":\"SUCCESS\",\"usage\":{\"input_tokens\":999,\"output_tokens\":999,\"total_tokens\":1998}}}\n";

        fs::write(&path, part1).unwrap();
        let (ev1, off1) = read_transcript_events_from_offset(&path, "agy", 0).unwrap();
        assert_eq!(off1, part1.len() as u64);
        assert_eq!(ev1.len(), 2);
        assert!(matches!(&ev1[0], TurnStreamEvent::Init { .. }));
        assert_eq!(
            ev1[1],
            TurnStreamEvent::Stderr {
                text: "first stderr line".to_string()
            }
        );

        // Append JSON-looking line inside legacy STDERR and resume from nonzero offset.
        let mut f = OpenOptions::new().append(true).open(&path).unwrap();
        f.write_all(part2.as_bytes()).unwrap();
        f.flush().unwrap();

        let (ev2, off2) = read_transcript_events_from_offset(&path, "agy", off1).unwrap();
        assert_eq!(off2, (part1.len() + part2.len()) as u64);
        // Must be emitted as Stderr, NEVER parsed as stdout Usage or Result.
        assert_eq!(
            ev2,
            vec![TurnStreamEvent::Stderr {
                text: part2.trim_end_matches('\n').to_string()
            }]
        );
        assert!(
            extract_usage_from_transcript(&path, "agy")
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn offset_reader_handles_interleaved_partial_chunks_utf8_and_sentinel_spoofing() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("interleaved.log");

        // Multi-byte UTF-8 character '✓' = [0xE2, 0x9C, 0x93] split across two out+ / out| records
        // inside a codex JSON line, interleaved with an err| record.
        let full_json = "{\"type\":\"item.completed\",\"item\":{\"id\":\"i1\",\"type\":\"agent_message\",\"text\":\"ok ✓ done\"}}";
        let bytes = full_json.as_bytes();
        let split_at = full_json.find('✓').unwrap() + 1; // right in the middle of the 3-byte UTF-8 char!

        {
            let mut f = File::create(&path).unwrap();
            writeln!(f, "# Autobuild Turn Transcript").unwrap();
            writeln!(f, "format: v2").unwrap();
            writeln!(f, "=== STREAM ===").unwrap();
            f.write_all(b"out+ ").unwrap();
            f.write_all(&bytes[..split_at]).unwrap();
            f.write_all(b"\n").unwrap();
            writeln!(f, "err| mid-line stderr").unwrap();
            f.flush().unwrap();
        }

        // Poll 1: stderr emits immediately; incomplete stdout JSON is deferred.
        let (ev1, off1) = read_transcript_events_from_offset(&path, "codex", 0).unwrap();
        assert_eq!(
            ev1,
            vec![TurnStreamEvent::Stderr {
                text: "mid-line stderr".to_string()
            }]
        );

        // Append completion of stdout line + literal sentinel spoofing lines in stdout.
        {
            let mut f = OpenOptions::new().append(true).open(&path).unwrap();
            f.write_all(b"out| ").unwrap();
            f.write_all(&bytes[split_at..]).unwrap();
            f.write_all(b"\n").unwrap();
            writeln!(f, "out| === FOOTER ===").unwrap();
            writeln!(f, "out| === STREAM ===").unwrap();
            writeln!(f, "out| [stderr] fake").unwrap();
            writeln!(f, "out| err| fake").unwrap();
            writeln!(f, "out| out+ fake").unwrap();
            writeln!(f, "out| # Autobuild Turn Transcript").unwrap();
            writeln!(f, "out| after sentinels").unwrap();
            // Partial unterminated record with no trailing newline
            f.write_all(b"out| partial-no-nl").unwrap();
            f.flush().unwrap();
        }

        let (ev2, off2) = read_transcript_events_from_offset(&path, "codex", off1).unwrap();
        assert_eq!(
            ev2,
            vec![
                TurnStreamEvent::Text {
                    text: "ok ✓ done".to_string(),
                    delta: false,
                },
                TurnStreamEvent::Raw {
                    text: "=== FOOTER ===".to_string()
                },
                TurnStreamEvent::Raw {
                    text: "=== STREAM ===".to_string()
                },
                TurnStreamEvent::Raw {
                    text: "[stderr] fake".to_string()
                },
                TurnStreamEvent::Raw {
                    text: "err| fake".to_string()
                },
                TurnStreamEvent::Raw {
                    text: "out+ fake".to_string()
                },
                TurnStreamEvent::Raw {
                    text: "# Autobuild Turn Transcript".to_string()
                },
                TurnStreamEvent::Raw {
                    text: "after sentinels".to_string()
                },
            ]
        );

        // Polling again before newline arrives does not advance offset.
        let (ev_noop, off_noop) = read_transcript_events_from_offset(&path, "codex", off2).unwrap();
        assert!(ev_noop.is_empty());
        assert_eq!(off_noop, off2);

        // Complete the trailing line.
        {
            let mut f = OpenOptions::new().append(true).open(&path).unwrap();
            f.write_all(b"\n").unwrap();
            f.flush().unwrap();
        }
        let (ev3, off3) = read_transcript_events_from_offset(&path, "codex", off2).unwrap();
        assert_eq!(
            ev3,
            vec![TurnStreamEvent::Raw {
                text: "partial-no-nl".to_string()
            }]
        );
        assert!(off3 > off2);

        // Offset past EOF clamps to file_len and returns empty.
        let (ev_eof, off_eof) =
            read_transcript_events_from_offset(&path, "codex", off3 + 999).unwrap();
        assert!(ev_eof.is_empty());
        assert_eq!(off_eof, off3);
    }

    #[test]
    fn offset_reader_handles_raw_jsonl_and_unaligned_mid_line_offset() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("raw.jsonl");
        let line1 = "{\"type\":\"thread.started\",\"thread_id\":\"t1\"}\n";
        let line2 = "{\"type\":\"item.completed\",\"item\":{\"id\":\"m1\",\"type\":\"agent_message\",\"text\":\"hi\"}}\n";
        fs::write(&path, format!("{line1}{line2}")).unwrap();

        // Start from offset 0 on headerless raw JSONL.
        let (all, end) = read_transcript_events_from_offset(&path, "codex", 0).unwrap();
        assert_eq!(end, (line1.len() + line2.len()) as u64);
        assert_eq!(all.len(), 2);

        // Start from an unaligned offset inside line 2.
        let mid_line2 = (line1.len() + 10) as u64;
        let (ev, end2) = read_transcript_events_from_offset(&path, "codex", mid_line2).unwrap();
        assert_eq!(end2, end);
        assert_eq!(
            ev,
            vec![TurnStreamEvent::Text {
                text: "hi".to_string(),
                delta: false
            }]
        );
    }

    #[test]
    fn extract_usage_handles_legacy_v1_eof_record_without_trailing_newline() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("legacy_eof_codex.log");

        let content = concat!(
            "# Autobuild Turn Transcript\n",
            "turn_id: trn_leg_eof\n",
            "actor: coder:demo\n",
            "runner: codex\n",
            "exit_code: 0 timed_out=false duration_ms=15\n",
            "\n",
            "=== STDOUT ===\n",
            r#"{"type":"turn.completed","usage":{"input_tokens":100,"output_tokens":20}}"#,
        );
        fs::write(&path, content).unwrap();

        let usage = extract_usage_from_transcript(&path, "codex").unwrap();
        assert_eq!(
            usage,
            TurnUsage {
                input_tokens: Some(100),
                output_tokens: Some(20),
                cached_tokens: None,
                total_tokens: Some(120),
            }
        );

        // Live offset API must still defer the non-newline-terminated trailing record.
        let (live_events, next_off) =
            read_transcript_events_from_offset(&path, "codex", 0).unwrap();
        assert!(live_events.is_empty());
        let expected_before_last = content.rfind('\n').unwrap() as u64 + 1;
        assert_eq!(next_off, expected_before_last);

        // Once the trailing newline arrives, the live offset API emits it.
        {
            let mut f = OpenOptions::new().append(true).open(&path).unwrap();
            f.write_all(b"\n").unwrap();
            f.flush().unwrap();
        }
        let (completed_events, final_off) =
            read_transcript_events_from_offset(&path, "codex", next_off).unwrap();
        assert_eq!(final_off, (content.len() + 1) as u64);
        assert!(completed_events.iter().any(|e| matches!(
            e,
            TurnStreamEvent::Usage { usage, final_total: false, .. }
                if usage.input_tokens == Some(100) && usage.output_tokens == Some(20)
        )));
    }

    #[test]
    fn extract_usage_prefers_authoritative_eof_result_in_legacy_v1_and_raw_jsonl() {
        let dir = TempDir::new().unwrap();

        // Legacy v1 transcript: intermediate step usage + authoritative final result at EOF without newline.
        let legacy_path = dir.path().join("legacy_eof_result.log");
        let legacy_content = concat!(
            "# Autobuild Turn Transcript\n",
            "turn_id: trn_leg_res\n",
            "actor: coder:demo\n",
            "runner: agy\n",
            "exit_code: 0 timed_out=false duration_ms=42\n",
            "\n",
            "=== STDOUT ===\n",
            r#"{"event":"step_update","step_update":{"step_index":1,"state":"DONE","step_type":"agent_response","usage":{"input_tokens":100,"output_tokens":20,"cache_read_tokens":10,"total_tokens":120}}}"#,
            "\n",
            r#"{"event":"result","result":{"status":"SUCCESS","usage":{"input_tokens":250,"output_tokens":60,"cache_read_tokens":80,"total_tokens":310}}}"#,
        );
        fs::write(&legacy_path, legacy_content).unwrap();

        assert_eq!(
            extract_usage_from_transcript(&legacy_path, "agy").unwrap(),
            TurnUsage {
                input_tokens: Some(250),
                output_tokens: Some(60),
                cached_tokens: Some(80),
                total_tokens: Some(310),
            }
        );

        // Multi-line raw JSONL: intermediate assistant usage + final result at EOF without newline.
        let raw_multi_path = dir.path().join("raw_multi_eof.jsonl");
        let raw_multi_content = concat!(
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"step"}],"usage":{"input_tokens":100,"output_tokens":25}}}"#,
            "\n",
            r#"{"type":"result","subtype":"success","usage":{"input_tokens":300,"output_tokens":75,"cache_read_input_tokens":50,"total_tokens":375}}"#,
        );
        fs::write(&raw_multi_path, raw_multi_content).unwrap();

        assert_eq!(
            extract_usage_from_transcript(&raw_multi_path, "claude").unwrap(),
            TurnUsage {
                input_tokens: Some(300),
                output_tokens: Some(75),
                cached_tokens: Some(50),
                total_tokens: Some(375),
            }
        );

        // Single-line headerless raw JSONL with no trailing newline.
        let raw_single_path = dir.path().join("raw_single_eof.jsonl");
        let raw_single_content =
            r#"{"type":"turn.completed","usage":{"input_tokens":100,"output_tokens":20}}"#;
        fs::write(&raw_single_path, raw_single_content).unwrap();

        assert_eq!(
            extract_usage_from_transcript(&raw_single_path, "codex").unwrap(),
            TurnUsage {
                input_tokens: Some(100),
                output_tokens: Some(20),
                cached_tokens: None,
                total_tokens: Some(120),
            }
        );

        // Live offset API still defers the single unterminated raw JSONL line.
        let (raw_live, raw_off) =
            read_transcript_events_from_offset(&raw_single_path, "codex", 0).unwrap();
        assert!(raw_live.is_empty());
        assert_eq!(raw_off, 0);
    }

    #[test]
    fn extract_usage_ignores_malformed_eof_json_and_incomplete_v2_framing() {
        let dir = TempDir::new().unwrap();

        // 1. Malformed/partial JSON at EOF with no prior valid usage -> all None, no panic.
        let malformed_only = dir.path().join("legacy_malformed_only.log");
        fs::write(
            &malformed_only,
            concat!(
                "# Autobuild Turn Transcript\n",
                "turn_id: trn_bad1\n",
                "runner: codex\n",
                "=== STDOUT ===\n",
                r#"{"type":"turn.completed","usage":{"input_tokens":100"#,
            ),
        )
        .unwrap();
        assert_eq!(
            extract_usage_from_transcript(&malformed_only, "codex").unwrap(),
            TurnUsage::default()
        );

        // 2. Malformed/partial JSON at EOF after valid prior usage -> prior usage preserved intact.
        let malformed_after_valid = dir.path().join("legacy_malformed_tail.log");
        fs::write(
            &malformed_after_valid,
            concat!(
                "# Autobuild Turn Transcript\n",
                "turn_id: trn_bad2\n",
                "runner: agy\n",
                "=== STDOUT ===\n",
                r#"{"event":"step_update","step_update":{"step_index":1,"state":"DONE","step_type":"agent_response","usage":{"input_tokens":100,"output_tokens":20,"total_tokens":120}}}"#,
                "\n",
                r#"{"event":"result","result":{"status":"SUCCESS","usage":{"input_tokens":999"#,
            ),
        )
        .unwrap();
        assert_eq!(
            extract_usage_from_transcript(&malformed_after_valid, "agy").unwrap(),
            TurnUsage {
                input_tokens: Some(100),
                output_tokens: Some(20),
                cached_tokens: None,
                total_tokens: Some(120),
            }
        );

        // 3. Incomplete v2 framed record (missing trailing newline) is NOT parsed.
        let v2_no_nl = dir.path().join("v2_truncated_record.log");
        fs::write(
            &v2_no_nl,
            concat!(
                "# Autobuild Turn Transcript\n",
                "format: v2\n",
                "=== STREAM ===\n",
                r#"out| {"type":"turn.completed","usage":{"input_tokens":100,"output_tokens":20}}"#,
            ),
        )
        .unwrap();
        assert_eq!(
            extract_usage_from_transcript(&v2_no_nl, "codex").unwrap(),
            TurnUsage::default()
        );

        // 4. Incomplete v2 open partial chunk (`out+ ` without closing `out| `) is NOT flushed.
        let v2_open_chunk = dir.path().join("v2_open_chunk.log");
        fs::write(
            &v2_open_chunk,
            concat!(
                "# Autobuild Turn Transcript\n",
                "format: v2\n",
                "=== STREAM ===\n",
                "out+ {\"type\":\"turn.completed\",\"usage\":{\"input_tokens\":100,\"output_tokens\":20}}\n",
            ),
        )
        .unwrap();
        assert_eq!(
            extract_usage_from_transcript(&v2_open_chunk, "codex").unwrap(),
            TurnUsage::default()
        );
    }

    fn v2_transcript(records: &str) -> String {
        format!(
            "{TRANSCRIPT_HEADER_PREFIX}\n{TRANSCRIPT_FORMAT_V2}\nturn_id: trn_header_x\nactor: lead:x\nrunner: sh:x\nstarted: now\n{STREAM_MARKER}\n{records}{FOOTER_MARKER}\nexit_code: 7 timed_out=false duration_ms=1\nended: now\n"
        )
    }

    fn tail_of(contents: &str, max: usize) -> String {
        let dir = tempfile::TempDir::new().unwrap();
        let p = dir.path().join("t.log");
        std::fs::write(&p, contents).unwrap();
        transcript_failure_tail(&p, max)
    }

    #[test]
    fn failure_tail_strips_framing_and_keeps_interleaved_order() {
        let t = v2_transcript(
            "out| hello\nerr| Resets in 33m\nout+ part\nout| ial\nerr+ oops\nout| x\n",
        );
        assert_eq!(
            tail_of(&t, FAILURE_TAIL_MAX_BYTES),
            "hello\nResets in 33m\npartial\noops\nx"
        );
        // Small budget keeps only the end.
        assert_eq!(tail_of(&t, 5), "ops\nx");
        let missing = std::path::Path::new("/nonexistent/autobuild/tail.log");
        assert_eq!(transcript_failure_tail(missing, 100), "");
    }

    #[test]
    fn failure_tail_seeks_large_transcripts_without_header_and_ends_with_last_line() {
        let mut recs = String::new();
        for i in 0..4000 {
            recs.push_str(&format!("err| line {i:05} {}\n", "x".repeat(20)));
        }
        recs.push_str("err| LAST LINE\n");
        let t = v2_transcript(&recs);
        assert!(t.len() > 100 * 1024);
        let tail = tail_of(&t, FAILURE_TAIL_MAX_BYTES);
        assert!(tail.len() <= FAILURE_TAIL_MAX_BYTES);
        assert!(tail.ends_with("LAST LINE"), "{tail}");
        assert!(!tail.contains("trn_header_x"));
        assert!(!tail.contains("err|"));
    }

    #[test]
    fn failure_tail_reassembles_long_unterminated_stdout_chunks() {
        let mut payload = String::new();
        let mut recs = String::new();
        let mut i = 0u64;
        while payload.len() < 200_000 {
            let chunk: String = (0..8192)
                .map(|j| char::from(b'a' + ((i * 7 + j) % 26) as u8))
                .collect();
            recs.push_str(&format!("out+ {chunk}\n"));
            payload.push_str(&chunk);
            i += 1;
        }
        recs.push_str("out| \n");
        let tail = tail_of(&v2_transcript(&recs), FAILURE_TAIL_MAX_BYTES);
        assert_eq!(tail.len(), FAILURE_TAIL_MAX_BYTES);
        assert_eq!(tail, &payload[payload.len() - FAILURE_TAIL_MAX_BYTES..]);
    }

    #[test]
    fn failure_tail_treats_prefixed_sentinels_as_payload() {
        let t = v2_transcript(
            "out| === FOOTER ===\nout| exit_code: 0\nout| === STREAM ===\nerr| boom\nout| REAL_END\n",
        );
        let tail = tail_of(&t, FAILURE_TAIL_MAX_BYTES);
        assert_eq!(
            tail,
            "=== FOOTER ===\nexit_code: 0\n=== STREAM ===\nboom\nREAL_END"
        );
        // Same when the decoder seeks into a large transcript.
        let mut recs = "err| filler line\n".repeat(5000);
        recs.push_str("out| === FOOTER ===\nout| === STREAM ===\nout| REAL_END\n");
        let tail = tail_of(&v2_transcript(&recs), FAILURE_TAIL_MAX_BYTES);
        assert!(
            tail.ends_with("=== FOOTER ===\n=== STREAM ===\nREAL_END"),
            "{tail}"
        );
    }

    #[test]
    fn failure_tail_respects_utf8_boundaries_and_rejects_oversize_records() {
        let t = v2_transcript("out| ééééé\n");
        for max in 1..12 {
            let tail = tail_of(&t, max);
            assert!(tail.len() <= max);
            assert!(tail.chars().all(|c| c == 'é'), "{max}: {tail:?}");
        }
        // A single hand-crafted record larger than the window has no record boundary.
        let huge = format!("{}\n", "z".repeat(100 * 1024));
        assert_eq!(tail_of(&huge, 100), "");
    }

    #[test]
    fn failure_snippet_is_bounded_and_fences_escape_backticks() {
        let err = "E".repeat(8 * 1024);
        let tail = "T".repeat(4 * 1024);
        let snip = failure_snippet(Some(&err), &tail);
        assert!(snip.len() <= FAILURE_TAIL_MAX_BYTES);
        assert!(snip.starts_with(&"E".repeat(1024)));
        assert!(snip.ends_with('T'));
        assert_eq!(failure_snippet(None, "abc\n"), "abc");
        assert_eq!(failure_snippet(Some("spawn failed"), ""), "spawn failed");
        assert_eq!(fenced_block("x"), "```\nx\n```");
        assert_eq!(fenced_block("a ```` b"), "`````\na ```` b\n`````");
    }
}
