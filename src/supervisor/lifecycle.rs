//! Supervisor lifecycle primitives (T-41 CP4): the shutdown signal, the worker registry, the
//! fenced `supervisor` lease (holder identity, startup precedence, renewal) and the drain
//! deadline. See `docs/design/runtime.md` §1.

use std::collections::HashMap;
use std::fmt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use uuid::Uuid;

use crate::board::Board;
use crate::board::lifecycle::{SUPERVISOR_LEASE_TTL_SECONDS, TakeOver, lease_expired};
use crate::proc_group;
use crate::runner::{CancelReason, TurnCancel};

/// Total time allowed for a shutdown or lease-loss drain, measured from when it starts.
pub const SHUTDOWN_DRAIN: Duration = Duration::from_secs(15);
/// How often the [`LeaseKeeper`] renews the supervisor lease.
pub const LEASE_RENEW_INTERVAL: Duration = Duration::from_secs(5);
/// `busy_timeout` for the keeper's own connection.
const KEEPER_BUSY_TIMEOUT: Duration = Duration::from_secs(2);
/// Re-observe attempts after a `Raced` takeover before refusing.
const TAKEOVER_ATTEMPTS: usize = 3;

// --- Deadline ----------------------------------------------------------------------------------

/// The drain deadline has passed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeadlineExceeded;

impl fmt::Display for DeadlineExceeded {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("shutdown drain deadline exceeded")
    }
}

impl std::error::Error for DeadlineExceeded {}

/// A single drain deadline. Callers recompute `remaining()` before every blocking operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Deadline {
    pub at: Instant,
}

impl Deadline {
    pub fn after(d: Duration) -> Self {
        Self {
            at: Instant::now() + d,
        }
    }

    pub fn remaining(&self) -> Result<Duration, DeadlineExceeded> {
        let left = self.at.saturating_duration_since(Instant::now());
        if left.is_zero() {
            Err(DeadlineExceeded)
        } else {
            Ok(left)
        }
    }
}

// --- Shutdown signal ---------------------------------------------------------------------------

#[derive(Debug, Default)]
struct ShutdownState {
    reason: Option<CancelReason>,
}

/// Process-wide stop signal. The ctrlc handler, TUI quit and lease loss call [`trigger`]; the
/// supervisor loop waits on it instead of sleeping.
///
/// [`trigger`]: ShutdownSignal::trigger
#[derive(Debug, Clone, Default)]
pub struct ShutdownSignal {
    inner: Arc<(Mutex<ShutdownState>, Condvar)>,
}

impl ShutdownSignal {
    pub fn new() -> Self {
        Self::default()
    }

    /// Requests shutdown. The first reason wins. Returns `true` when this call set it.
    pub fn trigger(&self, reason: CancelReason) -> bool {
        let (lock, cvar) = &*self.inner;
        let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
        let set = st.reason.is_none();
        if set {
            st.reason = Some(reason);
        }
        cvar.notify_all();
        set
    }

    pub fn reason(&self) -> Option<CancelReason> {
        self.inner
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .reason
    }

    pub fn is_set(&self) -> bool {
        self.reason().is_some()
    }

    /// Waits up to `timeout`; returns `true` once shutdown has been requested.
    pub fn wait_timeout(&self, timeout: Duration) -> bool {
        let (lock, cvar) = &*self.inner;
        let st = lock.lock().unwrap_or_else(|e| e.into_inner());
        if st.reason.is_some() || timeout.is_zero() {
            return st.reason.is_some();
        }
        let (st, _) = cvar
            .wait_timeout_while(st, timeout, |s| s.reason.is_none())
            .unwrap_or_else(|e| e.into_inner());
        st.reason.is_some()
    }

