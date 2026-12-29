//! Loop-level (L*) and real-composer (C*) tests for the color-probe reply filter wiring:
//! `pump_input` / `exit_drain` driven through a virtual-time [`EventSource`].

use std::cell::Cell;
use std::collections::VecDeque;
use std::rc::Rc;

use ratatui::crossterm::event::{KeyCode, KeyModifiers, MouseEvent, MouseEventKind};

use super::palette::{ProbedColors, PulsePalette, Rgb};
use super::probe::test_support::*;
use super::probe::{FilterOutput, PREFIX_BUDGET, ProbeReplyFilter, ProbeSlot};
use super::*;
use crate::board::Board;
use crate::config::board_db_path;
use crate::fixtures::{FixtureScenario, FixtureWorkspace};

const MS: Duration = Duration::from_millis(1);

type Replies = Vec<(ProbeSlot, Option<Rgb>)>;

/// Virtual clock + scripted input. `poll(t)` jumps to the next event if it is due by
/// `now + t`, otherwise advances the clock by `t`; reads never move time backwards, so
/// events that queued while the loop was busy are read as a burst at the same `now`.
struct VirtualSource {
    clock: Rc<Cell<Instant>>,
    t0: Instant,
    script: VecDeque<(Instant, Event)>,
    polls: Vec<Duration>,
    reads: Vec<Instant>,
}

impl VirtualSource {
    fn new() -> Self {
        let t0 = Instant::now();
        Self {
            clock: Rc::new(Cell::new(t0)),
            t0,
            script: VecDeque::new(),
            polls: Vec::new(),
            reads: Vec::new(),
        }
    }

    fn at(&self, ms: u64) -> Instant {
        self.t0 + MS * ms as u32
    }

    fn schedule(&mut self, ms: u64, ev: Event) {
        let at = self.at(ms);
        assert!(
            self.script.back().is_none_or(|(last, _)| *last <= at),
            "script must be scheduled in time order"
        );
        self.script.push_back((at, ev));
    }

    fn busy(&mut self, d: Duration) {
        self.clock.set(self.clock.get() + d);
    }
}

impl EventSource for VirtualSource {
    fn now(&self) -> Instant {
        self.clock.get()
    }

    fn poll(&mut self, t: Duration) -> io::Result<bool> {
        self.polls.push(t);
        let now = self.clock.get();
        match self.script.front() {
            Some((at, _)) if *at <= now + t => {
                if *at > now {
                    self.clock.set(*at);
                }
                Ok(true)
            }
            _ => {
                self.clock.set(now + t);
                Ok(false)
            }
        }
    }

    fn read(&mut self) -> io::Result<Event> {
        let (at, ev) = self
            .script
            .pop_front()
            .expect("read() without a ready poll()");
        if at > self.clock.get() {
            self.clock.set(at);
        }
        self.reads.push(self.clock.get());
        Ok(ev)
    }
}

/// Calls `pump_input` like `run_live` does (with `draw` busy time between calls) until the
/// script is exhausted and the clock reaches `until`. Asserts L5 after every return.
fn drive(
    src: &mut VirtualSource,
    filter: &mut ProbeReplyFilter,
    base: Duration,
    mut draw: impl FnMut() -> Duration,
    until: Instant,
) -> Vec<(Instant, FilterOutput)> {
    let clock = src.clock.clone();
    let mut log = Vec::new();
    loop {
        let flow = pump_input(src, filter, base, |o| {
            log.push((clock.get(), o));
            ControlFlow::Continue(())
        })
        .unwrap();
        assert!(flow.is_continue());
        assert_eq!(
            filter.next_deadline(),
            None,
            "L5: pump_input returned while a prefix was held"
        );
        if src.script.is_empty() && clock.get() >= until {
            return log;
        }
        src.busy(draw());
    }
}

fn delivered(log: &[(Instant, FilterOutput)]) -> Vec<(Instant, Event)> {
    log.iter()
        .filter_map(|(t, o)| match o {
            FilterOutput::Deliver(ev) => Some((*t, ev.clone())),
            FilterOutput::Reply(..) => None,
        })
        .collect()
}

fn replies(log: &[(Instant, FilterOutput)]) -> Replies {
    log.iter()
        .filter_map(|(_, o)| match o {
            FilterOutput::Reply(s, rgb) => Some((*s, *rgb)),
            FilterOutput::Deliver(_) => None,
        })
        .collect()
}

fn is_passive(ev: &Event) -> bool {
    matches!(
        ev,
        Event::Resize(..) | Event::FocusGained | Event::FocusLost
    )
}

// --- L1–L4 ------------------------------------------------------------------------------

#[test]
fn l1_passive_flood_does_not_extend_hold() {
    let mut src = VirtualSource::new();
    src.schedule(0, esc());
    for ms in 1..=2000 {
        src.schedule(ms, Event::Resize(ms as u16, 1));
    }
    let mut f = ProbeReplyFilter::armed();
    let until = src.at(2000);
    let log = drive(&mut src, &mut f, Duration::from_millis(50), || MS, until);
    let d = delivered(&log);
    let esc_at = d.iter().find(|(_, ev)| *ev == esc()).unwrap().0;
    assert_eq!(esc_at, src.at(50));
    let resizes: Vec<u16> = d
        .iter()
        .filter_map(|(_, ev)| match ev {
            Event::Resize(w, _) => Some(*w),
            _ => None,
        })
        .collect();
    assert_eq!(resizes, (1..=2000).collect::<Vec<u16>>());
}

