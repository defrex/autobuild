//! pty acceptance harness for the live TUI's OSC 11 / OSC 4;6 color probe (T-53).
//!
//! Each scenario runs the real `ab ui` binary on the slave side of a 120x40 pty against a
//! showcase fixture board (whose active Director turn redraws the `●` pulse about every
//! 50ms). The test plays the terminal: it watches for the query bytes (**Q**), answers (or
//! not) according to the scenario, types keys after the first frame, decodes truecolor `●`
//! samples from the output, and finally checks the posted `#general` body.
//!
//! The harness assumes nothing about how master writes are split or merged into child
//! reads; every script is decoding-independent by construction (see the plan, §5.2).
#![cfg(target_os = "linux")]

use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::os::fd::{FromRawFd, OwnedFd};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ExitStatus, Stdio};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use autobuild::board::Board;
use autobuild::config::board_db_path;
use autobuild::fixtures::{FixtureScenario, FixtureWorkspace};
use tempfile::TempDir;

mod support;

type Rgb = (u8, u8, u8);

const QUERIES: &[u8] = b"\x1b]11;?\x07\x1b]4;6;?\x07";
const CY_BEL: &[u8] = b"\x1b]4;6;rgb:1e1e/6464/c8c8\x07";
const CY_ST: &[u8] = b"\x1b]4;6;rgb:1e1e/6464/c8c8\x1b\\";
const BG_BEL: &[u8] = b"\x1b]11;rgb:1010/1010/1010\x07";
const BG_ST: &[u8] = b"\x1b]11;rgb:1010/1010/1010\x1b\\";
const CTRL_C: &[u8] = b"\x03";

/// Default muted teal (no usable Cyan reply).
const SEG_T: (Rgb, Rgb) = ((72, 112, 108), (145, 210, 205));
/// Cyan + background answered.
const SEG_D: (Rgb, Rgb) = ((23, 58, 108), (30, 100, 200));
/// Cyan only.
const SEG_DC: (Rgb, Rgb) = ((15, 50, 100), (30, 100, 200));

const EXIT_TIMEOUT: Duration = Duration::from_secs(10);

fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

fn sleep_ms(n: u64) {
    thread::sleep(ms(n));
}

/// Limits concurrently running pty sessions so timing-sensitive scenarios are not starved
/// when cargo runs the tests in parallel.
fn session_slot() -> SlotGuard {
    static SLOTS: OnceLock<(Mutex<usize>, Condvar)> = OnceLock::new();
    let (lock, cvar) = SLOTS.get_or_init(|| (Mutex::new(3), Condvar::new()));
    let mut free = lock.lock().unwrap_or_else(|e| e.into_inner());
    while *free == 0 {
        free = cvar.wait(free).unwrap_or_else(|e| e.into_inner());
    }
    *free -= 1;
    SlotGuard {
        slots: (lock, cvar),
    }
}

struct SlotGuard {
    slots: (&'static Mutex<usize>, &'static Condvar),
}

impl Drop for SlotGuard {
    fn drop(&mut self) {
        let mut free = self.slots.0.lock().unwrap_or_else(|e| e.into_inner());
        *free += 1;
        self.slots.1.notify_one();
    }
}

fn stub_path_dir() -> &'static Path {
    static DIR: OnceLock<TempDir> = OnceLock::new();
    DIR.get_or_init(|| {
        use std::os::unix::fs::PermissionsExt;
        let dir = TempDir::new().unwrap();
        for name in ["claude", "codex", "agy"] {
            let p = dir.path().join(name);
            fs::write(
                &p,
                "#!/bin/sh\necho \"unexpected runner $0\" >&2\nexit 97\n",
            )
            .unwrap();
            fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
        }
        dir
    })
    .path()
}

type OutLog = Arc<Mutex<Vec<(Instant, Vec<u8>)>>>;

struct Session {
    fixture: FixtureWorkspace,
    child: Child,
    master: Option<File>,
    log: OutLog,
    reader: Option<JoinHandle<()>>,
    spawned: Instant,
    _slot: SlotGuard,
}

struct Opts<'a> {
    colorterm: bool,
    extra_args: &'a [&'a str],
    close_master_first: bool,
    /// Extra child env, applied after the harness defaults (so it can override them).
    env: Vec<(OsString, OsString)>,
    env_remove: &'a [&'a str],
    /// Directory placed first on the child's PATH.
    path_prepend: Option<PathBuf>,
}

