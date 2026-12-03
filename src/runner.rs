use std::collections::VecDeque;
use std::fs::{self, File};
use std::io::{ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};

use crate::board::{
    Board, Build, Message, SpecialistJob, TurnUsage, build_channel_id, now_rfc3339,
    turn_transcript_rel_path,
};
use crate::config::{Config, ResolvedRoleRunner, artifacts_dir};
use crate::skills;
use crate::stream::{
    FOOTER_MARKER, MAX_LINE_PARSE_BYTES, STDERR_CHUNK_PREFIX, STDERR_LINE_PREFIX,
    STDOUT_CHUNK_PREFIX, STDOUT_LINE_PREFIX, STREAM_MARKER, TRANSCRIPT_FORMAT_V2,
    TRANSCRIPT_HEADER_PREFIX, UsageAccumulator,
};

const IO_CHUNK_SIZE: usize = 8192;
const ROLLING_TAIL_MAX_BYTES: usize = 8192;
const POLL_SLICE: Duration = Duration::from_millis(25);

#[derive(Debug, Clone)]
pub struct TurnRequest {
    pub turn_id: String,
    pub actor: String,
    pub role: String,
    pub build_slug: Option<String>,
    pub workdir: PathBuf,
    pub repo_root: PathBuf,
    pub prompt: String,
    pub runner: ResolvedRoleRunner,
    pub timeout_seconds: u64,
}

#[derive(Debug, Clone)]
pub struct TurnOutput {
    pub exit_code: i32,
    pub timed_out: bool,
    pub duration_ms: i64,
    pub transcript_rel_path: String,
    pub tail_excerpt: String,
    pub usage: TurnUsage,
}

pub fn prepend_self_to_path() -> String {
    let existing = std::env::var("PATH").unwrap_or_default();
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        let dir_str = dir.display().to_string();
        if existing.is_empty() {
            return dir_str;
        }
        return format!("{dir_str}:{existing}");
    }
    existing
}

#[derive(Debug, Default)]
struct RollingTail {
    buf: VecDeque<u8>,
}

impl RollingTail {
    fn push(&mut self, data: &[u8]) {
        if data.len() >= ROLLING_TAIL_MAX_BYTES {
            self.buf.clear();
            self.buf
                .extend(&data[data.len() - ROLLING_TAIL_MAX_BYTES..]);
            return;
        }
        let total = self.buf.len() + data.len();
        if total > ROLLING_TAIL_MAX_BYTES {
            self.buf.drain(..(total - ROLLING_TAIL_MAX_BYTES));
        }
        self.buf.extend(data);
    }

    fn into_lossy_string(self) -> String {
        let bytes: Vec<u8> = self.buf.into_iter().collect();
        String::from_utf8_lossy(&bytes).into_owned()
    }
}

fn frame_chunk(
    data: &[u8],
    line_prefix: &[u8],
    chunk_prefix: &[u8],
    had_open_partial: &mut bool,
    out: &mut Vec<u8>,
) {
    out.clear();
    let mut rest = data;
    while !rest.is_empty() {
        if let Some(nl) = rest.iter().position(|&b| b == b'\n') {
            out.extend_from_slice(line_prefix);
            out.extend_from_slice(&rest[..nl]);
            out.push(b'\n');
            *had_open_partial = false;
            rest = &rest[nl + 1..];
        } else {
            out.extend_from_slice(chunk_prefix);
            out.extend_from_slice(rest);
            out.push(b'\n');
            *had_open_partial = true;
            break;
        }
    }
}

fn feed_usage_chunk(
    runner: &str,
    data: &[u8],
    pending_line: &mut Vec<u8>,
    overflowed: &mut bool,
    acc: &mut UsageAccumulator,
) {
    let mut rest = data;
    while !rest.is_empty() {
        if let Some(nl) = rest.iter().position(|&b| b == b'\n') {
            append_bounded_line(pending_line, overflowed, &rest[..nl]);
            if !*overflowed && !pending_line.is_empty() {
                let s = String::from_utf8_lossy(pending_line);
                acc.ingest_stdout_line(runner, &s);
            }
            pending_line.clear();
            if pending_line.capacity() > 64 * 1024 {
                pending_line.shrink_to(8192);
            }
            *overflowed = false;
            rest = &rest[nl + 1..];
        } else {
            append_bounded_line(pending_line, overflowed, rest);
            break;
        }
    }
}

fn append_bounded_line(buf: &mut Vec<u8>, overflowed: &mut bool, src: &[u8]) {
    if *overflowed {
        return;
    }
    if buf.len().saturating_add(src.len()) > MAX_LINE_PARSE_BYTES {
        *overflowed = true;
        buf.clear();
    } else {
        buf.extend_from_slice(src);
    }
}

fn record_io_error(io_error: &Mutex<Option<String>>, io_failed: &AtomicBool, msg: String) {
    let mut guard = io_error.lock().unwrap_or_else(|e| e.into_inner());
    if guard.is_none() {
        *guard = Some(msg);
    }
    io_failed.store(true, Ordering::Release);
}

fn build_transcript_header(req: &TurnRequest) -> String {
    let mut header = format!(
        "{TRANSCRIPT_HEADER_PREFIX}\n{TRANSCRIPT_FORMAT_V2}\nturn_id: {}\nactor: {}\nrunner: {}\n",
        req.turn_id, req.actor, req.runner.runner
    );
    if let Some(model) = &req.runner.model {
        header.push_str(&format!("model: {model}\n"));
    }
    header.push_str(&format!("started: {}\n{STREAM_MARKER}\n", now_rfc3339()));
    header
}