#[test]
fn l2_header_chars_do_not_extend_hold() {
    let mut src = VirtualSource::new();
    src.schedule(0, esc());
    src.schedule(40, key(']'));
    src.schedule(80, key('4'));
    let mut f = ProbeReplyFilter::armed();
    let until = src.at(500);
    let log = drive(&mut src, &mut f, Duration::from_millis(100), || MS, until);
    let d = delivered(&log);
    assert_eq!(d[0], (src.at(50), esc()));
    assert_eq!(d[1], (src.at(50), key(']')));
    assert_eq!(d.len(), 3);
}

#[test]
fn l3_reply_queued_while_busy_is_read_as_one_burst() {
    let mut src = VirtualSource::new();
    src.schedule(5, esc());
    for ev in decode_like_crossterm_0_28(&[&CY_BEL[1..]]) {
        src.schedule(6, ev);
    }
    src.busy(Duration::from_millis(200));
    let mut f = ProbeReplyFilter::armed();
    let until = src.at(400);
    let log = drive(&mut src, &mut f, Duration::from_millis(100), || MS, until);
    assert!(delivered(&log).is_empty(), "{log:?}");
    assert_eq!(replies(&log), vec![(ProbeSlot::Cyan, Some(CYAN))]);
}

#[test]
fn l4_disarmed_call_sequence_matches_pre_probe_loop() {
    let mut src = VirtualSource::new();
    let evs = vec![esc(), alt(']'), key('x'), ctrl('g')];
    for ev in &evs {
        src.schedule(0, ev.clone());
    }
    let mut f = ProbeReplyFilter::disarmed();
    let base = Duration::from_millis(100);
    let mut got = Vec::new();
    let flow = pump_input(&mut src, &mut f, base, |o| {
        got.push(o);
        ControlFlow::Continue(())
    })
    .unwrap();
    assert!(flow.is_continue());
    assert_eq!(
        src.polls,
        vec![
            base,
            Duration::ZERO,
            Duration::ZERO,
            Duration::ZERO,
            Duration::ZERO
        ]
    );
    assert_eq!(
        got,
        evs.into_iter()
            .map(FilterOutput::Deliver)
            .collect::<Vec<_>>()
    );

    // Idle: one poll(base), then return.
    src.polls.clear();
    let flow = pump_input(&mut src, &mut f, base, |_| ControlFlow::Continue(())).unwrap();
    assert!(flow.is_continue());
    assert_eq!(src.polls, vec![base]);
}

#[test]
fn n1_boundary_case_through_the_loop() {
    // Alt+]@0, 4@40, ;@80, 6@120, ;@160: every gap is 40ms but the header cannot
    // complete within the absolute 50ms first-hold budget (+ one-shot resume).
    let mut src = VirtualSource::new();
    for (ms, ev) in [
        (0, alt(']')),
        (40, key('4')),
        (80, key(';')),
        (120, key('6')),
        (160, key(';')),
    ] {
        src.schedule(ms, ev);
    }
    for ev in keys("rgb:1e1e/6464/c8c8") {
        src.schedule(200, ev);
    }
    src.schedule(200, ctrl('g'));
    let mut f = ProbeReplyFilter::armed();
    let until = src.at(1000);
    let log = drive(&mut src, &mut f, Duration::from_millis(50), || MS, until);
    assert!(replies(&log).is_empty());
    let mut want = vec![alt(']')];
    want.extend(keys("4;6;rgb:1e1e/6464/c8c8"));
    want.push(ctrl('g'));
    assert_eq!(
        delivered(&log)
            .into_iter()
            .map(|(_, e)| e)
            .collect::<Vec<_>>(),
        want
    );
    assert!(f.is_armed());
}

// --- L6 randomized ----------------------------------------------------------------------

struct Lcg(u64);