impl Default for Opts<'_> {
    fn default() -> Self {
        Self {
            colorterm: true,
            extra_args: &[],
            close_master_first: false,
            env: Vec::new(),
            env_remove: &[],
            path_prepend: None,
        }
    }
}

impl Session {
    fn start() -> Self {
        Self::start_with(Opts::default())
    }

    fn start_with(opts: Opts<'_>) -> Self {
        let slot = session_slot();
        let fixture = FixtureWorkspace::create(FixtureScenario::Showcase, false).unwrap();
        let root = fixture.repo_root().to_path_buf();

        let (mut master_fd, mut slave_fd) = (-1, -1);
        let ws = libc::winsize {
            ws_row: 40,
            ws_col: 120,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        // SAFETY: openpty writes two fds into the provided out-params.
        let rc = unsafe {
            libc::openpty(
                &mut master_fd,
                &mut slave_fd,
                std::ptr::null_mut(),
                std::ptr::null(),
                &ws,
            )
        };
        assert_eq!(rc, 0, "openpty failed");
        // The child must not inherit the master, or closing it would never hang up the pty.
        // SAFETY: plain fcntl on an fd we own.
        unsafe { libc::fcntl(master_fd, libc::F_SETFD, libc::FD_CLOEXEC) };
        // SAFETY: both fds were just returned by openpty and are owned here.
        let master = unsafe { OwnedFd::from_raw_fd(master_fd) };
        let slave = unsafe { OwnedFd::from_raw_fd(slave_fd) };

        let mut cmd = support::ab_command(&PathBuf::from(env!("CARGO_BIN_EXE_ab")), &root);
        let mut dirs: Vec<PathBuf> = opts.path_prepend.iter().cloned().collect();
        dirs.push(stub_path_dir().to_path_buf());
        if let Some(p) = std::env::var_os("PATH") {
            dirs.extend(std::env::split_paths(&p));
        }
        let path = std::env::join_paths(dirs).unwrap();
        cmd.arg("ui")
            .args(opts.extra_args)
            .env("PATH", path)
            .env("TERM", "xterm-256color")
            .env_remove("COLORTERM")
            // crossterm drops all SGR colour when NO_COLOR is set; the scenarios sample RGB
            // pulse cells, so a NO_COLOR parent must not leak into the child.
            .env_remove("NO_COLOR")
            .stdin(Stdio::from(slave.try_clone().unwrap()))
            .stdout(Stdio::from(slave.try_clone().unwrap()))
            .stderr(Stdio::from(slave.try_clone().unwrap()));
        if opts.colorterm {
            cmd.env("COLORTERM", "truecolor");
        }
        for k in opts.env_remove {
            cmd.env_remove(k);
        }
        cmd.envs(opts.env.iter().map(|(k, v)| (k, v)));
        // SAFETY: only async-signal-safe libc calls between fork and exec.
        unsafe {
            cmd.pre_exec(|| {
                if libc::setsid() < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                if libc::ioctl(0, libc::TIOCSCTTY as _, 0) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }

        let master_file = File::from(master);
        let reader_file = master_file.try_clone().unwrap();
        let log: OutLog = Arc::new(Mutex::new(Vec::new()));
        let spawned = Instant::now();
        let child = cmd.spawn().expect("spawn ab ui");
        drop(slave);
        let (mut master, mut reader_file) = (Some(master_file), Some(reader_file));
        if opts.close_master_first {
            // Hang up the terminal before the TUI has finished starting.
            master = None;
            reader_file = None;
        }

        let reader = reader_file.map(|mut f| {
            let log = Arc::clone(&log);
            thread::spawn(move || {
                let mut buf = [0u8; 4096];
                loop {
                    match f.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            let now = Instant::now();
                            log.lock().unwrap().push((now, buf[..n].to_vec()));
                        }
                    }
                }
            })
        });

        Self {
            fixture,
            child,
            master,
            log,
            reader,
            spawned,
            _slot: slot,
        }
    }

    /// One master write; returns the instant it completed.
    fn write(&mut self, bytes: &[u8]) -> Instant {
        let m = self.master.as_mut().expect("master open");
        m.write_all(bytes).unwrap();
        m.flush().unwrap();
        Instant::now()
    }

    /// Writes each byte string as its own master write, `gap_ms` apart.
    fn type_keys(&mut self, keys: &[&[u8]], gap_ms: u64) -> Instant {
        let mut t = Instant::now();
        for k in keys {
            t = self.write(k);
            sleep_ms(gap_ms);
        }
        t
    }

    fn output(&self) -> (Vec<u8>, Vec<(usize, Instant)>) {
        let log = self.log.lock().unwrap();
        let mut bytes = Vec::new();
        let mut ends = Vec::new();
        for (t, chunk) in log.iter() {
            bytes.extend_from_slice(chunk);
            ends.push((bytes.len(), *t));
        }
        (bytes, ends)
    }

    /// Read timestamp of the chunk that completed the first occurrence of `needle`.
    fn find(&self, needle: &[u8]) -> Option<Instant> {
        let (bytes, ends) = self.output();
        let pos = bytes.windows(needle.len()).position(|w| w == needle)?;
        let last = pos + needle.len();
        ends.iter().find(|(end, _)| *end >= last).map(|(_, t)| *t)
    }

    fn wait_for(&self, needle: &[u8], timeout: Duration) -> Instant {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(t) = self.find(needle) {
                return t;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {:?}; output tail: {:?}",
                String::from_utf8_lossy(needle),
                self.tail()
            );
            sleep_ms(2);
        }
    }