    /// Bridges a legacy `Arc<AtomicBool>` flag (ctrlc handlers, the TUI's `external_shutdown`)
    /// into this signal. The bridge thread exits once either side is set.
    pub fn bridge_flag(&self, flag: Arc<AtomicBool>) {
        let signal = self.clone();
        let _ = thread::Builder::new()
            .name("ab-shutdown-bridge".into())
            .spawn(move || {
                loop {
                    if flag.load(Ordering::SeqCst) {
                        signal.trigger(CancelReason::Shutdown);
                        return;
                    }
                    if signal.wait_timeout(Duration::from_millis(50)) {
                        flag.store(true, Ordering::SeqCst);
                        return;
                    }
                }
            });
    }
}

// --- Worker registry ---------------------------------------------------------------------------

/// Which concurrency class a worker turn belongs to (ADR 016 §1): specialist and standalone assignment turns count
/// against `runtime.max_concurrent_turns`; coordinator (Lead / Director) turns are uncapped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkerKind {
    Assignment,
    Specialist,
    Coordinator,
}

/// Running worker turns keyed by turn ID. Critical sections are O(1): the lock is never held
/// across I/O, sleeps or SQL.
type WorkerMap = HashMap<String, (TurnCancel, WorkerKind)>;

#[derive(Debug, Clone, Default)]
pub struct WorkerRegistry {
    inner: Arc<(Mutex<WorkerMap>, Condvar)>,
    /// Cancellations requested for turns that committed a launch but are not registered yet
    /// (forge.md §5.3). Lock order: `inner` before `preempted`.
    preempted: Arc<Mutex<HashMap<String, CancelReason>>>,
}

/// Soft cap of the preemption tombstone map (far above the real bound: committed-but-
/// unregistered launches ≤ worker concurrency). At the cap nothing is evicted.
pub const PREEMPT_TOMBSTONE_CAP: usize = 1024;

/// Result of [`WorkerRegistry::preempt`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreemptOutcome {
    /// The turn was registered and has been cancelled.
    Cancelled,
    /// A tombstone was recorded; `register` cancels the turn immediately.
    Tombstoned,
    /// The tombstone map is full; the caller retries on its next pass.
    Full,
}

fn finalize_cancel_deadline() -> Instant {
    Instant::now() + crate::runner::TERM_GRACE_MAX + Duration::from_secs(2)
}

/// Removes its turn from the registry when dropped (including on worker panic).
#[derive(Debug)]
pub struct WorkerGuard {
    registry: WorkerRegistry,
    turn_id: String,
}

impl Drop for WorkerGuard {
    fn drop(&mut self) {
        let (lock, cvar) = &*self.registry.inner;
        lock.lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.turn_id);
        cvar.notify_all();
    }
}

