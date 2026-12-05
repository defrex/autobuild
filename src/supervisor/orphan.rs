//! Orphan-turn safety after a supervisor crash (T-41 CP6, ADR 010; runtime.md section 1).
//!
//! The split is enforced by type:
//! - [`ProcClassifier`] is **read-only**: it reads `/proc` through a [`ProcFs`] and holds no
//!   signaller. `--assume-dead` request processing (R1) and the CLI preflight only ever get one.
//! - [`OrphanReaper`] is the ordinary signal-capable startup/tick path (R2): classify,
//!   TERM/KILL verified members through a [`Signaller`], then re-classify.
//!
//! Identity rules (plan #724 section 3, #736 section B4, #749 section A'):
//! - recorded host differs from ours: `Unknown` (never proven dead across hosts);
//! - same host, recorded `boot_id` differs: proven dead without a scan;
//! - candidates are members with `pgrp == proc_pgid` plus same-uid processes tagged
//!   `AB_TURN_ID=<turn>` (catches `setsid` escapes); `Z`/`X` states are dead;
//! - a candidate is verified when it is the leader with the exact recorded starttime, or its
//!   starttime is >= the recorded leader starttime and it carries the tag (or the leader is
//!   verified alive);
//! - an unverified candidate, a different-uid pgid member, or any `/proc` error other than
//!   `ENOENT`/`ESRCH` is `Unknown` (fail closed). "No candidates" requires a complete scan.

use std::collections::BTreeMap;
use std::io;
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, Instant};

use crate::board::TurnRun;
use crate::supervisor::lifecycle::SupervisorHolder;

/// Read access to a process table (real `/proc` or a fixture tree for error injection).
pub trait ProcFs: Send + Sync {
    /// Every PID currently listed. An error means the enumeration is incomplete.
    fn list_pids(&self) -> io::Result<Vec<u32>>;
    /// Raw `/proc/<pid>/stat`.
    fn stat(&self, pid: u32) -> io::Result<String>;
    /// Raw NUL-separated `/proc/<pid>/environ`.
    fn environ(&self, pid: u32) -> io::Result<Vec<u8>>;
    /// Owner uid of `/proc/<pid>`.
    fn owner_uid(&self, pid: u32) -> io::Result<u32>;
    fn my_uid(&self) -> u32;
    fn boot_id(&self) -> Option<String>;
    fn hostname(&self) -> String;
}

/// The real `/proc` (Linux). Elsewhere enumeration fails, so every turn is `Unknown`.
pub struct RealProcFs;

impl ProcFs for RealProcFs {
    fn list_pids(&self) -> io::Result<Vec<u32>> {
        if !cfg!(target_os = "linux") {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "no /proc on this platform",
            ));
        }
        let mut pids = Vec::new();
        for entry in std::fs::read_dir("/proc")? {
            let entry = entry?;
            if let Some(pid) = entry.file_name().to_str().and_then(|s| s.parse().ok()) {
                pids.push(pid);
            }
        }
        Ok(pids)
    }

    fn stat(&self, pid: u32) -> io::Result<String> {
        std::fs::read_to_string(format!("/proc/{pid}/stat"))
    }

    fn environ(&self, pid: u32) -> io::Result<Vec<u8>> {
        std::fs::read(format!("/proc/{pid}/environ"))
    }

    #[cfg(unix)]
    fn owner_uid(&self, pid: u32) -> io::Result<u32> {
        use std::os::unix::fs::MetadataExt;
        Ok(std::fs::metadata(format!("/proc/{pid}"))?.uid())
    }

    #[cfg(not(unix))]
    fn owner_uid(&self, _pid: u32) -> io::Result<u32> {
        Err(io::Error::new(io::ErrorKind::Unsupported, "no uid"))
    }

    fn my_uid(&self) -> u32 {
        #[cfg(unix)]
        {
            // SAFETY: getuid has no preconditions and cannot fail.
            unsafe { libc::getuid() }
        }
        #[cfg(not(unix))]
        {
            0
        }
    }

    fn boot_id(&self) -> Option<String> {
        crate::proc_group::current_boot_id()
    }

    fn hostname(&self) -> String {
        crate::supervisor::lifecycle::hostname()
    }
}

/// Recorded identity of a possibly orphaned turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnIdentity {
    pub turn_id: String,
    pub pgid: Option<i64>,
    pub starttime: Option<i64>,
    pub boot_id: Option<String>,
    /// Hostname of the supervisor that launched the turn (from `supervisor_holder`).
    pub host: Option<String>,
}