    fn tail(&self) -> String {
        let (bytes, _) = self.output();
        let start = bytes.len().saturating_sub(600);
        String::from_utf8_lossy(&bytes[start..]).into_owned()
    }

    /// Q: when the probe bytes were seen.
    fn q(&self) -> Instant {
        self.wait_for(QUERIES, ms(5000))
    }

    /// First frame: the Briefing pane title has been drawn.
    fn first_frame(&self) -> Instant {
        self.wait_for(b"Briefing", ms(5000))
    }

    /// Truecolor foregrounds of every `●` drawn, with read timestamps.
    fn samples(&self) -> Vec<(Instant, Rgb)> {
        let (bytes, ends) = self.output();
        let ts = |i: usize| -> Instant {
            ends.iter()
                .find(|(end, _)| *end > i)
                .map(|(_, t)| *t)
                .unwrap()
        };
        let mut out = Vec::new();
        let mut fg: Option<Rgb> = None;
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == 0x1b && bytes.get(i + 1) == Some(&b'[') {
                let mut j = i + 2;
                while j < bytes.len() && !(0x40..=0x7e).contains(&bytes[j]) {
                    j += 1;
                }
                if j < bytes.len() && bytes[j] == b'm' {
                    let params = String::from_utf8_lossy(&bytes[i + 2..j]).into_owned();
                    apply_sgr(&params, &mut fg);
                }
                i = j + 1;
                continue;
            }
            if bytes[i..].starts_with("●".as_bytes()) {
                if let Some(c) = fg {
                    out.push((ts(i), c));
                }
                i += 3;
                continue;
            }
            i += 1;
        }
        out
    }

    /// Post rule: keep the TUI alive until a truecolor `●` sample with ts ≥ `r`+200ms has
    /// been seen (≤5s), then require every such sample to lie on `seg` (±1).
    fn assert_post(&self, r: Instant, seg: (Rgb, Rgb), ctx: &str) {
        let from = r + ms(200);
        let deadline = Instant::now() + ms(5000);
        loop {
            if self.samples().iter().any(|(t, _)| *t >= from) {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "{ctx}: no post sample; {}",
                self.tail()
            );
            sleep_ms(10);
        }
        let post: Vec<Rgb> = self
            .samples()
            .into_iter()
            .filter(|(t, _)| *t >= from)
            .map(|(_, c)| c)
            .collect();
        for c in &post {
            assert!(on_segment(*c, seg), "{ctx}: sample {c:?} not on {seg:?}");
        }
    }

    /// Pre rule: at least one default-palette sample before `first_write`.
    fn assert_pre(&self, first_write: Instant, ctx: &str) {
        let pre: Vec<_> = self
            .samples()
            .into_iter()
            .filter(|(t, _)| *t < first_write)
            .collect();
        assert!(
            pre.iter().any(|(_, c)| on_segment(*c, SEG_T)),
            "{ctx}: no muted-teal sample before the first reply write: {pre:?}"
        );
    }

    fn wait_exit(&mut self, timeout: Duration) -> Option<(ExitStatus, Instant)> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(st) = self.child.try_wait().unwrap() {
                return Some((st, Instant::now()));
            }
            if Instant::now() >= deadline {
                return None;
            }
            sleep_ms(2);
        }
    }

    /// Quits with `key` and asserts a clean exit within 10s.
    fn quit(&mut self, key: &[u8]) -> Instant {
        self.write(key);
        let (st, at) = self
            .wait_exit(EXIT_TIMEOUT)
            .unwrap_or_else(|| panic!("ab ui did not exit; {}", self.tail()));
        assert!(st.success(), "exit status {st:?}; {}", self.tail());
        at
    }

    fn newest_user_post(&self) -> Option<String> {
        let board = Board::open(&board_db_path(self.fixture.repo_root())).unwrap();
        board
            .read_messages(Some("general"), None, None, 100_000)
            .unwrap()
            .into_iter()
            .rev()
            .find(|m| m.author == "user")
            .map(|m| m.body)
    }

    fn assert_body(&self, want: &str, ctx: &str) {
        assert_eq!(self.newest_user_post().as_deref(), Some(want), "{ctx}");
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        if self.child.try_wait().ok().flatten().is_none() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
        self.master = None;
        if let Some(h) = self.reader.take() {
            // The reader ends with EIO once the child side is gone.
            let _ = h.join();
        }
    }
}

