//! Bounded process-group teardown for headless turns (ADR 009 liveness safety net).
//!
//! On unix every headless turn is spawned as the leader of its own process group
//! (`process_group(0)`), so `pgid == leader pid`. While a turn is registered, its leader is
//! **never reaped**: exit is observed with `waitid(P_PID, pid, WEXITED | WNOHANG | WNOWAIT)`, so
//! the exited leader stays a zombie and keeps its PID — and therefore its PGID — reserved. Every
//! `killpg` (deadline, transcript I/O failure, wait error, drain-at-deadline, shutdown) therefore
//! targets a group ID that cannot have been reused. A turn deregisters *before* reaping.
//!
//! [`TurnProcessRegistry`] is owned by the supervisor (never a process-wide static) and lets
//! `ab up` shutdown terminate live turn groups now that children no longer share the terminal's
//! foreground process group. Registration and shutdown share one mutex, so a worker that spawns
//! after shutdown began is killed immediately instead of escaping.

use std::collections::HashMap;
use std::io;
use std::process::{Child, ExitStatus};
use std::sync::{Arc, Mutex};
use std::time::Instant;

#[derive(Debug, Default)]
struct RegistryState {
    /// When shutdown began (`Some` once closing). Turns use it to cut pipe drains short.
    closing_since: Option<Instant>,
    groups: HashMap<String, u32>,
}

/// Supervisor-owned set of live headless-turn process groups.
#[derive(Debug, Default)]
pub struct TurnProcessRegistry {
    state: Mutex<RegistryState>,
}

impl TurnProcessRegistry {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, RegistryState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Registers `pgid` for `turn_id`. If shutdown already began, the group is SIGKILLed under
    /// the lock and `false` is returned (the caller must reap and fail the launch).
    fn register(&self, turn_id: &str, pgid: u32) -> bool {
        let mut st = self.lock();
        if st.closing_since.is_some() {
            signal_group(pgid, Signal::Kill);
            return false;
        }
        st.groups.insert(turn_id.to_string(), pgid);
        true
    }

    fn deregister(&self, turn_id: &str) {
        self.lock().groups.remove(turn_id);
    }

    /// Marks the registry closing and SIGTERMs every registered group (under the mutex).
    pub fn begin_shutdown(&self) {
        let mut st = self.lock();
        st.closing_since.get_or_insert_with(Instant::now);
        for &pgid in st.groups.values() {
            signal_group(pgid, Signal::Term);
        }
    }

    /// SIGKILLs every group still registered. Entries exist only for unreaped leaders, so no
    /// stale PGID is ever signalled. Workers deregister asynchronously afterwards.
    pub fn kill_remaining(&self) {
        let st = self.lock();
        for &pgid in st.groups.values() {
            signal_group(pgid, Signal::Kill);
        }
    }

    pub fn is_closing(&self) -> bool {
        self.lock().closing_since.is_some()
    }

    /// When shutdown began, if it has. A turn whose pipes are still held after its leader exited
    /// (or was killed) stops waiting for EOF at `closing_since + PIPE_DRAIN_GRACE` rather than at
    /// the turn's original deadline, so shutdown never waits on an escaped pipe holder.
    pub fn closing_since(&self) -> Option<Instant> {
        self.lock().closing_since
    }