/// Runs a single non-interactive agent turn using the configured local CLI adapter.
pub fn run_headless_turn(req: &TurnRequest) -> Result<TurnOutput> {
    // Validate runner command and monotonic deadline BEFORE creating any transcript file.
    let mut cmd = build_headless_command(&req.runner, &req.prompt)?;
    let started = Instant::now();
    let deadline = started
        .checked_add(Duration::from_secs(req.timeout_seconds))
        .with_context(|| {
            format!(
                "turn timeout_seconds out of range for monotonic clock: {}",
                req.timeout_seconds
            )
        })?;

    cmd.current_dir(&req.workdir)
        .env("AB_ACTOR", &req.actor)
        .env("AB_ROLE", &req.role)
        .env("AB_REPO_ROOT", &req.repo_root)
        .env("AB_TURN_ID", &req.turn_id)
        .env("PATH", prepend_self_to_path())
        .stdin(headless_stdin(&req.runner.runner))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    if let Some(slug) = &req.build_slug {
        cmd.env("AB_BUILD", slug);
    }

    let rel_log = turn_transcript_rel_path(&req.turn_id);
    let full_log = artifacts_dir(&req.repo_root).join(&rel_log);
    if let Some(parent) = full_log.parent() {
        fs::create_dir_all(parent)?;
    }
    let log_file = File::create(&full_log)
        .with_context(|| format!("failed to create transcript {}", full_log.display()))?;

    run_headless_turn_with_writer(req, cmd, started, deadline, rel_log, log_file)
}