fn apply_sgr(params: &str, fg: &mut Option<Rgb>) {
    let p: Vec<&str> = params.split(';').collect();
    let mut k = 0;
    while k < p.len() {
        match p[k] {
            "" | "0" | "39" => *fg = None,
            "38" if p.get(k + 1) == Some(&"2") && k + 4 < p.len() => {
                let n = |s: &str| s.parse::<u8>().unwrap_or(0);
                *fg = Some((n(p[k + 2]), n(p[k + 3]), n(p[k + 4])));
                k += 4;
            }
            "38" if p.get(k + 1) == Some(&"5") => {
                *fg = None;
                k += 2;
            }
            "48" if p.get(k + 1) == Some(&"2") => k += 4,
            "48" if p.get(k + 1) == Some(&"5") => k += 2,
            s if matches!(s.parse::<u16>(), Ok(30..=37 | 90..=97)) => *fg = None,
            _ => {}
        }
        k += 1;
    }
}

/// Whether `c` is within ±1 per channel of some point on the trough→peak segment.
fn on_segment(c: Rgb, (lo, hi): (Rgb, Rgb)) -> bool {
    (0..=2000).any(|i| {
        let t = f64::from(i) / 2000.0;
        let ch = |a: u8, b: u8, v: u8| {
            let x = (f64::from(a) + (f64::from(b) - f64::from(a)) * t).round();
            (x - f64::from(v)).abs() <= 1.0
        };
        ch(lo.0, hi.0, c.0) && ch(lo.1, hi.1, c.1) && ch(lo.2, hi.2, c.2)
    })
}

// --- Scenarios ---------------------------------------------------------------------------

#[test]
fn segments_are_distinguishable() {
    assert!(on_segment((30, 100, 200), SEG_D) && on_segment((30, 100, 200), SEG_DC));
    assert!(!on_segment((23, 58, 108), SEG_DC));
    assert!(!on_segment((145, 210, 205), SEG_D));
    let mut fg = None;
    apply_sgr("38;2;1;2;3", &mut fg);
    assert_eq!(fg, Some((1, 2, 3)));
    apply_sgr("1;38;5;6", &mut fg);
    assert_eq!(fg, None);
}

#[test]
fn s1_replies_at_q_bel() {
    let mut s = Session::start();
    s.q();
    let r = s.write(&[BG_BEL, CY_BEL].concat());
    s.first_frame();
    s.type_keys(&[b"i", b"hello", b"\r"], 20);
    s.assert_post(r, SEG_D, "S1");
    s.quit(CTRL_C);
    s.assert_body("hello", "S1");
}

#[test]
fn s2_replies_at_q_st() {
    let mut s = Session::start();
    s.q();
    let r = s.write(&[BG_ST, CY_ST].concat());
    s.first_frame();
    s.type_keys(&[b"i", b"hello", b"\r"], 20);
    s.assert_post(r, SEG_D, "S2");
    s.quit(CTRL_C);
    s.assert_body("hello", "S2");
}

#[test]
fn s3_silent_terminal_lone_user_esc() {
    let mut s = Session::start();
    s.q();
    let f = s.first_frame();
    s.type_keys(&[b"i", b"he"], 20);
    s.write(b"\x1b");
    sleep_ms(200);
    s.type_keys(&[b"i", b"llo", b"\r"], 20);
    s.assert_post(f, SEG_T, "S3");
    s.quit(b"q");
    s.assert_body("hello", "S3");
}

