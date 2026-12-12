//! Running a subprocess on a pseudo-terminal (a human terminal) from integration tests.
//!
//! The child gets the pty slave as stdin, stdout and stderr, its own session and the slave as its
//! controlling terminal. A reader thread drains the master into a shared buffer, so a test can
//! wait for output (or any other condition) while the child is still running, and type into the
//! terminal with [`PtyChild::send`].

use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::{FromRawFd, OwnedFd};
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// A new pty pair `(master, slave)`, 120x40; the master is close-on-exec.
pub fn open_pty() -> (OwnedFd, OwnedFd) {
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
    // SAFETY: plain fcntl on an fd we own; the child must not inherit the master.
    unsafe { libc::fcntl(master_fd, libc::F_SETFD, libc::FD_CLOEXEC) };
    // SAFETY: both fds were just returned by openpty and are owned here.
    unsafe {
        (
            OwnedFd::from_raw_fd(master_fd),
            OwnedFd::from_raw_fd(slave_fd),
        )
    }
}

/// A finished pty run: the exit code (`None` when killed by a signal) and everything the child
/// wrote to the terminal.
pub struct PtyRun {
    pub code: Option<i32>,
    pub status: ExitStatus,
    pub output: String,
}

/// A child running on a pty, in its own session (and so its own process group).
///
/// Timeouts and `Drop` kill the whole process group, not just the direct child, so a panicking
/// test never orphans the child's descendants (e.g. a stub agent parked in a sleep loop).
pub struct PtyChild {
    child: Child,
    /// The child has been waited on; its pid (and so the process-group id) may be reused.
    reaped: bool,
    /// A second handle on the master, for typing into the terminal.
    writer: File,
    buf: Arc<Mutex<Vec<u8>>>,
    reader: Option<JoinHandle<()>>,
}

impl PtyChild {
    /// Spawns `cmd` on a new pty with `TERM=xterm-256color`.
    pub fn spawn(mut cmd: Command) -> Self {
        let (master, slave) = open_pty();
        cmd.env("TERM", "xterm-256color")
            .stdin(Stdio::from(slave.try_clone().unwrap()))
            .stdout(Stdio::from(slave.try_clone().unwrap()))
            .stderr(Stdio::from(slave.try_clone().unwrap()));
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
        let child = cmd.spawn().expect("spawn on pty");
        // Drop every parent copy of the slave so the master sees EOF / EIO once the child exits.
        drop(cmd);
        drop(slave);
        let mut master = File::from(master);
        let writer = master.try_clone().expect("clone pty master");
        let buf = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&buf);
        let reader = thread::spawn(move || {
            let mut chunk = [0u8; 4096];
            loop {
                match master.read(&mut chunk) {
                    // Linux reports EIO on the master once every slave fd is closed.
                    Ok(0) | Err(_) => break,
                    Ok(n) => sink.lock().unwrap().extend_from_slice(&chunk[..n]),
                }
            }
        });
        Self {
            child,
            reaped: false,
            writer,
            buf,
            reader: Some(reader),
        }
    }

    /// `try_wait` that records a reaped child.
    fn try_wait(&mut self) -> Option<ExitStatus> {
        let status = self.child.try_wait().unwrap();
        self.reaped |= status.is_some();
        status
    }

    /// `SIGKILL`s the child's whole process group and reaps the child, unless it was already
    /// reaped. The group id is the child's pid (`setsid` in `spawn`), and it cannot have been
    /// reused while the child is unreaped.
    fn kill_group(&mut self) {
        if self.reaped {
            return;
        }
        // SAFETY: plain kill(2) on the process group our unreaped child leads.
        unsafe { libc::kill(-(self.child.id() as libc::pid_t), libc::SIGKILL) };
        let _ = self.child.wait();
        self.reaped = true;
    }

    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    /// Types `input` into the terminal; the line discipline buffers it until the child reads.
    pub fn send(&mut self, input: &[u8]) {
        self.writer.write_all(input).expect("write to pty master");
    }

    /// Everything written to the terminal so far.
    pub fn output(&self) -> String {
        String::from_utf8_lossy(&self.buf.lock().unwrap()).into_owned()
    }

    /// Sends `signal` to the child.
    pub fn signal(&self, signal: i32) {
        // SAFETY: plain kill(2) on our own child's pid.
        unsafe { libc::kill(self.child.id() as libc::pid_t, signal) };
    }

    /// Waits until `cond` holds, panicking (after killing the child) on timeout or when the child
    /// exits first.
    pub fn wait_until(
        &mut self,
        what: &str,
        timeout: Duration,
        mut cond: impl FnMut(&Self) -> bool,
    ) {
        let deadline = Instant::now() + timeout;
        loop {
            if cond(self) {
                return;
            }
            if let Some(status) = self.try_wait() {
                // One last look: the condition may have become true just before the exit.
                if cond(self) {
                    return;
                }
                thread::sleep(Duration::from_millis(100));
                panic!(
                    "child exited ({status}) before {what}; output:\n{}",
                    self.output()
                );
            }
            if Instant::now() > deadline {
                self.kill_group();
                panic!("timed out waiting for {what}; output:\n{}", self.output());
            }
            thread::sleep(Duration::from_millis(20));
        }
    }

    /// Waits for the child to exit (killing it and panicking after `timeout`), then drains the
    /// terminal output.
    pub fn wait(mut self, timeout: Duration) -> PtyRun {
        let deadline = Instant::now() + timeout;
        let status = loop {
            if let Some(status) = self.try_wait() {
                break status;
            }
            if Instant::now() > deadline {
                self.kill_group();
                panic!("child did not exit on the pty; output:\n{}", self.output());
            }
            thread::sleep(Duration::from_millis(20));
        };
        // A lingering descendant may keep the slave open; don't wait for it forever.
        let reader = self.reader.take().unwrap();
        let drain_deadline = Instant::now() + Duration::from_secs(5);
        while !reader.is_finished() && Instant::now() < drain_deadline {
            thread::sleep(Duration::from_millis(20));
        }
        if reader.is_finished() {
            let _ = reader.join();
        }
        PtyRun {
            code: status.code(),
            status,
            output: self.output(),
        }
    }
}

impl Drop for PtyChild {
    fn drop(&mut self) {
        self.kill_group();
    }
}

/// Runs `cmd` on a pty until it exits (60 s limit).
pub fn run_on_pty(cmd: Command) -> PtyRun {
    run_on_pty_with_input(cmd, b"")
}

/// Runs `cmd` on a pty, types `input` into the terminal right away, and waits for it to exit
/// (60 s limit).
pub fn run_on_pty_with_input(cmd: Command, input: &[u8]) -> PtyRun {
    let mut child = PtyChild::spawn(cmd);
    if !input.is_empty() {
        child.send(input);
    }
    child.wait(Duration::from_secs(60))
}