fn run_headless_turn_with_writer<W: Write + Send + 'static>(
    req: &TurnRequest,
    mut cmd: Command,
    started: Instant,
    deadline: Instant,
    rel_log: String,
    mut writer: W,
) -> Result<TurnOutput> {
    // Write and flush the v2 metadata header atomically BEFORE spawning the child process.
    let header = build_transcript_header(req);
    writer
        .write_all(header.as_bytes())
        .context("failed to write transcript header")?;
    writer
        .flush()
        .context("failed to flush transcript header")?;

    let sink = Arc::new(Mutex::new(writer));

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(spawn_err) => {
            let err_footer = format!(
                "{FOOTER_MARKER}\nspawn_error: {spawn_err}\nexit_code: -1 timed_out=false duration_ms=0\nended: {}\n",
                now_rfc3339()
            );
            if let Ok(mut w) = sink.lock() {
                let _ = w.write_all(err_footer.as_bytes());
                let _ = w.flush();
            }
            return Err(spawn_err).with_context(|| {
                format!(
                    "failed to spawn runner `{}` for actor `{}`",
                    req.runner.runner, req.actor
                )
            });
        }
    };

    let stop_flag = Arc::new(AtomicBool::new(false));
    let io_failed = Arc::new(AtomicBool::new(false));
    let io_error: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));

    // Spawn stdout & stderr chunk-streaming reader threads BEFORE writing stdin so large
    // prompts/outputs never deadlock on pipes.
    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();
    let stdin_pipe = child.stdin.take();

    let out_sink = Arc::clone(&sink);
    let out_io_failed = Arc::clone(&io_failed);
    let out_io_error = Arc::clone(&io_error);
    let runner_name = req.runner.runner.clone();
    let out_handle = thread::spawn(move || -> (RollingTail, UsageAccumulator) {
        let mut tail = RollingTail::default();
        let mut usage_acc = UsageAccumulator::new();
        let Some(mut pipe) = stdout_pipe else {
            return (tail, usage_acc);
        };
        let mut chunk = [0u8; IO_CHUNK_SIZE];
        let mut framed = Vec::with_capacity(IO_CHUNK_SIZE + 64);
        let mut had_open_partial = false;
        let mut pending_line = Vec::new();
        let mut line_overflowed = false;

        loop {
            match pipe.read(&mut chunk) {
                Ok(0) => {
                    if had_open_partial && !out_io_failed.load(Ordering::Acquire) {
                        let write_res = (|| -> std::io::Result<()> {
                            let mut w = out_sink.lock().unwrap_or_else(|e| e.into_inner());
                            w.write_all(STDOUT_LINE_PREFIX.as_bytes())?;
                            w.write_all(b"\n")?;
                            w.flush()
                        })();
                        if let Err(e) = write_res {
                            record_io_error(
                                &out_io_error,
                                &out_io_failed,
                                format!("failed to finalize stdout transcript line: {e}"),
                            );
                        }
                    }
                    if !line_overflowed && !pending_line.is_empty() {
                        let s = String::from_utf8_lossy(&pending_line);
                        usage_acc.ingest_stdout_line(&runner_name, &s);
                    }
                    break;
                }
                Ok(n) => {
                    let data = &chunk[..n];
                    tail.push(data);
                    feed_usage_chunk(
                        &runner_name,
                        data,
                        &mut pending_line,
                        &mut line_overflowed,
                        &mut usage_acc,
                    );
                    if !out_io_failed.load(Ordering::Acquire) {
                        frame_chunk(
                            data,
                            STDOUT_LINE_PREFIX.as_bytes(),
                            STDOUT_CHUNK_PREFIX.as_bytes(),
                            &mut had_open_partial,
                            &mut framed,
                        );
                        let write_res = (|| -> std::io::Result<()> {
                            let mut w = out_sink.lock().unwrap_or_else(|e| e.into_inner());
                            w.write_all(&framed)?;
                            w.flush()
                        })();
                        if let Err(e) = write_res {
                            record_io_error(
                                &out_io_error,
                                &out_io_failed,
                                format!("failed to write stdout transcript chunk: {e}"),
                            );
                            // Keep draining the pipe while shutting down so the child never
                            // deadlocks on a full stdout pipe.
                        }
                    }
                }
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) => {
                    record_io_error(
                        &out_io_error,
                        &out_io_failed,
                        format!("failed to read runner stdout: {e}"),
                    );
                    break;
                }
            }
        }
        (tail, usage_acc)
    });

    let err_sink = Arc::clone(&sink);
    let err_io_failed = Arc::clone(&io_failed);
    let err_io_error = Arc::clone(&io_error);
    let err_handle = thread::spawn(move || -> RollingTail {
        let mut tail = RollingTail::default();
        let Some(mut pipe) = stderr_pipe else {
            return tail;
        };
        let mut chunk = [0u8; IO_CHUNK_SIZE];
        let mut framed = Vec::with_capacity(IO_CHUNK_SIZE + 64);
        let mut had_open_partial = false;

        loop {
            match pipe.read(&mut chunk) {
                Ok(0) => {
                    if had_open_partial && !err_io_failed.load(Ordering::Acquire) {
                        let write_res = (|| -> std::io::Result<()> {
                            let mut w = err_sink.lock().unwrap_or_else(|e| e.into_inner());
                            w.write_all(STDERR_LINE_PREFIX.as_bytes())?;
                            w.write_all(b"\n")?;
                            w.flush()
                        })();
                        if let Err(e) = write_res {
                            record_io_error(
                                &err_io_error,
                                &err_io_failed,
                                format!("failed to finalize stderr transcript line: {e}"),
                            );
                        }
                    }
                    break;
                }
                Ok(n) => {
                    let data = &chunk[..n];
                    tail.push(data);
                    if !err_io_failed.load(Ordering::Acquire) {
                        frame_chunk(
                            data,
                            STDERR_LINE_PREFIX.as_bytes(),
                            STDERR_CHUNK_PREFIX.as_bytes(),
                            &mut had_open_partial,
                            &mut framed,
                        );
                        let write_res = (|| -> std::io::Result<()> {
                            let mut w = err_sink.lock().unwrap_or_else(|e| e.into_inner());
                            w.write_all(&framed)?;
                            w.flush()
                        })();
                        if let Err(e) = write_res {
                            record_io_error(
                                &err_io_error,
                                &err_io_failed,
                                format!("failed to write stderr transcript chunk: {e}"),
                            );
                        }
                    }
                }
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) => {
                    record_io_error(
                        &err_io_error,
                        &err_io_failed,
                        format!("failed to read runner stderr: {e}"),
                    );
                    break;
                }
            }
        }
        tail
    });

    // Deliver prompt concurrently on a dedicated thread so a child that never reads a large
    // prompt still hits the hard deadline instead of blocking before supervision starts.
    let stdin_handle = stdin_pipe.map(|mut stdin| {
        let prompt_bytes = req.prompt.as_bytes().to_vec();
        let stop = Arc::clone(&stop_flag);
        thread::spawn(move || -> std::result::Result<(), String> {
            let mut offset = 0usize;
            while offset < prompt_bytes.len() {
                if stop.load(Ordering::Acquire) {
                    return Ok(());
                }
                let end = (offset + IO_CHUNK_SIZE).min(prompt_bytes.len());
                match stdin.write(&prompt_bytes[offset..end]) {
                    Ok(0) => break,
                    Ok(n) => offset += n,
                    Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                    Err(e) if e.kind() == ErrorKind::BrokenPipe => return Ok(()),
                    Err(e) => {
                        if stop.load(Ordering::Acquire) {
                            return Ok(());
                        }
                        return Err(format!("failed to write prompt to runner stdin: {e}"));
                    }
                }
            }
            if !stop.load(Ordering::Acquire) {
                match stdin.flush() {
                    Ok(()) => {}
                    Err(e) if e.kind() == ErrorKind::BrokenPipe => {}
                    Err(e) if !stop.load(Ordering::Acquire) => {
                        return Err(format!("failed to flush runner stdin: {e}"));
                    }
                    Err(_) => {}
                }
            }
            Ok(())
        })
    });

    // Hard deadline and I/O-failure supervision loop.
    let mut timed_out = false;
    let mut wait_err: Option<anyhow::Error> = None;
    let mut exit_status = None;

    loop {
        if io_failed.load(Ordering::Acquire) {
            stop_flag.store(true, Ordering::Release);
            let _ = child.kill();
            let _ = child.wait();
            break;
        }
        match child.try_wait() {
            Ok(Some(st)) => {
                exit_status = Some(st);
                break;
            }
            Ok(None) => {
                let now = Instant::now();
                if now >= deadline {
                    timed_out = true;
                    stop_flag.store(true, Ordering::Release);
                    let _ = child.kill();
                    match child.wait() {
                        Ok(st) => exit_status = Some(st),
                        Err(e) => wait_err = Some(e.into()),
                    }
                    break;
                }
                let remaining = deadline.saturating_duration_since(now);
                thread::sleep(remaining.min(POLL_SLICE));
            }
            Err(e) => {
                stop_flag.store(true, Ordering::Release);
                let _ = child.kill();
                let _ = child.wait();
                wait_err = Some(e.into());
                break;
            }
        }
    }

    stop_flag.store(true, Ordering::Release);

    let (stdout_tail, stdout_usage) = out_handle
        .join()
        .map_err(|_| anyhow!("stdout reader thread panicked"))?;
    let stderr_tail = err_handle
        .join()
        .map_err(|_| anyhow!("stderr reader thread panicked"))?;
    let stdin_res = match stdin_handle {
        Some(h) => h
            .join()
            .map_err(|_| anyhow!("stdin writer thread panicked"))?,
        None => Ok(()),
    };

    if let Some(msg) = io_error.lock().unwrap_or_else(|e| e.into_inner()).take() {
        return Err(anyhow!(msg));
    }
    if let Some(err) = wait_err {
        return Err(err);
    }
    if let Err(msg) = stdin_res
        && !timed_out
    {
        return Err(anyhow!(msg));
    }

    let duration_ms = started.elapsed().as_millis() as i64;
    let exit_code = if timed_out {
        124
    } else {
        exit_status.and_then(|s| s.code()).unwrap_or(-1)
    };

    // Write and flush the atomic completion footer.
    let footer = format!(
        "{FOOTER_MARKER}\nexit_code: {exit_code} timed_out={timed_out} duration_ms={duration_ms}\nended: {}\n",
        now_rfc3339()
    );
    {
        let mut w = sink.lock().unwrap_or_else(|e| e.into_inner());
        w.write_all(footer.as_bytes())
            .context("failed to write transcript footer")?;
        w.flush().context("failed to flush transcript footer")?;
    }

    let stdout_str = stdout_tail.into_lossy_string();
    let stderr_str = stderr_tail.into_lossy_string();
    let combined = if stdout_str.trim().is_empty() {
        stderr_str.trim().to_string()
    } else {
        stdout_str.trim().to_string()
    };
    let tail_excerpt = truncate_tail(&combined, 600);
    let usage = stdout_usage.finish();

    Ok(TurnOutput {
        exit_code,
        timed_out,
        duration_ms,
        transcript_rel_path: rel_log,
        tail_excerpt,
        usage,
    })
}

fn headless_stdin(adapter: &str) -> Stdio {
    if adapter == "agy" {
        Stdio::null()
    } else {
        Stdio::piped()
    }
}