#[test]
fn s4_late_replies() {
    let mut s = Session::start();
    let q = s.q();
    s.first_frame();
    s.type_keys(&[b"i", b"hello", b"\r"], 10);
    let wait_until = |t: Instant| {
        if let Some(d) = t.checked_duration_since(Instant::now()) {
            thread::sleep(d);
        }
    };
    wait_until(q + ms(300));
    let first = s.write(BG_BEL);
    wait_until(q + ms(2000));
    let r = s.write(CY_BEL);
    s.assert_pre(first, "S4");
    s.assert_post(r, SEG_D, "S4");
    s.quit(CTRL_C);
    s.assert_body("hello", "S4");
}

#[test]
fn s5_replies_interleaved_with_typing() {
    let mut s = Session::start();
    s.q();
    s.first_frame();
    s.type_keys(&[b"i", b"he"], 0);
    sleep_ms(30);
    let first = s.write(BG_BEL);
    sleep_ms(30);
    s.write(b"l");
    sleep_ms(30);
    let r = s.write(CY_ST);
    sleep_ms(30);
    s.write(b"lo\r");
    s.assert_pre(first, "S5");
    s.assert_post(r, SEG_D, "S5");
    s.quit(CTRL_C);
    s.assert_body("hello", "S5");
}

fn fragments_scenario(gap_after_cyan_head: u64, ctx: &str) {
    let mut s = Session::start();
    s.q();
    s.first_frame();
    s.write(b"\x1b");
    sleep_ms(15);
    s.write(&BG_BEL[1..]);
    sleep_ms(15);
    s.write(b"\x1b]4;6;rgb:1e1e/");
    sleep_ms(gap_after_cyan_head.max(15));
    s.write(b"6464/c8c8\x1b");
    sleep_ms(15);
    let r = s.write(b"\\");
    sleep_ms(100);
    s.type_keys(&[b"i", b"hello", b"\r"], 20);
    s.assert_post(r, SEG_D, ctx);
    s.quit(CTRL_C);
    s.assert_body("hello", ctx);
}

#[test]
fn s6_fragmented_replies() {
    fragments_scenario(15, "S6");
}

#[test]
fn s6b_fragmented_replies_with_committed_gap() {
    fragments_scenario(500, "S6b");
}

#[test]
fn s7_da1_then_replies() {
    let mut s = Session::start();
    let q = s.q();
    s.write(b"\x1b[?62;22c");
    s.first_frame();
    if let Some(d) = (q + ms(500)).checked_duration_since(Instant::now()) {
        thread::sleep(d);
    }
    let r = s.write(&[CY_BEL, BG_BEL].concat());
    s.type_keys(&[b"i", b"hello", b"\r"], 20);
    s.assert_post(r, SEG_D, "S7");
    s.quit(CTRL_C);
    s.assert_body("hello", "S7");
}

#[test]
fn s8_malformed_reply_then_typing_flood() {
    let mut s = Session::start();
    s.q();
    let f = s.first_frame();
    s.write(b"i");
    sleep_ms(20);
    s.write(b"\x1b]4;6;rgb:zz\x07");
    let chunk = [b'x'; 64];
    let mut sent = 0;
    while sent < 2000 {
        let n = (2000 - sent).min(64);
        s.write(&chunk[..n]);
        sent += n;
        sleep_ms(1);
    }
    s.write(b"\r");
    s.assert_post(f, SEG_T, "S8");
    s.quit(CTRL_C);
    s.assert_body(&"x".repeat(2000), "S8");
}

#[test]
fn s8s_main_screen_esc_gap_leak_is_harmless() {
    let mut s = Session::start();
    s.q();
    let f = s.first_frame();
    s.write(b"\x1b");
    sleep_ms(200);
    s.write(b"]~~");
    sleep_ms(200);
    s.type_keys(&[b"i", b"abcd", b"\r"], 20);
    s.assert_post(f, SEG_T, "S8s");
    s.quit(CTRL_C);
    s.assert_body("abcd", "S8s");
}

#[test]
fn s9_quick_quit_with_replies_in_flight() {
    let mut s = Session::start();
    let q = s.q();
    let f = s.first_frame();
    if let Some(d) = (f + ms(20)).checked_duration_since(Instant::now()) {
        thread::sleep(d);
    }
    let ctrl_c = s.write(CTRL_C);
    if let Some(d) = (q + ms(100)).checked_duration_since(Instant::now()) {
        thread::sleep(d);
    }
    let _ = s
        .master
        .as_mut()
        .unwrap()
        .write_all(&[BG_BEL, CY_BEL].concat());
    let (st, at) = s.wait_exit(EXIT_TIMEOUT).expect("S9: no exit");
    assert!(st.success(), "S9: {st:?}");
    let bound = ctrl_c.max(q + ms(200)) + ms(250);
    assert!(at <= bound, "S9: exited {:?} after bound", at - bound);
}

