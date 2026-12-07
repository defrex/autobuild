//! Tests for copy-on-select: the pure [`CopySequencer`], the backend table, OSC 52, and
//! (unix) real-process job/worker integration with fake clipboard tools and an injected
//! read-back. Nothing here touches the real OS clipboard.

use super::*;
use crate::tui::clipboard::Step;

fn t0() -> Instant {
    Instant::now()
}

fn toasts(cmds: &[CopyCmd]) -> Vec<ToastKind> {
    cmds.iter()
        .filter_map(|c| match c {
            CopyCmd::Toast(k) => Some(k.clone()),
            _ => None,
        })
        .collect()
}

fn warn(s: &str) -> ToastKind {
    ToastKind::Warn(s.to_string())
}

fn long_text() -> String {
    "x".repeat(OSC52_MAX_TEXT + 1)
}

// --- OSC 52 & backends -------------------------------------------------------------------

#[test]
fn base64_matches_rfc4648_vectors() {
    for (input, out) in [
        ("", ""),
        ("f", "Zg=="),
        ("fo", "Zm8="),
        ("foo", "Zm9v"),
        ("foob", "Zm9vYg=="),
        ("fooba", "Zm9vYmE="),
        ("foobar", "Zm9vYmFy"),
    ] {
        assert_eq!(base64_encode(input.as_bytes()), out, "{input:?}");
    }
    assert_eq!(base64_encode(&[0xff, 0xfe, 0xfd]), "//79");
}

#[test]
fn osc52_sequence_format_and_cap() {
    assert_eq!(
        osc52_sequence("hi").unwrap(),
        b"\x1b]52;c;aGk=\x07".to_vec()
    );
    assert!(osc52_sequence(&"a".repeat(OSC52_MAX_TEXT)).is_some());
    assert!(osc52_sequence(&long_text()).is_none());
    let mut out = Vec::new();
    assert!(crate::tui::terminal::write_osc52_to(&mut out, "hi").unwrap());
    assert_eq!(out, b"\x1b]52;c;aGk=\x07");
    let mut out = Vec::new();
    assert!(!crate::tui::terminal::write_osc52_to(&mut out, &long_text()).unwrap());
    assert!(out.is_empty());
}

fn env(wayland: bool, display: bool, macos: bool) -> EnvSnapshot {
    EnvSnapshot {
        path: None,
        wayland_display: wayland,
        display,
        macos,
    }
}

#[test]
fn copy_backends_table() {
    let all = |n: &str| Some(PathBuf::from(format!("/bin/{n}")));
    let tools = |b: &[CopyBackend]| b.iter().map(|b| b.tool).collect::<Vec<_>>();

    let mac = copy_backends(&env(true, true, true), all);
    assert_eq!(tools(&mac), vec!["pbcopy"]);
    assert_eq!(mac[0].kind, CopyKind::Oneshot);
    assert_eq!(mac[0].readback, None);

    let both = copy_backends(&env(true, true, false), all);
    assert_eq!(tools(&both), vec!["wl-copy", "xclip"]);
    assert_eq!(
        both[0].readback,
        Some(Backend::WlPaste(PathBuf::from("/bin/wl-paste")))
    );
    assert_eq!(
        both[1].readback,
        Some(Backend::Xclip(PathBuf::from("/bin/xclip")))
    );
    assert!(both.iter().all(|b| b.kind == CopyKind::Holder));
    assert_eq!(
        tools(&copy_backends(&env(false, false, false), all)),
        Vec::<&str>::new()
    );

    // Foreground flags on every Linux tool.
    let flag = |b: &CopyBackend, f: &str| b.argv.iter().any(|a| a == f);
    assert!(flag(&both[0], "--foreground"));
    assert!(flag(&both[1], "-quiet"));
    let xsel = copy_backends(&env(false, true, false), |n| {
        (n == "xsel").then(|| PathBuf::from("/bin/xsel"))
    });
    assert_eq!(tools(&xsel), vec!["xsel"]);
    assert!(flag(&xsel[0], "--nodetach"));
    assert_eq!(
        xsel[0].readback,
        Some(Backend::Xsel(PathBuf::from("/bin/xsel")))
    );

    // A holder whose read-back binary is missing is skipped.
    let no_paste = copy_backends(&env(true, false, false), |n| {
        (n == "wl-copy").then(|| PathBuf::from("/bin/wl-copy"))
    });
    assert!(no_paste.is_empty());
}

// --- Sequencer (pure) --------------------------------------------------------------------

/// Dispatches one request and returns its id.
fn start(seq: &mut CopySequencer, text: &str, now: Instant) -> (u64, Vec<CopyCmd>) {
    let cmds = seq.request(text.to_string(), now);
    (seq.current_id().unwrap(), cmds)
}

#[test]
fn toast_matrix_osc_written_or_skipped() {
    let now = t0();
    for osc in [true, false] {
        let text = if osc {
            "hello".to_string()
        } else {
            long_text()
        };
        let success = ToastKind::copied(&text);
        let cases: Vec<(Vec<LocalEvent>, Vec<ToastKind>)> = vec![
            (
                vec![LocalEvent::Ready],
                if osc { vec![] } else { vec![success.clone()] },
            ),
            (
                vec![LocalEvent::Failed("xclip".into())],
                vec![if osc {
                    warn("Copied via OSC 52 only (xclip failed)")
                } else {
                    warn("Copy failed: xclip failed")
                }],
            ),
            (
                vec![LocalEvent::NoTool],
                if osc {
                    vec![]
                } else {
                    vec![warn(NO_CLIPBOARD)]
                },
            ),
            (
                vec![
                    LocalEvent::Ready,
                    LocalEvent::HolderExited {
                        ok: false,
                        tool: "xclip".into(),
                    },
                ],
                {
                    let mut v = if osc { vec![] } else { vec![success.clone()] };
                    v.push(warn("Copy failed: xclip failed"));
                    v
                },
            ),
        ];
        for (events, expected) in cases {
            let mut seq = CopySequencer::new();
            let (id, cmds) = start(&mut seq, &text, now);
            let initial = toasts(&cmds);
            assert_eq!(initial, if osc { vec![success.clone()] } else { vec![] });
            assert_eq!(
                cmds.iter()
                    .filter(|c| matches!(c, CopyCmd::WriteOsc52(_)))
                    .count(),
                usize::from(osc)
            );
            let mut got = Vec::new();
            for ev in events.iter().cloned() {
                got.extend(toasts(&seq.local_event(id, ev, now)));
            }
            // InputDelivered and Settled never add an outcome toast after one was taken.
            got.extend(toasts(&seq.local_event(
                id,
                LocalEvent::InputDelivered,
                now,
            )));
            got.extend(toasts(&seq.local_event(id, LocalEvent::Settled, now)));
            assert_eq!(got, expected, "osc={osc} events={events:?}");
        }
    }
}