fn build_headless_command(runner: &ResolvedRoleRunner, prompt: &str) -> Result<Command> {
    if let Some(shell_cmd) = runner.runner.strip_prefix("sh:") {
        let mut c = Command::new("sh");
        c.arg("-lc").arg(shell_cmd);
        return Ok(c);
    }
    if let Some(exec_path) = runner.runner.strip_prefix("cmd:") {
        let mut c = Command::new(exec_path);
        c.args(&runner.args);
        return Ok(c);
    }

    match runner.runner.as_str() {
        "claude" => {
            let mut c = Command::new("claude");
            c.arg("-p").arg("--dangerously-skip-permissions");
            if let Some(model) = &runner.model {
                c.arg("--model").arg(model);
            }
            c.args(&runner.args);
            Ok(c)
        }
        "codex" => {
            let mut c = Command::new("codex");
            c.arg("exec")
                .arg("--dangerously-bypass-approvals-and-sandbox")
                .arg("--json");
            if let Some(model) = &runner.model {
                c.arg("-m").arg(model);
            }
            c.args(&runner.args).arg("-");
            Ok(c)
        }
        "agy" => {
            let mut c = Command::new("agy");
            c.arg("--dangerously-skip-permissions")
                .arg("--output-format")
                .arg("stream-json");
            if let Some(model) = &runner.model {
                c.arg("--model").arg(model);
            }
            c.args(&runner.args).arg(format!("-p={prompt}"));
            Ok(c)
        }
        other => bail!(
            "unknown runner `{other}` (expected `claude`, `codex`, `agy`, `sh:<cmd>`, or `cmd:<path>`)"
        ),
    }
}

/// Launches an interactive native coding CLI in the `director` role.
pub fn launch_interactive_director(
    repo_root: &Path,
    config: &Config,
    board: &mut Board,
) -> Result<i32> {
    let runner = config.resolve_role("director");
    let skill = skills::load_skill(repo_root, "director")?;
    let builds = board.list_builds(false)?;
    let pending_wakes = board.list_pending_wakes(Some("director"))?;

    let mut summary_lines = Vec::new();
    for b in &builds {
        summary_lines.push(format!(
            "- `{}` [status={}, stage={}, verify={}, turns={}/{}] — {}",
            b.slug, b.status, b.stage, b.verify_status, b.turns_used, b.turns_budget, b.summary
        ));
    }
    let builds_block = if summary_lines.is_empty() {
        "(no active builds)".to_string()
    } else {
        summary_lines.join("\n")
    };

    let initial_prompt = format!(
        "{skill}\n\n---\n\n## Live Session Context\n- Repository: `{}`\n- Base branch: `{}`\n- Active builds:\n{builds_block}\n- Pending wakes for director: {}\n\nGreet the user concisely, summarize any pending `#merges` or `#escalations` (check `ab inbox`), and ask what they want to direct next.",
        repo_root.display(),
        config.base_branch,
        pending_wakes.len()
    );

    let _ = board.acquire_lease("director:interactive", "user-session", 86400);

    let mut cmd = match runner.runner.as_str() {
        "claude" => {
            let mut c = Command::new("claude");
            if let Some(model) = &runner.model {
                c.arg("--model").arg(model);
            }
            c.args(&runner.args).arg(&initial_prompt);
            c
        }
        "codex" => {
            let mut c = Command::new("codex");
            if let Some(model) = &runner.model {
                c.arg("-m").arg(model);
            }
            c.args(&runner.args).arg(&initial_prompt);
            c
        }
        "agy" => {
            let mut c = Command::new("agy");
            if let Some(model) = &runner.model {
                c.arg("--model").arg(model);
            }
            c.args(&runner.args).arg("-i").arg(&initial_prompt);
            c
        }
        other => {
            let _ = board.release_lease("director:interactive", Some("user-session"));
            bail!(
                "unsupported interactive director runner `{other}` (expected `claude`, `codex`, or `agy`)"
            );
        }
    };

    let status = cmd
        .current_dir(repo_root)
        .env("AB_ACTOR", "director")
        .env("AB_ROLE", "director")
        .env("AB_REPO_ROOT", repo_root)
        .env("PATH", prepend_self_to_path())
        .status()
        .with_context(|| format!("failed to launch interactive director `{}`", runner.runner));

    let _ = board.release_lease("director:interactive", Some("user-session"));
    Ok(status?.code().unwrap_or(0))
}

fn format_cross_channel_section(messages: &[Message]) -> String {
    if messages.is_empty() {
        return String::new();
    }
    let body = messages
        .iter()
        .map(|m| {
            let thread = m
                .thread_id
                .map(|t| format!(" (thread #{t})"))
                .unwrap_or_default();
            format!(
                "[#{}] #{}{} `{}` ({}):\n{}",
                m.id, m.channel_id, thread, m.author, m.created_at, m.body
            )
        })
        .collect::<Vec<_>>()
        .join("\n\n---\n\n");
    format!("\n\n## Cross-Channel Mentions / Directives\n{body}")
}

