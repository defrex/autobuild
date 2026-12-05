use std::collections::BTreeMap;
use std::io;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use super::*;

pub(crate) const ME: u32 = 1000;
pub(crate) const TURN: &str = "trn_orphan";

#[derive(Clone)]
pub(crate) enum Entry {
    Proc {
        state: char,
        pgrp: i64,
        start: i64,
        uid: u32,
        tagged: bool,
    },
    /// Injected per-file errors.
    Err {
        stat: Option<io::ErrorKind>,
        stat_raw: Option<String>,
        environ: Option<i32>,
        pgrp: i64,
        start: i64,
    },
}

#[derive(Default)]
pub(crate) struct Fixture {
    pub(crate) procs: Mutex<BTreeMap<u32, Entry>>,
    pub(crate) enum_err: Option<i32>,
    pub(crate) boot: Option<String>,
    pub(crate) host: String,
}

impl Fixture {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            boot: Some("boot-a".into()),
            host: "hostA".into(),
            ..Default::default()
        })
    }
    pub(crate) fn with(self: Arc<Self>, pid: u32, e: Entry) -> Arc<Self> {
        self.procs.lock().unwrap().insert(pid, e);
        self
    }
    pub(crate) fn alive(&self, pid: u32) -> bool {
        self.procs.lock().unwrap().contains_key(&pid)
    }
    pub(crate) fn remove(&self, pid: u32) {
        self.procs.lock().unwrap().remove(&pid);
    }
}

pub(crate) fn p(pgrp: i64, start: i64, tagged: bool) -> Entry {
    Entry::Proc {
        state: 'S',
        pgrp,
        start,
        uid: ME,
        tagged,
    }
}

fn stat_line(pid: u32, state: char, pgrp: i64, start: i64) -> String {
    // pid (comm) state ppid pgrp session tty tpgid flags minflt cminflt majflt cmajflt utime
    // stime cutime cstime priority nice threads itrealvalue starttime ...
    format!(
        "{pid} (we ird) comm) {state} 1 {pgrp} {pgrp} 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 {start} 0 0"
    )
}

impl ProcFs for Fixture {
    fn list_pids(&self) -> io::Result<Vec<u32>> {
        if let Some(code) = self.enum_err {
            return Err(io::Error::from_raw_os_error(code));
        }
        Ok(self.procs.lock().unwrap().keys().copied().collect())
    }
    fn stat(&self, pid: u32) -> io::Result<String> {
        match self.procs.lock().unwrap().get(&pid) {
            None => Err(io::ErrorKind::NotFound.into()),
            Some(Entry::Proc {
                state, pgrp, start, ..
            }) => Ok(stat_line(pid, *state, *pgrp, *start)),
            Some(Entry::Err {
                stat,
                stat_raw,
                pgrp,
                start,
                ..
            }) => {
                if let Some(k) = stat {
                    Err((*k).into())
                } else if let Some(raw) = stat_raw {
                    Ok(raw.clone())
                } else {
                    Ok(stat_line(pid, 'S', *pgrp, *start))
                }
            }
        }
    }
    fn environ(&self, pid: u32) -> io::Result<Vec<u8>> {
        let tag = format!("PATH=/bin\0AB_TURN_ID={TURN}\0");
        match self.procs.lock().unwrap().get(&pid) {
            None => Err(io::ErrorKind::NotFound.into()),
            Some(Entry::Proc { tagged, .. }) => Ok(if *tagged {
                tag.into_bytes()
            } else {
                b"PATH=/bin\0AB_TURN_ID=trn_other\0".to_vec()
            }),
            Some(Entry::Err { environ, .. }) => match environ {
                Some(code) => Err(io::Error::from_raw_os_error(*code)),
                None => Ok(Vec::new()),
            },
        }
    }
    fn owner_uid(&self, pid: u32) -> io::Result<u32> {
        match self.procs.lock().unwrap().get(&pid) {
            None => Err(io::ErrorKind::NotFound.into()),
            Some(Entry::Proc { uid, .. }) => Ok(*uid),
            Some(Entry::Err { .. }) => Ok(ME),
        }
    }
    fn my_uid(&self) -> u32 {
        ME
    }
    fn boot_id(&self) -> Option<String> {
        self.boot.clone()
    }
    fn hostname(&self) -> String {
        self.host.clone()
    }
}