#[test]
fn holder_exit_zero_after_ready_is_silent() {
    let now = t0();
    let mut seq = CopySequencer::new();
    let (id, _) = start(&mut seq, "x", now);
    assert!(toasts(&seq.local_event(id, LocalEvent::Ready, now)).is_empty());
    let ok = LocalEvent::HolderExited {
        ok: true,
        tool: "wl-copy".into(),
    };
    assert!(toasts(&seq.local_event(id, ok, now)).is_empty());
}

#[test]
fn outcome_watchdog_toasts_once_and_a_late_ready_is_silent() {
    let now = t0();
    let mut seq = CopySequencer::new();
    let (id, _) = start(&mut seq, &long_text(), now);
    let due = now + REQUEST_BUDGET + WATCHDOG_GRACE;
    assert!(seq.tick(due - Duration::from_millis(1)).is_empty());
    assert_eq!(
        toasts(&seq.tick(due)),
        vec![warn("Copy failed: clipboard tool failed")]
    );
    assert!(seq.tick(due + Duration::from_secs(5)).is_empty());
    assert!(toasts(&seq.local_event(id, LocalEvent::Ready, due)).is_empty());
}

#[test]
fn never_settling_job_holds_the_queue_latest_wins() {
    let now = t0();
    let mut seq = CopySequencer::new();
    let (a, _) = start(&mut seq, "A", now);
    assert_eq!(
        seq.request("B".into(), now),
        vec![CopyCmd::TerminateLocal { id: a }]
    );
    let late = now + REQUEST_BUDGET + WATCHDOG_GRACE * 4;
    let t = seq.tick(late);
    assert_eq!(toasts(&t), vec![warn(DELAYED)]);
    assert!(
        !t.iter()
            .any(|c| matches!(c, CopyCmd::StartLocal { .. } | CopyCmd::WriteOsc52(_)))
    );
    assert!(
        seq.request("C".into(), late).is_empty(),
        "terminate is sent once"
    );
    assert_eq!(toasts(&seq.tick(late)), vec![warn(DELAYED)]);
    assert!(seq.tick(late).is_empty());
    let c = seq.pending_id().unwrap();
    assert_eq!(c, a + 2);
    // Stuck behaves like no Settled.
    assert!(
        seq.local_event(a, LocalEvent::Stuck("EPERM".into()), late)
            .is_empty()
    );
    assert_eq!(seq.current_id(), Some(a));
    let cmds = seq.local_event(a, LocalEvent::Settled, late);
    assert_eq!(
        cmds,
        vec![
            CopyCmd::WriteOsc52(Arc::from("C")),
            CopyCmd::Toast(ToastKind::copied("C")),
            CopyCmd::StartLocal {
                id: c,
                text: Arc::from("C")
            },
        ]
    );
}

#[test]
fn superseded_events_never_toast_and_settled_without_outcome_warns() {
    let now = t0();
    let mut seq = CopySequencer::new();
    let (a, _) = start(&mut seq, &long_text(), now);
    seq.request("B".into(), now);
    assert!(toasts(&seq.local_event(a, LocalEvent::Failed("x".into()), now)).is_empty());
    // A job that settles with no outcome (e.g. it panicked) still gets a failure toast.
    let mut seq = CopySequencer::new();
    let (a, _) = start(&mut seq, &long_text(), now);
    assert_eq!(
        toasts(&seq.local_event(a, LocalEvent::Settled, now)),
        vec![warn("Copy failed: clipboard tool failed")]
    );
}

#[test]
fn release_candidate_only_for_an_unsuperseded_ready_holder() {
    let now = t0();
    let mut seq = CopySequencer::new();
    assert_eq!(seq.release_candidate(), None);
    let (a, _) = start(&mut seq, "A", now);
    assert_eq!(seq.release_candidate(), None, "before Ready");
    seq.local_event(a, LocalEvent::InputDelivered, now);
    seq.local_event(a, LocalEvent::Ready, now);
    assert_eq!(seq.release_candidate(), Some(a));
    seq.request("B".into(), now);
    assert_eq!(seq.release_candidate(), None, "pending + TerminateLocal");

    let mut seq = CopySequencer::new();
    let (a, _) = start(&mut seq, "A", now);
    seq.local_event(a, LocalEvent::Ready, now);
    let exit = LocalEvent::HolderExited {
        ok: true,
        tool: "t".into(),
    };
    seq.local_event(a, exit, now);
    assert_eq!(seq.release_candidate(), None, "holder exited");
}

#[test]
fn oversized_selection_is_refused_without_side_effects() {
    let mut seq = CopySequencer::new();
    let cmds = seq.request("x".repeat(MAX_TEXT_BYTES + 1), t0());
    assert_eq!(cmds, vec![CopyCmd::Toast(warn(TOO_LARGE))]);
    assert!(!seq.is_active());
}

