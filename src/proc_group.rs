//! Process-group ownership shared by ticket adapters (T-24) and agent turns (T-41).
//!
//! [`GroupChild`] is the T-24 `AdapterProcess`, lifted unchanged so both callers share one set of
//! invariants: the leader is observed with `waitid(WNOWAIT)` (it stays an unreaped zombie, pinning
//! its PID = PGID), the group is only ever signalled while the leader is unreaped, `ECHILD` marks
//! the leader as reaped-elsewhere (never signal again), and `Drop` is an idempotent backstop.
//!
//! Turns additionally use [`GroupChild::term_kill_and_reap`] (SIGTERM → grace → SIGKILL) and the
//! Linux parent-death signal installed by [`configure_group`]. Adapters keep the T-24
//! wait → SIGKILL teardown ([`GroupChild::terminate_and_reap`]).
//!
//! Non-Unix platforms have no process groups: teardown is a leader-only `Child::kill`.

use std::io::ErrorKind;
use std::process::{Child, Command};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::board::lifecycle::ProcessIdentity;

/// Exit observation result from [`GroupChild::peek_exit`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LeaderState {
    /// The leader has not exited yet.
    Running,
    /// The leader has exited (exit code, `None` when killed by a signal). On Unix it is still an
    /// unreaped zombie unless [`GroupChild::terminate_and_reap`] already ran.
    Exited(Option<i32>),
}

