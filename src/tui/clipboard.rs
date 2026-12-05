//! Bounded, off-UI-thread clipboard reads and dropped-path ingestion for the `@director`
//! composer.
//!
//! - [`IngestWorker`] lives only inside `run_live`; headless `--dump-frame` rendering never
//!   creates one, so it can never probe the OS clipboard.
//! - Every request has one absolute deadline (`REQUEST_BUDGET`). Tool detection (PATH lookups)
//!   and every backend command run on a per-request job thread, never on the UI thread.
//! - [`run_capped`] runs each clipboard tool in its own process group with non-blocking pipes and
//!   a single deadline-bounded service loop, and kills the whole group on every return path.
//! - A watchdog bounds how long the **UI waits** for any request (`deadline + WATCHDOG_GRACE`).
//!   It does not bound how long a job thread lives while blocked in a filesystem syscall on a
//!   stalled mount (`open`/`read` of a dropped path, or `metadata` during PATH detection); such a
//!   thread lives until the kernel returns. Live job threads stay capped: at most 1 clipboard and
//!   4 path jobs in flight, and new jobs are refused while 2 or more are abandoned (worst case
//!   6 job threads).
//! - Detached child reapers (only spawned when a SIGKILLed child is stuck in an uninterruptible
//!   kernel wait) are **not** covered by the job caps, because their job has already finished.
//!   They are counted separately and new clipboard requests are refused while
//!   `MAX_OUTSTANDING_REAPERS` or more are outstanding, so their total stays finite (at most the
//!   cap plus the commands of the one request admitted just below it).

use std::collections::{HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use super::attachments::{
    IngestOutcome, LoadError, MAX_IMAGE_BYTES, lexical_image_path, load_image_file,
};

/// Absolute budget for one clipboard or dropped-path request.
pub const REQUEST_BUDGET: Duration = Duration::from_secs(3);
/// Extra time the watchdog waits past a request deadline before abandoning it.
pub const WATCHDOG_GRACE: Duration = Duration::from_secs(2);
/// Clipboard text larger than this is refused rather than inserted.
pub const MAX_TEXT_BYTES: usize = 1024 * 1024;

const PROBE_TIMEOUT: Duration = Duration::from_millis(500);
const READ_TIMEOUT: Duration = Duration::from_millis(1500);
/// Steps are not started with less than this much of the request budget remaining.
const MIN_STEP: Duration = Duration::from_millis(50);
const MAX_LIST_BYTES: usize = 64 * 1024;
const MAX_STDERR_BYTES: usize = 4096;
const MAX_PATH_JOBS: usize = 4;
const MAX_ABANDONED: usize = 2;
const MAX_OUTSTANDING_REAPERS: usize = 2;

const TIMED_OUT: &str = "Clipboard read timed out";
const STUCK_NOTICE: &str = "Previous clipboard/file read still stuck; try again shortly";
const WORKER_FAILED: &str = "attachment worker failed";

/// Image MIME types in preference order.
const IMAGE_MIMES: [&str; 4] = ["image/png", "image/jpeg", "image/webp", "image/gif"];

/// Environment captured on the UI thread with `var_os` only (no I/O).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnvSnapshot {
    pub path: Option<OsString>,
    pub wayland_display: bool,
    pub display: bool,
    pub macos: bool,
}

impl EnvSnapshot {
    pub fn capture() -> Self {
        let set = |k: &str| std::env::var_os(k).is_some_and(|v| !v.is_empty());
        Self {
            path: std::env::var_os("PATH"),
            wayland_display: set("WAYLAND_DISPLAY"),
            display: set("DISPLAY"),
            macos: cfg!(target_os = "macos"),
        }
    }
}

/// One clipboard tool, with its resolved executable path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Backend {
    WlPaste(PathBuf),
    Xclip(PathBuf),
    Xsel(PathBuf),
    Pngpaste(PathBuf),
    Osascript(PathBuf),
    Pbpaste(PathBuf),
    /// Test-only raw command: stdout is sniffed as an image, otherwise treated as text.
    #[cfg(test)]
    Raw(Vec<String>),
}

/// Chooses clipboard backends for `env`. Pure: all lookups go through `which`.
pub fn select_backends(env: &EnvSnapshot, which: impl Fn(&str) -> Option<PathBuf>) -> Vec<Backend> {
    let mut out = Vec::new();
    if env.macos {
        if let Some(p) = which("pngpaste") {
            out.push(Backend::Pngpaste(p));
        }
        if let Some(p) = which("osascript") {
            out.push(Backend::Osascript(p));
        }
        if let Some(p) = which("pbpaste") {
            out.push(Backend::Pbpaste(p));
        }
        return out;
    }
    if env.wayland_display
        && let Some(p) = which("wl-paste")
    {
        out.push(Backend::WlPaste(p));
    }
    if env.display {
        if let Some(p) = which("xclip") {
            out.push(Backend::Xclip(p));
        } else if let Some(p) = which("xsel") {
            out.push(Backend::Xsel(p));
        }
    }
    out
}

/// Finds an executable `name` on `path`, giving up (not found) once `deadline` passes.
pub fn find_in_path(name: &str, path: Option<&OsStr>, deadline: Instant) -> Option<PathBuf> {
    let path = path?;
    for dir in std::env::split_paths(path) {
        if Instant::now() >= deadline {
            return None;
        }
        if dir.as_os_str().is_empty() {
            continue;
        }
        let candidate = dir.join(name);
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
    }
    None
}