#[test]
fn sequencer_property_ordering_and_toast_bounds() {
    let mut state: u64 = 42;
    let mut rnd = move |n: u64| {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (state >> 33) % n
    };
    for _ in 0..300 {
        let base = t0();
        let mut now = base;
        let mut seq = CopySequencer::new();
        let mut started: Vec<u64> = Vec::new();
        let mut osc_count = 0usize;
        let mut settled: std::collections::HashSet<u64> = Default::default();
        let mut requested: Vec<u64> = Vec::new();
        let mut outcome_toasts: HashMap<u64, usize> = HashMap::new();
        let mut holder_toasts: HashMap<u64, usize> = HashMap::new();
        for _ in 0..60 {
            let before = seq.current_id();
            let (cmds, ev) = match rnd(4) {
                0 => {
                    let text = if rnd(3) == 0 { long_text() } else { "t".into() };
                    let c = seq.request(text, now);
                    if seq.pending_id().is_some() || seq.current_id().is_some() {
                        requested.push(seq.pending_id().or(seq.current_id()).unwrap());
                    }
                    (c, None)
                }
                1 | 2 => {
                    let Some(id) = before else { continue };
                    let ev = match rnd(7) {
                        0 => LocalEvent::InputDelivered,
                        1 => LocalEvent::Ready,
                        2 => LocalEvent::Failed("t".into()),
                        3 => LocalEvent::NoTool,
                        4 => LocalEvent::HolderExited {
                            ok: rnd(2) == 0,
                            tool: "t".into(),
                        },
                        5 => LocalEvent::Stuck("e".into()),
                        _ => LocalEvent::Settled,
                    };
                    if ev == LocalEvent::Settled {
                        settled.insert(id);
                    }
                    (seq.local_event(id, ev.clone(), now), Some(ev))
                }
                _ => {
                    now += Duration::from_millis(rnd(4000));
                    (seq.tick(now), None)
                }
            };
            // Attribute toasts: those after a dispatch's WriteOsc52 belong to the new id.
            let mut owner = before;
            let mut dispatch_toast = false;
            for c in &cmds {
                match c {
                    CopyCmd::WriteOsc52(_) => {
                        osc_count += 1;
                        owner = None;
                        dispatch_toast = true;
                    }
                    CopyCmd::StartLocal { id, .. } => {
                        // Strictly increasing, and only after the predecessor settled.
                        if let Some(prev) = started.last() {
                            assert!(id > prev, "{id} after {prev}");
                            assert!(settled.contains(prev), "{id} before {prev} settled");
                        }
                        started.push(*id);
                        owner = Some(*id);
                        dispatch_toast = false;
                    }
                    CopyCmd::Toast(ToastKind::Warn(w)) if w == DELAYED => {}
                    CopyCmd::Toast(k) => {
                        if dispatch_toast {
                            dispatch_toast = false;
                            continue;
                        }
                        let Some(id) = owner else { continue };
                        let holder = matches!(ev, Some(LocalEvent::HolderExited { .. }));
                        let m = if holder {
                            &mut holder_toasts
                        } else {
                            &mut outcome_toasts
                        };
                        *m.entry(id).or_default() += 1;
                        let _ = k;
                    }
                    CopyCmd::TerminateLocal { .. } => {}
                }
            }
        }
        assert!(osc_count <= started.len());
        // Dropped ids (requested, replaced while pending) never had side effects.
        for id in &requested {
            if !started.contains(id) && Some(*id) != seq.pending_id() {
                assert!(!started.contains(id));
            }
        }
        assert!(
            outcome_toasts.values().all(|&n| n <= 1),
            "{outcome_toasts:?}"
        );
        assert!(holder_toasts.values().all(|&n| n <= 1), "{holder_toasts:?}");
    }
}

// --- Job / worker integration (real processes) -------------------------------------------

#[cfg(unix)]
mod integration {
    use std::collections::VecDeque;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::thread;

    use super::*;

    const HANDSHAKE: Duration = Duration::from_secs(5);
    const DEATH: Duration = Duration::from_secs(2);

    /// The fake clipboard tool. Each spawn takes the next number `n` (tag `s<n>`) and runs
    /// the mode in `$D/mode.<n>` (default `hold`):
    /// - `hold[:code]`: read stdin, claim, hold until `$D/s<n>.quit`, then exit `code`;
    /// - `gate`: read stdin, start a sleeping descendant, never claim until `$D/go`;
    /// - `desc`: read stdin, start a descendant that claims after `$D/go`, claim, hold;
    /// - `early`: read stdin and exit 0 without claiming;
    /// - `fail`: exit 1 before reading stdin.
    ///
    /// Descendants are fresh `sh` processes, so their `$$` is their real PID.
    const FAKE: &str = r#"
D="$1"
n=$(( $(cat "$D/spawns" 2>/dev/null || echo 0) + 1 ))
echo $n > "$D/spawns"
tag="s$n"
echo "$tag $$" >> "$D/spawned"
mode=$(cat "$D/mode.$n" 2>/dev/null || echo hold)
case "$mode" in fail) exit 1;; esac
cat > "$D/$tag.tmp"
mv "$D/$tag.tmp" "$D/$tag.in"
code=0
case "$mode" in
  early) exit 0;;
  gate)
    D="$D" tag="$tag" sh -c 'echo $$ > "$D/$tag.gpid"; while :; do sleep 0.05; done' &
    until [ -e "$D/go" ]; do sleep 0.01; done
    echo "$tag $$" >> "$D/claims";;
  desc)
    D="$D" tag="$tag" sh -c 'echo $$ > "$D/$tag.gpid"; until [ -e "$D/go" ]; do sleep 0.01; done; echo "$tag $$" >> "$D/claims"' &
    echo "$tag $$" >> "$D/claims";;
  hold:*) code="${mode#hold:}"; echo "$tag $$" >> "$D/claims";;
  *) echo "$tag $$" >> "$D/claims";;