/// Configures `cmd` to start in its own process group (Unix).
///
/// With `kill_on_parent_death` (Linux only), the child also installs
/// `prctl(PR_SET_PDEATHSIG, SIGKILL)` before `exec` and then checks `getppid()` against the
/// spawning process, exiting immediately if the parent already died in between. This is best
/// effort and covers the leader only: the signal fires when the spawning *thread* exits, and turn
/// workers keep that thread alive until they have reaped the leader.
pub(crate) fn configure_group(cmd: &mut Command, kill_on_parent_death: bool) {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    #[cfg(target_os = "linux")]
    if kill_on_parent_death {
        use std::os::unix::process::CommandExt;
        // SAFETY: `getpid` has no preconditions.
        let parent = unsafe { libc::getpid() };
        // SAFETY: the closure runs in the forked child before `exec` and only calls the
        // async-signal-safe `prctl`, `getppid` and `_exit`.
        unsafe {
            cmd.pre_exec(move || {
                if libc::prctl(
                    libc::PR_SET_PDEATHSIG,
                    libc::SIGKILL as libc::c_ulong,
                    0 as libc::c_ulong,
                    0 as libc::c_ulong,
                    0 as libc::c_ulong,
                ) == -1
                {
                    return Err(std::io::Error::last_os_error());
                }
                if libc::getppid() != parent {
                    libc::_exit(1);
                }
                Ok(())
            });
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = (cmd, kill_on_parent_death);
}

/// Sole owner of a child process and of its process group.
///
/// **Cleanup-ownership invariant.** The leader is reaped in exactly one place,
/// [`GroupChild::reap_after_group_signal`] (reached through [`GroupChild::terminate_and_reap`] or
/// [`GroupChild::term_kill_and_reap`]), and only *after* its process group has been killed.
/// Anything that merely wants to know whether the leader exited uses [`GroupChild::peek_exit`],
/// which on Unix calls `waitid(..., WEXITED | WNOHANG | WNOWAIT)` and therefore leaves the leader
/// a zombie. An unreaped zombie keeps its PID allocated, and the group's PGID equals that PID, so
/// no unrelated process or group can be assigned the ID while we may still `killpg` it. Once the
/// leader is reaped (or found to have been reaped by someone else), the cached PID is never
/// signalled again — repeated or late cleanup is a no-op.
pub(crate) struct GroupChild {
    pub(crate) child: Child,
    /// `Some(code)` once the leader has been reaped; never signal the PID/PGID after that.
    reaped: Option<Option<i32>>,
    /// Number of `SIGKILL` `killpg` calls issued (test observability of the "never signal after
    /// reap" rule).
    #[cfg(test)]
    pub(crate) group_kills: usize,
    /// Number of `SIGTERM` `killpg` calls issued.
    #[cfg(test)]
    pub(crate) group_terms: usize,
}

impl GroupChild {
    pub(crate) fn new(child: Child) -> Self {
        Self {
            child,
            reaped: None,
            #[cfg(test)]
            group_kills: 0,
            #[cfg(test)]
            group_terms: 0,
        }
    }

    pub(crate) fn pid(&self) -> u32 {
        self.child.id()
    }

    /// Reports whether the leader has exited **without reaping it** (Unix), so the PID/PGID stays
    /// pinned until the group has been killed.
    pub(crate) fn peek_exit(&mut self) -> LeaderState {
        if let Some(code) = self.reaped {
            return LeaderState::Exited(code);
        }
        self.peek_exit_platform()
    }

    #[cfg(unix)]
    fn peek_exit_platform(&mut self) -> LeaderState {
        let pid = libc::id_t::from(self.child.id());
        loop {
            // SAFETY: `siginfo_t` is plain old data; all-zero is a valid initial value, and with
            // `WNOHANG` a zero `si_pid` afterwards means "no state change".
            let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
            // SAFETY: `info` is a valid, writable `siginfo_t`; `WNOWAIT` leaves the child
            // waitable (unreaped).
            let rc = unsafe {
                libc::waitid(
                    libc::P_PID,
                    pid,
                    &mut info,
                    libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
                )
            };
            if rc == 0 {
                // SAFETY: the kernel filled `info` for a child state change (or left it zeroed).
                let (si_pid, si_status) = unsafe { (info.si_pid(), info.si_status()) };
                if si_pid == 0 {
                    return LeaderState::Running;
                }
                let code = (info.si_code == libc::CLD_EXITED).then_some(si_status);
                return LeaderState::Exited(code);
            }
            let err = std::io::Error::last_os_error();
            if err.kind() == ErrorKind::Interrupted {
                continue;
            }
            // `ECHILD`: the leader is no longer our waitable child (e.g. reaped elsewhere because
            // `SIGCHLD` is ignored). Its PID may already be recycled, so record it as reaped and
            // never signal it again.
            self.reaped = Some(None);
            return LeaderState::Exited(None);
        }
    }

    #[cfg(not(unix))]
    fn peek_exit_platform(&mut self) -> LeaderState {
        // Non-Unix has no process-group kill and `Child::kill` uses a process handle, so reaping
        // here cannot misdirect a later signal.
        match self.child.try_wait() {
            Ok(Some(status)) => {
                self.reaped = Some(status.code());
                LeaderState::Exited(status.code())
            }
            Ok(None) => LeaderState::Running,
            Err(_) => {
                self.reaped = Some(None);
                LeaderState::Exited(None)
            }
        }
    }

    /// Waits up to `grace` for the leader to exit, then kills its whole process group (Unix) and
    /// reaps the leader. Idempotent: after the first reap it returns the cached exit code and
    /// sends no signal. This is the T-24 adapter teardown (no SIGTERM).
    ///
    /// The group is killed even when the leader exits on its own: a descendant that inherited the
    /// leader's stdout/stderr would otherwise keep reader threads (and therefore teardown)
    /// blocked indefinitely. The kill always happens while the leader is still unreaped (alive or
    /// zombie), which pins the PGID.
    pub(crate) fn terminate_and_reap(&mut self, grace: Duration) -> Option<i32> {
        if let Some(code) = self.reaped {
            return code;
        }
        self.wait_for_leader(Instant::now() + grace);
        self.reap_after_group_signal()
    }

    /// Turn teardown: if the leader is still running, sends `SIGTERM` to the whole group, waits up
    /// to `grace` for the leader to exit, then `SIGKILL`s whatever remains of the group and reaps
    /// the leader. A leader that already exited gets no `SIGTERM`; its leftover group is killed.
    /// Idempotent like [`Self::terminate_and_reap`].
    pub(crate) fn term_kill_and_reap(&mut self, grace: Duration) -> Option<i32> {
        if let Some(code) = self.reaped {
            return code;
        }
        if self.peek_exit_platform() == LeaderState::Running {
            self.signal_group_term();
            self.wait_for_leader(Instant::now() + grace);
        }
        self.reap_after_group_signal()
    }

    fn wait_for_leader(&mut self, deadline: Instant) {
        while self.reaped.is_none()
            && self.peek_exit_platform() == LeaderState::Running
            && Instant::now() < deadline
        {
            thread::sleep(Duration::from_millis(20));
        }
    }

    fn reap_after_group_signal(&mut self) -> Option<i32> {
        if let Some(code) = self.reaped {
            // The leader vanished from under us (`ECHILD`); its PID is not ours to signal.
            return code;
        }
        self.kill_group();
        let code = self.child.wait().ok().and_then(|s| s.code());
        self.reaped = Some(code);
        code
    }

    /// Sends `SIGTERM` to the whole group. Must only be called while the leader is unreaped.
    #[cfg(unix)]
    fn signal_group_term(&mut self) {
        debug_assert!(self.reaped.is_none(), "never signal a reaped leader's PGID");
        #[cfg(test)]
        {
            self.group_terms += 1;
        }
        self.killpg(libc::SIGTERM);
    }

    #[cfg(not(unix))]
    fn signal_group_term(&mut self) {
        // No portable graceful signal: non-Unix teardown is the leader-only kill below.
    }

    /// Kills the whole process group (Unix) so descendants holding our pipes exit too.
    /// Must only be called while the leader is unreaped (see the type-level invariant).
    #[cfg(unix)]
    fn kill_group(&mut self) {
        debug_assert!(self.reaped.is_none(), "never signal a reaped leader's PGID");
        #[cfg(test)]
        {
            self.group_kills += 1;
        }
        self.killpg(libc::SIGKILL);
    }

    #[cfg(unix)]
    fn killpg(&self, signal: libc::c_int) {
        let Ok(pgid) = libc::pid_t::try_from(self.child.id()) else {
            return;
        };
        if pgid <= 1 {
            return;
        }
        // SAFETY: `killpg` takes plain integer arguments and has no memory-safety preconditions.
        unsafe {
            libc::killpg(pgid, signal);
        }
    }

    #[cfg(not(unix))]
    fn kill_group(&mut self) {
        let _ = self.child.kill();
    }
}

impl Drop for GroupChild {
    /// Backstop so an early return or panic never leaks an unreaped leader or its group.
    fn drop(&mut self) {
        let _ = self.terminate_and_reap(Duration::ZERO);
    }
}

/// Reads the identity recorded for a freshly spawned (still unreaped) leader: its PGID (= PID),
/// its `/proc/<pid>/stat` start time (field 22, clock ticks since boot) and the current boot ID.
/// Start time and boot ID are `None` where `/proc` is unavailable.
pub(crate) fn leader_identity(pid: u32) -> ProcessIdentity {
    ProcessIdentity {
        pgid: i64::from(pid),
        starttime: proc_starttime(pid),
        boot_id: current_boot_id(),
    }
}

/// `/proc/<pid>/stat` field 22 (`starttime`), parsed after the last `)` so a `comm` containing
/// spaces or parentheses cannot shift the fields.
pub(crate) fn proc_starttime(pid: u32) -> Option<i64> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    parse_stat_starttime(&stat)
}

/// Fail-closed observation of a process's `/proc/<pid>/stat` start time, for decisions where a
/// read failure must not be mistaken for death (supervisor lease takeover).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StarttimeProbe {
    /// The stat file was read and parsed.
    Started(i64),
    /// The process does not exist (`ENOENT`/`ESRCH`).
    Absent,
    /// Any other read error (`EACCES`, `EPERM`, `EIO`, ...) or a malformed stat line.
    Unknown(String),
}