impl TurnIdentity {
    pub fn from_turn(turn: &TurnRun) -> Self {
        Self {
            turn_id: turn.id.clone(),
            pgid: turn.proc_pgid,
            starttime: turn.proc_starttime,
            boot_id: turn.proc_boot_id.clone(),
            host: turn
                .supervisor_holder
                .as_deref()
                .and_then(SupervisorHolder::parse)
                .map(|h| h.hostname),
        }
    }
}

/// A verified live member of an orphaned turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct LiveMember {
    pub pid: u32,
    pub starttime: i64,
}

/// Aggregate classification, in precedence order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TurnClass {
    /// At least one verified live member, even if other members or the enumeration are unknown.
    AnyVerifiedAlive {
        members: Vec<LiveMember>,
        unknowns: Vec<String>,
    },
    /// No verified live member, but something could not be verified.
    Unverifiable(Vec<String>),
    /// A complete scan found no candidate (or the machine rebooted since).
    ProvenDead,
}

#[derive(Debug, Clone)]
struct Parsed {
    state: char,
    pgrp: i64,
    starttime: i64,
}

fn parse_stat(stat: &str) -> Option<Parsed> {
    let rest = &stat[stat.rfind(')')? + 1..];
    let fields: Vec<&str> = rest.split_whitespace().collect();
    // Field 3 is `state`, field 5 `pgrp`, field 22 `starttime`.
    Some(Parsed {
        state: fields.first()?.chars().next()?,
        pgrp: fields.get(5 - 3)?.parse().ok()?,
        starttime: fields.get(22 - 3)?.parse().ok()?,
    })
}

fn gone(err: &io::Error) -> bool {
    err.kind() == io::ErrorKind::NotFound || err.raw_os_error() == Some(libc_esrch())
}

const fn libc_esrch() -> i32 {
    3 // ESRCH on Linux and macOS.
}

fn has_tag(environ: &[u8], tag: &[u8]) -> bool {
    environ.split(|b| *b == 0).any(|entry| entry == tag)
}

/// Read-only classifier. It holds no signaller by construction.
pub struct ProcClassifier<'a> {
    procfs: &'a dyn ProcFs,
}

impl<'a> ProcClassifier<'a> {
    pub fn new(procfs: &'a dyn ProcFs) -> Self {
        Self { procfs }
    }