impl WorkerRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers a turn. A turn registered after a drain started is cancelled immediately by
    /// the caller via [`WorkerRegistry::cancel_all`] semantics (see `Supervisor`).
    pub fn register(&self, turn_id: &str, cancel: TurnCancel, kind: WorkerKind) -> WorkerGuard {
        let (lock, cvar) = &*self.inner;
        let tombstone = {
            let mut map = lock.lock().unwrap_or_else(|e| e.into_inner());
            map.insert(turn_id.to_string(), (cancel.clone(), kind));
            self.preempted
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(turn_id)
        };
        cvar.notify_all();
        if let Some(reason) = tombstone {
            cancel.cancel(reason, Some(finalize_cancel_deadline()));
        }
        WorkerGuard {
            registry: self.clone(),
            turn_id: turn_id.to_string(),
        }
    }

    /// Every registered worker (specialists and coordinators); used by drain.
    pub fn active_count(&self) -> usize {
        self.inner.0.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    /// Registered specialist and assignment workers: the set capped by `max_concurrent_turns`.
    pub fn specialist_count(&self) -> usize {
        self.inner
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .filter(|(_, kind)| matches!(kind, WorkerKind::Specialist | WorkerKind::Assignment))
            .count()
    }

    /// IDs of the turns with a live worker in this process.
    pub fn turn_ids(&self) -> Vec<String> {
        self.inner
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .keys()
            .cloned()
            .collect()
    }

    /// Cancels one turn. Returns `false` when it is not running.
    pub fn cancel(&self, turn_id: &str, reason: CancelReason, deadline: Option<Instant>) -> bool {
        let handle = self
            .inner
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(turn_id)
            .map(|(c, _)| c.clone());
        match handle {
            Some(c) => {
                c.cancel(reason, deadline);
                true
            }
            None => false,
        }
    }

    /// Cancels `turn_id` if registered, else records a tombstone that `register` honours
    /// (the turn committed its launch but its worker has not registered yet).
    pub fn preempt(&self, turn_id: &str, reason: CancelReason) -> PreemptOutcome {
        let handle = {
            let map = self.inner.0.lock().unwrap_or_else(|e| e.into_inner());
            match map.get(turn_id) {
                Some((h, _)) => Some(h.clone()),
                None => {
                    let mut tomb = self.preempted.lock().unwrap_or_else(|e| e.into_inner());
                    if !tomb.contains_key(turn_id) && tomb.len() >= PREEMPT_TOMBSTONE_CAP {
                        return PreemptOutcome::Full;
                    }
                    tomb.insert(turn_id.to_string(), reason);
                    None
                }
            }
        };
        match handle {
            Some(h) => {
                h.cancel(reason, Some(finalize_cancel_deadline()));
                PreemptOutcome::Cancelled
            }
            None => PreemptOutcome::Tombstoned,
        }
    }

    /// Turn IDs with an open preemption tombstone.
    pub fn tombstones(&self) -> Vec<String> {
        self.preempted
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .keys()
            .cloned()
            .collect()
    }

    /// Drops a tombstone whose turn row has ended (never an open cancellation).
    pub fn drop_tombstone(&self, turn_id: &str) -> bool {
        self.preempted
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(turn_id)
            .is_some()
    }

    /// Cancels every running turn. Handles are cloned out before signalling.
    pub fn cancel_all(&self, reason: CancelReason, deadline: Option<Instant>) -> usize {
        let handles: Vec<TurnCancel> = self
            .inner
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .map(|(c, _)| c.clone())
            .collect();
        for h in &handles {
            h.cancel(reason, deadline);
        }
        handles.len()
    }

    /// Waits until no worker is registered or the deadline passes. Returns `true` when empty.
    pub fn wait_empty(&self, deadline: Deadline) -> bool {
        let (lock, cvar) = &*self.inner;
        let mut map = lock.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if map.is_empty() {
                return true;
            }
            let Ok(left) = deadline.remaining() else {
                return false;
            };
            map = cvar
                .wait_timeout(map, left)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
    }
}

// --- Supervisor holder identity ----------------------------------------------------------------

/// `sup|<hostname>|<boot_id>|<pid>|<starttime>|<nonce>`; `boot_id`/`starttime` are `-` off Linux.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SupervisorHolder {
    pub hostname: String,
    pub boot_id: Option<String>,
    pub pid: u32,
    pub starttime: Option<i64>,
    pub nonce: String,
}

fn field(v: &Option<impl ToString>) -> String {
    v.as_ref()
        .map(|s| s.to_string())
        .unwrap_or_else(|| "-".into())
}

impl SupervisorHolder {
    /// The identity of this process.
    pub fn current() -> Self {
        let pid = std::process::id();
        Self {
            hostname: hostname(),
            boot_id: proc_group::current_boot_id(),
            pid,
            starttime: proc_group::proc_starttime(pid),
            nonce: Uuid::new_v4().simple().to_string()[..12].to_string(),
        }
    }

    pub fn encode(&self) -> String {
        format!(
            "sup|{}|{}|{}|{}|{}",
            self.hostname.replace('|', "_"),
            field(&self.boot_id),
            self.pid,
            field(&self.starttime),
            self.nonce
        )
    }

