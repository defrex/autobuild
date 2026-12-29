//! The on-disk version probe ([ADR 021] §4): bounded `--version` runs and the worker thread that
//! records `supervisor_runtime` off the supervisor tick.
//!
//! Every subprocess runs in its own process group with stdout in an anonymous temp file (never a
//! pipe), so a hanging binary or a descendant still holding stdout can never block the worker.
//! Every Board call uses the hook workers' stop-aware connection (`hooks::db`), so a stop request
//! bounds the join even while SQLite is busy.
//!
//! [ADR 021]: ../../../docs/decisions/021-update-alerts-and-restart.md

use std::ffi::OsStr;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use semver::Version;

use super::{NPM_RESOLVE_JS, ProbeCommand};
use crate::board::Board;
use crate::board::forge::Guarded;
use crate::board::restart::SupervisorRuntime;
use crate::hooks::StopToken;
use crate::hooks::db::{HookDbError, hook_db_call, hook_open};
use crate::proc_group::{GroupChild, LeaderState, configure_group};

/// Most bytes of probe output read.
const MAX_OUTPUT: u64 = 4096;
/// Exit polling granularity.
const POLL: Duration = Duration::from_millis(20);

/// Version from `--version` output: the last whitespace token, with a leading `v` stripped.
pub fn parse_version_output(out: &str) -> Option<Version> {
    let token = out.split_whitespace().last()?;
    Version::parse(token.strip_prefix('v').unwrap_or(token)).ok()
}

/// Runs `cmd args` until it exits, `deadline` passes or `stop` is set. stdin and stderr are null,
/// stdout goes to a temp file, and the process group is killed **unconditionally** before the
/// leader is reaped (on a clean exit too), so no descendant survives the call. Returns at most
/// 4 KiB of stdout when the leader exited with status 0.
pub fn run_bounded(
    cmd: &Path,
    args: &[&OsStr],
    deadline: Instant,
    stop: &StopToken,
) -> Option<Vec<u8>> {
    if stop.is_set() || Instant::now() >= deadline {
        return None;
    }
    let mut out = tempfile::tempfile().ok()?;
    let mut command = Command::new(cmd);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(out.try_clone().ok()?)
        .stderr(Stdio::null());
    configure_group(&mut command, true);
    let mut child = GroupChild::new(command.spawn().ok()?);
    let exited = loop {
        if let LeaderState::Exited(code) = child.peek_exit() {
            break Some(code);
        }
        let now = Instant::now();
        if stop.is_set() || now >= deadline {
            break None;
        }
        stop.wait(POLL.min(deadline - now));
    };
    // Kills the group (descendants included) while the leader is still unreaped, then reaps.
    child.terminate_and_reap(Duration::ZERO);
    if exited != Some(Some(0)) {
        return None;
    }
    out.seek(SeekFrom::Start(0)).ok()?;
    let mut buf = Vec::new();
    out.take(MAX_OUTPUT).read_to_end(&mut buf).ok()?;
    Some(buf)
}

/// One probe within `timeout`. `None` on any failure (missing or partial binary, `ETXTBSY`,
/// resolver failure, timeout, stop, unparseable output).
pub fn probe_once(cmd: &ProbeCommand, timeout: Duration, stop: &StopToken) -> Option<Version> {
    let deadline = Instant::now() + timeout;
    let exe = match cmd {
        ProbeCommand::Native { exe } => exe.clone(),
        ProbeCommand::Npm { node, anchor, pkg } => {
            let out = run_bounded(
                node,
                &[
                    OsStr::new("-e"),
                    OsStr::new(NPM_RESOLVE_JS),
                    anchor.as_os_str(),
                    OsStr::new(pkg),
                ],
                deadline,
                stop,
            )?;
            let v: serde_json::Value = serde_json::from_slice(&out).ok()?;
            PathBuf::from(v.get("bin")?.as_str()?)
        }
    };
    let out = run_bounded(&exe, &[OsStr::new("--version")], deadline, stop)?;
    parse_version_output(&String::from_utf8_lossy(&out))
}

/// Probe cadence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProbeConfig {
    /// Backstop: probe at least this often.
    pub interval: Duration,
    /// How often the Board triggers are polled.
    pub trigger_poll: Duration,
    /// Budget of one probe.
    pub timeout: Duration,
}

impl Default for ProbeConfig {
    fn default() -> Self {
        Self {
            interval: Duration::from_secs(30),
            trigger_poll: Duration::from_secs(2),
            timeout: Duration::from_secs(2),
        }
    }
}

impl ProbeConfig {
    /// The defaults, with the debug-build test knobs `AB_TEST_VERSION_PROBE_INTERVAL_MS` and
    /// `AB_TEST_VERSION_PROBE_TRIGGER_POLL_MS` applied.
    pub fn from_env() -> Self {
        #[allow(unused_mut)]
        let mut cfg = Self::default();
        #[cfg(debug_assertions)]
        {
            let ms = |k: &str| {
                std::env::var(k)
                    .ok()
                    .and_then(|v| v.parse::<u64>().ok())
                    .filter(|v| *v > 0)
                    .map(Duration::from_millis)
            };
            if let Some(d) = ms("AB_TEST_VERSION_PROBE_INTERVAL_MS") {
                cfg.interval = d;
            }
            if let Some(d) = ms("AB_TEST_VERSION_PROBE_TRIGGER_POLL_MS") {
                cfg.trigger_poll = d;
            }
        }
        cfg
    }
}

pub type ProbeLog = Arc<dyn Fn(String) + Send + Sync>;