#[test]
fn s10_master_closed_before_startup_exits_without_hanging() {
    let mut s = Session::start_with(Opts {
        close_master_first: true,
        ..Opts::default()
    });
    let (st, _) = s.wait_exit(EXIT_TIMEOUT).expect("S10: hung");
    assert!(!st.success(), "S10: expected an error exit, got {st:?}");
}

#[test]
fn s11_no_truecolor_never_probes() {
    let mut s = Session::start_with(Opts {
        colorterm: false,
        ..Opts::default()
    });
    s.first_frame();
    s.type_keys(&[b"i", b"hello", b"\r"], 20);
    sleep_ms(300);
    s.quit(b"q");
    s.assert_body("hello", "S11");
    let (bytes, _) = s.output();
    let has = |n: &[u8]| bytes.windows(n.len()).any(|w| w == n);
    assert!(!has(b"]11;?") && !has(b"]4;6;?"), "S11: probe sent");
    assert!(s.samples().is_empty(), "S11: truecolor dot drawn");
    assert!(has("●".as_bytes()) || has("◉".as_bytes()));
}

#[test]
fn s12_dump_frame_never_probes() {
    let mut s = Session::start_with(Opts {
        extra_args: &["--dump-frame", "120x40"],
        ..Opts::default()
    });
    let (st, _) = s.wait_exit(EXIT_TIMEOUT).expect("S12: hung");
    assert!(st.success());
    // Let the reader drain the pty.
    sleep_ms(100);
    let (bytes, _) = s.output();
    assert!(!bytes.contains(&0x1b), "S12: escape bytes in dump");
    assert!(String::from_utf8_lossy(&bytes).contains("Briefing"));
}

fn main_screen_gap_scenario(first: &[u8], rest: &[u8], ctx: &str) {
    let mut s = Session::start();
    s.q();
    s.first_frame();
    let w = s.write(first);
    sleep_ms(200);
    let r = s.write(rest);
    sleep_ms(100);
    s.type_keys(&[b"i", b"hello", b"\r"], 20);
    s.assert_pre(w, ctx);
    s.assert_post(r, SEG_DC, ctx);
    s.quit(CTRL_C);
    s.assert_body("hello", ctx);
}

#[test]
fn s13a_esc_gap_on_main_screen() {
    main_screen_gap_scenario(b"\x1b", b"]4;6;rgb:1e1e/6464/c8c8\x07", "S13a");
}

#[test]
fn s13b_mid_header_gap_on_main_screen() {
    main_screen_gap_scenario(b"\x1b]4;", b"6;rgb:1e1e/6464/c8c8\x07", "S13b");
}

#[test]
fn s13c_committed_gap_while_composing() {
    let mut s = Session::start();
    s.q();
    s.first_frame();
    s.type_keys(&[b"i", b"ab"], 20);
    let w = s.write(b"\x1b]4;6;rgb:1e1e/");
    sleep_ms(1500);
    let r = s.write(b"6464/c8c8\x07");
    s.type_keys(&[b"cd", b"\r"], 20);
    s.assert_pre(w, "S13c");
    s.assert_post(r, SEG_DC, "S13c");
    s.quit(CTRL_C);
    s.assert_body("abcd", "S13c");
}

#[test]
fn s13c2_second_committed_gap_while_composing() {
    let mut s = Session::start();
    s.q();
    s.first_frame();
    s.type_keys(&[b"i", b"ab"], 20);
    let w = s.write(b"\x1b]4;6;rgb:1e1e/");
    sleep_ms(1500);
    s.write(b"64");
    sleep_ms(1500);
    let r = s.write(b"64/c8c8\x07");
    s.type_keys(&[b"cd", b"\r"], 20);
    s.assert_pre(w, "S13c2");
    s.assert_post(r, SEG_DC, "S13c2");
    s.quit(CTRL_C);
    s.assert_body("abcd", "S13c2");
}

#[test]
fn s13d_truncated_reply_owns_following_typing() {
    let mut s = Session::start();
    s.q();
    let f = s.first_frame();
    s.type_keys(&[b"i", b"ab"], 20);
    s.write(b"\x1b]4;6;rgb:1e1e/64");
    sleep_ms(1500);
    s.type_keys(&[b"c", b"d", b"\r"], 20);
    s.assert_post(f, SEG_T, "S13d");
    s.quit(CTRL_C);
    s.assert_body("ab", "S13d");
}