    pub fn parse(raw: &str) -> Option<Self> {
        let parts: Vec<&str> = raw.split('|').collect();
        let [tag, host, boot, pid, start, nonce] = parts.as_slice() else {
            return None;
        };
        if *tag != "sup" {
            return None;
        }
        let opt = |s: &str| (s != "-" && !s.is_empty()).then(|| s.to_string());
        Some(Self {
            hostname: host.to_string(),
            boot_id: opt(boot),
            pid: pid.parse().ok()?,
            starttime: match opt(start) {
                Some(s) => Some(s.parse().ok()?),
                None => None,
            },
            nonce: nonce.to_string(),
        })
    }
}

pub(crate) fn hostname() -> String {
    #[cfg(unix)]
    {
        let mut buf = [0u8; 256];
        // SAFETY: buf is valid for buf.len() bytes; gethostname NUL-terminates on success.
        let rc = unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) };
        if rc == 0 {
            let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
            if let Ok(s) = std::str::from_utf8(&buf[..end])
                && !s.is_empty()
            {
                return s.to_string();
            }
        }
    }
    std::env::var("HOSTNAME").unwrap_or_else(|_| "unknown-host".into())
}

/// Liveness of an observed (same-host) holder process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HolderLiveness {
    Alive,
    Dead,
    /// The probe failed in a way that proves nothing (e.g. `EACCES` on `/proc/<pid>/stat`):
    /// the holder may be live, so startup refuses (fail closed).
    Unknown(String),
}

/// Probes a same-host holder. Linux: `/proc/<pid>/stat` starttime must match. Elsewhere:
/// `kill(pid, 0)` (a reused PID can only cause a false refusal, never a takeover). Only proof
/// of absence (`ENOENT`/`ESRCH`) or a different starttime is `Dead`; any other failure is
/// `Unknown`.
pub fn probe_same_host(holder: &SupervisorHolder) -> HolderLiveness {
    #[cfg(target_os = "linux")]
    {
        liveness_from_starttime(holder, proc_group::probe_starttime(holder.pid))
    }
    #[cfg(all(unix, not(target_os = "linux")))]
    {
        let pid = libc::pid_t::try_from(holder.pid).unwrap_or(0);
        // SAFETY: signal 0 only checks permission/existence.
        let rc = unsafe { libc::kill(pid, 0) };
        let err = std::io::Error::last_os_error();
        match err.raw_os_error() {
            _ if rc == 0 => HolderLiveness::Alive,
            Some(libc::EPERM) => HolderLiveness::Alive,
            Some(libc::ESRCH) => HolderLiveness::Dead,
            _ => HolderLiveness::Unknown(format!("kill({pid}, 0): {err}")),
        }
    }
    #[cfg(not(unix))]
    {
        let _ = holder;
        HolderLiveness::Alive
    }
}

/// Same-host liveness from a fail-closed starttime observation of the holder's PID.
pub(crate) fn liveness_from_starttime(
    holder: &SupervisorHolder,
    observed: proc_group::StarttimeProbe,
) -> HolderLiveness {
    use proc_group::StarttimeProbe as P;
    match (holder.starttime, observed) {
        (_, P::Unknown(reason)) => HolderLiveness::Unknown(reason),
        (_, P::Absent) => HolderLiveness::Dead,
        (Some(want), P::Started(got)) if want == got => HolderLiveness::Alive,
        // A different starttime: the PID was reused, so the recorded holder is gone.
        (Some(_), P::Started(_)) => HolderLiveness::Dead,
        // Holder recorded no starttime: fall back to existence.
        (None, P::Started(_)) => HolderLiveness::Alive,
    }
}

/// What startup decided about an observed supervisor lease.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LeaseDecision {
    /// Empty slot or provably dead holder: take over.
    TakeOver,
    /// Cross-host holder whose lease expired: take over, loudly (not fenced).
    TakeOverCrossHost,
    /// A live (or unexpired cross-host) owner holds it.
    Refuse { reason: String },
}