/// Inputs of the probe worker thread.
pub struct ProbeWorkerParams {
    pub cmd: ProbeCommand,
    pub db_path: PathBuf,
    /// Our supervisor lease holder (guards every write).
    pub holder: String,
    pub running: Version,
    /// The `on_disk_version` already recorded (`Some(None)` after a successful startup init),
    /// so the worker writes only on change; `None` when unknown.
    pub recorded: Option<Option<String>>,
    pub cfg: ProbeConfig,
    pub log: ProbeLog,
}

/// The off-tick probe thread. It owns its Board connection and never touches the tick.
pub struct VersionProbeWorker {
    stop: StopToken,
    handle: Option<JoinHandle<()>>,
}

impl VersionProbeWorker {
    pub fn spawn(params: ProbeWorkerParams) -> Self {
        let stop = StopToken::new();
        let thread_stop = stop.clone();
        let handle = thread::Builder::new()
            .name("ab-version-probe".into())
            .spawn(move || worker_loop(params, &thread_stop))
            .ok();
        Self { stop, handle }
    }

    /// Asks the worker to stop: an in-flight probe is killed within ~20 ms and a busy Board call
    /// gives up within ~5 ms.
    pub fn request_stop(&self) {
        self.stop.request_stop(Some(Instant::now()));
    }

    pub fn stop_and_join(mut self) {
        self.request_stop();
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

impl Drop for VersionProbeWorker {
    fn drop(&mut self) {
        self.request_stop();
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

/// Logs each distinct error once until it clears.
struct OnceLog {
    log: ProbeLog,
    last: Option<String>,
}

impl OnceLog {
    fn error(&mut self, what: &str, err: &HookDbError) {
        let msg = format!("[ab up] version probe: {what}: {err}");
        if self.last.as_deref() != Some(msg.as_str()) {
            (self.log)(msg.clone());
            self.last = Some(msg);
        }
    }
}

enum Flow<T> {
    Value(T),
    Skip,
    Stop,
}

fn db<T>(
    board: &mut Board,
    stop: &StopToken,
    errs: &mut OnceLog,
    what: &str,
    op: impl FnOnce(&mut Board) -> anyhow::Result<T>,
) -> Flow<T> {
    match hook_db_call(board, stop, op) {
        Ok(v) => Flow::Value(v),
        Err(HookDbError::Stopped) => Flow::Stop,
        Err(e) => {
            errs.error(what, &e);
            Flow::Skip
        }
    }
}

fn worker_loop(p: ProbeWorkerParams, stop: &StopToken) {
    let mut errs = OnceLog {
        log: Arc::clone(&p.log),
        last: None,
    };
    let mut board = loop {
        match hook_open(&p.db_path, stop) {
            Ok(b) => break b,
            Err(HookDbError::Stopped) => return,
            Err(e) => {
                errs.error("open board", &e);
                if stop.wait(p.cfg.trigger_poll) {
                    return;
                }
            }
        }
    };
    let running = p.running.to_string();
    let mut cursor: Option<i64> = None;
    let mut fingerprint: Option<String> = None;
    let mut recorded = p.recorded.clone();
    let mut wanted: Option<Option<String>> = None;
    let mut last_probe: Option<Instant> = None;
    loop {
        // Triggers. The first successful read of each only sets its baseline.
        let mut triggered = false;
        let from = cursor.unwrap_or(0);
        match db(&mut board, stop, &mut errs, "read events", |b| {
            if cursor.is_some() {
                b.terminal_build_events_after(from)
            } else {
                b.latest_event_id().map(|id| (id, false))
            }
        }) {
            Flow::Value((next, hit)) => {
                cursor = Some(next);
                triggered |= hit;
            }
            Flow::Skip => {}
            Flow::Stop => return,
        }
        match db(&mut board, stop, &mut errs, "read tickets", |b| {
            let count: i64 = b.conn().query_row(
                "SELECT count(*) FROM mechanical_upgrade_prs WHERE sync_status='done'",
                [],
                |r| r.get(0),
            )?;
            Ok(format!(
                "{count}:{}",
                b.closed_upgrade_tickets_fingerprint()?
            ))
        }) {
            Flow::Value(fp) => {
                if fingerprint.as_ref().is_some_and(|old| *old != fp) {
                    triggered = true;
                }
                fingerprint = Some(fp);
            }
            Flow::Skip => {}
            Flow::Stop => return,
        }

        let due = last_probe.is_none_or(|t| t.elapsed() >= p.cfg.interval);
        if due || triggered {
            last_probe = Some(Instant::now());
            if let Some(v) = probe_once(&p.cmd, p.cfg.timeout, stop) {
                wanted = Some((v > p.running).then(|| v.to_string()));
            }
            if stop.is_set() {
                return;
            }
        }

        if let Some(value) = wanted.clone()
            && recorded.as_ref() != Some(&value)
        {
            let rt = SupervisorRuntime::new(&p.holder, &running, value.clone());
            match db(&mut board, stop, &mut errs, "record version", |b| {
                b.put_supervisor_runtime(&p.holder, &rt)
            }) {
                Flow::Value(Guarded::Done(())) => {
                    if let Some(v) = &value {
                        (p.log)(format!(
                            "[ab up] newer ab on disk: {v} (running {running}); restart ready"
                        ));
                    }
                    recorded = Some(value);
                }
                Flow::Value(Guarded::Fenced) | Flow::Stop => return,
                Flow::Skip => {}
            }
        }

        if stop.wait(p.cfg.trigger_poll) {
            return;
        }
    }
}

#[cfg(test)]
mod tests;