pub fn compose_lead_prompt(
    repo_root: &Path,
    build: &Build,
    pinned_summary: Option<&str>,
    unread_messages: &[Message],
    cross_channel_messages: &[Message],
    jobs: &[SpecialistJob],
) -> Result<String> {
    let skill = skills::load_skill(repo_root, "lead")?;
    let ch = build_channel_id(&build.slug);

    let pinned_block =
        pinned_summary.unwrap_or("(none yet — use `ab msg pin-summary` after major milestones)");

    let jobs_block = if jobs.is_empty() {
        "(no specialist jobs yet)".to_string()
    } else {
        jobs.iter()
            .rev()
            .take(10)
            .map(|j| {
                format!(
                    "- {} role=`{}` status=`{}` exit={:?}",
                    j.id, j.role, j.status, j.exit_code
                )
            })
            .collect::<Vec<_>>()
            .join("\n")
    };

    let msgs_block = if unread_messages.is_empty() {
        "(no new messages)".to_string()
    } else {
        unread_messages
            .iter()
            .map(|m| {
                let thread = m
                    .thread_id
                    .map(|t| format!(" (thread #{t})"))
                    .unwrap_or_default();
                format!(
                    "[#{}]{} `{}` ({}):\n{}",
                    m.id, thread, m.author, m.created_at, m.body
                )
            })
            .collect::<Vec<_>>()
            .join("\n\n---\n\n")
    };

    let cross_channel_section = format_cross_channel_section(cross_channel_messages);

    Ok(format!(
        r#"{skill}

---

## Current Build State
- Build slug: `{slug}` (id: `{id}`)
- Ticket: `{ticket}`
- Channel: `#{ch}`
- Target branch: `{target}` | Build branch: `{branch}`
- Worktree: `{worktree}`
- Status: `{status}` | Stage: `{stage}`
- Summary: {summary}
- HEAD: `{head}` | Verify: `{vstatus}` (sha: `{vsha}`, receipt: `{vrec}`)
- Turns used: {used}/{budget}

## Pinned Rolling Summary
{pinned_block}

## Recent Specialist Jobs
{jobs_block}

## New / Unread Messages in `#{ch}`
{msgs_block}{cross_channel_section}

---

Take the appropriate next action(s) using `ab` CLI commands (`ab build update`, `ab spawn`, `ab msg post`, `ab msg pin-summary`, `ab timer set`), then exit cleanly.
"#,
        slug = build.slug,
        id = build.id,
        ticket = build.ticket_id.as_deref().unwrap_or("none"),
        target = build.target_branch,
        branch = build.branch,
        worktree = build.worktree_path,
        status = build.status,
        stage = build.stage,
        summary = build.summary,
        head = build.head_sha.as_deref().unwrap_or("unknown"),
        vstatus = build.verify_status,
        vsha = build.verify_sha.as_deref().unwrap_or("none"),
        vrec = build.verify_receipt_id.as_deref().unwrap_or("none"),
        used = build.turns_used,
        budget = build.turns_budget,
    ))
}

pub fn compose_specialist_prompt(
    repo_root: &Path,
    build: &Build,
    job: &SpecialistJob,
    pinned_summary: Option<&str>,
    recent_messages: &[Message],
) -> Result<String> {
    let skill = skills::load_skill(repo_root, &job.role)?;
    let ch = build_channel_id(&build.slug);
    let thread_hint = job
        .thread_id
        .map(|t| format!(" --thread {t}"))
        .unwrap_or_default();

    let context_msgs = if recent_messages.is_empty() {
        "(none)".to_string()
    } else {
        recent_messages
            .iter()
            .map(|m| format!("[#{}] `{}`: {}", m.id, m.author, m.body))
            .collect::<Vec<_>>()
            .join("\n\n")
    };

    Ok(format!(
        r#"{skill}

---

## Build Context
- Build slug: `{slug}`
- Channel: `#{ch}` (post your report with `ab msg post {ch}{thread_hint} "..."`)
- Target branch: `{target}` | Build branch: `{branch}`
- Worktree: `{worktree}`
- Verify status: `{vstatus}` (receipt: `{vrec}`)

## Pinned Summary
{pinned}

## Recent Build Messages
{context_msgs}

## Your Assignment (from Build Lead)
{assignment}
"#,
        slug = build.slug,
        target = build.target_branch,
        branch = build.branch,
        worktree = build.worktree_path,
        vstatus = build.verify_status,
        vrec = build.verify_receipt_id.as_deref().unwrap_or("none"),
        pinned = pinned_summary.unwrap_or("(none)"),
        assignment = job.prompt,
    ))
}

pub fn compose_reactive_director_prompt(
    repo_root: &Path,
    builds: &[Build],
    unread_blocks: &[(String, Vec<Message>)],
    cross_channel_messages: &[Message],
) -> Result<String> {
    let skill = skills::load_skill(repo_root, "director")?;
    let builds_block = if builds.is_empty() {
        "(no active builds)".to_string()
    } else {
        builds
            .iter()
            .map(|b| {
                format!(
                    "- `{}` [status={}, stage={}, verify={}, turns={}/{}] — {}",
                    b.slug,
                    b.status,
                    b.stage,
                    b.verify_status,
                    b.turns_used,
                    b.turns_budget,
                    b.summary
                )
            })
            .collect::<Vec<_>>()
            .join("\n")
    };

    let mut msgs = String::new();
    for (ch, list) in unread_blocks {
        msgs.push_str(&format!("### #{ch}\n"));
        for m in list {
            msgs.push_str(&format!("[#{}] `{}`: {}\n\n", m.id, m.author, m.body));
        }
    }
    if msgs.is_empty() {
        msgs = "(no unread messages)".to_string();
    }

    let cross_channel_section = format_cross_channel_section(cross_channel_messages);
    let msgs_rendered = if cross_channel_section.is_empty() {
        msgs.as_str()
    } else {
        msgs.trim_end_matches('\n')
    };

    Ok(format!(
        "{skill}\n\n---\n\n## Active Builds\n{builds_block}\n\n## Unread Messages\n{msgs_rendered}{cross_channel_section}\n\n---\n\nRespond to pending requests using `ab` CLI commands (`ab build start`, `ab build abort`, `ab merge approve`, `ab msg post`, `ab build budget`, `ab timer set`), then exit cleanly.\n"
    ))
}