/// Startup precedence (runtime.md §1): a live owner always beats expiry; same host with a
/// different boot is dead; cross-host refuses until expiry.
pub fn decide_lease(
    ours: &SupervisorHolder,
    observed_holder: &str,
    observed_expires_at: &str,
    probe: impl Fn(&SupervisorHolder) -> HolderLiveness,
) -> LeaseDecision {
    let Some(theirs) = SupervisorHolder::parse(observed_holder) else {
        // Unparsable holder: only an expired lease may be taken over.
        return if lease_expired(observed_expires_at) {
            LeaseDecision::TakeOver
        } else {
            LeaseDecision::Refuse {
                reason: format!("supervisor lease held by unrecognised holder `{observed_holder}`"),
            }
        };
    };
    if theirs.hostname != ours.hostname {
        return if lease_expired(observed_expires_at) {
            LeaseDecision::TakeOverCrossHost
        } else {
            LeaseDecision::Refuse {
                reason: format!(
                    "another process (pid {}) on host `{}` holds the supervisor lease",
                    theirs.pid, theirs.hostname
                ),
            }
        };
    }
    if let (Some(a), Some(b)) = (&theirs.boot_id, &ours.boot_id)
        && a != b
    {
        return LeaseDecision::TakeOver;
    }
    match probe(&theirs) {
        HolderLiveness::Alive => LeaseDecision::Refuse {
            reason: format!(
                "another process (pid {}) holds the supervisor lease for this repository",
                theirs.pid
            ),
        },
        HolderLiveness::Dead => LeaseDecision::TakeOver,
        HolderLiveness::Unknown(why) => LeaseDecision::Refuse {
            reason: format!(
                "another process (pid {}) holds the supervisor lease for this repository: its liveness \
                 could not be verified ({why}); refusing to take over the supervisor lease",
                theirs.pid
            ),
        },
    }
}

/// Whether an observed supervisor lease names a live holder, by the rule startup uses to take a
/// lease over: the holder is stale exactly when a fresh `ab up` would take its lease over
/// (#1613). Same host: the `/proc` starttime must match; another `boot_id` is dead; cross-host
/// and unparseable holders stay live until the lease expires; an unverifiable probe is live.
pub fn supervisor_lease_live(lease: &crate::board::Lease) -> bool {
    supervisor_lease_live_with(lease, &SupervisorHolder::current(), probe_same_host)
}

/// [`supervisor_lease_live`] with an injectable identity and probe (tests).
pub fn supervisor_lease_live_with(
    lease: &crate::board::Lease,
    ours: &SupervisorHolder,
    probe: impl Fn(&SupervisorHolder) -> HolderLiveness,
) -> bool {
    matches!(
        decide_lease(ours, &lease.holder, &lease.expires_at, probe),
        LeaseDecision::Refuse { .. }
    )
}

/// A supervisor owns the lease. Desktop launches may attach instead of failing.
#[derive(Debug)]
pub struct SupervisorBusy(pub(crate) String);

impl fmt::Display for SupervisorBusy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for SupervisorBusy {}

/// Result of [`acquire_supervisor_lease`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Acquired {
    Fresh,
    /// Took over from a dead (or expired cross-host) holder.
    TookOver {
        previous: String,
        cross_host: bool,
    },
}

/// Observes and acquires the supervisor lease with the startup precedence, re-observing after a
/// `Raced` takeover up to 3 times before refusing.
pub fn acquire_supervisor_lease(board: &mut Board, ours: &SupervisorHolder) -> Result<Acquired> {
    acquire_supervisor_lease_with(board, ours, probe_same_host)
}