    pub fn classify_turn(&self, id: &TurnIdentity) -> TurnClass {
        let my_host = self.procfs.hostname();
        if let Some(host) = id.host.as_deref()
            && host != my_host
        {
            return TurnClass::Unverifiable(vec![format!("recorded on host {host}")]);
        }
        if let (Some(rec), Some(cur)) = (id.boot_id.as_deref(), self.procfs.boot_id())
            && rec != cur
        {
            return TurnClass::ProvenDead;
        }
        let mut unknowns = Vec::new();
        let pids = match self.procfs.list_pids() {
            Ok(p) => p,
            Err(err) => {
                return TurnClass::Unverifiable(vec![format!("proc enumeration: {err}")]);
            }
        };
        let tag = format!("AB_TURN_ID={}", id.turn_id).into_bytes();
        let my_uid = self.procfs.my_uid();
        // (pid, starttime, is_pg_member, tagged)
        let mut candidates: Vec<(u32, i64, bool, bool)> = Vec::new();
        for pid in pids {
            let parsed = match self.procfs.stat(pid) {
                Ok(raw) => match parse_stat(&raw) {
                    Some(p) => p,
                    None => {
                        unknowns.push(format!("pid {pid}: unparsable stat"));
                        continue;
                    }
                },
                Err(e) if gone(&e) => continue,
                Err(e) => {
                    unknowns.push(format!("pid {pid}: stat: {e}"));
                    continue;
                }
            };
            if matches!(parsed.state, 'Z' | 'X') {
                continue;
            }
            let member = id.pgid.is_some_and(|g| g == parsed.pgrp);
            let uid = match self.procfs.owner_uid(pid) {
                Ok(u) => u,
                Err(e) if gone(&e) => continue,
                Err(e) => {
                    unknowns.push(format!("pid {pid}: owner: {e}"));
                    continue;
                }
            };
            if uid != my_uid {
                if member {
                    unknowns.push(format!("pgid member {pid} owned by uid {uid}"));
                }
                continue;
            }
            let tagged = match self.procfs.environ(pid) {
                Ok(env) => has_tag(&env, &tag),
                Err(e) if gone(&e) => continue,
                Err(e)
                    if !member
                        && matches!(e.raw_os_error(), Some(libc::EACCES | libc::EPERM))
                        && id.starttime.is_some_and(|st| parsed.starttime < st) =>
                {
                    // Same-uid non-dumpable processes (agents, setgid binaries, sandboxed
                    // browser renderers) refuse `environ`. One that started strictly before
                    // the turn's leader cannot be its escape, so it does not make the turn
                    // unverifiable. This is the ONLY permission-error exception (#999, #1026):
                    // parent age, executable name and ancestry never prove nonmembership.
                    continue;
                }
                Err(e) => {
                    unknowns.push(format!("pid {pid}: environ: {e}"));
                    continue;
                }
            };
            if member || tagged {
                candidates.push((pid, parsed.starttime, member, tagged));
            }
        }
        let leader_alive = match (id.pgid, id.starttime) {
            (Some(g), Some(st)) => candidates
                .iter()
                .any(|(pid, s, _, _)| i64::from(*pid) == g && *s == st),
            _ => false,
        };
        let mut members = Vec::new();
        for (pid, start, _member, tagged) in candidates {
            let is_leader = id.pgid.is_some_and(|g| g == i64::from(pid))
                && id.starttime.is_some_and(|st| st == start);
            let after_leader = id.starttime.is_none_or(|st| start >= st);
            if is_leader || (after_leader && (tagged || leader_alive)) {
                members.push(LiveMember {
                    pid,
                    starttime: start,
                });
            } else {
                unknowns.push(format!(
                    "pgid member {pid} (starttime {start}) unverifiable: no turn tag and the leader is gone"
                ));
            }
        }
        if !members.is_empty() {
            members.sort();
            TurnClass::AnyVerifiedAlive { members, unknowns }
        } else if !unknowns.is_empty() {
            TurnClass::Unverifiable(unknowns)
        } else {
            TurnClass::ProvenDead
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sig {
    Term,
    Kill,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SignalResult {
    Sent,
    /// The process exited, or its identity changed since classification (never signalled).
    Gone,
    /// The signal could not be delivered safely (for example `pidfd_open` ENOSYS/EPERM).
    Unknown(String),
}

/// Sends a signal to one verified member. Implementations must re-verify the identity after
/// pinning the process so a recycled PID is never signalled.
pub trait Signaller: Send + Sync {
    fn signal(&self, member: LiveMember, sig: Sig) -> SignalResult;
}

/// `pidfd_open` + starttime re-check + `pidfd_send_signal` (Linux); `Unknown` elsewhere.
pub struct PidfdSignaller;

impl Signaller for PidfdSignaller {
    #[cfg(target_os = "linux")]
    fn signal(&self, member: LiveMember, sig: Sig) -> SignalResult {
        let pid = member.pid as libc::pid_t;
        // SAFETY: plain syscall with integer arguments; the returned fd is closed below.
        let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) };
        if fd < 0 {
            let err = io::Error::last_os_error();
            return if err.raw_os_error() == Some(libc::ESRCH) {
                SignalResult::Gone
            } else {
                SignalResult::Unknown(format!("pidfd_open {pid}: {err}"))
            };
        }
        let fd = fd as libc::c_int;
        let result = (|| {
            // The pidfd pins the process; re-check it is still the classified one.
            match RealProcFs.stat(member.pid) {
                Ok(raw) => match parse_stat(&raw) {
                    Some(p) if p.starttime == member.starttime && !matches!(p.state, 'Z' | 'X') => {
                    }
                    _ => return SignalResult::Gone,
                },
                Err(e) if gone(&e) => return SignalResult::Gone,
                Err(e) => return SignalResult::Unknown(format!("re-verify {pid}: {e}")),
            }
            let signo = match sig {
                Sig::Term => libc::SIGTERM,
                Sig::Kill => libc::SIGKILL,
            };
            // SAFETY: fd is a valid pidfd we own; null siginfo is allowed.
            let rc = unsafe {
                libc::syscall(
                    libc::SYS_pidfd_send_signal,
                    fd,
                    signo,
                    std::ptr::null::<libc::siginfo_t>(),
                    0,
                )
            };
            if rc == 0 {
                SignalResult::Sent
            } else {
                let err = io::Error::last_os_error();
                if err.raw_os_error() == Some(libc::ESRCH) {
                    SignalResult::Gone
                } else {
                    SignalResult::Unknown(format!("pidfd_send_signal {pid}: {err}"))
                }
            }
        })();
        // SAFETY: fd was returned by pidfd_open and is closed exactly once.
        unsafe { libc::close(fd) };
        result
    }

    #[cfg(not(target_os = "linux"))]
    fn signal(&self, member: LiveMember, _sig: Sig) -> SignalResult {
        SignalResult::Unknown(format!("no pidfd on this platform (pid {})", member.pid))
    }
}

/// Test signaller: records every signal and optionally applies an effect (for fixture trees).
#[derive(Default)]
pub struct RecordingSignaller {
    pub sent: Mutex<Vec<(u32, Sig)>>,
    #[allow(clippy::type_complexity)]
    effect: Option<Box<dyn Fn(LiveMember, Sig) + Send + Sync>>,
}

impl RecordingSignaller {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_effect(effect: impl Fn(LiveMember, Sig) + Send + Sync + 'static) -> Self {
        Self {
            sent: Mutex::new(Vec::new()),
            effect: Some(Box::new(effect)),
        }
    }

    pub fn sent(&self) -> Vec<(u32, Sig)> {
        self.sent.lock().expect("recording signaller").clone()
    }
}

impl Signaller for RecordingSignaller {
    fn signal(&self, member: LiveMember, sig: Sig) -> SignalResult {
        self.sent
            .lock()
            .expect("recording signaller")
            .push((member.pid, sig));
        if let Some(effect) = &self.effect {
            effect(member, sig);
        }
        SignalResult::Sent
    }
}

/// Result of the signal-capable scan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScanOutcome {
    /// Nothing was alive (complete scan, or reboot).
    ProvenDead,
    /// Verified members were signalled and a re-scan proved the turn dead.
    Killed(Vec<LiveMember>),
    /// Fail closed: the turn must be held with this reason.
    Held(String),
}

/// The ordinary signal-capable orphan scan (startup and tick, R2).
pub struct OrphanReaper<'a> {
    classifier: ProcClassifier<'a>,
    signaller: &'a dyn Signaller,
    /// How long to wait for TERM before KILL.
    pub term_grace: Duration,
    /// Overall bound per turn.
    pub limit: Duration,
    pub poll: Duration,
}