impl Lcg {
    fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        self.0 >> 33
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
    fn chance(&mut self, pct: u64) -> bool {
        self.below(100) < pct
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Tag {
    /// User input outside any reply span.
    User,
    /// A user non-printable or passive event interleaved inside a reply body.
    Interleaved,
    /// A reply event that the state contract says must be delivered (leaked).
    ReplyLeaked,
    /// A reply event that must be owned (never delivered).
    ReplyOwned,
}

/// How a reply's header timing classifies under the state contract.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum HeaderClass {
    /// Whole header read in one burst: recognised in the first hold.
    Fast,
    /// One ≥80ms gap inside the header: the prefix before it is released at the budget and
    /// the one-shot resume recognises the remainder.
    Resumed,
    /// Two ≥80ms gaps inside the header: no chaining, so every reply event leaks.
    Broken,
}

const USER_PRINTABLES: &[u8] = b"hijklmnopstuvwxyz";

fn user_event(rng: &mut Lcg) -> Event {
    match rng.below(8) {
        0..=3 => key(USER_PRINTABLES[rng.below(USER_PRINTABLES.len() as u64) as usize] as char),
        4 => esc(),
        5 => alt(']'),
        6 => enter(),
        _ => Event::Key(KeyCode::Up.into()),
    }
}

fn interleaved_event(rng: &mut Lcg) -> Event {
    match rng.below(4) {
        0 => enter(),
        1 => Event::Key(KeyCode::Down.into()),
        2 => Event::Mouse(MouseEvent {
            kind: MouseEventKind::Moved,
            column: rng.below(80) as u16,
            row: 0,
            modifiers: KeyModifiers::NONE,
        }),
        _ => Event::Resize(rng.below(200) as u16, 50),
    }
}

struct Generated {
    events: Vec<(u64, Event, Tag)>,
    want_replies: Replies,
}

fn generate(rng: &mut Lcg) -> Generated {
    let mut events: Vec<(u64, Event, Tag)> = Vec::new();
    let mut want_replies = Vec::new();
    let mut t = 0u64;
    let mut pending: Vec<(ProbeSlot, &[u8], Rgb)> = vec![
        (
            ProbeSlot::Background,
            if rng.chance(50) { BG_BEL } else { BG_ST },
            BG,
        ),
        (
            ProbeSlot::Cyan,
            if rng.chance(50) { CY_BEL } else { CY_ST },
            CYAN,
        ),
    ];
    if rng.chance(50) {
        pending.swap(0, 1);
    }
    let steps = 4 + rng.below(20);
    for step in 0..steps {
        let force_reply = step + 1 == steps && !pending.is_empty();
        match rng.below(10) {
            _ if force_reply => {}
            0..=5 => {
                events.push((t, user_event(rng), Tag::User));
                t += rng.below(120);
                continue;
            }
            6 => {
                for _ in 0..1 + rng.below(30) {
                    events.push((t, Event::Resize(rng.below(300) as u16, 1), Tag::User));
                    t += 1;
                }
                continue;
            }
            _ if pending.is_empty() => continue,
            _ => {}
        }
        let (slot, bytes, rgb) = pending.remove(0);
        let split = rng.chance(50);
        let reply = if split {
            let mut reads: Vec<&[u8]> = Vec::new();
            let mut start = 0;
            for (i, b) in bytes.iter().enumerate() {
                if *b == 0x1b {
                    if i > start {
                        reads.push(&bytes[start..i]);
                    }
                    reads.push(&bytes[i..=i]);
                    start = i + 1;
                }
            }
            reads.push(&bytes[start..]);
            decode_like_crossterm_0_28(&reads)
        } else {
            decode_like_crossterm_0_28(&[bytes])
        };
        let header_chars = if slot == ProbeSlot::Background { 3 } else { 4 };
        let header_len = header_chars + if split { 2 } else { 1 };
        let class = match rng.below(10) {
            0..=5 => HeaderClass::Fast,
            6..=8 => HeaderClass::Resumed,
            _ => HeaderClass::Broken,
        };
        // Gaps (≥ 50ms budget + 20ms max draw + margin) before these header indices.
        let mut gaps: Vec<usize> = Vec::new();
        match class {
            HeaderClass::Fast => {}
            HeaderClass::Resumed => gaps.push(1 + rng.below(header_len as u64 - 1) as usize),
            HeaderClass::Broken => {
                let a = 1 + rng.below(header_len as u64 - 1) as usize;
                let mut b = 1 + rng.below(header_len as u64 - 1) as usize;
                while b == a {
                    b = 1 + rng.below(header_len as u64 - 1) as usize;
                }
                gaps.push(a.min(b));
                gaps.push(a.max(b));
            }
        }
        for (i, ev) in reply.into_iter().enumerate() {
            if gaps.contains(&i) {
                t += 80 + rng.below(400);
            }
            if i >= header_len {
                if rng.chance(15) {
                    t += rng.below(2000);
                }
                if rng.chance(15) {
                    events.push((t, interleaved_event(rng), Tag::Interleaved));
                }
            }
            let tag = match class {
                HeaderClass::Fast => Tag::ReplyOwned,
                HeaderClass::Resumed if i < gaps[0] => Tag::ReplyLeaked,
                HeaderClass::Resumed => Tag::ReplyOwned,
                HeaderClass::Broken => Tag::ReplyLeaked,
            };
            events.push((t, ev, tag));
        }
        if class != HeaderClass::Broken {
            want_replies.push((slot, Some(rgb)));
        }
        t += rng.below(100);
    }
    Generated {
        events,
        want_replies,
    }
}

#[test]
fn l6_randomized_scripts_follow_the_state_contract() {
    let mut rng = Lcg(0x7530_5c0d);
    for script_no in 0..500 {
        let g = generate(&mut rng);
        let mut src = VirtualSource::new();
        for (ms, ev, _) in &g.events {
            src.schedule(*ms, ev.clone());
        }
        let last = g.events.last().map(|e| e.0).unwrap_or(0);
        let until = src.at(last + 200);
        let base = if rng.chance(50) {
            Duration::from_millis(50)
        } else {
            Duration::from_millis(100)
        };
        let mut f = ProbeReplyFilter::armed();
        let draws: Vec<u64> = (0..10_000).map(|_| rng.below(21)).collect();
        let mut di = 0;
        let log = drive(
            &mut src,
            &mut f,
            base,
            || {
                di = (di + 1) % draws.len();
                MS * draws[di] as u32
            },
            until,
        );
        let ctx = format!("script {script_no}: {:?}", g.events);

        // (iv) every reply whose header completes in the first hold or via the one-shot
        // resume, with no interleaved user printable, yields Reply(Some), in order.
        assert_eq!(replies(&log), g.want_replies, "{ctx}");

        // Expected deliveries in read order (script order == read order).
        assert_eq!(src.reads.len(), g.events.len(), "{ctx}");
        let expected: Vec<(usize, &Event)> = g
            .events
            .iter()
            .enumerate()
            .filter(|(_, (_, _, tag))| *tag != Tag::ReplyOwned)
            .map(|(i, (_, ev, _))| (i, ev))
            .collect();
        let got = delivered(&log);

        // Passive events are delivered at once, in read order.
        let exp_passive: Vec<&Event> = expected
            .iter()
            .filter(|(_, e)| is_passive(e))
            .map(|(_, e)| *e)
            .collect();
        let got_passive: Vec<&Event> = got
            .iter()
            .filter(|(_, e)| is_passive(e))
            .map(|(_, e)| e)
            .collect();
        assert_eq!(got_passive, exp_passive, "{ctx}");

        // (i) owned reply tokens are never delivered and (iii) user events outside reply
        // spans (and non-printables inside them) are delivered, in order.
        let exp_np: Vec<(usize, &Event)> = expected
            .iter()
            .filter(|(_, e)| !is_passive(e))
            .copied()
            .collect();
        let got_np: Vec<&(Instant, Event)> = got.iter().filter(|(_, e)| !is_passive(e)).collect();
        assert_eq!(
            got_np.iter().map(|(_, e)| e).collect::<Vec<_>>(),
            exp_np.iter().map(|(_, e)| *e).collect::<Vec<_>>(),
            "{ctx}"
        );

        // (ii) nothing in these scripts is pushed while a reply is open (no user Esc or
        // printable inside a body), so every delivery is ≤50ms after its read.
        for ((t_del, ev), (idx, _)) in got_np.iter().zip(&exp_np) {
            let read_at = src.reads[*idx];
            assert!(*t_del >= read_at, "{ctx}");
            assert!(
                t_del.duration_since(read_at) <= PREFIX_BUDGET,
                "{ev:?} delivered {:?} after read; {ctx}",
                t_del.duration_since(read_at)
            );
        }
    }
}

// --- L7 exit_drain ----------------------------------------------------------------------

/// Endless key stream whose clock advances 1ms on every call.
struct EndlessSource {
    clock: Cell<Instant>,
    polls: usize,
    reads: usize,
    fail_poll: bool,
    fail_read: bool,
}

impl EndlessSource {
    fn new() -> Self {
        Self {
            clock: Cell::new(Instant::now()),
            polls: 0,
            reads: 0,
            fail_poll: false,
            fail_read: false,
        }
    }
    fn tick(&self) -> Instant {
        self.clock.set(self.clock.get() + MS);
        self.clock.get()
    }
}

impl EventSource for EndlessSource {
    fn now(&self) -> Instant {
        self.tick()
    }
    fn poll(&mut self, _t: Duration) -> io::Result<bool> {
        self.polls += 1;
        self.tick();
        if self.fail_poll {
            return Err(io::Error::other("poll"));
        }
        Ok(true)
    }
    fn read(&mut self) -> io::Result<Event> {
        self.reads += 1;
        self.tick();
        if self.fail_read {
            return Err(io::Error::other("read"));
        }
        Ok(key('x'))
    }
}

#[test]
fn l7_exit_drain_is_bounded_and_swallows_errors() {
    let mut src = EndlessSource::new();
    let deadline = src.clock.get() + Duration::from_millis(200);
    let mut f = ProbeReplyFilter::armed();
    exit_drain(&mut src, &mut f, deadline);
    // The last `now()` it acted on was before the deadline; one more tick ended it.
    assert!(src.clock.get() >= deadline);
    assert!(src.clock.get() <= deadline + MS * 4, "overran the deadline");
    assert!(src.reads > 0 && src.reads < 200);

    // Disarmed: returns at once.
    let mut src = EndlessSource::new();
    let deadline = src.clock.get() + Duration::from_millis(200);
    exit_drain(&mut src, &mut ProbeReplyFilter::disarmed(), deadline);
    assert_eq!((src.polls, src.reads), (0, 0));

    // Errors end the drain silently.
    let mut src = EndlessSource::new();
    src.fail_poll = true;
    let deadline = src.clock.get() + Duration::from_millis(200);
    exit_drain(&mut src, &mut ProbeReplyFilter::armed(), deadline);
    assert_eq!((src.polls, src.reads), (1, 0));
    let mut src = EndlessSource::new();
    src.fail_read = true;
    let deadline = src.clock.get() + Duration::from_millis(200);
    exit_drain(&mut src, &mut ProbeReplyFilter::armed(), deadline);
    assert_eq!((src.polls, src.reads), (1, 1));

    // A late reply inside the window is consumed (and disarms once both are answered).
    let mut src = VirtualSource::new();
    for ev in decode_like_crossterm_0_28(&[BG_BEL, CY_ST]) {
        src.schedule(150, ev);
    }
    src.schedule(150, key('z'));
    let mut f = ProbeReplyFilter::armed();
    let deadline = src.at(200);
    exit_drain(&mut src, &mut f, deadline);
    assert!(!f.is_armed());
    assert_eq!(src.script.len(), 1, "stops reading once disarmed");
}

// --- Real-composer harness --------------------------------------------------------------

struct Harness {
    fixture: FixtureWorkspace,
    app: App,
    loader: TuiDataLoader,
    ingest: IngestWorker,
    copy: RecordingCopy,
    jobs: update_worker::RecordingUpdateJobs,
    hits: HitRegions,
    filter: ProbeReplyFilter,
    probed: ProbedColors,
    src: VirtualSource,
    dec: Decoder,
}

impl Harness {
    fn new() -> Self {
        let fixture = FixtureWorkspace::create(FixtureScenario::Showcase, false).unwrap();
        let mut loader = TuiDataLoader::new(fixture.repo_root().to_path_buf());
        let mut app = App::new(Some("showcase".to_string()));
        let snap = loader.load_full(app.active_feed_load_target()).unwrap();
        app.apply_snapshot(snap);
        app.truecolor = true;
        app.gantt_window = GanttWindow::Minutes(15);
        let mut terminal = Terminal::new(TestBackend::new(120, 40)).unwrap();
        let mut hits = HitRegions::default();
        terminal
            .draw(|frame| {
                hits = ui::render(frame, &app);
            })
            .unwrap();
        app.sync_layout_metrics(&hits);
        Self {
            fixture,
            app,
            loader,
            // Never touches the real OS clipboard: Ctrl+V finds no backends.
            ingest: IngestWorker::for_tests(Vec::new()),
            copy: RecordingCopy::default(),
            jobs: update_worker::RecordingUpdateJobs::default(),
            hits,
            filter: ProbeReplyFilter::armed(),
            probed: ProbedColors::default(),
            src: VirtualSource::new(),
            dec: Decoder::default(),
        }
    }