/// [`acquire_supervisor_lease`] with an injectable same-host liveness probe (tests).
pub fn acquire_supervisor_lease_with(
    board: &mut Board,
    ours: &SupervisorHolder,
    probe: impl Fn(&SupervisorHolder) -> HolderLiveness,
) -> Result<Acquired> {
    let encoded = ours.encode();
    for _ in 0..TAKEOVER_ATTEMPTS {
        let observed = board.observe_supervisor_lease()?;
        let (prev, cross_host) = match &observed {
            None => (None, false),
            Some(lease) => match decide_lease(ours, &lease.holder, &lease.expires_at, &probe) {
                LeaseDecision::Refuse { reason } => return Err(SupervisorBusy(reason).into()),
                LeaseDecision::TakeOver => (Some(lease.holder.clone()), false),
                LeaseDecision::TakeOverCrossHost => (Some(lease.holder.clone()), true),
            },
        };
        match board.take_over_supervisor_lease(
            prev.as_deref(),
            &encoded,
            SUPERVISOR_LEASE_TTL_SECONDS,
        )? {
            TakeOver::Acquired => {
                return Ok(match prev {
                    None => Acquired::Fresh,
                    Some(previous) => Acquired::TookOver {
                        previous,
                        cross_host,
                    },
                });
            }
            TakeOver::Raced { .. } => continue,
        }
    }
    let holder = board
        .observe_supervisor_lease()?
        .map(|l| l.holder)
        .unwrap_or_default();
    match SupervisorHolder::parse(&holder) {
        Some(h) => bail!(
            "another process (pid {}) won the supervisor lease race",
            h.pid
        ),
        None => bail!("lost the supervisor lease race to `{holder}`"),
    }
}

// --- Lease keeper ------------------------------------------------------------------------------

/// Renews the supervisor lease on its own connection every [`LEASE_RENEW_INTERVAL`]. Zero rows
/// updated means the lease is lost: it sets `fenced` and triggers a `LeaseLost` shutdown. Busy or
/// SQL errors are retried, never treated as loss.
pub struct LeaseKeeper {
    stop: ShutdownSignal,
    handle: Option<JoinHandle<()>>,
}

impl LeaseKeeper {
    pub fn spawn(
        db_path: PathBuf,
        ours: String,
        shutdown: ShutdownSignal,
        fenced: Arc<AtomicBool>,
        interval: Duration,
        log: impl Fn(String) + Send + 'static,
    ) -> Self {
        let stop = ShutdownSignal::new();
        let keeper_stop = stop.clone();
        let handle = thread::Builder::new()
            .name("ab-lease-keeper".into())
            .spawn(move || {
                let mut board: Option<Board> = None;
                while !keeper_stop.wait_timeout(interval) {
                    if board.is_none() {
                        match Board::open_and_init(&db_path) {
                            Ok(b) => {
                                let _ = b.conn().busy_timeout(KEEPER_BUSY_TIMEOUT);
                                board = Some(b);
                            }
                            Err(err) => {
                                log(format!(
                                    "[ab up] lease keeper: open failed (retrying): {err:#}"
                                ));
                                continue;
                            }
                        }
                    }
                    let Some(b) = board.as_mut() else { continue };
                    match b.renew_supervisor_lease(&ours, SUPERVISOR_LEASE_TTL_SECONDS) {
                        Ok(true) => {}
                        Ok(false) => {
                            fenced.store(true, Ordering::SeqCst);
                            log("[ab up] supervisor lease lost; fencing and draining".into());
                            shutdown.trigger(CancelReason::LeaseLost);
                            return;
                        }
                        Err(err) => {
                            log(format!(
                                "[ab up] lease keeper: renew failed (retrying): {err:#}"
                            ));
                        }
                    }
                }
            })
            .ok();
        Self { stop, handle }
    }

    /// Stops renewal. The join is bounded by `deadline`; on timeout the thread is detached.
    pub fn stop(mut self, deadline: Deadline) {
        self.stop.trigger(CancelReason::Shutdown);
        if let Some(h) = self.handle.take() {
            let _ = proc_group::join_until(h, deadline.at);
        }
    }
}

impl Drop for LeaseKeeper {
    fn drop(&mut self) {
        self.stop.trigger(CancelReason::Shutdown);
    }
}

#[cfg(test)]
mod tests;