impl<'a> OrphanReaper<'a> {
    pub fn new(procfs: &'a dyn ProcFs, signaller: &'a dyn Signaller) -> Self {
        Self {
            classifier: ProcClassifier::new(procfs),
            signaller,
            term_grace: Duration::from_secs(5),
            limit: Duration::from_secs(10),
            poll: Duration::from_millis(50),
        }
    }

    pub fn classifier(&self) -> &ProcClassifier<'a> {
        &self.classifier
    }

    /// `scan_orphans(turn)`: classify, TERM verified members, wait up to `term_grace`, KILL,
    /// re-scan to catch forks, all within `limit`. Any survivor or unknown fails closed.
    pub fn scan_orphans(&self, id: &TurnIdentity) -> ScanOutcome {
        let start = Instant::now();
        let deadline = start + self.limit;
        let mut killed: BTreeMap<u32, LiveMember> = BTreeMap::new();
        let mut sig = Sig::Term;
        let mut term_sent_at: Option<Instant> = None;
        loop {
            let (members, unknowns) = match self.classifier.classify_turn(id) {
                TurnClass::ProvenDead => {
                    return if killed.is_empty() {
                        ScanOutcome::ProvenDead
                    } else {
                        ScanOutcome::Killed(killed.into_values().collect())
                    };
                }
                TurnClass::Unverifiable(reasons) => return ScanOutcome::Held(reasons.join("; ")),
                TurnClass::AnyVerifiedAlive { members, unknowns } => (members, unknowns),
            };
            if !unknowns.is_empty() {
                // Never signal while part of the turn is unverifiable: hold it as a unit.
                return ScanOutcome::Held(unknowns.join("; "));
            }
            if Instant::now() >= deadline {
                return ScanOutcome::Held(format!(
                    "{} verified member(s) survived TERM/KILL within {:?}: {}",
                    members.len(),
                    self.limit,
                    members
                        .iter()
                        .map(|m| m.pid.to_string())
                        .collect::<Vec<_>>()
                        .join(",")
                ));
            }
            if let Some(at) = term_sent_at
                && sig == Sig::Term
                && at.elapsed() >= self.term_grace
            {
                sig = Sig::Kill;
            }
            let fresh: Vec<LiveMember> = members
                .iter()
                .filter(|m| sig == Sig::Kill || !killed.contains_key(&m.pid))
                .copied()
                .collect();
            for m in fresh {
                match self.signaller.signal(m, sig) {
                    SignalResult::Sent => {
                        killed.insert(m.pid, m);
                    }
                    SignalResult::Gone => {}
                    SignalResult::Unknown(reason) => return ScanOutcome::Held(reason),
                }
            }
            if sig == Sig::Term && term_sent_at.is_none() {
                term_sent_at = Some(Instant::now());
            }
            thread::sleep(
                self.poll
                    .min(deadline.saturating_duration_since(Instant::now())),
            );
        }
    }
}

#[cfg(test)]
#[path = "orphan/tests.rs"]
pub(crate) mod tests;