pub(crate) fn ident() -> TurnIdentity {
    TurnIdentity {
        turn_id: TURN.into(),
        pgid: Some(500),
        starttime: Some(1000),
        boot_id: Some("boot-a".into()),
        host: Some("hostA".into()),
    }
}

fn classify(fx: &Fixture, id: &TurnIdentity) -> TurnClass {
    ProcClassifier::new(fx).classify_turn(id)
}

fn fast<'a>(fx: &'a Fixture, sig: &'a dyn Signaller) -> OrphanReaper<'a> {
    let mut r = OrphanReaper::new(fx, sig);
    r.term_grace = Duration::from_millis(30);
    r.limit = Duration::from_millis(300);
    r.poll = Duration::from_millis(5);
    r
}

#[test]
fn scan_no_candidates_is_proven_dead() {
    let fx = Fixture::new()
        .with(1, p(1, 1, false))
        .with(700, p(700, 2000, false));
    assert_eq!(classify(&fx, &ident()), TurnClass::ProvenDead);
}

#[test]
fn scan_leader_with_exact_starttime_is_verified() {
    let fx = Fixture::new()
        .with(500, p(500, 1000, false))
        .with(501, p(500, 1001, false));
    assert_eq!(
        classify(&fx, &ident()),
        TurnClass::AnyVerifiedAlive {
            members: vec![
                LiveMember {
                    pid: 500,
                    starttime: 1000
                },
                LiveMember {
                    pid: 501,
                    starttime: 1001
                }
            ],
            unknowns: vec![]
        }
    );
}

#[test]
fn scan_untagged_member_without_leader_is_unverifiable() {
    let fx = Fixture::new().with(501, p(500, 1001, false));
    assert!(matches!(
        classify(&fx, &ident()),
        TurnClass::Unverifiable(_)
    ));
}

#[test]
fn scan_tagged_setsid_escape_is_verified() {
    // Different pgrp (setsid), but carries the turn tag and started after the leader.
    let fx = Fixture::new().with(900, p(900, 1500, true));
    assert!(matches!(
        classify(&fx, &ident()),
        TurnClass::AnyVerifiedAlive { ref members, .. } if members[0].pid == 900
    ));
}

#[test]
fn scan_pid_reuse_is_held_and_never_signalled() {
    // Recorded pgid now names an unrelated leader with a different starttime and no tag.
    let fx = Fixture::new().with(500, p(500, 77777, false));
    let sig = RecordingSignaller::new();
    let out = fast(&fx, &sig).scan_orphans(&ident());
    assert!(matches!(out, ScanOutcome::Held(_)), "{out:?}");
    assert!(sig.sent().is_empty());
}

#[test]
fn scan_reboot_is_proven_dead_without_scan() {
    let mut fx = Fixture {
        boot: Some("boot-b".into()),
        host: "hostA".into(),
        enum_err: Some(libc::EACCES),
        ..Default::default()
    };
    fx.procs.get_mut().unwrap().insert(500, p(500, 1000, true));
    assert_eq!(classify(&fx, &ident()), TurnClass::ProvenDead);
}

#[test]
fn scan_host_mismatch_with_boot_mismatch_is_held() {
    let fx = Fixture {
        boot: Some("boot-b".into()),
        host: "hostB".into(),
        ..Default::default()
    };
    assert!(matches!(
        classify(&fx, &ident()),
        TurnClass::Unverifiable(ref r) if r[0].contains("hostA")
    ));
}

#[test]
fn scan_enumeration_error_is_held() {
    let fx = Fixture {
        boot: Some("boot-a".into()),
        host: "hostA".into(),
        enum_err: Some(libc::EACCES),
        ..Default::default()
    };
    assert!(matches!(
        classify(&fx, &ident()),
        TurnClass::Unverifiable(ref r) if r[0].starts_with("proc enumeration")
    ));
}

fn err_entry(stat: Option<io::ErrorKind>, raw: Option<&str>, environ: Option<i32>) -> Entry {
    Entry::Err {
        stat,
        stat_raw: raw.map(str::to_string),
        environ,
        pgrp: 500,
        start: 1001,
    }
}

#[test]
fn scan_eacces_environ_on_member_is_held() {
    let fx = Fixture::new().with(501, err_entry(None, None, Some(libc::EACCES)));
    assert!(matches!(
        classify(&fx, &ident()),
        TurnClass::Unverifiable(_)
    ));
}