#[test]
fn s14_exit_drain_is_bounded_under_input_flood() {
    let mut s = Session::start();
    let q = s.q();
    let f = s.first_frame();
    if let Some(d) = (f + ms(20)).checked_duration_since(Instant::now()) {
        thread::sleep(d);
    }
    let ctrl_c = s.write(CTRL_C);
    let chunk = [b'x'; 64];
    let start = Instant::now();
    let mut exited = None;
    while start.elapsed() < ms(1000) {
        if let Some(m) = s.master.as_mut() {
            let _ = m.write_all(&chunk);
        }
        if let Some(st) = s.child.try_wait().unwrap() {
            exited = Some((st, Instant::now()));
            break;
        }
        sleep_ms(1);
    }
    let (st, at) = exited
        .or_else(|| s.wait_exit(EXIT_TIMEOUT))
        .expect("S14: no exit");
    assert!(st.success(), "S14: {st:?}");
    let bound = ctrl_c.max(q + ms(200)) + ms(250);
    assert!(at <= bound, "S14: exited {:?} after bound", at - bound);
}

#[test]
fn s15_no_color_never_probes() {
    let mut s = Session::start_with(Opts {
        env: vec![("NO_COLOR".into(), "1".into())],
        ..Opts::default()
    });
    s.first_frame();
    s.type_keys(&[b"i", b"hello", b"\r"], 20);
    sleep_ms(300);
    s.quit(b"q");
    s.assert_body("hello", "S15");
    let (bytes, _) = s.output();
    let has = |n: &[u8]| bytes.windows(n.len()).any(|w| w == n);
    assert!(
        !has(b"]11;?") && !has(b"]4;6;?"),
        "S15: probe sent under NO_COLOR"
    );
}

/// `(state, pgrp)` from `/proc/<pid>/stat`.
fn proc_stat(pid: i32) -> Option<(char, i32)> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let (_, rest) = stat.rsplit_once(") ")?;
    let mut fields = rest.split_whitespace();
    let state = fields.next()?.chars().next()?;
    let _ppid = fields.next()?;
    Some((state, fields.next()?.parse().ok()?))
}

/// Non-zombie processes whose process group is `pgid`.
fn group_members(pgid: i32) -> Vec<i32> {
    let Ok(dir) = fs::read_dir("/proc") else {
        return Vec::new();
    };
    dir.filter_map(|e| e.ok()?.file_name().to_str()?.parse::<i32>().ok())
        .filter(|&pid| matches!(proc_stat(pid), Some((st, pg)) if pg == pgid && st != 'Z'))
        .collect()
}

fn read_pids(path: &Path) -> Vec<i32> {
    fs::read_to_string(path)
        .unwrap_or_default()
        .split_inclusive('\n')
        .filter(|l| l.ends_with('\n'))
        .filter_map(|l| l.trim().parse().ok())
        .collect()
}

/// SIGKILLs `pid` only if, pinned by a pidfd, it is still a live member of `pgid`. The pidfd
/// rules out signalling a recycled pid; it does not prove the pgid is the historical group
/// once its leader has been reaped, so only pgids this test recorded are swept.
fn pidfd_kill_if_member(pid: i32, pgid: i32) {
    // SAFETY: plain syscalls on a pid / an fd we own.
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) } as i32;
    if fd < 0 {
        if std::io::Error::last_os_error().raw_os_error() == Some(libc::ENOSYS) {
            eprintln!("pidfd_open unsupported; skipping cleanup of pid {pid}");
        }
        return;
    }
    if matches!(proc_stat(pid), Some((st, pg)) if pg == pgid && st != 'Z') {
        unsafe {
            libc::syscall(
                libc::SYS_pidfd_send_signal,
                fd,
                libc::SIGKILL,
                std::ptr::null::<libc::siginfo_t>(),
                0,
            );
        }
    }
    unsafe {
        libc::close(fd);
    }
}

/// Best-effort cleanup (on `Drop`) of the groups whose leaders recorded themselves in
/// `pidfile`, so a failing scenario never leaks fake clipboard tools.
struct GroupKill {
    pidfile: PathBuf,
}

impl Drop for GroupKill {
    fn drop(&mut self) {
        for pgid in read_pids(&self.pidfile).into_iter().filter(|&p| p > 1) {
            for _ in 0..3 {
                let members = group_members(pgid);
                if members.is_empty() {
                    break;
                }
                for pid in members {
                    pidfd_kill_if_member(pid, pgid);
                }
                sleep_ms(10);
            }
        }
    }
}