    pub fn len(&self) -> usize {
        self.lock().groups.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[derive(Debug, Clone, Copy)]
enum Signal {
    Term,
    Kill,
}

#[cfg(unix)]
fn signal_group(pgid: u32, sig: Signal) {
    let Ok(pgid) = i32::try_from(pgid) else {
        return;
    };
    if pgid <= 1 {
        return;
    }
    let signo = match sig {
        Signal::Term => libc::SIGTERM,
        Signal::Kill => libc::SIGKILL,
    };
    // SAFETY: `kill(2)` with a negative pid signals the process group; no memory is touched.
    unsafe {
        libc::kill(-pgid, signo);
    }
}

#[cfg(not(unix))]
fn signal_group(_pgid: u32, _sig: Signal) {}

/// Registry entry for a process group whose leader is owned and reaped elsewhere (the runner's
/// `GroupChild`, which already keeps the leader unreaped and its PGID pinned while it is alive).
/// Dropping it, or calling [`GroupRegistration::release`], deregisters; the owner must do so
/// **before** reaping the leader, so the registry never signals a PGID that may be reused.
#[derive(Debug)]
pub struct GroupRegistration {
    registry: Option<Arc<TurnProcessRegistry>>,
    turn_id: String,
}

impl GroupRegistration {
    /// Registers `pgid` for `turn_id`. If shutdown already began, the group is SIGKILLed under
    /// the registry lock and [`ShutdownInProgress`] is returned (the caller reaps and fails the
    /// launch as a shutdown interruption).
    pub fn register(
        registry: &Arc<TurnProcessRegistry>,
        turn_id: &str,
        pgid: u32,
    ) -> Result<Self, ShutdownInProgress> {
        if !registry.register(turn_id, pgid) {
            return Err(ShutdownInProgress);
        }
        Ok(Self {
            registry: Some(Arc::clone(registry)),
            turn_id: turn_id.to_string(),
        })
    }

    /// Deregisters (idempotent). Call before reaping the leader.
    pub fn release(&mut self) {
        if let Some(reg) = self.registry.take() {
            reg.deregister(&self.turn_id);
        }
    }
}

impl Drop for GroupRegistration {
    fn drop(&mut self) {
        self.release();
    }
}

/// Error returned when a turn is spawned after its registry began shutting down.
#[derive(Debug)]
pub struct ShutdownInProgress;

impl std::fmt::Display for ShutdownInProgress {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "supervisor shutdown in progress; turn was killed at launch"
        )
    }
}

impl std::error::Error for ShutdownInProgress {}

/// RAII owner of a spawned headless-turn leader. While alive it keeps the leader registered and
/// unreaped; dropping it without [`RegisteredChild::finish`] SIGKILLs the group, deregisters,
/// and reaps, so panics and early returns neither leak registry entries nor live groups.
pub struct RegisteredChild {
    child: Option<Child>,
    pgid: u32,
    turn_id: String,
    registry: Option<Arc<TurnProcessRegistry>>,
}

impl RegisteredChild {
    /// Wraps a freshly spawned leader (spawned with `process_group(0)` on unix) and registers it.
    pub fn register(
        child: Child,
        turn_id: &str,
        registry: Option<Arc<TurnProcessRegistry>>,
    ) -> Result<Self, ShutdownInProgress> {
        let pgid = child.id();
        let mut guard = Self {
            child: Some(child),
            pgid,
            turn_id: turn_id.to_string(),
            registry: None,
        };
        if let Some(reg) = registry {
            if !reg.register(turn_id, pgid) {
                // Already SIGKILLed under the registry lock; Drop reaps.
                return Err(ShutdownInProgress);
            }
            guard.registry = Some(reg);
        }
        Ok(guard)
    }

    pub fn pid(&self) -> u32 {
        self.pgid
    }

    /// When this turn's registry began shutting down (`None` without a registry or before
    /// shutdown).
    pub fn shutdown_since(&self) -> Option<Instant> {
        self.registry.as_ref().and_then(|r| r.closing_since())
    }

    /// Non-reaping exit check: `Ok(true)` once the leader has exited (it stays a zombie).
    pub fn has_exited(&mut self) -> io::Result<bool> {
        #[cfg(unix)]
        {
            let _ = &self.child;
            leader_exited_nowait(self.pgid)
        }
        #[cfg(not(unix))]
        {
            match self.child.as_mut() {
                Some(c) => c.try_wait().map(|s| s.is_some()),
                None => Ok(true),
            }
        }
    }

    /// SIGKILLs the whole process group (on non-unix, kills the direct child).
    pub fn kill_group(&mut self) {
        #[cfg(unix)]
        {
            signal_group(self.pgid, Signal::Kill);
        }
        #[cfg(not(unix))]
        {
            if let Some(c) = self.child.as_mut() {
                let _ = c.kill();
            }
        }
    }

    /// Deregisters (first) and then reaps the leader, returning its exit status.
    pub fn finish(mut self) -> io::Result<ExitStatus> {
        self.deregister();
        let mut child = self.child.take().expect("child present until finish");
        child.wait()
    }

    fn deregister(&mut self) {
        if let Some(reg) = self.registry.take() {
            reg.deregister(&self.turn_id);
        }
    }
}