fn is_executable_file(p: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(p) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn no_tool_message(env: &EnvSnapshot) -> String {
    if cfg!(not(unix)) {
        "Clipboard paste not supported on this platform".to_string()
    } else if env.macos {
        "No clipboard tool found".to_string()
    } else if !env.wayland_display && !env.display {
        "No graphical clipboard (WAYLAND_DISPLAY/DISPLAY unset)".to_string()
    } else {
        "No clipboard tool found (install wl-clipboard or xclip)".to_string()
    }
}

/// Picks the preferred image MIME type from a `wl-paste --list-types` / xclip `TARGETS` listing.
pub fn pick_image_mime(listing: &str) -> Option<&'static str> {
    let types: Vec<&str> = listing.lines().map(str::trim).collect();
    IMAGE_MIMES
        .iter()
        .copied()
        .find(|m| types.iter().any(|t| t.eq_ignore_ascii_case(m)))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tool {
    WlPaste,
    Xclip,
    Other,
}

/// True when a tool's non-zero-exit stderr means "the clipboard has nothing (of that type)".
fn stderr_means_empty(tool: Tool, stderr: &[u8]) -> bool {
    let s = String::from_utf8_lossy(stderr).to_ascii_lowercase();
    match tool {
        Tool::WlPaste => {
            s.contains("no selection")
                || s.contains("nothing is copied")
                || s.contains("no suitable type")
        }
        Tool::Xclip => s.contains("target") && s.contains("not available"),
        Tool::Other => false,
    }
}

fn first_stderr_line(stderr: &[u8]) -> String {
    let s = String::from_utf8_lossy(stderr);
    let line = s
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("");
    line.chars().take(120).collect()
}

/// Encoded-output cap for `osascript` hex output of an image up to `max` decoded bytes.
pub fn osascript_cap(max: usize) -> usize {
    max.saturating_mul(2).saturating_add(64)
}

/// Parses `osascript -e 'the clipboard as «class PNGf»'` output (`«data PNGf89504E47…»`).
pub fn parse_osascript_png_hex(out: &[u8]) -> Option<Vec<u8>> {
    let s = std::str::from_utf8(out).ok()?.trim();
    let hex = s.strip_prefix("«data PNGf")?.strip_suffix('»')?;
    if hex.is_empty() || !hex.len().is_multiple_of(2) {
        return None;
    }
    let bytes = hex.as_bytes();
    let mut v = Vec::with_capacity(bytes.len() / 2);
    for pair in bytes.as_chunks::<2>().0 {
        let pair = std::str::from_utf8(pair).ok()?;
        v.push(u8::from_str_radix(pair, 16).ok()?);
    }
    Some(v)
}

/// Outcome of one backend step inside a clipboard request.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Step {
    Image(Vec<u8>, &'static str),
    Text(String),
    Empty,
    /// The tool reported no image; continue with the next backend.
    NoImage,
    Failed(String),
    TooLarge,
    Timeout,
}

/// Decodes osascript hex output, enforcing the decoded-size cap.
fn decode_osascript_image(out: &[u8], max: usize) -> Step {
    match parse_osascript_png_hex(out) {
        Some(bytes) if bytes.len() > max => Step::TooLarge,
        Some(bytes) => match super::attachments::sniff_image_ext(&bytes) {
            Some(ext) => Step::Image(bytes, ext),
            None => Step::NoImage,
        },
        None => Step::NoImage,
    }
}

/// Turns clipboard text into an outcome; text that is a local image path loads that image.
fn finish_text(text: String, deadline: Instant, max: usize) -> IngestOutcome {
    if text.is_empty() {
        return IngestOutcome::Empty;
    }
    if let Some(path) = lexical_image_path(&text)
        && deadline.saturating_duration_since(Instant::now()) >= MIN_STEP
    {
        return match load_image_file(&path, max) {
            Ok(img) => IngestOutcome::Image {
                bytes: img.bytes,
                ext: img.ext,
                name: Some(img.name),
            },
            Err(LoadError::TooLarge) => IngestOutcome::TooLarge,
            Err(_) => IngestOutcome::Text(text),
        };
    }
    IngestOutcome::Text(text)
}

/// Reads the clipboard through `backends` in order, all bounded by the absolute `deadline`.
pub fn read_clipboard(backends: &[Backend], deadline: Instant) -> IngestOutcome {
    read_clipboard_capped(backends, deadline, MAX_IMAGE_BYTES)
}

#[cfg(not(unix))]
fn read_clipboard_capped(_backends: &[Backend], _deadline: Instant, _max: usize) -> IngestOutcome {
    IngestOutcome::Unavailable("Clipboard paste not supported on this platform".to_string())
}

#[cfg(unix)]
fn read_clipboard_capped(backends: &[Backend], deadline: Instant, max: usize) -> IngestOutcome {
    let mut saw_empty = false;
    let mut timed_out = false;
    let mut last_failure: Option<String> = None;
    for backend in backends {
        if deadline.saturating_duration_since(Instant::now()) < MIN_STEP {
            timed_out = true;
            break;
        }
        match unix_impl::read_backend(backend, deadline, max) {
            Step::Image(bytes, ext) => {
                return IngestOutcome::Image {
                    bytes,
                    ext,
                    name: None,
                };
            }
            Step::Text(text) if !text.is_empty() => return finish_text(text, deadline, max),
            Step::Text(_) | Step::Empty => saw_empty = true,
            Step::NoImage => {}
            Step::TooLarge => return IngestOutcome::TooLarge,
            Step::Timeout => timed_out = true,
            Step::Failed(msg) => last_failure = Some(msg),
        }
    }
    if saw_empty {
        IngestOutcome::Empty
    } else if timed_out {
        IngestOutcome::Unavailable(TIMED_OUT.to_string())
    } else if let Some(msg) = last_failure {
        IngestOutcome::Unavailable(msg)
    } else {
        IngestOutcome::Unavailable("Clipboard has no image or text".to_string())
    }
}

#[cfg(unix)]
pub use unix_impl::{Captured, CmdError, run_capped};

#[cfg(unix)]
mod unix_impl {
    use std::io::{ErrorKind, Read};
    use std::os::unix::io::{AsRawFd, RawFd};
    use std::os::unix::process::CommandExt;
    use std::process::{Child, Command, ExitStatus, Stdio};
    use std::sync::atomic::Ordering;
    use std::thread;
    use std::time::{Duration, Instant};

    use super::{
        Backend, MAX_LIST_BYTES, MAX_STDERR_BYTES, MAX_TEXT_BYTES, OUTSTANDING_REAPERS,
        PROBE_TIMEOUT, READ_TIMEOUT, Step, Tool, decode_osascript_image, first_stderr_line,
        osascript_cap, pick_image_mime, stderr_means_empty,
    };
    use crate::tui::attachments::sniff_image_ext;

    const READ_CHUNK: usize = 8 * 1024;
    const PIPE_PASS_BYTES: usize = 64 * 1024;
    /// Also bounds `EINTR` retries within one pass.
    const PIPE_PASS_READS: usize = 16;
    const IDLE_WAIT_MAX: Duration = Duration::from_millis(10);
    const EXIT_GRACE: Duration = Duration::from_millis(100);
    const REAP_WAIT: Duration = Duration::from_millis(100);

    #[derive(Debug)]
    pub struct Captured {
        pub stdout: Vec<u8>,
        pub stderr: Vec<u8>,
        pub status: ExitStatus,
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub enum CmdError {
        NotFound,
        Timeout,
        TooLarge,
        Io(String),
    }

    /// Kills the child's whole process group and reaps the child (bounded) exactly once, on
    /// every return path. Idempotent: explicit `finish()` followed by `Drop` is a no-op.
    struct GroupGuard {
        pgid: i32,
        child: Option<Child>,
        finished: bool,
    }

    impl GroupGuard {
        fn child(&mut self) -> &mut Child {
            self.child.as_mut().expect("child present until finish")
        }

        fn finish(&mut self) {
            if self.finished {
                return;
            }
            self.finished = true;
            kill_group(self.pgid);
            if let Some(child) = self.child.take() {
                reap(child);
            }
        }
    }

    impl Drop for GroupGuard {
        fn drop(&mut self) {
            self.finish();
        }
    }

    fn kill_group(pgid: i32) {
        if pgid > 0 {
            // ESRCH (group already gone) is expected and ignored.
            unsafe {
                libc::kill(-pgid, libc::SIGKILL);
            }
        }
    }

    /// Reaps `child`, polling for at most `REAP_WAIT`. A child still unreaped after SIGKILL is
    /// stuck in an uninterruptible kernel wait; it is handed to a detached reaper thread so it
    /// does not become a permanent zombie. That thread's lifetime is the one unbounded case; it
    /// is counted in `OUTSTANDING_REAPERS`, which gates clipboard admission.
    fn reap(mut child: Child) {
        let until = Instant::now() + REAP_WAIT;
        loop {
            match child.try_wait() {
                Ok(Some(_)) | Err(_) => return,
                Ok(None) => {}
            }
            if Instant::now() >= until {
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
        struct ReaperCount;
        impl Drop for ReaperCount {
            fn drop(&mut self) {
                OUTSTANDING_REAPERS.fetch_sub(1, Ordering::SeqCst);
            }
        }
        OUTSTANDING_REAPERS.fetch_add(1, Ordering::SeqCst);
        let spawned = thread::Builder::new()
            .name("ab-clipboard-reaper".to_string())
            .spawn(move || {
                let _count = ReaperCount;
                let _ = child.wait();
            });
        if spawned.is_err() {
            OUTSTANDING_REAPERS.fetch_sub(1, Ordering::SeqCst);
        }
    }

    fn set_nonblocking(fd: RawFd) -> std::io::Result<()> {
        unsafe {
            let flags = libc::fcntl(fd, libc::F_GETFL);
            if flags < 0 || libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) < 0 {
                return Err(std::io::Error::last_os_error());
            }
        }
        Ok(())
    }

    enum Pass {
        Open { progressed: bool },
        Eof,
        OverCap,
        Failed(String),
    }

    /// Services one pipe for at most `PIPE_PASS_BYTES` / `PIPE_PASS_READS`, checking `hard`
    /// before every read, so a flooding pipe can never starve the other pipe, `try_wait`, or
    /// the deadline. `sink` returns true when an output cap is exceeded.
    fn drain_pass<R: Read>(
        r: &mut R,
        hard: Instant,
        buf: &mut [u8],
        mut sink: impl FnMut(&[u8]) -> bool,
    ) -> Pass {
        let (mut bytes, mut reads, mut progressed) = (0usize, 0usize, false);
        while bytes < PIPE_PASS_BYTES && reads < PIPE_PASS_READS {
            if Instant::now() >= hard {
                break;
            }
            reads += 1;
            let want = READ_CHUNK.min(PIPE_PASS_BYTES - bytes);
            match r.read(&mut buf[..want]) {
                Ok(0) => return Pass::Eof,
                Ok(n) => {
                    bytes += n;
                    progressed = true;
                    if sink(&buf[..n]) {
                        return Pass::OverCap;
                    }
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) => return Pass::Failed(e.to_string()),
            }
        }
        Pass::Open { progressed }
    }

    fn idle_wait(fds: &[RawFd], rem: Duration) {
        let wait = IDLE_WAIT_MAX.min(rem);
        if wait.is_zero() {
            return;
        }
        let mut pfds: Vec<libc::pollfd> = fds
            .iter()
            .map(|&fd| libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            })
            .collect();
        let ms = wait.as_millis().clamp(1, IDLE_WAIT_MAX.as_millis()) as libc::c_int;
        let rc = unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, ms) };
        if rc < 0 {
            thread::sleep(wait);
        }
    }

    /// Runs `cmd` with null stdin and piped stdout/stderr in its own process group, returning
    /// by `deadline` (plus one non-blocking read, the group kill, and at most `REAP_WAIT`).
    /// Stdout over `max_stdout` is `TooLarge`; stderr beyond `max_stderr` is discarded. After the
    /// child exits, pipes are drained for at most `EXIT_GRACE` (never past `deadline`) and the
    /// group is killed so pipe-holding descendants cannot linger.
    pub fn run_capped(
        cmd: &mut Command,
        deadline: Instant,
        max_stdout: usize,
        max_stderr: usize,
    ) -> Result<Captured, CmdError> {
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0);
        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) if e.kind() == ErrorKind::NotFound => return Err(CmdError::NotFound),
            Err(e) => return Err(CmdError::Io(e.to_string())),
        };
        let mut out = child.stdout.take();
        let mut err = child.stderr.take();
        let mut guard = GroupGuard {
            pgid: child.id() as i32,
            child: Some(child),
            finished: false,
        };
        for fd in [
            out.as_ref().map(|p| p.as_raw_fd()),
            err.as_ref().map(|p| p.as_raw_fd()),
        ]
        .into_iter()
        .flatten()
        {
            set_nonblocking(fd).map_err(|e| CmdError::Io(e.to_string()))?;
        }

        let mut stdout_buf: Vec<u8> = Vec::new();
        let mut stderr_buf: Vec<u8> = Vec::new();
        let mut status: Option<ExitStatus> = None;
        let mut grace_deadline: Option<Instant> = None;
        let mut buf = vec![0u8; READ_CHUNK];

        loop {
            // grace_deadline <= deadline always.
            let hard = grace_deadline.unwrap_or(deadline);
            if Instant::now() >= hard {
                guard.finish();
                return match status {
                    Some(status) => Ok(Captured {
                        stdout: stdout_buf,
                        stderr: stderr_buf,
                        status,
                    }),
                    None => Err(CmdError::Timeout),
                };
            }

            let mut progressed = false;
            if let Some(r) = out.as_mut() {
                match drain_pass(r, hard, &mut buf, |chunk| {
                    stdout_buf.extend_from_slice(chunk);
                    stdout_buf.len() > max_stdout
                }) {
                    Pass::Open { progressed: p } => progressed |= p,
                    Pass::Eof => {
                        out = None;
                        progressed = true;
                    }
                    Pass::OverCap => {
                        guard.finish();
                        return Err(CmdError::TooLarge);
                    }
                    Pass::Failed(e) => {
                        guard.finish();
                        return Err(CmdError::Io(e));
                    }
                }
            }
            if let Some(r) = err.as_mut() {
                match drain_pass(r, hard, &mut buf, |chunk| {
                    let room = max_stderr.saturating_sub(stderr_buf.len());
                    stderr_buf.extend_from_slice(&chunk[..chunk.len().min(room)]);
                    false
                }) {
                    Pass::Open { progressed: p } => progressed |= p,
                    Pass::Eof => {
                        err = None;
                        progressed = true;
                    }
                    Pass::OverCap => unreachable!("stderr sink never reports over-cap"),
                    Pass::Failed(e) => {
                        guard.finish();
                        return Err(CmdError::Io(e));
                    }
                }
            }

            if status.is_none() {
                match guard.child().try_wait() {
                    Ok(Some(st)) => {
                        status = Some(st);
                        grace_deadline = Some((Instant::now() + EXIT_GRACE).min(deadline));
                    }
                    Ok(None) => {}
                    Err(e) => {
                        guard.finish();
                        return Err(CmdError::Io(e.to_string()));
                    }
                }
            }

            if let Some(st) = status
                && out.is_none()
                && err.is_none()
            {
                // Kill any descendants still in the group before returning.
                guard.finish();
                return Ok(Captured {
                    stdout: stdout_buf,
                    stderr: stderr_buf,
                    status: st,
                });
            }

            if !progressed {
                // Recompute: the grace deadline may have just been set by try_wait above.
                let hard = grace_deadline.unwrap_or(deadline);
                let fds: Vec<RawFd> = [
                    out.as_ref().map(|p| p.as_raw_fd()),
                    err.as_ref().map(|p| p.as_raw_fd()),
                ]
                .into_iter()
                .flatten()
                .collect();
                idle_wait(&fds, hard.saturating_duration_since(Instant::now()));
            }
        }
    }

    fn run_step(
        cmd: &mut Command,
        deadline: Instant,
        per_cmd: Duration,
        cap: usize,
    ) -> Result<Captured, CmdError> {
        let step_deadline = deadline.min(Instant::now() + per_cmd);
        run_capped(cmd, step_deadline, cap, MAX_STDERR_BYTES)
    }

    fn cmd_error_step(e: CmdError, tool: &str) -> Step {
        match e {
            CmdError::Timeout => Step::Timeout,
            CmdError::TooLarge => Step::TooLarge,
            CmdError::NotFound => Step::Failed(format!("{tool}: not found")),
            CmdError::Io(m) => Step::Failed(format!("{tool}: {m}")),
        }
    }

    fn failure_step(tool_name: &str, tool: Tool, c: &Captured) -> Step {
        if stderr_means_empty(tool, &c.stderr) {
            return Step::Empty;
        }
        let line = first_stderr_line(&c.stderr);
        if line.is_empty() {
            Step::Failed(format!("{tool_name}: exited with {}", c.status))
        } else {
            Step::Failed(format!("{tool_name}: {line}"))
        }
    }

    /// Reads text with the 1 MiB cap; empty output is `Empty`.
    fn read_text(mut cmd: Command, tool_name: &str, tool: Tool, deadline: Instant) -> Step {
        match run_step(&mut cmd, deadline, READ_TIMEOUT, MAX_TEXT_BYTES) {
            Ok(c) if c.status.success() => {
                if c.stdout.is_empty() {
                    Step::Empty
                } else {
                    Step::Text(String::from_utf8_lossy(&c.stdout).into_owned())
                }
            }
            Ok(c) => failure_step(tool_name, tool, &c),
            Err(CmdError::TooLarge) => Step::Failed(format!(
                "Clipboard text exceeds {} MiB limit",
                MAX_TEXT_BYTES / (1024 * 1024)
            )),
            Err(e) => cmd_error_step(e, tool_name),
        }
    }

    /// Reads one typed image; `None` means "no usable image, try text".
    fn read_typed_image(mut cmd: Command, deadline: Instant, max: usize) -> Option<Step> {
        match run_step(&mut cmd, deadline, READ_TIMEOUT, max) {
            Ok(c) if c.status.success() => {
                sniff_image_ext(&c.stdout).map(|ext| Step::Image(c.stdout, ext))
            }
            Ok(_) => None,
            Err(CmdError::TooLarge) => Some(Step::TooLarge),
            Err(CmdError::Timeout) => Some(Step::Timeout),
            Err(_) => None,
        }
    }

    pub(super) fn read_backend(backend: &Backend, deadline: Instant, max: usize) -> Step {
        match backend {
            Backend::WlPaste(bin) => {
                let listing = match run_step(
                    Command::new(bin).arg("--list-types"),
                    deadline,
                    PROBE_TIMEOUT,
                    MAX_LIST_BYTES,
                ) {
                    Ok(c) if c.status.success() => String::from_utf8_lossy(&c.stdout).into_owned(),
                    Ok(c) => return failure_step("wl-paste", Tool::WlPaste, &c),
                    Err(e) => return cmd_error_step(e, "wl-paste"),
                };
                if let Some(mime) = pick_image_mime(&listing) {
                    let mut cmd = Command::new(bin);
                    cmd.args(["--no-newline", "--type", mime]);
                    if let Some(step) = read_typed_image(cmd, deadline, max) {
                        return step;
                    }
                }
                let mut cmd = Command::new(bin);
                cmd.args(["--no-newline", "--type", "text"]);
                read_text(cmd, "wl-paste", Tool::WlPaste, deadline)
            }
            Backend::Xclip(bin) => {
                let listing = match run_step(
                    Command::new(bin).args(["-selection", "clipboard", "-t", "TARGETS", "-o"]),
                    deadline,
                    PROBE_TIMEOUT,
                    MAX_LIST_BYTES,
                ) {
                    Ok(c) if c.status.success() => String::from_utf8_lossy(&c.stdout).into_owned(),
                    Ok(c) => return failure_step("xclip", Tool::Xclip, &c),
                    Err(e) => return cmd_error_step(e, "xclip"),
                };
                if let Some(mime) = pick_image_mime(&listing) {
                    let mut cmd = Command::new(bin);
                    cmd.args(["-selection", "clipboard", "-t", mime, "-o"]);
                    if let Some(step) = read_typed_image(cmd, deadline, max) {
                        return step;
                    }
                }
                let mut cmd = Command::new(bin);
                cmd.args(["-selection", "clipboard", "-o"]);
                read_text(cmd, "xclip", Tool::Xclip, deadline)
            }
            Backend::Xsel(bin) => {
                let mut cmd = Command::new(bin);
                cmd.arg("-ob");
                read_text(cmd, "xsel", Tool::Other, deadline)
            }
            Backend::Pngpaste(bin) => {
                let mut cmd = Command::new(bin);
                cmd.arg("-");
                read_typed_image(cmd, deadline, max).unwrap_or(Step::NoImage)
            }
            Backend::Osascript(bin) => {
                match run_step(
                    Command::new(bin).args(["-e", "the clipboard as «class PNGf»"]),
                    deadline,
                    READ_TIMEOUT,
                    osascript_cap(max),
                ) {
                    Ok(c) if c.status.success() => decode_osascript_image(&c.stdout, max),
                    Ok(_) => Step::NoImage,
                    Err(CmdError::TooLarge) => Step::TooLarge,
                    Err(CmdError::Timeout) => Step::Timeout,
                    Err(_) => Step::NoImage,
                }
            }
            Backend::Pbpaste(bin) => read_text(Command::new(bin), "pbpaste", Tool::Other, deadline),
            #[cfg(test)]
            Backend::Raw(argv) => {
                let mut cmd = Command::new(&argv[0]);
                cmd.args(&argv[1..]);
                match run_step(&mut cmd, deadline, PROBE_TIMEOUT, max) {
                    Ok(c) if c.status.success() => match sniff_image_ext(&c.stdout) {
                        Some(ext) => Step::Image(c.stdout, ext),
                        None if c.stdout.is_empty() => Step::Empty,
                        None => Step::Text(String::from_utf8_lossy(&c.stdout).into_owned()),
                    },
                    Ok(c) => failure_step("raw", Tool::Other, &c),
                    Err(e) => cmd_error_step(e, "raw"),
                }
            }
        }
    }
}