#[test]
fn scan_eio_stat_is_held() {
    let fx = Fixture::new().with(501, err_entry(Some(io::ErrorKind::Other), None, None));
    assert!(matches!(
        classify(&fx, &ident()),
        TurnClass::Unverifiable(_)
    ));
}

#[test]
fn scan_unparsable_stat_is_held() {
    let fx = Fixture::new().with(501, err_entry(None, Some("garbage"), None));
    assert!(matches!(
        classify(&fx, &ident()),
        TurnClass::Unverifiable(_)
    ));
}

#[test]
fn scan_enoent_mid_scan_is_skipped_then_proven_dead() {
    let fx = Fixture::new().with(501, err_entry(Some(io::ErrorKind::NotFound), None, None));
    assert_eq!(classify(&fx, &ident()), TurnClass::ProvenDead);
    // Contrast: the same fixture with the entry removed is also proven dead.
    fx.remove(501);
    assert_eq!(classify(&fx, &ident()), TurnClass::ProvenDead);
}

#[test]
fn scan_zombie_counts_as_dead() {
    let fx = Fixture::new().with(
        500,
        Entry::Proc {
            state: 'Z',
            pgrp: 500,
            start: 1000,
            uid: ME,
            tagged: true,
        },
    );
    assert_eq!(classify(&fx, &ident()), TurnClass::ProvenDead);
}

#[test]
fn scan_different_uid_member_is_unverifiable_but_nonmember_is_skipped() {
    let other = |pgrp| Entry::Proc {
        state: 'S',
        pgrp,
        start: 1001,
        uid: 0,
        tagged: true,
    };
    let fx = Fixture::new().with(42, other(42));
    assert_eq!(classify(&fx, &ident()), TurnClass::ProvenDead);
    fx.procs.lock().unwrap().insert(501, other(500));
    assert!(matches!(
        classify(&fx, &ident()),
        TurnClass::Unverifiable(_)
    ));
}