esac
until [ -e "$D/$tag.quit" ]; do sleep 0.02; done
exit "$code"
"#;

    fn wait_until(what: &str, limit: Duration, mut pred: impl FnMut() -> bool) {
        let until = Instant::now() + limit;
        while !pred() {
            assert!(Instant::now() < until, "timed out waiting for {what}");
            thread::sleep(Duration::from_millis(5));
        }
    }

    /// Dead: ESRCH, or a zombie per `/proc/<pid>/stat`.
    fn is_dead(pid: i32) -> bool {
        if unsafe { libc::kill(pid, 0) } != 0 {
            return true;
        }
        fs::read_to_string(format!("/proc/{pid}/stat"))
            .ok()
            .and_then(|s| {
                s.rsplit_once(')')
                    .and_then(|(_, rest)| rest.trim().chars().next())
            })
            .is_none_or(|c| c == 'Z')
    }

    fn assert_dies(pid: i32) {
        wait_until(&format!("pid {pid} to die"), DEATH, || is_dead(pid));
    }

    /// Read-back that returns queued steps one per read; the last stays sticky.
    struct Scripted(Mutex<VecDeque<Step>>);

    impl Scripted {
        fn new(steps: Vec<Step>) -> Arc<Self> {
            Arc::new(Self(Mutex::new(steps.into())))
        }
    }

    impl ReadBack for Scripted {
        fn read(&self, _: &Backend, _: Instant, _: &GroupRegistry) -> Step {
            let mut q = self.0.lock().unwrap();
            if q.len() > 1 {
                q.pop_front().unwrap()
            } else {
                q.front().cloned().unwrap_or(Step::Empty)
            }
        }
    }

    /// Read-back modelling ownership: the text of the last claim whose tag has no
    /// `$D/<tag>.dead` marker (written by the job hook right after its leader is reaped).
    struct FileOwner(PathBuf);

    impl FileOwner {
        fn owner(d: &Path) -> Option<String> {
            let claims = fs::read_to_string(d.join("claims")).unwrap_or_default();
            claims.lines().rev().find_map(|l| {
                let tag = l.split_whitespace().next()?;
                (!d.join(format!("{tag}.dead")).exists()).then(|| tag.to_string())
            })
        }
    }

    impl ReadBack for FileOwner {
        fn read(&self, _: &Backend, _: Instant, _: &GroupRegistry) -> Step {
            match Self::owner(&self.0) {
                Some(tag) => match fs::read(self.0.join(format!("{tag}.in"))) {
                    Ok(b) => Step::Text(String::from_utf8_lossy(&b).into_owned()),
                    Err(_) => Step::Empty,
                },
                None => Step::Empty,
            }
        }
    }

    /// A bounded park point for hooks.
    #[derive(Default)]
    struct Gate {
        state: Mutex<(bool, bool)>, // (parked, open)
        cv: Condvar,
    }

    impl Gate {
        fn park(&self) {
            let mut st = self.state.lock().unwrap();
            st.0 = true;
            self.cv.notify_all();
            let (_st, _) = self
                .cv
                .wait_timeout_while(st, Duration::from_secs(10), |s| !s.1)
                .unwrap();
        }
        fn wait_parked(&self) {
            let st = self.state.lock().unwrap();
            let (st, _) = self.cv.wait_timeout_while(st, HANDSHAKE, |s| !s.0).unwrap();
            assert!(st.0, "hook never parked");
        }
        fn open(&self) {
            self.state.lock().unwrap().1 = true;
            self.cv.notify_all();
        }
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    enum Rec {
        Cmd(CopyCmd),
        Ev(u64, LocalEvent),
        Hook(String),
    }

    /// Sequencer + worker wired like the live loop, with every command and event logged in
    /// order. The sequencer's clock is virtual; jobs run in real time.
    struct Rig {
        _dir: tempfile::TempDir,
        d: PathBuf,
        seq: CopySequencer,
        worker: CopyWorker,
        log: Arc<Mutex<Vec<Rec>>>,
        now: Instant,
        settled_at: Arc<Mutex<HashMap<u64, usize>>>,
    }

    struct RigOpts {
        backends: usize,
        missing_first: bool,
        no_readback_first: bool,
        budget: Duration,
        readback: Option<Arc<dyn ReadBack>>,
        hooks: CopyHooks,
    }

    impl Default for RigOpts {
        fn default() -> Self {
            Self {
                backends: 1,
                missing_first: false,
                no_readback_first: false,
                budget: Duration::from_secs(3),
                readback: None,
                hooks: CopyHooks::default(),
            }
        }
    }

    impl Rig {
        fn new(modes: &[&str], opts: RigOpts) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let d = dir.path().to_path_buf();
            for (i, m) in modes.iter().enumerate() {
                fs::write(d.join(format!("mode.{}", i + 1)), m).unwrap();
            }
            let script = d.join("fake.sh");
            fs::write(&script, FAKE).unwrap();
            fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
            let mut backends = Vec::new();
            for i in 0..opts.backends {
                let argv: Vec<OsString> = if i == 0 && opts.missing_first {
                    vec!["/nonexistent/ab-fake-tool".into()]
                } else {
                    vec!["/bin/sh".into(), script.clone().into(), d.clone().into()]
                };
                backends.push(CopyBackend {
                    tool: if i == 0 { "fake" } else { "fake2" },
                    argv,
                    kind: CopyKind::Holder,
                    readback: (!(i == 0 && opts.no_readback_first))
                        .then(|| Backend::Xsel(PathBuf::from("/fake/xsel"))),
                });
            }
            let log: Arc<Mutex<Vec<Rec>>> = Arc::default();
            let settled_at: Arc<Mutex<HashMap<u64, usize>>> = Arc::default();
            let mut hooks = opts.hooks;
            {
                let d = d.clone();
                let log = log.clone();
                let user = hooks.after_reap.clone();
                hooks.after_reap = Some(Arc::new(move |id, tool, pgid| {
                    // Mark the reaped leader's tag dead for the file read-back.
                    let spawned = fs::read_to_string(d.join("spawned")).unwrap_or_default();
                    for l in spawned.lines() {
                        let mut it = l.split_whitespace();
                        if let (Some(tag), Some(pid)) = (it.next(), it.next())
                            && pid.parse::<i32>().ok() == Some(pgid)
                        {
                            fs::write(d.join(format!("{tag}.dead")), "").unwrap();
                        }
                    }
                    log.lock().unwrap().push(Rec::Hook(format!("reaped {id}")));
                    if let Some(u) = &user {
                        u(id, tool, pgid);
                    }
                }));
            }
            {
                let d = d.clone();
                let settled_at = settled_at.clone();
                let user = hooks.at_settled.clone();
                hooks.at_settled = Some(Arc::new(move |id| {
                    let len = fs::metadata(d.join("claims")).map_or(0, |m| m.len() as usize);
                    settled_at.lock().unwrap().insert(id, len);
                    if let Some(u) = &user {
                        u(id);
                    }
                }));
            }
            // Fake scripts number themselves from a counter file, so a job killed before its
            // script registers would let the next spawn reuse its tag. Every EOF therefore
            // waits (bounded) until each script spawned so far has registered.
            let scripts = Arc::new(AtomicUsize::new(0));
            {
                let d = d.clone();
                let scripts = scripts.clone();
                let user = hooks.before_eof.clone();
                hooks.before_eof = Some(Arc::new(move |id| {
                    let want = scripts.load(Ordering::SeqCst);
                    wait_until("fake script registration", HANDSHAKE, || {
                        fs::read_to_string(d.join("spawned"))
                            .is_ok_and(|s| s.lines().count() >= want)
                    });
                    if let Some(u) = &user {
                        u(id);
                    }
                }));
            }
            {
                let log = log.clone();
                let user = hooks.before_spawn.clone();
                let missing_first = opts.missing_first;
                hooks.before_spawn = Some(Arc::new(move |id, tool| {
                    if !(missing_first && tool == "fake") {
                        scripts.fetch_add(1, Ordering::SeqCst);
                    }
                    log.lock()
                        .unwrap()
                        .push(Rec::Hook(format!("spawn {id} {tool}")));
                    if let Some(u) = &user {
                        u(id, tool);
                    }
                }));
            }
            let readback = opts
                .readback
                .unwrap_or_else(|| Arc::new(FileOwner(d.clone())));
            let worker = CopyWorker::with_deps(CopyJobDeps {
                backends: BackendSource::Fixed(backends),
                readback,
                budget: opts.budget,
                hooks,
            });
            Self {
                _dir: dir,
                d,
                seq: CopySequencer::new(),
                worker,
                log,
                now: Instant::now(),
                settled_at,
            }
        }

        fn exec(&mut self, cmds: Vec<CopyCmd>) {
            for c in cmds {
                self.log.lock().unwrap().push(Rec::Cmd(c.clone()));
                match c {
                    CopyCmd::StartLocal { id, text } => self.worker.start(id, text),
                    CopyCmd::TerminateLocal { id } => self.worker.terminate(id),
                    CopyCmd::WriteOsc52(_) | CopyCmd::Toast(_) => {}
                }
            }
        }

        fn request(&mut self, text: &str) -> Vec<CopyCmd> {
            let cmds = self.seq.request(text.to_string(), self.now);
            self.exec(cmds.clone());
            cmds
        }

        fn pump(&mut self) {
            for (id, ev) in self.worker.drain() {
                self.log.lock().unwrap().push(Rec::Ev(id, ev.clone()));
                let cmds = self.seq.local_event(id, ev, self.now);
                self.exec(cmds);
            }
            let cmds = self.seq.tick(self.now);
            self.exec(cmds);
        }

        fn has(&self, r: &Rec) -> bool {
            self.log.lock().unwrap().contains(r)
        }

        fn pos(&self, pred: impl Fn(&Rec) -> bool) -> Option<usize> {
            self.log.lock().unwrap().iter().position(pred)
        }

        fn pump_until(&mut self, what: &str, r: Rec) {
            let until = Instant::now() + HANDSHAKE;
            while !self.has(&r) {
                assert!(
                    Instant::now() < until,
                    "timed out waiting for {what}: {:?}",
                    self.log.lock().unwrap()
                );
                self.pump();
                thread::sleep(Duration::from_millis(5));
            }
        }

        fn toasts(&self) -> Vec<ToastKind> {
            self.log
                .lock()
                .unwrap()
                .iter()
                .filter_map(|r| match r {
                    Rec::Cmd(CopyCmd::Toast(k)) => Some(k.clone()),
                    _ => None,
                })
                .collect()
        }

        fn file(&self, name: &str) -> PathBuf {
            self.d.join(name)
        }

        fn pid_of(&self, tag: &str) -> i32 {
            let f = self.file("spawned");
            wait_until(&format!("{tag} spawned"), HANDSHAKE, || {
                fs::read_to_string(&f).is_ok_and(|s| s.lines().any(|l| l.starts_with(tag)))
            });
            fs::read_to_string(&f)
                .unwrap()
                .lines()
                .find_map(|l| {
                    let (t, pid) = l.split_once(' ')?;
                    (t == tag).then(|| pid.trim().parse().unwrap())
                })
                .unwrap()
        }

        fn gpid(&self, tag: &str) -> i32 {
            let f = self.file(&format!("{tag}.gpid"));
            wait_until(&format!("{tag}.gpid"), HANDSHAKE, || {
                fs::read_to_string(&f).is_ok_and(|s| !s.trim().is_empty())
            });
            fs::read_to_string(&f).unwrap().trim().parse().unwrap()
        }

        /// Claim lines by `tag` written after byte `offset` of `$D/claims`.
        fn claims_after(&self, tag: &str, offset: usize) -> Vec<String> {
            let claims = fs::read_to_string(self.file("claims")).unwrap_or_default();
            claims
                .get(offset..)
                .unwrap_or_default()
                .lines()
                .filter(|l| l.starts_with(&format!("{tag} ")))
                .map(str::to_string)
                .collect()
        }

        fn spawn_count(&self) -> usize {
            fs::read_to_string(self.file("spawned")).map_or(0, |s| s.lines().count())
        }

        fn past_every_deadline(&mut self) {
            self.now += REQUEST_BUDGET + WATCHDOG_GRACE * 4;
        }
    }

    impl Drop for Rig {
        fn drop(&mut self) {
            let _ = fs::write(self.d.join("go"), "");
            self.worker.shutdown(None);
        }
    }

    fn ev(id: u64, e: LocalEvent) -> Rec {
        Rec::Ev(id, e)
    }

    fn side_effect_of(rig: &Rig, id: u64) -> Option<usize> {
        rig.pos(|r| matches!(r, Rec::Cmd(CopyCmd::StartLocal { id: i, .. }) if *i == id))
    }

    fn gate_hooks(gate: &Arc<Gate>, which: &str, id: u64) -> CopyHooks {
        let g = gate.clone();
        let h: IdHook = Arc::new(move |i| {
            if i == id {
                g.park();
            }
        });
        let mut hooks = CopyHooks::default();
        match which {
            "before_eof" => hooks.before_eof = Some(h),
            "before_kill_wait" => hooks.before_kill_wait = Some(h),
            "before_finish_lock" => hooks.before_finish_lock = Some(h),
            _ => unreachable!(),
        }
        hooks
    }

    #[test]
    fn gate_after_eof_before_ownership_fails_without_a_premature_toast() {
        // (a) OSC 52 skipped.
        let mut rig = Rig::new(
            &["gate"],
            RigOpts {
                budget: Duration::from_millis(300),
                readback: Some(Scripted::new(vec![Step::Empty, Step::Text("old".into())])),
                ..RigOpts::default()
            },
        );
        rig.request(&long_text());
        rig.pump_until("InputDelivered", ev(1, LocalEvent::InputDelivered));
        assert!(rig.toasts().is_empty(), "InputDelivered never toasts");
        let leader = rig.pid_of("s1");
        let desc = rig.gpid("s1");
        rig.pump_until("Settled", ev(1, LocalEvent::Settled));
        assert!(rig.has(&ev(1, LocalEvent::Failed("fake".into()))));
        assert_eq!(rig.toasts(), vec![warn("Copy failed: fake failed")]);
        assert_dies(leader);
        assert_dies(desc);

        // (b) OSC 52 written: the immediate success toast, then the OSC-only warning.
        let mut rig = Rig::new(
            &["gate"],
            RigOpts {
                budget: Duration::from_millis(300),
                readback: Some(Scripted::new(vec![Step::Empty, Step::Text("old".into())])),
                ..RigOpts::default()
            },
        );
        rig.request("new");
        rig.pump_until("Settled", ev(1, LocalEvent::Settled));
        assert_eq!(
            rig.toasts(),
            vec![
                ToastKind::copied("new"),
                warn("Copied via OSC 52 only (fake failed)")
            ]
        );
    }

    #[test]
    fn request_during_the_unproven_window_waits_for_settled() {
        // (c) B arrives while A is between EOF and ownership; A parks before its reap.
        let gate = Arc::new(Gate::default());
        let mut rig = Rig::new(
            &["gate", "hold"],
            RigOpts {
                readback: Some(Scripted::new(vec![Step::Empty])),
                hooks: gate_hooks(&gate, "before_kill_wait", 1),
                ..RigOpts::default()
            },
        );
        rig.request("A");
        rig.pump_until("A delivered", ev(1, LocalEvent::InputDelivered));
        assert_eq!(rig.request("B"), vec![CopyCmd::TerminateLocal { id: 1 }]);
        gate.wait_parked();
        rig.past_every_deadline();
        rig.pump();
        rig.pump();
        assert!(
            side_effect_of(&rig, 2).is_none(),
            "B never dispatched while A unsettled"
        );
        let warns: Vec<_> = rig.toasts().into_iter().filter(|t| t.is_warn()).collect();
        assert_eq!(warns, vec![warn(DELAYED)]);
        gate.open();
        rig.pump_until("A settled", ev(1, LocalEvent::Settled));
        let settled = rig.pos(|r| *r == ev(1, LocalEvent::Settled)).unwrap();
        let b_osc = rig
            .pos(|r| matches!(r, Rec::Cmd(CopyCmd::WriteOsc52(t)) if &**t == "B"))
            .unwrap();
        assert!(settled < b_osc);
        assert!(settled < side_effect_of(&rig, 2).unwrap());
    }

    #[test]
    fn cancel_racing_eof_never_lets_a_outlive_settled() {
        let gate = Arc::new(Gate::default());
        let mut rig = Rig::new(
            &["hold", "hold"],
            RigOpts {
                hooks: gate_hooks(&gate, "before_eof", 1),
                ..RigOpts::default()
            },
        );
        rig.request("A");
        gate.wait_parked();
        assert_eq!(rig.request("B"), vec![CopyCmd::TerminateLocal { id: 1 }]);
        rig.past_every_deadline();
        rig.pump();
        assert!(side_effect_of(&rig, 2).is_none());
        assert_eq!(
            rig.toasts()
                .into_iter()
                .filter(|t| t.is_warn())
                .collect::<Vec<_>>(),
            vec![warn(DELAYED)]
        );
        gate.open();
        rig.pump_until("A settled", ev(1, LocalEvent::Settled));
        rig.pump_until("B ready", ev(2, LocalEvent::Ready));
        let settled = rig.pos(|r| *r == ev(1, LocalEvent::Settled)).unwrap();
        assert!(settled < side_effect_of(&rig, 2).unwrap());
        let offset = rig.settled_at.lock().unwrap()[&1];
        assert!(rig.claims_after("s1", offset).is_empty(), "late A claim");
        assert_eq!(FileOwner::owner(&rig.d).as_deref(), Some("s2"));
    }

    #[test]
    fn in_group_descendant_cannot_claim_after_settled() {
        for b_fails in [false, true] {
            let modes = if b_fails {
                ["desc", "fail"]
            } else {
                ["desc", "hold"]
            };
            let mut rig = Rig::new(&modes, RigOpts::default());
            rig.request("A");
            rig.pump_until("A ready", ev(1, LocalEvent::Ready));
            let desc = rig.gpid("s1");
            rig.request("B");
            rig.pump_until("A settled", ev(1, LocalEvent::Settled));
            fs::write(rig.file("go"), "").unwrap();
            assert_dies(desc);
            rig.pump_until("B settled or ready", {
                if b_fails {
                    ev(2, LocalEvent::Settled)
                } else {
                    ev(2, LocalEvent::Ready)
                }
            });
            let offset = rig.settled_at.lock().unwrap()[&1];
            thread::sleep(Duration::from_millis(100));
            assert!(rig.claims_after("s1", offset).is_empty(), "late A claim");
            let owner = FileOwner::owner(&rig.d);
            if b_fails {
                assert!(
                    rig.toasts()
                        .contains(&warn("Copied via OSC 52 only (fake failed)"))
                );
                assert_ne!(owner.as_deref(), Some("s1"));
            } else {
                assert_eq!(owner.as_deref(), Some("s2"));
            }
        }
    }

    #[test]
    fn unconfirmed_kill_reports_stuck_and_holds_the_queue() {
        let refused = Arc::new(AtomicBool::new(true));
        let mut hooks = CopyHooks::default();
        {
            let refused = refused.clone();
            hooks.kill = Some(Arc::new(move |_| {
                refused
                    .load(Ordering::SeqCst)
                    .then(|| io::Error::from_raw_os_error(libc::EPERM))
            }));
        }
        let mut rig = Rig::new(
            &["hold", "hold"],
            RigOpts {
                hooks,
                ..RigOpts::default()
            },
        );
        rig.request("A");
        rig.pump_until("A ready", ev(1, LocalEvent::Ready));
        let leader = rig.pid_of("s1");
        rig.request("B");
        let until = Instant::now() + HANDSHAKE;
        while !rig
            .log
            .lock()
            .unwrap()
            .iter()
            .any(|r| matches!(r, Rec::Ev(1, LocalEvent::Stuck(_))))
        {
            assert!(Instant::now() < until, "no Stuck");
            rig.pump();
            thread::sleep(Duration::from_millis(5));
        }
        rig.pump();
        assert!(!rig.has(&ev(1, LocalEvent::Settled)));
        assert_eq!(rig.seq.pending_id(), Some(2));
        assert!(side_effect_of(&rig, 2).is_none());
        // Cleanup: the group stayed registered, so shutdown's real kill reaches it.
        refused.store(false, Ordering::SeqCst);
        rig.worker.shutdown(None);
        assert_dies(leader);
    }

    #[test]
    fn holder_exit_after_ready_zero_is_silent_and_nonzero_warns() {
        let mut rig = Rig::new(&["hold:0", "hold"], RigOpts::default());
        rig.request("A");
        rig.pump_until("A ready", ev(1, LocalEvent::Ready));
        fs::write(rig.file("s1.quit"), "").unwrap();
        rig.pump_until("A settled", ev(1, LocalEvent::Settled));
        assert_eq!(rig.toasts(), vec![ToastKind::copied("A")]);
        rig.request("B");
        assert!(
            side_effect_of(&rig, 2).is_some(),
            "next request dispatches at once"
        );

        let mut rig = Rig::new(&["hold:3"], RigOpts::default());
        rig.request("A");
        rig.pump_until("A ready", ev(1, LocalEvent::Ready));
        fs::write(rig.file("s1.quit"), "").unwrap();
        rig.pump_until("A settled", ev(1, LocalEvent::Settled));
        assert_eq!(
            rig.toasts(),
            vec![ToastKind::copied("A"), warn("Copy failed: fake failed")]
        );
        assert_eq!(rig.spawn_count(), 1, "no fallthrough after Ready");
    }

    #[test]
    fn early_exit_falls_through_with_the_failed_group_reaped_first() {
        for osc in [true, false] {
            let text = if osc { "A".to_string() } else { long_text() };
            let mut rig = Rig::new(
                &["early", "hold"],
                RigOpts {
                    backends: 2,
                    ..RigOpts::default()
                },
            );
            rig.request(&text);
            rig.pump_until("ready via backend 2", ev(1, LocalEvent::Ready));
            rig.pump();
            let reaped = rig.pos(|r| *r == Rec::Hook("reaped 1".into())).unwrap();
            let spawn2 = rig
                .pos(|r| *r == Rec::Hook("spawn 1 fake2".into()))
                .unwrap();
            assert!(reaped < spawn2, "backend 1 reaped before backend 2 spawns");
            assert!(
                !rig.log
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|r| matches!(r, Rec::Ev(_, LocalEvent::Failed(_))))
            );
            // No failure toast when backend 2 reaches Ready.
            assert_eq!(rig.toasts(), vec![ToastKind::copied(&text)], "osc={osc}");
        }
    }

    #[test]
    fn spawn_errors_and_pipe_errors_fall_through() {
        // ENOENT on backend 1.
        let mut rig = Rig::new(
            &["hold"],
            RigOpts {
                backends: 2,
                missing_first: true,
                ..RigOpts::default()
            },
        );
        rig.request("A");
        rig.pump_until("ready", ev(1, LocalEvent::Ready));

        // EPIPE / leader exit before EOF on backend 1 (1 MiB never fits a pipe buffer).
        let big = "y".repeat(1024 * 1024 - 8);
        let mut rig = Rig::new(
            &["fail", "hold"],
            RigOpts {
                backends: 2,
                ..RigOpts::default()
            },
        );
        rig.request(&big);
        rig.pump_until("ready", ev(1, LocalEvent::Ready));
        assert_eq!(fs::read(rig.file("s2.in")).unwrap(), big.as_bytes());
    }

    #[test]
    fn readback_errors_are_failures_and_missing_readback_is_skipped() {
        for step in [
            Step::Failed("xsel: boom".into()),
            Step::TooLarge,
            Step::Timeout,
        ] {
            let mut rig = Rig::new(
                &["hold"],
                RigOpts {
                    readback: Some(Scripted::new(vec![step.clone()])),
                    ..RigOpts::default()
                },
            );
            rig.request(&long_text());
            rig.pump_until("settled", ev(1, LocalEvent::Settled));
            assert!(
                rig.has(&ev(1, LocalEvent::Failed("fake".into()))),
                "{step:?}"
            );
        }

        let mut rig = Rig::new(
            &["hold"],
            RigOpts {
                backends: 2,
                no_readback_first: true,
                ..RigOpts::default()
            },
        );
        rig.request("A");
        rig.pump_until("ready", ev(1, LocalEvent::Ready));
        assert!(!rig.has(&Rec::Hook("spawn 1 fake".into())));
        assert!(rig.has(&Rec::Hook("spawn 1 fake2".into())));
    }

    #[test]
    fn stdin_is_delivered_byte_exact() {
        let text: String = (0..(1024 * 1024 - 16))
            .map(|i| char::from(b'a' + (i % 26) as u8))
            .collect();
        let mut rig = Rig::new(&["hold"], RigOpts::default());
        rig.request(&text);
        rig.pump_until("ready", ev(1, LocalEvent::Ready));
        assert_eq!(fs::read(rig.file("s1.in")).unwrap(), text.as_bytes());
    }

    #[test]
    fn a_panicking_job_still_kills_reaps_and_settles() {
        let hooks = CopyHooks {
            before_eof: Some(Arc::new(|_| panic!("injected job panic"))),
            ..CopyHooks::default()
        };
        let mut rig = Rig::new(
            &["hold"],
            RigOpts {
                hooks,
                ..RigOpts::default()
            },
        );
        rig.request(&long_text());
        let leader = rig.pid_of("s1");
        rig.pump_until("settled", ev(1, LocalEvent::Settled));
        assert!(rig.has(&Rec::Hook("reaped 1".into())));
        assert_dies(leader);
        assert_eq!(
            rig.toasts(),
            vec![warn("Copy failed: clipboard tool failed")]
        );
    }

    fn kill_released(pgid: i32) {
        unsafe {
            libc::kill(-pgid, libc::SIGKILL);
            let mut status = 0;
            libc::waitpid(pgid, &mut status, 0);
        }
    }

    #[test]
    fn shutdown_releases_a_ready_holder_without_killing_it() {
        let killed = Arc::new(AtomicBool::new(false));
        let mut hooks = CopyHooks::default();
        {
            let killed = killed.clone();
            hooks.on_kill = Some(Arc::new(move |_| killed.store(true, Ordering::SeqCst)));
        }
        let mut rig = Rig::new(
            &["hold"],
            RigOpts {
                hooks,
                ..RigOpts::default()
            },
        );
        rig.request("A");
        rig.pump_until("ready", ev(1, LocalEvent::Ready));
        let leader = rig.pid_of("s1");
        let candidate = rig.seq.release_candidate();
        assert_eq!(candidate, Some(1));
        rig.worker.shutdown(candidate);
        assert!(!rig.worker.registry().is_live(leader));
        rig.pump_until("job exits", ev(1, LocalEvent::Settled));
        assert!(
            !killed.load(Ordering::SeqCst),
            "released holder never killed"
        );
        thread::sleep(Duration::from_millis(100));
        assert!(!is_dead(leader), "holder outlives shutdown");
        kill_released(leader);
    }

    #[test]
    fn shutdown_without_a_candidate_kills_and_refuses_later_spawns() {
        // Starting (unproven): no candidate, killed.
        let mut rig = Rig::new(
            &["gate"],
            RigOpts {
                readback: Some(Scripted::new(vec![Step::Empty])),
                ..RigOpts::default()
            },
        );
        rig.request("A");
        rig.pump_until("delivered", ev(1, LocalEvent::InputDelivered));
        let leader = rig.pid_of("s1");
        assert_eq!(rig.seq.release_candidate(), None);
        rig.worker.shutdown(rig.seq.release_candidate());
        assert_dies(leader);

        // A spawn after shutdown is refused.
        rig.worker.start(9, Arc::from("late"));
        rig.pump_until("late settled", ev(9, LocalEvent::Settled));
        assert_eq!(rig.spawn_count(), 1);
    }

    #[test]
    fn shutdown_never_waits_on_a_job_parked_before_its_reap() {
        let gate = Arc::new(Gate::default());
        let mut rig = Rig::new(
            &["hold"],
            RigOpts {
                hooks: gate_hooks(&gate, "before_kill_wait", 1),
                ..RigOpts::default()
            },
        );
        rig.request("A");
        rig.pump_until("ready", ev(1, LocalEvent::Ready));
        rig.request("B");
        gate.wait_parked();
        let started = Instant::now();
        rig.worker.shutdown(None);
        assert!(started.elapsed() < Duration::from_secs(1));
        gate.open();
    }

    #[test]
    fn release_racing_finish_is_decided_under_the_lock() {
        // Release wins: the job is parked inside finish before it takes the lock.
        let gate = Arc::new(Gate::default());
        let killed = Arc::new(AtomicBool::new(false));
        let mut hooks = gate_hooks(&gate, "before_finish_lock", 1);
        {
            let killed = killed.clone();
            hooks.on_kill = Some(Arc::new(move |_| killed.store(true, Ordering::SeqCst)));
        }
        let mut rig = Rig::new(
            &["hold"],
            RigOpts {
                hooks,
                ..RigOpts::default()
            },
        );
        rig.request("A");
        rig.pump_until("ready", ev(1, LocalEvent::Ready));
        let leader = rig.pid_of("s1");
        rig.worker.wake(1);
        gate.wait_parked();
        assert!(rig.worker.registry().job_release(1));
        gate.open();
        rig.pump_until("job exits", ev(1, LocalEvent::Settled));
        assert!(!killed.load(Ordering::SeqCst));
        assert!(!is_dead(leader));
        kill_released(leader);

        // Finish wins: the group is killed and the release is refused.
        let gate = Arc::new(Gate::default());
        let mut rig = Rig::new(
            &["hold"],
            RigOpts {
                hooks: gate_hooks(&gate, "before_kill_wait", 1),
                ..RigOpts::default()
            },
        );
        rig.request("A");
        rig.pump_until("ready", ev(1, LocalEvent::Ready));
        let leader = rig.pid_of("s1");
        rig.worker.wake(1);
        gate.wait_parked();
        assert!(!rig.worker.registry().job_release(1));
        gate.open();
        assert_dies(leader);
    }

    #[test]
    fn release_racing_terminate_first_one_wins() {
        // Terminate first: release refused.
        let mut rig = Rig::new(&["hold"], RigOpts::default());
        rig.request("A");
        rig.pump_until("ready", ev(1, LocalEvent::Ready));
        let leader = rig.pid_of("s1");
        assert!(rig.worker.registry().job_terminate(1));
        assert!(!rig.worker.registry().job_release(1));
        rig.worker.terminate(1);
        rig.pump_until("settled", ev(1, LocalEvent::Settled));
        assert_dies(leader);

        // Release first: terminate is a no-op.
        let mut rig = Rig::new(&["hold"], RigOpts::default());
        rig.request("A");
        rig.pump_until("ready", ev(1, LocalEvent::Ready));
        let leader = rig.pid_of("s1");
        assert!(rig.worker.registry().job_release(1));
        assert!(!rig.worker.registry().job_terminate(1));
        assert_eq!(
            rig.worker.registry().job_state(1),
            Some(crate::tui::clipboard::LifeState::Released)
        );
        rig.worker.wake(1);
        rig.pump_until("job exits", ev(1, LocalEvent::Settled));
        assert!(!is_dead(leader));
        kill_released(leader);
    }
}