/// Writes an executable via a child process so this (multi-threaded) test process never holds
/// a writable fd to it that a concurrent fork could inherit (ETXTBSY, rust-lang/rust#114554).
fn write_exec(path: &Path, script: &str) {
    let mut child = std::process::Command::new("sh")
        .args(["-c", "cat > \"$1\" && chmod 755 \"$1\"", "_"])
        .arg(path)
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(script.as_bytes())
        .unwrap();
    assert!(child.wait().unwrap().success());
}

/// T-57 regression: quitting while a clipboard image read is stuck (a fake `wl-paste` that
/// ignores TERM and loops, with a TERM-ignoring child) leaves no process behind.
#[test]
fn s16_quit_kills_in_flight_clipboard_group() {
    let dir = TempDir::new().unwrap();
    let pidfile = dir.path().join("pids");
    write_exec(
        &dir.path().join("wl-paste"),
        "#!/bin/sh\n\
         case \"$*\" in\n\
         *--list-types*) printf 'image/png\\ntext/plain\\n' ;;\n\
         *image/png*) trap '' TERM; echo $$ >> \"$T57_PIDFILE\"; \
         (trap '' TERM; while :; do sleep 0.05; done) & while :; do sleep 0.05; done ;;\n\
         *) printf hi ;;\n\
         esac\n",
    );
    let mut s = Session::start_with(Opts {
        colorterm: false,
        env: vec![
            ("WAYLAND_DISPLAY".into(), "t57-fake".into()),
            ("T57_PIDFILE".into(), pidfile.clone().into()),
        ],
        env_remove: &["DISPLAY", "WAYLAND_SOCKET"],
        path_prepend: Some(dir.path().to_path_buf()),
        ..Opts::default()
    });
    s.first_frame();
    // Created before any key is sent, so the group is cleaned up even on failure.
    let _kill = GroupKill {
        pidfile: pidfile.clone(),
    };
    s.type_keys(&[b"i"], 50);
    let t_v = s.write(b"\x16");

    let deadline = Instant::now() + ms(1000);
    let pgid = loop {
        if let Some(&p) = read_pids(&pidfile).first() {
            break p;
        }
        assert!(
            Instant::now() < deadline,
            "S16: fake wl-paste image read never started"
        );
        sleep_ms(5);
    };
    let deadline = Instant::now() + ms(1000);
    while group_members(pgid).len() < 2 {
        assert!(
            Instant::now() < deadline,
            "S16: fake tool's child never started"
        );
        sleep_ms(5);
    }

    s.type_keys(&[b"\x1b"], 50);
    s.write(b"q");
    let (st, t_exit) = s
        .wait_exit(ms(2000))
        .unwrap_or_else(|| panic!("S16: ab ui did not exit; {}", s.tail()));
    assert!(st.success(), "S16: exit status {st:?}; {}", s.tail());
    // Below the image step's 1.5s cap: the timeout path cannot be what killed the group.
    assert!(
        t_exit < t_v + ms(1400),
        "S16: exit took {:?} after Ctrl+V",
        t_exit - t_v
    );
    let deadline = Instant::now() + ms(1000);
    loop {
        let members = group_members(pgid);
        if members.is_empty() {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "S16: clipboard tool group {pgid} survived quit: {members:?}"
        );
        sleep_ms(10);
    }
}

/// Measures that probing adds no startup latency: spawn → first frame, with and without
/// `COLORTERM`, 10 runs each.
#[test]
#[ignore = "timing measurement; run with --include-ignored"]
fn probe_adds_no_startup_delay() {
    let mut with = Vec::new();
    let mut without = Vec::new();
    for _ in 0..10 {
        for (colorterm, v) in [(true, &mut with), (false, &mut without)] {
            let mut s = Session::start_with(Opts {
                colorterm,
                ..Opts::default()
            });
            let f = s.first_frame();
            v.push(f - s.spawned);
            s.quit(CTRL_C);
        }
    }
    with.sort();
    without.sort();
    let median_delta = with[5].saturating_sub(without[5]);
    let max_delta = with[9].saturating_sub(without[9]);
    eprintln!("with={with:?}\nwithout={without:?}");
    assert!(median_delta < ms(5), "median delta {median_delta:?}");
    assert!(max_delta < ms(50), "max delta {max_delta:?}");
}