impl Drop for RegisteredChild {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            #[cfg(unix)]
            signal_group(self.pgid, Signal::Kill);
            #[cfg(not(unix))]
            let _ = child.kill();
            self.deregister();
            let _ = child.wait();
        } else {
            self.deregister();
        }
    }
}

#[cfg(unix)]
fn leader_exited_nowait(pid: u32) -> io::Result<bool> {
    let id = libc::id_t::from(pid);
    loop {
        // SAFETY: `siginfo_t` is plain data; zero-initialisation is valid and `waitid` writes it.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        // SAFETY: valid pointer to a live `siginfo_t`; WNOWAIT leaves the child waitable.
        let rc = unsafe {
            libc::waitid(
                libc::P_PID,
                id,
                &mut info,
                libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
            )
        };
        if rc == -1 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        // SAFETY: populated by a successful `waitid`; `si_pid` is 0 when no child changed state.
        return Ok(unsafe { info.si_pid() } != 0);
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    use super::*;

    fn spawn_group(script: &str) -> Child {
        let mut cmd = Command::new("sh");
        cmd.arg("-c")
            .arg(script)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0);
        cmd.spawn().unwrap()
    }

    #[test]
    fn registering_after_shutdown_kills_the_group_immediately() {
        let reg = TurnProcessRegistry::new();
        reg.begin_shutdown();
        assert!(reg.is_closing());
        let child = spawn_group("exec sleep 30");
        let start = Instant::now();
        let err = RegisteredChild::register(child, "t1", Some(Arc::clone(&reg)));
        assert!(
            err.is_err(),
            "register must fail (the guard already killed and reaped)"
        );
        assert!(start.elapsed() < Duration::from_secs(5));
        assert!(reg.is_empty());
    }

    #[test]
    fn entries_are_removed_on_finish_on_drop_and_on_panic() {
        let reg = TurnProcessRegistry::new();
        let mut rc =
            RegisteredChild::register(spawn_group("exit 3"), "ok", Some(Arc::clone(&reg))).unwrap();
        assert_eq!(reg.len(), 1);
        let start = Instant::now();
        while !rc.has_exited().unwrap() {
            assert!(start.elapsed() < Duration::from_secs(5));
            std::thread::sleep(Duration::from_millis(10));
        }
        // Exited but unreaped: still registered until finish deregisters, then reaps.
        assert!(rc.has_exited().unwrap());
        assert_eq!(reg.len(), 1);
        assert_eq!(rc.finish().unwrap().code(), Some(3));
        assert!(reg.is_empty());

        let rc = RegisteredChild::register(
            spawn_group("exec sleep 30"),
            "dropped",
            Some(Arc::clone(&reg)),
        )
        .unwrap();
        assert_eq!(reg.len(), 1);
        drop(rc);
        assert!(reg.is_empty());

        let reg2 = Arc::clone(&reg);
        let res = std::panic::catch_unwind(move || {
            let _rc = RegisteredChild::register(spawn_group("exec sleep 30"), "panics", Some(reg2))
                .unwrap();
            panic!("boom");
        });
        assert!(res.is_err());
        assert!(reg.is_empty());
    }

    #[test]
    fn begin_shutdown_and_kill_remaining_signal_registered_groups() {
        let reg = TurnProcessRegistry::new();
        let dir = tempfile::TempDir::new().unwrap();
        let ready = dir.path().join("ready");
        let mut rc = RegisteredChild::register(
            spawn_group(&format!(
                "trap '' TERM; touch '{}'; while :; do sleep 0.05; done",
                ready.display()
            )),
            "stubborn",
            Some(Arc::clone(&reg)),
        )
        .unwrap();
        let start = Instant::now();
        while !ready.exists() {
            assert!(
                start.elapsed() < Duration::from_secs(10),
                "child never became ready"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        reg.begin_shutdown();
        std::thread::sleep(Duration::from_millis(200));
        assert!(!rc.has_exited().unwrap(), "TERM was trapped");
        reg.kill_remaining();
        let start = Instant::now();
        while !rc.has_exited().unwrap() {
            assert!(start.elapsed() < Duration::from_secs(5));
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(reg.len(), 1, "kill_remaining does not deregister");
        assert!(rc.finish().is_ok());
        assert!(reg.is_empty());
    }
}