#[test]
fn classify_live_beats_unknown() {
    // #749 (b) case 1: an EACCES member plus a verified tagged member is AnyVerifiedAlive.
    let fx = Fixture::new()
        .with(501, err_entry(None, None, Some(libc::EACCES)))
        .with(900, p(900, 1500, true));
    match classify(&fx, &ident()) {
        TurnClass::AnyVerifiedAlive { members, unknowns } => {
            assert_eq!(members.len(), 1);
            assert_eq!(unknowns.len(), 1);
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn scan_null_pgid_uses_tag_only() {
    let id = TurnIdentity {
        pgid: None,
        starttime: None,
        ..ident()
    };
    let fx = Fixture::new()
        .with(500, p(500, 5, false))
        .with(901, p(901, 9, true));
    match classify(&fx, &id) {
        TurnClass::AnyVerifiedAlive { members, .. } => {
            assert_eq!(members.iter().map(|m| m.pid).collect::<Vec<_>>(), vec![901])
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn reaper_terms_then_proves_dead() {
    let fx = Fixture::new()
        .with(500, p(500, 1000, true))
        .with(501, p(500, 1001, true));
    let fx2 = Arc::clone(&fx);
    let sig = RecordingSignaller::with_effect(move |m, _| fx2.remove(m.pid));
    let out = fast(&fx, &sig).scan_orphans(&ident());
    assert!(
        matches!(out, ScanOutcome::Killed(ref k) if k.len() == 2),
        "{out:?}"
    );
    assert_eq!(sig.sent(), vec![(500, Sig::Term), (501, Sig::Term)]);
    assert!(!fx.alive(500) && !fx.alive(501));
}

#[test]
fn reaper_escalates_to_kill_and_rescans_forks() {
    let fx = Fixture::new().with(500, p(500, 1000, true));
    let fx2 = Arc::clone(&fx);
    let sig = RecordingSignaller::with_effect(move |m, s| {
        if s == Sig::Kill {
            fx2.remove(m.pid);
        } else if m.pid == 500 {
            // TERM is ignored, and the leader forks a tagged child.
            fx2.procs.lock().unwrap().insert(502, p(500, 1002, true));
        }
    });
    let out = fast(&fx, &sig).scan_orphans(&ident());
    assert!(matches!(out, ScanOutcome::Killed(_)), "{out:?}");
    let sent = sig.sent();
    assert!(
        sent.contains(&(500, Sig::Kill)) && sent.contains(&(502, Sig::Kill)),
        "{sent:?}"
    );
    assert!(!fx.alive(500) && !fx.alive(502));
}

#[test]
fn reaper_survivor_is_held() {
    let fx = Fixture::new().with(500, p(500, 1000, true));
    let sig = RecordingSignaller::new();
    let out = fast(&fx, &sig).scan_orphans(&ident());
    assert!(
        matches!(out, ScanOutcome::Held(ref r) if r.contains("survived")),
        "{out:?}"
    );
}

#[test]
fn reaper_never_signals_when_part_is_unknown() {
    let fx = Fixture::new()
        .with(501, err_entry(None, None, Some(libc::EACCES)))
        .with(900, p(900, 1500, true));
    let sig = RecordingSignaller::new();
    let out = fast(&fx, &sig).scan_orphans(&ident());
    assert!(matches!(out, ScanOutcome::Held(_)), "{out:?}");
    assert!(sig.sent().is_empty());
}

/// Kills (SIGKILL) and reaps a test child on every path, including panics, so real-`/proc`
/// tests never leak a process. `disarm` once the test reaped it itself.
pub(crate) struct ReapGuard {
    pub(crate) pid: u32,
    pub(crate) child: Option<std::process::Child>,
}

impl ReapGuard {
    pub(crate) fn new(child: std::process::Child) -> Self {
        Self {
            pid: child.id(),
            child: Some(child),
        }
    }
    pub(crate) fn disarm(&mut self) {
        self.pid = 0;
        self.child = None;
    }
}

impl Drop for ReapGuard {
    fn drop(&mut self) {
        if let Some(mut c) = self.child.take() {
            let _ = c.kill();
            let _ = c.wait();
        } else if self.pid != 0 {
            // The child moved to a reaper thread that has not finished: kill by PID (still
            // unreaped, so the PID cannot have been recycled).
            #[cfg(unix)]
            // SAFETY: plain kill(2) on a PID we spawned and have not reaped.
            unsafe {
                libc::kill(self.pid as i32, libc::SIGKILL);
            }
        }
    }
}

#[cfg(target_os = "linux")]
#[test]
fn real_proc_tagged_setsid_child_is_verified_and_killed_by_pidfd() {
    use std::process::Command;
    // Isolated PID namespace + namespace /proc (#1026): host processes are invisible.
    if !crate::test_support::run_in_pid_namespace(
        module_path!(),
        "real_proc_tagged_setsid_child_is_verified_and_killed_by_pidfd",
    ) {
        return;
    }
    let turn = format!("trn_real_{}", std::process::id());
    let mut cmd = Command::new("sleep");
    cmd.arg("600").env("AB_TURN_ID", &turn);
    crate::proc_group::configure_group(&mut cmd, false);
    let mut guard = ReapGuard::new(cmd.spawn().expect("spawn sleep"));
    let pid = guard.pid;
    let id = TurnIdentity {
        turn_id: turn,
        pgid: Some(i64::from(pid)),
        starttime: crate::proc_group::proc_starttime(pid),
        boot_id: crate::proc_group::current_boot_id(),
        host: Some(crate::supervisor::lifecycle::hostname()),
    };
    let real = RealProcFs;
    match ProcClassifier::new(&real).classify_turn(&id) {
        TurnClass::AnyVerifiedAlive { members, .. } => {
            assert_eq!(members.iter().map(|m| m.pid).collect::<Vec<_>>(), vec![pid])
        }
        other => panic!("{other:?}"),
    }
    // Reap concurrently so the leader does not linger as a zombie of this test process.
    let mut child = guard.child.take().unwrap();
    let waiter = std::thread::spawn(move || child.wait());
    let out = OrphanReaper::new(&real, &PidfdSignaller).scan_orphans(&id);
    assert!(matches!(out, ScanOutcome::Killed(_)), "{out:?}");
    let status = waiter.join().unwrap();
    guard.disarm();
    status.unwrap();
}

#[test]
fn scan_unreadable_environ_of_older_nonmember_is_skipped_but_newer_is_held() {
    let older = Entry::Err {
        stat: None,
        stat_raw: None,
        environ: Some(libc::EACCES),
        pgrp: 42,
        start: 10,
    };
    let fx = Fixture::new().with(42, older);
    assert_eq!(classify(&fx, &ident()), TurnClass::ProvenDead);
    let newer = Entry::Err {
        stat: None,
        stat_raw: None,
        environ: Some(libc::EACCES),
        pgrp: 43,
        start: 2000,
    };
    fx.procs.lock().unwrap().insert(43, newer);
    assert!(matches!(
        classify(&fx, &ident()),
        TurnClass::Unverifiable(_)
    ));
}

// --- #999 pins for the narrow environ-permission exception -----------------------------------

fn env_err(environ: i32, pgrp: i64, start: i64) -> Entry {
    Entry::Err {
        stat: None,
        stat_raw: None,
        environ: Some(environ),
        pgrp,
        start,
    }
}

#[test]
fn scan_permission_error_skip_covers_eacces_and_eperm_only_for_older_nonmembers() {
    for code in [libc::EACCES, libc::EPERM] {
        let fx = Fixture::new().with(42, env_err(code, 42, 10));
        assert_eq!(
            classify(&fx, &ident()),
            TurnClass::ProvenDead,
            "errno {code}"
        );
        fx.procs.lock().unwrap().insert(43, env_err(code, 43, 2000));
        assert!(
            matches!(classify(&fx, &ident()), TurnClass::Unverifiable(_)),
            "errno {code}: a newer unreadable nonmember is held"
        );
    }
}

#[test]
fn scan_unreadable_nonmember_with_equal_starttime_is_unverifiable() {
    for code in [libc::EACCES, libc::EPERM] {
        let fx = Fixture::new().with(42, env_err(code, 42, 1000));
        assert!(
            matches!(classify(&fx, &ident()), TurnClass::Unverifiable(_)),
            "errno {code}: equal starttime is not strictly older"
        );
    }
}

#[test]
fn scan_unreadable_old_nonmember_with_null_recorded_starttime_is_unverifiable() {
    let id = TurnIdentity {
        starttime: None,
        ..ident()
    };
    for code in [libc::EACCES, libc::EPERM] {
        let fx = Fixture::new().with(42, env_err(code, 42, 10));
        assert!(
            matches!(classify(&fx, &id), TurnClass::Unverifiable(_)),
            "errno {code}"
        );
    }
}

#[test]
fn scan_unreadable_older_pgid_member_is_unverifiable() {
    for code in [libc::EACCES, libc::EPERM] {
        let fx = Fixture::new().with(501, env_err(code, 500, 10));
        assert!(
            matches!(classify(&fx, &ident()), TurnClass::Unverifiable(_)),
            "errno {code}: members never use the exception"
        );
    }
}

#[test]
fn scan_older_nonmember_with_eio_environ_is_unverifiable() {
    let fx = Fixture::new().with(42, env_err(libc::EIO, 42, 10));
    assert!(matches!(
        classify(&fx, &ident()),
        TurnClass::Unverifiable(_)
    ));
}

// --- #1026 pins: no parent-based permission-error exception ----------------------------------

/// A permission-denied entry for `pid` whose stat names `ppid` as its parent.
fn env_err_with_parent(pid: u32, code: i32, pgrp: i64, start: i64, ppid: u32) -> Entry {
    Entry::Err {
        stat: None,
        stat_raw: Some(format!(
            "{pid} (renderer) S {ppid} {pgrp} {pgrp} 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 {start} 0 0"
        )),
        environ: Some(code),
        pgrp,
        start,
    }
}

fn reasons(class: &TurnClass) -> Vec<String> {
    match class {
        TurnClass::AnyVerifiedAlive { unknowns, .. } => unknowns.clone(),
        TurnClass::Unverifiable(r) => r.clone(),
        TurnClass::ProvenDead => Vec::new(),
    }
}

/// The parent contexts #1026 lists. Each returns the fixture without P; P (pid 600) names
/// the returned parent pid. Leader starttime is 1000 and the recorded pgid 500 (`ident()`).
fn parent_contexts() -> Vec<(&'static str, Arc<Fixture>, u32)> {
    vec![
        ("pid 1 parent", Fixture::new().with(1, p(1, 1, false)), 1),
        // The current reconciler (or an ancestor of it), older than the leader.
        (
            "current-supervisor ancestor",
            Fixture::new().with(300, p(300, 5, false)),
            300,
        ),
        // A subreaper in the ORIGINAL supervisor's ancestry, older than the leader.
        (
            "old-supervisor ancestor (subreaper)",
            Fixture::new().with(301, p(301, 6, false)),
            301,
        ),
        (
            "older ordinary parent",
            Fixture::new().with(77, p(77, 50, false)),
            77,
        ),
        (
            "younger parent",
            Fixture::new().with(77, p(77, 3000, false)),
            77,
        ),
        (
            "equal-age parent",
            Fixture::new().with(77, p(77, 1000, false)),
            77,
        ),
        // Unreadable parent: itself an older permission-denied nonmember (skipped on its own).
        (
            "unreadable parent",
            Fixture::new().with(77, env_err(libc::EACCES, 77, 40)),
            77,
        ),
        ("dead parent", Fixture::new(), 77),
        // A parent that is a pgid member (an untagged member of a dead leader: Unknown itself).
        (
            "member parent",
            Fixture::new().with(77, p(500, 1200, false)),
            77,
        ),
        // The PID now naming the parent was reused by a process younger than P.
        (
            "reused parent pid",
            Fixture::new().with(77, p(77, 2500, false)),
            77,
        ),
        // Reparented: the original parent died and P was adopted by an old subreaper.
        (
            "reparented to subreaper",
            Fixture::new().with(301, p(301, 6, false)),
            301,
        ),
    ]
}

#[test]
fn pin_older_permission_denied_nonmember_skips_regardless_of_parent() {
    for (ctx, fx, ppid) in parent_contexts() {
        for code in [libc::EACCES, libc::EPERM] {
            let without = classify(&fx, &ident());
            fx.procs
                .lock()
                .unwrap()
                .insert(600, env_err_with_parent(600, code, 600, 900, ppid));
            let with = classify(&fx, &ident());
            assert_eq!(
                with, without,
                "{ctx} errno {code}: an older P never changes the class"
            );
            assert!(
                !reasons(&with).iter().any(|r| r.contains("pid 600")),
                "{ctx} errno {code}: {with:?}"
            );
            fx.remove(600);
        }
    }
    // NULL recorded pgid: the nonmember condition holds trivially.
    let id = TurnIdentity {
        pgid: None,
        ..ident()
    };
    let fx = Fixture::new().with(600, env_err_with_parent(600, libc::EACCES, 600, 900, 1));
    assert_eq!(classify(&fx, &id), TurnClass::ProvenDead);
}

#[test]
fn pin_equal_or_newer_permission_denied_nonmember_is_unknown_whatever_its_parent() {
    for (ctx, fx, ppid) in parent_contexts() {
        for code in [libc::EACCES, libc::EPERM] {
            for start in [1000, 1001, 5000] {
                fx.procs
                    .lock()
                    .unwrap()
                    .insert(600, env_err_with_parent(600, code, 600, start, ppid));
                let class = classify(&fx, &ident());
                assert!(
                    !matches!(class, TurnClass::ProvenDead),
                    "{ctx} errno {code} start {start}: {class:?}"
                );
                assert!(
                    reasons(&class)
                        .iter()
                        .any(|r| r.starts_with("pid 600: environ")),
                    "{ctx} errno {code} start {start}: {class:?}"
                );
                fx.remove(600);
            }
        }
    }
}

#[test]
fn pin_eio_and_other_errnos_are_always_unknown_whatever_age_or_parent() {
    for (ctx, fx, ppid) in parent_contexts() {
        for code in [libc::EIO, libc::EINVAL, libc::ENOMEM] {
            for start in [10, 900, 1000, 5000] {
                fx.procs
                    .lock()
                    .unwrap()
                    .insert(600, env_err_with_parent(600, code, 600, start, ppid));
                let class = classify(&fx, &ident());
                assert!(
                    reasons(&class)
                        .iter()
                        .any(|r| r.starts_with("pid 600: environ")),
                    "{ctx} errno {code} start {start}: {class:?}"
                );
                fx.remove(600);
            }
        }
    }
}

#[test]
fn pin_older_permission_denied_pgid_member_is_unknown_whatever_its_parent() {
    for (ctx, fx, ppid) in parent_contexts() {
        fx.procs
            .lock()
            .unwrap()
            .insert(600, env_err_with_parent(600, libc::EACCES, 500, 900, ppid));
        let class = classify(&fx, &ident());
        assert!(
            reasons(&class)
                .iter()
                .any(|r| r.starts_with("pid 600: environ")),
            "{ctx}: {class:?}"
        );
    }
}