/// Detached reapers currently waiting on an unkillable child (see module docs).
static OUTSTANDING_REAPERS: AtomicUsize = AtomicUsize::new(0);

fn outstanding_reapers() -> usize {
    OUTSTANDING_REAPERS.load(Ordering::SeqCst)
}

/// One ingest request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IngestJob {
    Clipboard,
    /// A dropped/pasted path; `raw` is the original pasted text, inserted verbatim if the path is
    /// not a readable image.
    Path {
        path: PathBuf,
        raw: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum JobKind {
    Clipboard,
    Path,
}

#[derive(Debug, Clone, Copy)]
struct Pending {
    kind: JobKind,
    deadline: Instant,
}

type WhichFn = Arc<dyn Fn(&str) -> Option<PathBuf> + Send + Sync>;
type JobHook = Arc<dyn Fn(u64) + Send + Sync>;

/// Sends exactly one reply per job; if the job panics (or forgets), `Drop` sends a failure.
struct ReplyGuard {
    id: u64,
    tx: Option<Sender<(u64, IngestOutcome)>>,
}

impl ReplyGuard {
    fn send(&mut self, outcome: IngestOutcome) {
        if let Some(tx) = self.tx.take() {
            let _ = tx.send((self.id, outcome));
        }
    }
}

impl Drop for ReplyGuard {
    fn drop(&mut self) {
        self.send(IngestOutcome::Unavailable(WORKER_FAILED.to_string()));
    }
}

/// Runs clipboard and dropped-path reads on per-request job threads with request IDs, an
/// absolute deadline, a watchdog, and admission caps. Owned by `run_live` only.
pub struct IngestWorker {
    backends: Arc<Mutex<Option<Vec<Backend>>>>,
    which: Option<WhichFn>,
    env_override: Option<EnvSnapshot>,
    job_hook: Option<JobHook>,
    budget: Duration,
    watchdog_grace: Duration,
    tx: Sender<(u64, IngestOutcome)>,
    rx: Receiver<(u64, IngestOutcome)>,
    next_id: u64,
    in_flight: HashMap<u64, Pending>,
    abandoned: HashSet<u64>,
}

impl Default for IngestWorker {
    fn default() -> Self {
        Self::new()
    }
}

impl IngestWorker {
    /// Creates an idle worker. No clipboard tool is detected or probed until the first
    /// clipboard request.
    pub fn new() -> Self {
        let (tx, rx) = mpsc::channel();
        Self {
            backends: Arc::new(Mutex::new(None)),
            which: None,
            env_override: None,
            job_hook: None,
            budget: REQUEST_BUDGET,
            watchdog_grace: WATCHDOG_GRACE,
            tx,
            rx,
            next_id: 1,
            in_flight: HashMap::new(),
            abandoned: HashSet::new(),
        }
    }

    #[cfg(test)]
    fn with_hooks(
        backends: Option<Vec<Backend>>,
        which: Option<WhichFn>,
        env_override: Option<EnvSnapshot>,
        budget: Duration,
        job_hook: Option<JobHook>,
        watchdog_grace: Duration,
    ) -> Self {
        let mut w = Self::new();
        w.backends = Arc::new(Mutex::new(backends));
        w.which = which;
        w.env_override = env_override;
        w.budget = budget;
        w.job_hook = job_hook;
        w.watchdog_grace = watchdog_grace;
        w
    }

    #[cfg(test)]
    fn set_backends(&self, backends: Vec<Backend>) {
        *self.backends.lock().unwrap() = Some(backends);
    }

    /// True while any request is in flight.
    pub fn busy(&self) -> bool {
        !self.in_flight.is_empty()
    }

    fn count(&self, kind: JobKind) -> usize {
        self.in_flight.values().filter(|p| p.kind == kind).count()
    }

    /// Admits and starts a request without doing any I/O on the calling (UI) thread.
    /// Returns the request id, or a refusal notice.
    pub fn submit(&mut self, job: IngestJob) -> Result<u64, String> {
        if self.abandoned.len() >= MAX_ABANDONED {
            return Err(STUCK_NOTICE.to_string());
        }
        let kind = match job {
            IngestJob::Clipboard => JobKind::Clipboard,
            IngestJob::Path { .. } => JobKind::Path,
        };
        match kind {
            JobKind::Clipboard => {
                if self.count(JobKind::Clipboard) >= 1 {
                    return Err("Clipboard read already in progress".to_string());
                }
                if outstanding_reapers() >= MAX_OUTSTANDING_REAPERS {
                    return Err(STUCK_NOTICE.to_string());
                }
            }
            JobKind::Path => {
                if self.count(JobKind::Path) >= MAX_PATH_JOBS {
                    return Err("Too many file reads in progress; try again shortly".to_string());
                }
            }
        }

        let id = self.next_id;
        self.next_id += 1;
        let deadline = Instant::now() + self.budget;
        let env = self
            .env_override
            .clone()
            .unwrap_or_else(EnvSnapshot::capture);
        let tx = self.tx.clone();
        let backends = Arc::clone(&self.backends);
        let which = self.which.clone();
        let job_hook = self.job_hook.clone();

        let spawned = thread::Builder::new()
            .name("ab-ingest".to_string())
            .spawn(move || {
                let mut reply = ReplyGuard { id, tx: Some(tx) };
                if let Some(hook) = &job_hook {
                    hook(id);
                }
                let outcome = match job {
                    IngestJob::Clipboard => {
                        clipboard_job(&env, &backends, which.as_ref(), deadline)
                    }
                    IngestJob::Path { path, raw } => path_job(&path, raw),
                };
                reply.send(outcome);
            });
        if spawned.is_err() {
            return Err("Failed to start attachment reader".to_string());
        }
        self.in_flight.insert(id, Pending { kind, deadline });
        Ok(id)
    }

    /// Drains finished results (ignoring late results for abandoned requests) and applies the
    /// watchdog to requests still silent past `deadline + watchdog_grace`.
    pub fn poll(&mut self, now: Instant) -> Vec<IngestOutcome> {
        let mut out = Vec::new();
        loop {
            match self.rx.try_recv() {
                Ok((id, outcome)) => {
                    if self.in_flight.remove(&id).is_some() {
                        out.push(outcome);
                    } else {
                        self.abandoned.remove(&id);
                    }
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    // Unreachable while we hold `tx`; recover rather than stay busy forever.
                    for _ in self.in_flight.drain() {
                        out.push(IngestOutcome::Unavailable(WORKER_FAILED.to_string()));
                    }
                    break;
                }
            }
        }

        let mut expired: Vec<(u64, JobKind)> = self
            .in_flight
            .iter()
            .filter(|(_, p)| now > p.deadline + self.watchdog_grace)
            .map(|(&id, p)| (id, p.kind))
            .collect();
        expired.sort_by_key(|(id, _)| *id);
        for (id, kind) in expired {
            self.in_flight.remove(&id);
            self.abandoned.insert(id);
            out.push(IngestOutcome::Unavailable(match kind {
                JobKind::Clipboard => TIMED_OUT.to_string(),
                JobKind::Path => "File read timed out".to_string(),
            }));
        }
        out
    }
}

fn clipboard_job(
    env: &EnvSnapshot,
    cache: &Mutex<Option<Vec<Backend>>>,
    which: Option<&WhichFn>,
    deadline: Instant,
) -> IngestOutcome {
    // Never hold the lock across I/O.
    let cached = cache.lock().ok().and_then(|g| g.clone());
    let backends = match cached {
        Some(b) => b,
        None => {
            let found = select_backends(env, |name| match which {
                Some(w) => w(name),
                None => find_in_path(name, env.path.as_deref(), deadline),
            });
            if Instant::now() >= deadline {
                // Possibly partial: do not cache.
                return IngestOutcome::Unavailable(TIMED_OUT.to_string());
            }
            if let Ok(mut g) = cache.lock() {
                *g = Some(found.clone());
            }
            found
        }
    };
    if backends.is_empty() {
        return IngestOutcome::Unavailable(no_tool_message(env));
    }
    read_clipboard(&backends, deadline)
}

fn path_job(path: &Path, raw: String) -> IngestOutcome {
    match load_image_file(path, MAX_IMAGE_BYTES) {
        Ok(img) => IngestOutcome::Image {
            bytes: img.bytes,
            ext: img.ext,
            name: Some(img.name),
        },
        Err(LoadError::TooLarge) => IngestOutcome::TooLarge,
        Err(_) => IngestOutcome::Text(raw),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR";

    fn env(wayland: bool, display: bool, macos: bool) -> EnvSnapshot {
        EnvSnapshot {
            path: Some(OsString::from("/snapshot/bin")),
            wayland_display: wayland,
            display,
            macos,
        }
    }

    fn which_all(name: &str) -> Option<PathBuf> {
        Some(PathBuf::from(format!("/bin/{name}")))
    }

    #[test]
    fn select_backends_across_env_combinations() {
        assert_eq!(
            select_backends(&env(true, true, false), which_all),
            vec![
                Backend::WlPaste("/bin/wl-paste".into()),
                Backend::Xclip("/bin/xclip".into())
            ]
        );
        assert_eq!(
            select_backends(&env(true, false, false), which_all),
            vec![Backend::WlPaste("/bin/wl-paste".into())]
        );
        assert_eq!(
            select_backends(&env(false, true, false), |n| (n == "xsel")
                .then(|| PathBuf::from("/bin/xsel"))),
            vec![Backend::Xsel("/bin/xsel".into())]
        );
        assert!(select_backends(&env(false, false, false), which_all).is_empty());
        assert!(select_backends(&env(true, true, false), |_| None).is_empty());
        assert_eq!(
            select_backends(&env(false, false, true), which_all),
            vec![
                Backend::Pngpaste("/bin/pngpaste".into()),
                Backend::Osascript("/bin/osascript".into()),
                Backend::Pbpaste("/bin/pbpaste".into())
            ]
        );
    }

    #[test]
    fn select_backends_only_consults_which_and_detection_uses_snapshot_path() {
        let calls = AtomicUsize::new(0);
        let _ = select_backends(&env(true, true, false), |_| {
            calls.fetch_add(1, Ordering::SeqCst);
            None
        });
        // wl-paste, xclip, xsel.
        assert_eq!(calls.load(Ordering::SeqCst), 3);

        let dir = tempfile::tempdir().unwrap();
        let tool = dir.path().join("wl-paste");
        std::fs::write(&tool, "#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let far = Instant::now() + Duration::from_secs(5);
        let snap_path = std::env::join_paths([Path::new("/nonexistent-ab"), dir.path()]).unwrap();
        assert_eq!(
            find_in_path("wl-paste", Some(&snap_path), far),
            Some(tool.clone())
        );
        assert_eq!(find_in_path("xclip", Some(&snap_path), far), None);
        assert_eq!(find_in_path("wl-paste", None, far), None);
        // Past the deadline, lookups report "not found" without touching the filesystem.
        assert_eq!(
            find_in_path("wl-paste", Some(&snap_path), Instant::now()),
            None
        );
    }

    #[test]
    fn mime_preference_and_empty_stderr_patterns() {
        assert_eq!(
            pick_image_mime("text/plain\nimage/gif\nimage/png\n"),
            Some("image/png")
        );
        assert_eq!(
            pick_image_mime("TARGETS\nimage/jpeg\nimage/webp"),
            Some("image/jpeg")
        );
        assert_eq!(pick_image_mime("UTF8_STRING\ntext/plain"), None);

        assert!(stderr_means_empty(Tool::WlPaste, b"No selection\n"));
        assert!(stderr_means_empty(Tool::WlPaste, b"Nothing is copied\n"));
        assert!(stderr_means_empty(
            Tool::WlPaste,
            b"No suitable type of content copied\n"
        ));
        assert!(!stderr_means_empty(
            Tool::WlPaste,
            b"Failed to connect to a Wayland server\n"
        ));
        assert!(stderr_means_empty(
            Tool::Xclip,
            b"Error: target image/png not available\n"
        ));
        assert!(!stderr_means_empty(
            Tool::Xclip,
            b"Error: Can't open display\n"
        ));
        assert!(!stderr_means_empty(Tool::Other, b"No selection"));

        let long = "x".repeat(300);
        assert_eq!(
            first_stderr_line(format!("\n  {long}\nmore").as_bytes()).len(),
            120
        );
    }

    #[test]
    fn osascript_hex_parsing_and_caps() {
        let mut hex = String::from("«data PNGf");
        for b in PNG {
            hex.push_str(&format!("{b:02X}"));
        }
        hex.push_str("»\n");
        assert_eq!(parse_osascript_png_hex(hex.as_bytes()), Some(PNG.to_vec()));
        assert_eq!(parse_osascript_png_hex("«data PNGf89504»".as_bytes()), None);
        assert_eq!(parse_osascript_png_hex("«data PNGfZZ»".as_bytes()), None);
        assert_eq!(parse_osascript_png_hex(b"garbage"), None);
        assert_eq!(parse_osascript_png_hex("«data PNGf»".as_bytes()), None);

        assert_eq!(osascript_cap(MAX_IMAGE_BYTES), 2 * MAX_IMAGE_BYTES + 64);
        assert!(osascript_cap(MAX_IMAGE_BYTES) >= hex_len_for(MAX_IMAGE_BYTES));

        assert_eq!(
            decode_osascript_image(hex.as_bytes(), PNG.len()),
            Step::Image(PNG.to_vec(), "png")
        );
        assert_eq!(
            decode_osascript_image(hex.as_bytes(), PNG.len() - 1),
            Step::TooLarge
        );
    }

    fn hex_len_for(decoded: usize) -> usize {
        "«data PNGf»\n".len() + decoded * 2
    }

    #[test]
    fn clipboard_text_that_is_an_image_path_loads_the_image() {
        let dir = tempfile::tempdir().unwrap();
        let png = dir.path().join("dropped.png");
        std::fs::write(&png, PNG).unwrap();
        let far = Instant::now() + Duration::from_secs(5);
        assert_eq!(
            finish_text(png.display().to_string(), far, MAX_IMAGE_BYTES),
            IngestOutcome::Image {
                bytes: PNG.to_vec(),
                ext: "png",
                name: Some("dropped.png".to_string())
            }
        );
        assert_eq!(
            finish_text(png.display().to_string(), far, 4),
            IngestOutcome::TooLarge
        );
        let missing = dir.path().join("missing.png").display().to_string();
        assert_eq!(
            finish_text(missing.clone(), far, MAX_IMAGE_BYTES),
            IngestOutcome::Text(missing)
        );
        assert_eq!(
            finish_text(String::new(), far, MAX_IMAGE_BYTES),
            IngestOutcome::Empty
        );
        assert_eq!(
            finish_text("  ".to_string(), far, MAX_IMAGE_BYTES),
            IngestOutcome::Text("  ".to_string())
        );
    }

    #[test]
    fn path_job_maps_load_results() {
        let dir = tempfile::tempdir().unwrap();
        let png = dir.path().join("a.png");
        std::fs::write(&png, PNG).unwrap();
        assert!(matches!(
            path_job(&png, "raw".into()),
            IngestOutcome::Image { ext: "png", .. }
        ));
        assert_eq!(
            path_job(&dir.path().join("nope.png"), "raw text".into()),
            IngestOutcome::Text("raw text".into())
        );
    }

    #[cfg(unix)]
    mod unix_tests {
        use super::super::*;
        use super::PNG;
        use std::process::Command;
        use std::sync::mpsc;

        /// Tolerance added to every injected budget for CI noise.
        const TOLERANCE: Duration = Duration::from_millis(400);
        /// Independent harness bound: a `run_capped` regression fails instead of hanging.
        const HARNESS_LIMIT: Duration = Duration::from_secs(10);

        /// Runs `f` on a helper thread and panics if it does not finish within `limit`.
        fn bounded<T: Send + 'static>(
            limit: Duration,
            f: impl FnOnce() -> T + Send + 'static,
        ) -> T {
            let (tx, rx) = mpsc::channel();
            thread::spawn(move || {
                let _ = tx.send(f());
            });
            rx.recv_timeout(limit)
                .expect("harness timeout: operation did not return (run_capped regression?)")
        }

        /// Records PIDs written by a fake child and SIGKILLs them on drop, so cleanup happens
        /// even when an assertion fails. Only this test's recorded PIDs are ever touched.
        struct PidFile {
            _dir: tempfile::TempDir,
            path: PathBuf,
        }

        impl PidFile {
            fn new() -> Self {
                let dir = tempfile::tempdir().unwrap();
                let path = dir.path().join("pids");
                Self { _dir: dir, path }
            }

            fn read(&self) -> Vec<u32> {
                std::fs::read_to_string(&self.path)
                    .unwrap_or_default()
                    .split_inclusive('\n')
                    .filter(|l| l.ends_with('\n'))
                    .filter_map(|l| l.trim().parse().ok())
                    .collect()
            }

            /// Waits until at least `n` complete PID records exist.
            fn wait_for(&self, n: usize) -> Vec<u32> {
                let until = Instant::now() + Duration::from_secs(3);
                loop {
                    let pids = self.read();
                    if pids.len() >= n {
                        return pids;
                    }
                    assert!(
                        Instant::now() < until,
                        "expected {n} PID records, got {pids:?}"
                    );
                    thread::sleep(Duration::from_millis(5));
                }
            }
        }

        impl Drop for PidFile {
            fn drop(&mut self) {
                for pid in self.read() {
                    if !is_terminated(pid) {
                        unsafe {
                            libc::kill(pid as i32, libc::SIGKILL);
                        }
                    }
                }
            }
        }

        /// Zombie-aware liveness check (mirrors the `runner.rs` test helper).
        fn is_terminated(pid: u32) -> bool {
            #[cfg(target_os = "linux")]
            {
                match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
                    Err(_) => true,
                    Ok(stat) => stat
                        .rsplit_once(") ")
                        .map(|(_, rest)| rest.starts_with('Z'))
                        .unwrap_or(false),
                }
            }
            #[cfg(not(target_os = "linux"))]
            {
                let out = Command::new("ps")
                    .args(["-o", "stat=", "-p", &pid.to_string()])
                    .output()
                    .unwrap();
                let st = String::from_utf8_lossy(&out.stdout).trim().to_string();
                st.is_empty() || st.starts_with('Z')
            }
        }

        fn assert_all_terminated(pids: &[u32]) {
            let until = Instant::now() + Duration::from_secs(1);
            for &pid in pids {
                while !is_terminated(pid) {
                    assert!(Instant::now() < until, "pid {pid} still alive");
                    thread::sleep(Duration::from_millis(10));
                }
            }
        }

        fn sh(script: &str, pidfile: &Path) -> Command {
            let mut cmd = Command::new("sh");
            cmd.arg("-c").arg(script).env("PIDFILE", pidfile);
            cmd
        }

        /// Runs `run_capped` on a helper thread, synchronizes on `expected_pids` records, and
        /// returns `(result, elapsed, pids)` under the harness bound.
        fn run_flood(
            script: &str,
            budget: Duration,
            max_stdout: usize,
            expected_pids: usize,
            pidfile: &PidFile,
        ) -> (Result<Captured, CmdError>, Duration, Vec<u32>) {
            let mut cmd = sh(script, &pidfile.path);
            let (tx, rx) = mpsc::channel();
            thread::spawn(move || {
                let start = Instant::now();
                let res = run_capped(&mut cmd, start + budget, max_stdout, 4096);
                let _ = tx.send((res, start.elapsed()));
            });
            let pids = pidfile.wait_for(expected_pids);
            let (res, elapsed) = rx
                .recv_timeout(HARNESS_LIMIT)
                .expect("harness timeout: run_capped did not return");
            (res, elapsed, pids)
        }

        #[test]
        fn run_capped_basics() {
            let start = Instant::now();
            let res = bounded(HARNESS_LIMIT, move || {
                run_capped(
                    Command::new("sleep").arg("5"),
                    Instant::now() + Duration::from_millis(300),
                    1024,
                    4096,
                )
            });
            assert_eq!(res.unwrap_err(), CmdError::Timeout);
            assert!(start.elapsed() < Duration::from_millis(300) + TOLERANCE);

            let res = bounded(HARNESS_LIMIT, || {
                run_capped(
                    Command::new("head").args(["-c", "200000", "/dev/zero"]),
                    Instant::now() + Duration::from_secs(5),
                    100_000,
                    4096,
                )
            });
            assert_eq!(res.unwrap_err(), CmdError::TooLarge);

            let ok = bounded(HARNESS_LIMIT, || {
                run_capped(
                    Command::new("head").args(["-c", "200000", "/dev/zero"]),
                    Instant::now() + Duration::from_secs(5),
                    1024 * 1024,
                    4096,
                )
            })
            .unwrap();
            assert_eq!(ok.stdout.len(), 200_000);
            assert!(ok.status.success());

            let res = run_capped(
                &mut Command::new("/nonexistent/ab-clipboard-tool"),
                Instant::now() + Duration::from_secs(1),
                1024,
                4096,
            );
            assert_eq!(res.unwrap_err(), CmdError::NotFound);

            let big_err = bounded(HARNESS_LIMIT, || {
                run_capped(
                    Command::new("sh").args(["-c", "head -c 10000 /dev/zero | tr '\\0' e >&2"]),
                    Instant::now() + Duration::from_secs(5),
                    1024,
                    4096,
                )
            })
            .unwrap();
            assert_eq!(big_err.stderr.len(), 4096);

            let failed = bounded(HARNESS_LIMIT, || {
                run_capped(
                    Command::new("sh").args(["-c", "echo oops >&2; exit 3"]),
                    Instant::now() + Duration::from_secs(5),
                    1024,
                    4096,
                )
            })
            .unwrap();
            assert_eq!(failed.status.code(), Some(3));
            assert_eq!(failed.stderr, b"oops\n");
        }

        #[test]
        fn stderr_flood_times_out_within_budget() {
            let pidfile = PidFile::new();
            let budget = Duration::from_millis(300);
            let (res, elapsed, pids) = run_flood(
                "echo $$ > \"$PIDFILE\"; exec yes floodfloodflood >&2",
                budget,
                1024 * 1024,
                1,
                &pidfile,
            );
            assert_eq!(res.unwrap_err(), CmdError::Timeout);
            assert!(elapsed >= budget, "{elapsed:?}");
            assert!(elapsed < budget + TOLERANCE, "{elapsed:?}");
            assert_all_terminated(&pids);
        }

        #[test]
        fn stderr_flood_with_stdout_trickle_times_out_and_kills_group() {
            let pidfile = PidFile::new();
            let budget = Duration::from_millis(300);
            let (res, elapsed, pids) = run_flood(
                "echo $$ > \"$PIDFILE\"; yes >&2 & echo $! >> \"$PIDFILE\"; \
                 while :; do printf ab; sleep 0.005; done",
                budget,
                1024 * 1024,
                2,
                &pidfile,
            );
            assert_eq!(res.unwrap_err(), CmdError::Timeout);
            assert!(elapsed >= budget, "{elapsed:?}");
            assert!(elapsed < budget + TOLERANCE, "{elapsed:?}");
            assert_eq!(pids.len(), 2);
            assert_all_terminated(&pids);
        }

        #[test]
        fn stdout_cap_is_enforced_while_stderr_floods() {
            let pidfile = PidFile::new();
            let (res, elapsed, pids) = run_flood(
                "echo $$ > \"$PIDFILE\"; yes >&2 & echo $! >> \"$PIDFILE\"; \
                 head -c 200000 /dev/zero; sleep 30",
                Duration::from_secs(2),
                100_000,
                2,
                &pidfile,
            );
            assert_eq!(res.unwrap_err(), CmdError::TooLarge);
            assert!(elapsed < Duration::from_secs(1), "{elapsed:?}");
            assert_all_terminated(&pids);
        }

        #[test]
        fn post_exit_grace_drain_is_bounded_despite_stderr_flood() {
            let pidfile = PidFile::new();
            let (res, elapsed, pids) = run_flood(
                "yes >&2 & echo $! > \"$PIDFILE\"; printf '\\211PNG\\r\\n\\032\\n'",
                Duration::from_secs(2),
                1024 * 1024,
                1,
                &pidfile,
            );
            let captured = res.expect("parent exited; captured output");
            assert_eq!(captured.stdout, b"\x89PNG\r\n\x1a\n");
            assert!(captured.status.success());
            assert!(
                elapsed < Duration::from_millis(100) + TOLERANCE,
                "{elapsed:?}"
            );
            assert_all_terminated(&pids);
        }

        #[test]
        fn parent_exit_with_descendant_holding_stdout_returns_promptly() {
            let pidfile = PidFile::new();
            let (res, elapsed, pids) = run_flood(
                "sleep 30 & echo $! > \"$PIDFILE\"; printf '\\211PNG\\r\\n\\032\\n'",
                Duration::from_secs(5),
                1024 * 1024,
                1,
                &pidfile,
            );
            assert_eq!(res.unwrap().stdout, b"\x89PNG\r\n\x1a\n");
            assert!(
                elapsed < Duration::from_millis(100) + TOLERANCE,
                "{elapsed:?}"
            );
            assert_all_terminated(&pids);
        }

        fn sleeper(pidfile: &Path) -> Backend {
            Backend::Raw(vec![
                "sh".into(),
                "-c".into(),
                format!("echo $$ >> '{}'; exec sleep 5", pidfile.display()),
            ])
        }

        #[test]
        fn stalled_fallbacks_share_one_absolute_deadline() {
            let pidfile = PidFile::new();
            let backends = vec![
                sleeper(&pidfile.path),
                sleeper(&pidfile.path),
                sleeper(&pidfile.path),
            ];
            let budget = Duration::from_millis(600);
            let start = Instant::now();
            let outcome = bounded(HARNESS_LIMIT, move || {
                read_clipboard(&backends, Instant::now() + budget)
            });
            let elapsed = start.elapsed();
            assert_eq!(outcome, IngestOutcome::Unavailable(TIMED_OUT.to_string()));
            assert!(elapsed < budget + TOLERANCE, "{elapsed:?}");
            // The first probe takes 500ms of the 600ms budget; the second gets the remainder.
            let pids = pidfile.wait_for(2);
            assert_all_terminated(&pids);
        }

        fn wait_outcomes(worker: &mut IngestWorker, n: usize) -> Vec<IngestOutcome> {
            let until = Instant::now() + HARNESS_LIMIT;
            let mut got = Vec::new();
            while got.len() < n {
                got.extend(worker.poll(Instant::now()));
                assert!(
                    Instant::now() < until,
                    "harness timeout waiting for outcomes"
                );
                thread::sleep(Duration::from_millis(5));
            }
            got
        }

        fn no_display_env() -> EnvSnapshot {
            EnvSnapshot {
                path: None,
                wayland_display: false,
                display: false,
                macos: false,
            }
        }

        #[test]
        fn worker_repeated_failures_then_retry_succeeds() {
            let pidfile = PidFile::new();
            let mut worker = IngestWorker::with_hooks(
                Some(vec![sleeper(&pidfile.path)]),
                None,
                Some(no_display_env()),
                Duration::from_millis(300),
                None,
                Duration::from_millis(200),
            );
            for i in 0..3 {
                let t = Instant::now();
                worker.submit(IngestJob::Clipboard).unwrap();
                assert!(t.elapsed() < Duration::from_millis(50));
                assert!(worker.busy());
                assert_eq!(
                    worker.submit(IngestJob::Clipboard).unwrap_err(),
                    "Clipboard read already in progress"
                );
                let out = wait_outcomes(&mut worker, 1);
                assert_eq!(
                    out,
                    vec![IngestOutcome::Unavailable(TIMED_OUT.to_string())],
                    "request {i}"
                );
                assert!(!worker.busy());
                assert!(worker.abandoned.is_empty());
            }
            let pids = pidfile.wait_for(3);
            assert_all_terminated(&pids);

            let mut png_printf = String::from("printf '");
            for b in PNG {
                png_printf.push_str(&format!("\\{b:03o}"));
            }
            png_printf.push('\'');
            worker.set_backends(vec![Backend::Raw(vec![
                "sh".into(),
                "-c".into(),
                png_printf,
            ])]);
            worker.submit(IngestJob::Clipboard).unwrap();
            assert_eq!(
                wait_outcomes(&mut worker, 1),
                vec![IngestOutcome::Image {
                    bytes: PNG.to_vec(),
                    ext: "png",
                    name: None
                }]
            );
        }

        #[test]
        fn worker_submit_never_blocks_on_detection_and_watchdog_abandons() {
            let (release_tx, release_rx) = mpsc::channel::<()>();
            let release_rx = Arc::new(Mutex::new(release_rx));
            let calls = Arc::new(AtomicUsize::new(0));
            let calls_hook = Arc::clone(&calls);
            let which: WhichFn = Arc::new(move |_name: &str| {
                calls_hook.fetch_add(1, Ordering::SeqCst);
                // Blocks like a `metadata` call on a stalled PATH mount until released.
                let _ = release_rx.lock().unwrap().recv();
                None
            });
            let mut worker = IngestWorker::with_hooks(
                None,
                Some(which),
                Some(EnvSnapshot {
                    path: None,
                    wayland_display: true,
                    display: true,
                    macos: false,
                }),
                Duration::from_millis(100),
                None,
                Duration::from_millis(200),
            );
            let t = Instant::now();
            let id = worker.submit(IngestJob::Clipboard).unwrap();
            assert!(t.elapsed() < Duration::from_millis(50));
            assert!(worker.busy());

            // Before deadline + grace, nothing is reported.
            assert!(worker.poll(Instant::now()).is_empty());
            thread::sleep(Duration::from_millis(320));
            let out = worker.poll(Instant::now());
            assert_eq!(out, vec![IngestOutcome::Unavailable(TIMED_OUT.to_string())]);
            assert!(worker.abandoned.contains(&id));
            assert!(!worker.busy());
            assert!(calls.load(Ordering::SeqCst) >= 1);

            // Release the hook; the late result clears the abandoned id and is ignored.
            drop(release_tx);
            let until = Instant::now() + Duration::from_secs(2);
            while !worker.abandoned.is_empty() {
                assert!(
                    worker.poll(Instant::now()).is_empty(),
                    "late result ignored"
                );
                assert!(Instant::now() < until, "job thread did not finish");
                thread::sleep(Duration::from_millis(5));
            }
            // The timed-out partial detection was not cached.
            assert!(worker.backends.lock().unwrap().is_none());
        }

        #[test]
        fn worker_panicking_job_reports_failure_and_clears_in_flight() {
            let hook: JobHook = Arc::new(|_| panic!("injected job panic"));
            let mut worker = IngestWorker::with_hooks(
                Some(Vec::new()),
                None,
                Some(no_display_env()),
                Duration::from_secs(2),
                Some(hook),
                Duration::from_millis(200),
            );
            worker.submit(IngestJob::Clipboard).unwrap();
            assert_eq!(
                wait_outcomes(&mut worker, 1),
                vec![IngestOutcome::Unavailable(WORKER_FAILED.to_string())]
            );
            assert!(!worker.busy());
        }

        #[test]
        fn worker_watchdog_abandons_stuck_path_reads_and_caps_admission() {
            let (release_tx, release_rx) = mpsc::channel::<()>();
            let release_rx = Arc::new(Mutex::new(release_rx));
            let hook: JobHook = Arc::new(move |_| {
                let _ = release_rx.lock().unwrap().recv();
            });
            let mut worker = IngestWorker::with_hooks(
                Some(Vec::new()),
                None,
                Some(no_display_env()),
                Duration::from_millis(100),
                Some(hook),
                Duration::from_millis(200),
            );
            let job = |raw: &str| IngestJob::Path {
                path: PathBuf::from("/nonexistent/ab-test.png"),
                raw: raw.to_string(),
            };
            worker.submit(job("a")).unwrap();
            worker.submit(job("b")).unwrap();
            thread::sleep(Duration::from_millis(320));
            let out = worker.poll(Instant::now());
            assert_eq!(
                out,
                vec![
                    IngestOutcome::Unavailable("File read timed out".to_string()),
                    IngestOutcome::Unavailable("File read timed out".to_string())
                ]
            );
            assert_eq!(worker.abandoned.len(), 2);
            assert_eq!(worker.submit(job("c")).unwrap_err(), STUCK_NOTICE);
            assert_eq!(
                worker.submit(IngestJob::Clipboard).unwrap_err(),
                STUCK_NOTICE
            );

            drop(release_tx);
            let until = Instant::now() + Duration::from_secs(2);
            while !worker.abandoned.is_empty() {
                assert!(
                    worker.poll(Instant::now()).is_empty(),
                    "late results ignored"
                );
                assert!(Instant::now() < until, "job threads did not finish");
                thread::sleep(Duration::from_millis(5));
            }
            worker.submit(job("raw text")).unwrap();
            assert_eq!(
                wait_outcomes(&mut worker, 1),
                vec![IngestOutcome::Text("raw text".to_string())]
            );
        }

        #[test]
        fn worker_caps_concurrent_path_jobs() {
            let (release_tx, release_rx) = mpsc::channel::<()>();
            let release_rx = Arc::new(Mutex::new(release_rx));
            let hook: JobHook = Arc::new(move |_| {
                let _ = release_rx.lock().unwrap().recv();
            });
            let mut worker = IngestWorker::with_hooks(
                Some(Vec::new()),
                None,
                Some(no_display_env()),
                Duration::from_secs(5),
                Some(hook),
                Duration::from_secs(5),
            );
            let job = || IngestJob::Path {
                path: PathBuf::from("/nonexistent/ab-test.png"),
                raw: "r".to_string(),
            };
            for _ in 0..MAX_PATH_JOBS {
                worker.submit(job()).unwrap();
            }
            assert!(worker.submit(job()).is_err());
            drop(release_tx);
            assert_eq!(
                wait_outcomes(&mut worker, MAX_PATH_JOBS).len(),
                MAX_PATH_JOBS
            );
            assert!(!worker.busy());
        }

        #[test]
        fn worker_reports_missing_tools_without_probing() {
            let mut worker = IngestWorker::with_hooks(
                None,
                Some(Arc::new(|_: &str| None)),
                Some(no_display_env()),
                Duration::from_secs(2),
                None,
                Duration::from_millis(200),
            );
            worker.submit(IngestJob::Clipboard).unwrap();
            let out = wait_outcomes(&mut worker, 1);
            assert!(
                matches!(&out[0], IngestOutcome::Unavailable(m) if m.contains("No graphical clipboard")),
                "{out:?}"
            );
        }
    }
}