/// Classifies the result of reading `/proc/<pid>/stat`. Errno-exact (ruling #1026): only
/// `ENOENT`/`ESRCH` prove the process is gone; every other error is uncertain.
pub fn classify_stat_read(pid: u32, read: std::io::Result<String>) -> StarttimeProbe {
    match read {
        Ok(stat) => match parse_stat_starttime(&stat) {
            Some(t) => StarttimeProbe::Started(t),
            None => StarttimeProbe::Unknown(format!("malformed /proc/{pid}/stat")),
        },
        Err(e) if matches!(e.raw_os_error(), Some(libc::ENOENT | libc::ESRCH)) => {
            StarttimeProbe::Absent
        }
        Err(e) => StarttimeProbe::Unknown(format!("reading /proc/{pid}/stat: {e}")),
    }
}

/// [`classify_stat_read`] over the real `/proc/<pid>/stat`.
pub fn probe_starttime(pid: u32) -> StarttimeProbe {
    classify_stat_read(pid, std::fs::read_to_string(format!("/proc/{pid}/stat")))
}

pub(crate) fn parse_stat_starttime(stat: &str) -> Option<i64> {
    let rest = &stat[stat.rfind(')')? + 1..];
    // Fields after `comm` start at field 3 (`state`); `starttime` is field 22.
    rest.split_whitespace().nth(22 - 3)?.parse().ok()
}

/// The kernel boot ID (`/proc/sys/kernel/random/boot_id`), or `None` when unavailable.
pub(crate) fn current_boot_id() -> Option<String> {
    let id = std::fs::read_to_string("/proc/sys/kernel/random/boot_id").ok()?;
    let id = id.trim();
    (!id.is_empty()).then(|| id.to_string())
}

/// Joins `handle` if it finishes before `deadline`; otherwise detaches it and returns `None`.
pub(crate) fn join_until<T>(handle: JoinHandle<T>, deadline: Instant) -> Option<thread::Result<T>> {
    while !handle.is_finished() {
        if Instant::now() >= deadline {
            return None;
        }
        thread::sleep(Duration::from_millis(10));
    }
    Some(handle.join())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stat_starttime_parses_after_last_paren() {
        let stat = "1234 (we ird) (name)) S 1 1234 1234 0 -1 4194560 100 0 0 0 1 2 0 0 20 0 1 0 987654 1000 10";
        assert_eq!(parse_stat_starttime(stat), Some(987_654));
        assert_eq!(parse_stat_starttime("garbage"), None);
        assert_eq!(parse_stat_starttime("1 (x) S 1 2"), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn leader_identity_reads_proc() {
        let me = std::process::id();
        let id = leader_identity(me);
        assert_eq!(id.pgid, i64::from(me));
        assert!(id.starttime.is_some_and(|t| t > 0));
        assert!(id.boot_id.is_some());
    }
}