    /// One terminal write arriving as one read at `ms`.
    fn send(&mut self, ms: u64, bytes: &[u8]) {
        for ev in self.dec.read(bytes) {
            self.src.schedule(ms, ev);
        }
    }

    fn run_until(&mut self, ms: u64) {
        let until = self.src.at(ms);
        loop {
            let mut flags = LoopFlags::default();
            let Harness {
                app,
                loader,
                ingest,
                copy,
                jobs,
                hits,
                filter,
                probed,
                src,
                ..
            } = self;
            let _ = pump_input(src, filter, Duration::from_millis(50), |o| {
                handle_output(o, app, loader, ingest, copy, jobs, hits, &mut flags, probed)
            })
            .unwrap();
            assert_eq!(filter.next_deadline(), None, "L5");
            assert!(!flags.quit_now);
            assert!(app.last_error.is_none(), "{:?}", app.last_error);
            if src.script.is_empty() && src.now() >= until {
                return;
            }
            src.busy(Duration::from_millis(5));
        }
    }

    fn draft(&self) -> &str {
        self.app.draft_for("general").text()
    }

    fn newest_user_post(&self) -> Option<String> {
        let board = Board::open(&board_db_path(self.fixture.repo_root())).unwrap();
        board
            .read_messages(Some("general"), None, None, 10_000)
            .unwrap()
            .into_iter()
            .rev()
            .find(|m| m.author == "user")
            .map(|m| m.body)
    }
}

const PALETTE_D: PulsePalette = PulsePalette {
    peak: (30, 100, 200),
    trough: (23, 58, 108),
};
const PALETTE_DC: PulsePalette = PulsePalette {
    peak: (30, 100, 200),
    trough: (15, 50, 100),
};

fn composing_ab() -> Harness {
    let mut h = Harness::new();
    h.send(0, b"iab");
    h.run_until(10);
    assert_eq!(h.app.dashboard_focus, DashboardFocus::Channel);
    assert_eq!(h.draft(), "ab");
    h
}

#[test]
fn c1_whole_reply_joined_and_split_leaves_draft_untouched() {
    // Joined.
    let mut h = composing_ab();
    h.send(100, &[BG_BEL, CY_ST].concat());
    h.run_until(400);
    assert_eq!(h.draft(), "ab");
    assert_eq!(h.app.dashboard_focus, DashboardFocus::Channel);
    assert_eq!(h.app.pulse_palette, PALETTE_D);

    // Split: every ESC in its own read.
    let mut h = composing_ab();
    for chunk in [
        &b"\x1b"[..],
        &BG_BEL[1..],
        b"\x1b",
        &CY_ST[1..CY_ST.len() - 2],
        b"\x1b",
        b"\\",
    ] {
        h.send(100, chunk);
    }
    h.run_until(400);
    assert_eq!(h.draft(), "ab");
    assert_eq!(h.app.dashboard_focus, DashboardFocus::Channel);
    assert_eq!(h.app.pulse_palette, PALETTE_D);
}

#[test]
fn c2_esc_gap_cancels_composer_then_reply_is_consumed() {
    let mut h = composing_ab();
    h.send(100, b"\x1b");
    h.send(300, &CY_BEL[1..]);
    h.run_until(400);
    assert!(
        h.app.tabs_focused,
        "leaked Esc moved focus from composer to tab bar"
    );
    assert_eq!(h.draft(), "ab", "draft kept");
    assert_eq!(h.app.pulse_palette, PALETTE_DC);
    h.send(500, b"icd\r");
    h.run_until(600);
    assert_eq!(h.newest_user_post().as_deref(), Some("abcd"));
}

#[test]
fn c3_mid_header_gap_joined_types_4_semicolon() {
    let mut h = composing_ab();
    h.send(100, b"\x1b]4;");
    h.send(300, b"6;rgb:1e1e/6464/c8c8\x07");
    h.run_until(400);
    assert_eq!(h.draft(), "ab4;", "Alt+] ignored; 4 and ; typed");
    assert_eq!(h.app.dashboard_focus, DashboardFocus::Channel);
    assert_eq!(h.app.pulse_palette, PALETTE_DC);
}

#[test]
fn c3_mid_header_gap_split_cancels_and_released_bracket_zooms_gantt_out() {
    let mut h = composing_ab();
    h.send(100, b"\x1b");
    h.send(100, b"]4;");
    h.send(300, b"6;rgb:1e1e/6464/c8c8\x07");
    h.run_until(400);
    assert!(h.app.tabs_focused);
    assert_eq!(h.draft(), "ab");
    // Esc moved focus to tabs, so the released `]` does not zoom the Gantt out.
    assert_eq!(h.app.gantt_window, GanttWindow::Minutes(15));
    assert_eq!(h.app.pulse_palette, PALETTE_DC);
}

#[test]
fn c4_committed_gaps_never_leak() {
    let mut h = composing_ab();
    h.send(100, b"\x1b]4;6;rgb:1e1e/");
    h.send(1_600, b"6464/c8c8\x07");
    h.run_until(1_700);
    assert_eq!(h.draft(), "ab");
    assert_eq!(h.app.pulse_palette, PALETTE_DC);

    // #976 second-gap timeline.
    let mut h = composing_ab();
    h.send(100, b"\x1b]4;6;rgb:1e1e/");
    h.send(1_600, b"64");
    h.send(1_800, b"64/c8c8\x07");
    h.run_until(2_000);
    assert_eq!(h.draft(), "ab");
    assert_eq!(h.app.dashboard_focus, DashboardFocus::Channel);
    assert_eq!(h.app.pulse_palette, PALETTE_DC);
}

#[test]
fn c5_ownership_has_no_time_cap() {
    let mut h = composing_ab();
    h.send(100, b"\x1b]4;6;rgb:1e1e");
    h.send(3_100, b"/6464/");
    h.send(60_100, b"c8c8\x1b\\");
    h.run_until(60_200);
    assert_eq!(h.draft(), "ab");
    assert_eq!(h.app.pulse_palette, PALETTE_DC);
}

#[test]
fn c6_truncated_reply_owns_following_printables_but_not_enter() {
    let mut h = composing_ab();
    h.send(100, b"\x1b]4;6;rgb:1e1e/64");
    h.send(1_600, b"cd\r");
    h.run_until(1_700);
    assert_eq!(h.newest_user_post().as_deref(), Some("ab"));
}

#[test]
fn c6b_truncation_bound_delivers_exactly_last_k_of_48_typed() {
    // Director #1007: the 48-char cap counts the truncated body's own k chars, so of 48
    // typed printables exactly the last k reach the draft.
    for body in ["r", "rgb:1e1e/64", "rgba:ffff/ffff/ffff/ffff"] {
        let k = body.len();
        let typed: String = (0..48u8).map(|i| (b'a' + i % 26) as char).collect();
        let mut h = composing_ab();
        h.send(100, format!("\x1b]4;6;{body}").as_bytes());
        h.send(1_600, typed.as_bytes());
        h.run_until(1_700);
        assert_eq!(h.draft(), format!("ab{}", &typed[48 - k..]), "k={k}");
        assert_eq!(h.app.pulse_palette, PulsePalette::default());
    }
}

#[test]
fn c7_main_screen_esc_gap_bracket_zooms_out_without_opening_modal() {
    let mut h = Harness::new();
    assert_eq!(h.app.dashboard_focus, DashboardFocus::Agents);
    h.send(100, b"\x1b");
    h.send(300, b"]~~");
    h.run_until(400);
    assert!(h.app.tabs_focused);
    assert_eq!(h.app.gantt_window, GanttWindow::Minutes(15));
    assert!(!h.app.tickets_open);
}

// --- C8–C10: paste / Ctrl+V while a reply is in flight (T-57) ----------------------------

const PASTE_PNG: &[u8] = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR";

/// Empty paste, image-path paste, and Ctrl+V, with the notice each submits.
fn paste_like_cases(dir: &std::path::Path) -> Vec<(Event, &'static str)> {
    let png = dir.join("shot.png");
    std::fs::write(&png, PASTE_PNG).unwrap();
    vec![
        (Event::Paste(String::new()), "Reading clipboard…"),
        (Event::Paste(png.display().to_string()), "Reading image…"),
        (ctrl('v'), "Reading clipboard…"),
    ]
}

/// Polls the ingest worker (wall clock) into the app until `pred` holds; panics after `limit`.
fn poll_ingest_until(h: &mut Harness, mut pred: impl FnMut(&Harness) -> bool, limit: Duration) {
    let until = Instant::now() + limit;
    loop {
        for (id, outcome) in h.ingest.poll(Instant::now()) {
            h.app.apply_ingest_result(id, outcome);
        }
        if pred(h) {
            return;
        }
        assert!(
            Instant::now() < until,
            "ingest did not settle within {limit:?}"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// The paste/Ctrl+V was handled by the composer: its notice is shown and a request is in
/// flight; the request then settles (an attachment for the image path).
fn assert_paste_handled(h: &mut Harness, ev: &Event, notice: &str) {
    assert_eq!(h.app.status_notice.as_deref(), Some(notice), "{ev:?}");
    assert!(h.ingest.busy(), "{ev:?}: request submitted");
    poll_ingest_until(h, |h| !h.ingest.busy(), Duration::from_secs(2));
    let want_attachments = usize::from(matches!(ev, Event::Paste(p) if !p.is_empty()));
    assert_eq!(
        h.app.draft_for("general").attachments().len(),
        want_attachments,
        "{ev:?}"
    );
}

#[test]
fn c8_paste_and_ctrl_v_during_committed_reply() {
    let dir = tempfile::tempdir().unwrap();
    for (ev, notice) in paste_like_cases(dir.path()) {
        let mut h = composing_ab();
        h.send(100, b"\x1b]4;6;rgb:1e1e/");
        h.src.schedule(200, ev.clone());
        h.send(300, b"6464/c8c8\x07");
        h.run_until(400);
        assert_eq!(h.draft(), "ab", "{ev:?}");
        assert_eq!(h.app.dashboard_focus, DashboardFocus::Channel, "{ev:?}");
        assert_eq!(
            h.app.pulse_palette, PALETTE_DC,
            "{ev:?}: reply still consumed"
        );
        assert_paste_handled(&mut h, &ev, notice);
    }
}

#[test]
fn c9_paste_and_ctrl_v_during_st_pending() {
    let dir = tempfile::tempdir().unwrap();
    for (ev, notice) in paste_like_cases(dir.path()) {
        let mut h = composing_ab();
        h.send(100, b"\x1b]4;6;rgb:1e1e/6464/c8c8");
        // The ST's ESC in its own read, then the paste, then the ST's `\`.
        h.send(150, b"\x1b");
        h.src.schedule(200, ev.clone());
        h.send(300, b"\\");
        h.run_until(400);
        assert_eq!(h.draft(), "ab", "{ev:?}");
        assert_eq!(
            h.app.dashboard_focus,
            DashboardFocus::Channel,
            "{ev:?}: held ST Esc never reached the composer"
        );
        assert_eq!(h.app.pulse_palette, PALETTE_DC, "{ev:?}");
        assert_paste_handled(&mut h, &ev, notice);
    }
}

#[test]
fn c10_paste_and_ctrl_v_during_holding() {
    let dir = tempfile::tempdir().unwrap();
    for (ev, notice) in paste_like_cases(dir.path()) {
        // Held lone Esc: released (and applied) before the paste, so the composer is closed
        // and the paste/Ctrl+V reaches the main screen, which ignores it.
        let mut h = composing_ab();
        h.send(100, b"\x1b");
        h.src.schedule(120, ev.clone());
        h.run_until(300);
        assert!(h.app.tabs_focused, "{ev:?}: Esc applied first");
        assert_eq!(h.draft(), "ab", "{ev:?}");
        assert!(!h.ingest.busy(), "{ev:?}: nothing submitted");
        assert_eq!(h.app.status_notice, None, "{ev:?}");

        // Held Alt+]: released through `handle_key` first (the composer ignores it), then the
        // paste/Ctrl+V is handled with the composer still focused.
        let mut h = composing_ab();
        h.send(100, b"\x1b]");
        h.src.schedule(120, ev.clone());
        h.run_until(300);
        assert_eq!(h.app.dashboard_focus, DashboardFocus::Channel, "{ev:?}");
        assert_eq!(h.draft(), "ab", "{ev:?}");
        assert_paste_handled(&mut h, &ev, notice);
    }
}

// --- L8 ---------------------------------------------------------------------------------

#[test]
fn l8_outputs_after_quit_are_dropped() {
    let mut h = Harness::new();
    let mut flags = LoopFlags::default();
    let mut out = vec![
        FilterOutput::Deliver(ctrl('c')),
        FilterOutput::Deliver(key('i')),
    ];
    let Harness {
        app,
        loader,
        ingest,
        copy,
        jobs,
        hits,
        probed,
        ..
    } = &mut h;
    let flow = drain_outputs(&mut out, &mut |o| {
        handle_output(o, app, loader, ingest, copy, jobs, hits, &mut flags, probed)
    });
    assert!(flow.is_break());
    assert!(flags.quit_now);
    assert!(out.is_empty());
    assert_eq!(
        h.app.dashboard_focus,
        DashboardFocus::Agents,
        "`i` after Quit was not dispatched"
    );
}

// --- Update jobs through the loop (ADR 021 §2) ------------------------------------------

impl Harness {
    /// Dispatches `evs` through the live loop's handler, redrawing first so mouse events
    /// hit-test against a fresh frame.
    fn dispatch(&mut self, evs: Vec<Event>) {
        for ev in evs {
            let mut terminal = Terminal::new(TestBackend::new(120, 40)).unwrap();
            let mut hits = HitRegions::default();
            terminal
                .draw(|frame| {
                    hits = ui::render(frame, &self.app);
                })
                .unwrap();
            self.app.sync_layout_metrics(&hits);
            self.hits = hits;
            let mut flags = LoopFlags::default();
            let Harness {
                app,
                loader,
                ingest,
                copy,
                jobs,
                hits,
                probed,
                ..
            } = self;
            let _ = handle_output(
                FilterOutput::Deliver(ev),
                app,
                loader,
                ingest,
                copy,
                jobs,
                hits,
                &mut flags,
                probed,
            );
        }
    }

    /// A left press on the badge's first cell (always right after `Autobuild <version>`); the
    /// next [`Harness::dispatch`] redraws before hit-testing it.
    fn badge_click(&self) -> Event {
        let r = self.hits.update_badge.expect("badge drawn");
        Event::Mouse(MouseEvent {
            kind: MouseEventKind::Down(ratatui::crossterm::event::MouseButton::Left),
            column: r.x,
            row: r.y,
            modifiers: KeyModifiers::NONE,
        })
    }
}

#[test]
fn update_jobs_submit_once_and_serialize_through_the_loop() {
    use super::update::{UpdateJobDone, UpdateJobResult};
    use super::update_worker::UpdateJob;

    let mut h = Harness::new();
    h.app.available_update = fixture_update(Some("update"));
    let enter = Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    let esc = Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));

    // `[Upgrade]` twice, then Esc → `u` → Enter: exactly one upgrade job.
    h.dispatch(vec![
        key('u'),
        enter.clone(),
        enter.clone(),
        esc,
        key('u'),
        enter,
    ]);
    assert_eq!(h.jobs.jobs.len(), 1, "{:?}", h.jobs.jobs);
    let UpdateJob::RunUpgrade { id: upgrade, .. } = h.jobs.jobs[0].clone() else {
        panic!("expected an upgrade job: {:?}", h.jobs.jobs);
    };

    // A newer binary appears: clicking `↻ Restart` while the upgrade is unresolved submits
    // nothing.
    h.app.update_modal = None;
    h.app.supervisor_runtime = Some(crate::board::restart::SupervisorRuntime::new(
        "h1",
        "2.0.0",
        Some("9.0.0".into()),
    ));
    let click = h.badge_click();
    h.dispatch(vec![click]);
    assert_eq!(h.jobs.jobs.len(), 1);

    // Once the upgrade's result is applied, the click submits the next job id.
    h.app.apply_update_job_result(UpdateJobDone {
        id: upgrade,
        result: UpdateJobResult::FileFailed {
            error: "boom".into(),
            context: "branch".into(),
        },
    });
    let click = h.badge_click();
    h.dispatch(vec![click]);
    assert_eq!(h.jobs.jobs.len(), 2);
    assert_eq!(
        h.jobs.jobs[1],
        UpdateJob::RequestRestartNow {
            id: upgrade + 1,
            version: Some("9.0.0".into())
        }
    );
}

#[test]
fn failed_escalation_retries_only_locked_filing_after_reopen() {
    use super::update::{UpdateJobDone, UpdateJobResult};
    use super::update_worker::UpdateJob;
    let mut h = Harness::new();
    h.app.available_update = fixture_update(Some("update"));
    let enter = Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    h.dispatch(vec![key('u'), enter.clone()]);
    let UpdateJob::RunUpgrade {
        id, retry: None, ..
    } = h.jobs.jobs[0]
    else {
        panic!()
    };
    h.app.apply_update_job_result(UpdateJobDone {
        id,
        result: UpdateJobResult::FileFailed {
            error: "adapter".into(),
            context: "PR #42".into(),
        },
    });
    h.dispatch(vec![
        Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
        key('u'),
        enter,
    ]);
    assert!(
        matches!(&h.jobs.jobs[1],UpdateJob::RunUpgrade{retry:Some(context),..} if context=="PR #42")
    );
}