fn truncate_tail(s: &str, max_chars: usize) -> String {
    let count = s.chars().count();
    if count <= max_chars {
        return s.to_string();
    }
    let skip = count - max_chars;
    let tail: String = s.chars().skip(skip).collect();
    format!("...{tail}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_command(runner: &ResolvedRoleRunner, prompt: &str, program: &str, args: &[&str]) {
        let command = build_headless_command(runner, prompt).unwrap();
        assert_eq!(command.get_program(), program);
        assert_eq!(command.get_args().collect::<Vec<_>>(), args);
    }

    #[test]
    fn headless_argv_matrix() {
        let cases = [
            (
                None,
                vec![],
                vec!["-p", "--dangerously-skip-permissions"],
                vec![
                    "exec",
                    "--dangerously-bypass-approvals-and-sandbox",
                    "--json",
                    "-",
                ],
                vec![
                    "--dangerously-skip-permissions",
                    "--output-format",
                    "stream-json",
                ],
            ),
            (
                Some("test-model"),
                vec![],
                vec![
                    "-p",
                    "--dangerously-skip-permissions",
                    "--model",
                    "test-model",
                ],
                vec![
                    "exec",
                    "--dangerously-bypass-approvals-and-sandbox",
                    "--json",
                    "-m",
                    "test-model",
                    "-",
                ],
                vec![
                    "--dangerously-skip-permissions",
                    "--output-format",
                    "stream-json",
                    "--model",
                    "test-model",
                ],
            ),
            (
                None,
                vec!["--extra", "two words"],
                vec![
                    "-p",
                    "--dangerously-skip-permissions",
                    "--extra",
                    "two words",
                ],
                vec![
                    "exec",
                    "--dangerously-bypass-approvals-and-sandbox",
                    "--json",
                    "--extra",
                    "two words",
                    "-",
                ],
                vec![
                    "--dangerously-skip-permissions",
                    "--output-format",
                    "stream-json",
                    "--extra",
                    "two words",
                ],
            ),
            (
                Some("test-model"),
                vec!["--extra", "two words"],
                vec![
                    "-p",
                    "--dangerously-skip-permissions",
                    "--model",
                    "test-model",
                    "--extra",
                    "two words",
                ],
                vec![
                    "exec",
                    "--dangerously-bypass-approvals-and-sandbox",
                    "--json",
                    "-m",
                    "test-model",
                    "--extra",
                    "two words",
                    "-",
                ],
                vec![
                    "--dangerously-skip-permissions",
                    "--output-format",
                    "stream-json",
                    "--model",
                    "test-model",
                    "--extra",
                    "two words",
                ],
            ),
        ];
        for (model, args, claude, codex, agy) in cases {
            for prompt in [
                "hello world",
                "--apparent-option",
                "",
                "line one\n\"quoted\" 'text' λ=✓",
            ] {
                for (adapter, expected) in [("claude", &claude), ("codex", &codex), ("agy", &agy)] {
                    let runner = ResolvedRoleRunner {
                        runner: adapter.into(),
                        model: model.map(str::to_owned),
                        args: args.iter().map(|s| (*s).to_owned()).collect(),
                    };
                    let bound = format!("-p={prompt}");
                    let mut expected = expected.clone();
                    if adapter == "agy" {
                        expected.push(&bound);
                    }
                    assert_command(&runner, prompt, adapter, &expected);
                }
            }
        }
    }

    #[test]
    fn only_exact_agy_receives_eof_instead_of_piped_prompt() {
        let prompt = "--prompt\n\"quoted\" λ=✓";
        for adapter in [
            "agy",
            "claude",
            "codex",
            "sh:cat",
            "cmd:/bin/cat",
            "agy-extra",
        ] {
            // A per-command transport probe avoids changing global PATH or environment.
            let mut child = Command::new("sh")
                .args(["-c", "cat"])
                .stdin(headless_stdin(adapter))
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            assert_eq!(child.stdin.is_none(), adapter == "agy", "{adapter}");
            if let Some(mut stdin) = child.stdin.take() {
                stdin.write_all(prompt.as_bytes()).unwrap();
                stdin.flush().unwrap();
            }
            let output = child.wait_with_output().unwrap();
            assert!(output.status.success(), "{adapter}");
            let expected = if adapter == "agy" { "" } else { prompt };
            assert_eq!(output.stdout, expected.as_bytes(), "{adapter}");
        }
    }

    #[test]
    fn script_adapter_dispatch() {
        let mut runner = ResolvedRoleRunner {
            runner: "sh:cat -- -".into(),
            model: Some("ignored".into()),
            args: vec!["--configured".into(), "two words".into()],
        };
        assert_command(&runner, "prompt", "sh", &["-lc", "cat -- -"]);
        runner.runner = "cmd:/some/program".into();
        assert_command(
            &runner,
            "prompt",
            "/some/program",
            &["--configured", "two words"],
        );
    }

    #[test]
    fn run_headless_turn_rejects_overflowing_timeout_before_spawn() {
        let tmp = tempfile::TempDir::new().unwrap();
        let marker = tmp.path().join("spawned.marker");
        let req = TurnRequest {
            turn_id: "trn_overflow".into(),
            actor: "lead:test".into(),
            role: "lead".into(),
            build_slug: Some("test".into()),
            workdir: tmp.path().to_path_buf(),
            repo_root: tmp.path().to_path_buf(),
            prompt: "hello".into(),
            runner: ResolvedRoleRunner {
                runner: format!("sh:touch {}", marker.display()),
                model: None,
                args: Vec::new(),
            },
            timeout_seconds: u64::MAX,
        };

        let err = run_headless_turn(&req).unwrap_err();
        assert!(
            err.to_string().contains("timeout_seconds out of range"),
            "unexpected error: {err:#}"
        );
        assert!(
            !marker.exists(),
            "runner child must not be spawned when timeout overflows monotonic clock"
        );
        let log_path = artifacts_dir(tmp.path()).join("runs/trn_overflow.log");
        assert!(
            !log_path.exists(),
            "transcript file must not be created when timeout validation fails before spawn"
        );
    }

    struct FlagGuard(PathBuf);
    impl Drop for FlagGuard {
        fn drop(&mut self) {
            let _ = fs::write(&self.0, "release\n");
        }
    }

    fn wait_until<F: FnMut() -> bool>(timeout: Duration, mut pred: F) -> bool {
        let start = Instant::now();
        while start.elapsed() < timeout {
            if pred() {
                return true;
            }
            thread::sleep(Duration::from_millis(20));
        }
        pred()
    }

    #[test]
    fn run_headless_turn_flushes_no_newline_chunks_before_child_exit() {
        let tmp = tempfile::TempDir::new().unwrap();
        let ready = tmp.path().join("stage1.ready");
        let proceed = tmp.path().join("proceed.flag");
        let _guard = FlagGuard(proceed.clone());

        let script = format!(
            "printf 'partial-out'; printf 'partial-err' >&2; : > '{}'; while [ ! -f '{}' ]; do sleep 0.02; done; printf -- '-done\\n'; printf -- '-done\\n' >&2",
            ready.display(),
            proceed.display()
        );
        let req = TurnRequest {
            turn_id: "trn_chunk_live".into(),
            actor: "coder:test".into(),
            role: "coder".into(),
            build_slug: Some("test".into()),
            workdir: tmp.path().to_path_buf(),
            repo_root: tmp.path().to_path_buf(),
            prompt: String::new(),
            runner: ResolvedRoleRunner {
                runner: format!("sh:{script}"),
                model: Some("test-model".into()),
                args: Vec::new(),
            },
            timeout_seconds: 15,
        };

        let log_path = artifacts_dir(tmp.path()).join("runs/trn_chunk_live.log");
        let handle = thread::spawn(move || run_headless_turn(&req));

        assert!(
            wait_until(Duration::from_secs(5), || ready.exists()),
            "child never reached stage1.ready"
        );

        // Poll transcript with bounded deadline (child write != reader flush).
        assert!(
            wait_until(Duration::from_secs(5), || {
                fs::read_to_string(&log_path)
                    .map(|s| {
                        s.contains("format: v2\n")
                            && s.contains("model: test-model\n")
                            && s.contains("=== STREAM ===\n")
                            && s.contains("out+ partial-out\n")
                            && s.contains("err+ partial-err\n")
                    })
                    .unwrap_or(false)
            }),
            "expected partial no-newline chunks on disk before child release; got: {:?}",
            fs::read_to_string(&log_path)
        );

        // Offset reader must defer incomplete stdout/stderr events until newline arrives.
        let (ev_mid, off_mid) =
            crate::stream::read_transcript_events_from_offset(&log_path, "sh:test", 0).unwrap();
        assert!(
            ev_mid.is_empty(),
            "incomplete partial chunks should not emit structured events before newline: {ev_mid:?}"
        );
        assert!(off_mid > 0);

        // Release child and verify completion.
        fs::write(&proceed, "go\n").unwrap();
        let out = handle.join().unwrap().unwrap();
        assert_eq!(out.exit_code, 0);
        assert!(!out.timed_out);
        assert_eq!(out.tail_excerpt, "partial-out-done");

        let (ev_final, _) =
            crate::stream::read_transcript_events_from_offset(&log_path, "sh:test", off_mid)
                .unwrap();
        assert!(ev_final.contains(&crate::stream::TurnStreamEvent::Raw {
            text: "partial-out-done".to_string()
        }));
        assert!(ev_final.contains(&crate::stream::TurnStreamEvent::Stderr {
            text: "partial-err-done".to_string()
        }));

        let raw = fs::read_to_string(&log_path).unwrap();
        assert!(raw.contains("=== FOOTER ===\nexit_code: 0 timed_out=false"));
    }

    #[test]
    fn run_headless_turn_large_prompt_delivery_and_non_reading_timeout() {
        let tmp = tempfile::TempDir::new().unwrap();

        // 1. 256 KiB prompt delivered intact to `wc -c`.
        let prompt_256k = "a".repeat(256 * 1024);
        let req_ok = TurnRequest {
            turn_id: "trn_prompt_256k".into(),
            actor: "coder:test".into(),
            role: "coder".into(),
            build_slug: None,
            workdir: tmp.path().to_path_buf(),
            repo_root: tmp.path().to_path_buf(),
            prompt: prompt_256k.clone(),
            runner: ResolvedRoleRunner {
                runner: "sh:wc -c".into(),
                model: None,
                args: Vec::new(),
            },
            timeout_seconds: 15,
        };
        let out_ok = run_headless_turn(&req_ok).unwrap();
        assert_eq!(out_ok.exit_code, 0);
        assert_eq!(out_ok.tail_excerpt.trim(), prompt_256k.len().to_string());

        // 2. 512 KiB prompt (> pipe capacity) with child that never reads stdin still hits hard timeout.
        let prompt_512k = "b".repeat(512 * 1024);
        let req_to = TurnRequest {
            turn_id: "trn_prompt_512k_to".into(),
            actor: "coder:test".into(),
            role: "coder".into(),
            build_slug: None,
            workdir: tmp.path().to_path_buf(),
            repo_root: tmp.path().to_path_buf(),
            prompt: prompt_512k,
            runner: ResolvedRoleRunner {
                runner: "sh:exec sleep 30".into(),
                model: None,
                args: Vec::new(),
            },
            timeout_seconds: 1,
        };
        let start = Instant::now();
        let out_to = run_headless_turn(&req_to).unwrap();
        let elapsed = start.elapsed();
        assert!(
            elapsed < Duration::from_secs(5),
            "timeout took too long: {elapsed:?}"
        );
        assert!(out_to.timed_out);
        assert_eq!(out_to.exit_code, 124);

        let log_path = artifacts_dir(tmp.path()).join(&out_to.transcript_rel_path);
        let raw = fs::read_to_string(&log_path).unwrap();
        assert!(raw.contains("=== FOOTER ===\nexit_code: 124 timed_out=true"));
    }

    struct FailingWriter {
        remaining_ok_writes: usize,
    }

    impl Write for FailingWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            if self.remaining_ok_writes > 0 {
                self.remaining_ok_writes -= 1;
                Ok(buf.len())
            } else {
                Err(std::io::Error::other("simulated disk full"))
            }
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn run_headless_turn_propagates_transcript_write_errors_and_kills_child() {
        let tmp = tempfile::TempDir::new().unwrap();
        // Child emits > 128 KiB (larger than OS pipe buffer) to verify reader drains pipe
        // on write failure while supervision kills child without deadlock.
        let req = TurnRequest {
            turn_id: "trn_fail_writer".into(),
            actor: "coder:test".into(),
            role: "coder".into(),
            build_slug: None,
            workdir: tmp.path().to_path_buf(),
            repo_root: tmp.path().to_path_buf(),
            prompt: String::new(),
            runner: ResolvedRoleRunner {
                runner: "sh:head -c 262144 /dev/zero | tr '\\0' 'x'; echo; exec sleep 30".into(),
                model: None,
                args: Vec::new(),
            },
            timeout_seconds: 30,
        };
        let mut cmd = build_headless_command(&req.runner, &req.prompt).unwrap();
        cmd.current_dir(&req.workdir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let started = Instant::now();
        let deadline = started + Duration::from_secs(req.timeout_seconds);

        // Allow 1 write (the header) then fail on first stream chunk write.
        let writer = FailingWriter {
            remaining_ok_writes: 1,
        };
        let err = run_headless_turn_with_writer(
            &req,
            cmd,
            started,
            deadline,
            "runs/trn_fail_writer.log".into(),
            writer,
        )
        .unwrap_err();
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "writer failure did not abort promptly: {:?}",
            started.elapsed()
        );
        assert!(
            err.to_string().contains("simulated disk full"),
            "unexpected error: {err:#}"
        );
    }

    #[test]
    fn run_headless_turn_stderr_fallback_excerpt_and_spawn_error_footer() {
        let tmp = tempfile::TempDir::new().unwrap();

        // Stderr-only fallback for tail_excerpt.
        let req_err = TurnRequest {
            turn_id: "trn_stderr_only".into(),
            actor: "coder:test".into(),
            role: "coder".into(),
            build_slug: None,
            workdir: tmp.path().to_path_buf(),
            repo_root: tmp.path().to_path_buf(),
            prompt: String::new(),
            runner: ResolvedRoleRunner {
                runner: "sh:echo 'only stderr here' >&2".into(),
                model: None,
                args: Vec::new(),
            },
            timeout_seconds: 10,
        };
        let out_err = run_headless_turn(&req_err).unwrap();
        assert_eq!(out_err.exit_code, 0);
        assert_eq!(out_err.tail_excerpt, "only stderr here");

        // Spawn error writes diagnostic footer cleanly.
        let req_spawn = TurnRequest {
            turn_id: "trn_bad_spawn".into(),
            actor: "coder:test".into(),
            role: "coder".into(),
            build_slug: None,
            workdir: tmp.path().to_path_buf(),
            repo_root: tmp.path().to_path_buf(),
            prompt: String::new(),
            runner: ResolvedRoleRunner {
                runner: "cmd:/nonexistent/autobuild-missing-binary-xyz".into(),
                model: None,
                args: Vec::new(),
            },
            timeout_seconds: 10,
        };
        let err = run_headless_turn(&req_spawn).unwrap_err();
        assert!(err.to_string().contains("failed to spawn runner"));
        let log_path = artifacts_dir(tmp.path()).join("runs/trn_bad_spawn.log");
        let raw = fs::read_to_string(&log_path).unwrap();
        assert!(raw.contains("=== STREAM ===\n=== FOOTER ===\nspawn_error:"));
    }

    fn sample_build() -> Build {
        Build {
            id: "bld_test123".into(),
            slug: "demo".into(),
            ticket_id: Some("T-5".into()),
            target_branch: "main-v2".into(),
            branch: "ab/demo".into(),
            worktree_path: "/tmp/demo".into(),
            status: "active".into(),
            stage: "coding".into(),
            summary: "Working".into(),
            head_sha: Some("deadbeef".into()),
            verify_receipt_id: None,
            verify_sha: None,
            verify_status: "none".into(),
            blocked_reason: None,
            turns_used: 1,
            turns_budget: 10,
            merge_approved_by: None,
            merge_approved_sha: None,
            merge_approved_at: None,
            created_at: "2026-01-01T00:00:00Z".into(),
            updated_at: "2026-01-01T00:00:00Z".into(),
        }
    }

    fn sample_message(
        id: i64,
        channel_id: &str,
        thread_id: Option<i64>,
        author: &str,
        body: &str,
    ) -> Message {
        Message {
            id,
            channel_id: channel_id.into(),
            thread_id,
            author: author.into(),
            body: body.into(),
            mentions: Vec::new(),
            attachments: Vec::new(),
            created_at: "2026-01-02T03:04:05Z".into(),
        }
    }

    #[test]
    fn compose_lead_prompt_renders_cross_channel_section_only_when_present() {
        let tmp = tempfile::TempDir::new().unwrap();
        let build = sample_build();

        let without = compose_lead_prompt(tmp.path(), &build, None, &[], &[], &[]).unwrap();
        assert!(!without.contains("## Cross-Channel Mentions / Directives"));

        let cross = vec![
            sample_message(
                42,
                "merges",
                Some(10),
                "director",
                "@lead:demo please rebase onto main-v2",
            ),
            sample_message(43, "escalations", None, "user", "@lead:demo priority check"),
        ];
        let with = compose_lead_prompt(tmp.path(), &build, None, &[], &cross, &[]).unwrap();
        assert!(with.contains("## Cross-Channel Mentions / Directives"));
        assert!(with.contains(
            "[#42] #merges (thread #10) `director` (2026-01-02T03:04:05Z):\n@lead:demo please rebase onto main-v2"
        ));
        assert!(with.contains(
            "[#43] #escalations `user` (2026-01-02T03:04:05Z):\n@lead:demo priority check"
        ));
        assert!(with.contains("\n\n---\n\n[#43]"));
    }

    #[test]
    fn compose_reactive_director_prompt_renders_cross_channel_section_only_when_present() {
        let tmp = tempfile::TempDir::new().unwrap();
        let builds = vec![sample_build()];
        let unread_blocks = vec![(
            "merges".to_string(),
            vec![sample_message(
                11,
                "merges",
                None,
                "lead:demo",
                "ready to merge",
            )],
        )];

        let without =
            compose_reactive_director_prompt(tmp.path(), &builds, &unread_blocks, &[]).unwrap();
        assert!(!without.contains("## Cross-Channel Mentions / Directives"));

        let cross = vec![sample_message(
            55,
            "build-demo",
            Some(9),
            "lead:demo",
            "@director need approval on scope",
        )];
        let with =
            compose_reactive_director_prompt(tmp.path(), &builds, &unread_blocks, &cross).unwrap();
        assert!(with.contains("## Cross-Channel Mentions / Directives"));
        assert!(with.contains(
            "[#55] #build-demo (thread #9) `lead:demo` (2026-01-02T03:04:05Z):\n@director need approval on scope"
        ));
        assert!(
            !with.contains("\n\n\n## Cross-Channel Mentions / Directives"),
            "spacing before cross-channel section should not contain excess blank lines:\n{with}"
        );
    }
}
