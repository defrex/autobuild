//! Input-layer filter that consumes OSC 11 / OSC 4;6 color-probe replies.
//!
//! # Why this exists
//!
//! At startup the live TUI asks the terminal for its background (`OSC 11`) and ANSI Cyan
//! (`OSC 4;6`) colors so the Director pulse can match the theme (see [`super::palette`]).
//! The terminal answers on stdin, interleaved with the user's keystrokes, whenever it gets
//! round to it. crossterm 0.28 has no OSC parser: an `ESC ] 11 ; rgb:… BEL` reply arrives
//! as ordinary key events (`Alt+]`, `1`, `1`, `;`, `r`, …, `Ctrl+g`), or as `Esc`, `]`, …
//! when the reply's `ESC` lands at the end of a read. This filter therefore has to sit
//! **before** `App::handle_key`, so that reply bytes never reach the composer or the
//! key bindings.
//!
//! # Contract (Director #956)
//!
//! - **(a) Guarantee.** Once a header (`ESC]11;` or `ESC]4;6;`) is recognised, no
//!   printable/terminator event of that reply is ever delivered as a key, regardless of
//!   gaps, timers or interleaved non-printable input, for any reply whose body is ≤ 48
//!   printable chars (the longest legal body, `rgba:ffff/ffff/ffff/ffff`, is 24).
//! - **(b) Accepted residual.** Before the header is recognised, a candidate prefix is
//!   held for at most [`PREFIX_BUDGET`] (50ms) measured from the read of its first held
//!   event. If the header is still incomplete then, the held events are released as keys
//!   (`Esc` cancels the composer, `]` may zoom the Gantt, …). A one-shot resume still
//!   consumes the rest of the reply when it is the very next thing to arrive.
//! - **(c) Inherent ambiguity.** While armed, input that forms a header within the budget
//!   is treated as a reply. The 50ms budget makes this unlikely for hand typing but does
//!   not rule it out (keyboard macros, or a paste on a terminal without bracketed paste,
//!   can match); such input is consumed like a reply.
//!
//! # Residual limits
//!
//! 1. Pre-header gaps > 50ms leak the held prefix; if something other than the remainder
//!    arrives next, the remainder leaks too.
//! 2. After a *truncated* reply (conforming terminals never truncate), up to 48 printable
//!    keystrokes in total (counting the truncated body's own chars) are owned as reply
//!    body; an `Esc` reaches the app one keystroke late. Non-printable keys (Enter,
//!    arrows, Ctrl-C, …), mouse and paste are always delivered at once.
//! 3. A body longer than 48 printable chars ends ownership at the 49th char, which is
//!    delivered along with everything after it (Director-approved bound, #1006).
//! 4. A duplicate reply arriving after both slots are answered (filter disarmed) is not
//!    filtered.
//! 5. 8-bit C1 replies (sent only after `S8C1T`) are not handled.
//! 6. A user printable key that lands inside a fragmented reply is owned; the spec then
//!    fails to parse and that slot falls back to the default palette.

use std::time::{Duration, Instant};

use ratatui::crossterm::event::{Event, KeyCode, KeyEventKind, KeyModifiers};

use super::palette::{Rgb, parse_xparse_color};

/// Absolute hold budget for an unrecognised header prefix, measured from the read of the
/// first held event. This is the filter's only timer.
pub(crate) const PREFIX_BUDGET: Duration = Duration::from_millis(50);
/// Maximum owned body length after a recognised header (L-new, Director #1006).
pub(crate) const MAX_BODY_CHARS: usize = 48;

const BACKGROUND_HEADER: &str = "11;";
const CYAN_HEADER: &str = "4;6;";

/// Which probe a reply answers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProbeSlot {
    Background,
    Cyan,
}

impl ProbeSlot {
    fn index(self) -> usize {
        match self {
            ProbeSlot::Background => 0,
            ProbeSlot::Cyan => 1,
        }
    }
}

/// One output of the filter, in input order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum FilterOutput {
    /// Pass this event to the app unchanged.
    Deliver(Event),
    /// A complete reply was consumed; `None` if its spec did not parse.
    Reply(ProbeSlot, Option<Rgb>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Token {
    /// `Alt+]` (`ESC ]` decoded in one read).
    StartAlt,
    /// Plain `Esc`.
    Esc,
    /// Printable ASCII with no modifiers other than SHIFT.
    BodyChar(char),
    /// `Ctrl+g` (BEL, 0x07).
    Bel,
    /// `Alt+\` (`ESC \` decoded in one read).
    StAlt,
    /// Resize, focus changes and non-press key events: never part of a reply.
    Passive,
    /// Everything else: non-printable keys, chords, mouse, paste.
    Other,
}

fn classify(ev: &Event) -> Token {
    let Event::Key(key) = ev else {
        return match ev {
            Event::Resize(..) | Event::FocusGained | Event::FocusLost => Token::Passive,
            _ => Token::Other,
        };
    };
    if !matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) {
        return Token::Passive;
    }
    let mods = key.modifiers;
    match key.code {
        KeyCode::Esc if mods.is_empty() => Token::Esc,
        KeyCode::Char(']') if mods == KeyModifiers::ALT => Token::StartAlt,
        KeyCode::Char('\\') if mods == KeyModifiers::ALT => Token::StAlt,
        KeyCode::Char('g') if mods == KeyModifiers::CONTROL => Token::Bel,
        KeyCode::Char(c) if (' '..='~').contains(&c) && (mods - KeyModifiers::SHIFT).is_empty() => {
            Token::BodyChar(c)
        }
        _ => Token::Other,
    }
}

/// Position within an unrecognised header candidate.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Pos {
    /// A lone `Esc` that may be the reply's `ESC`.
    EscStart,
    /// After `ESC ]`; the string is a proper prefix of `11;` or `4;6;`.
    Prefix(String),
}

enum Advance {
    Pos(Pos),
    Header(ProbeSlot),
    Mismatch,
}

fn advance(pos: &Pos, tok: Token) -> Advance {
    match (pos, tok) {
        (Pos::EscStart, Token::BodyChar(']')) => Advance::Pos(Pos::Prefix(String::new())),
        (Pos::Prefix(b), Token::BodyChar(c)) => {
            let mut next = b.clone();
            next.push(c);
            if next == BACKGROUND_HEADER {
                Advance::Header(ProbeSlot::Background)
            } else if next == CYAN_HEADER {
                Advance::Header(ProbeSlot::Cyan)
            } else if BACKGROUND_HEADER.starts_with(&next) || CYAN_HEADER.starts_with(&next) {
                Advance::Pos(Pos::Prefix(next))
            } else {
                Advance::Mismatch
            }
        }
        _ => Advance::Mismatch,
    }
}

#[derive(Debug, Clone)]
enum State {
    /// Nothing held. `resume` is a one-shot continuation point left by a budget release.
    Idle { resume: Option<Pos> },
    /// Holding a header candidate (≤ 5 events) for at most [`PREFIX_BUDGET`].
    Holding {
        pos: Pos,
        held: Vec<Event>,
        started: Instant,
        resumed: bool,
    },
    /// Header recognised: owning the reply body until it ends. No timer.
    Committed {
        slot: ProbeSlot,
        spec: String,
        len: usize,
    },
    /// Committed body followed by an `Esc` that may be the ST's `ESC`.
    StPending {
        slot: ProbeSlot,
        spec: String,
        len: usize,
        esc: Event,
    },
}

/// Pure, time-parameterised filter separating probe replies from user input.
///
/// See the module docs for the contract. Callers feed every input event through
/// [`push`](Self::push), call [`expire`](Self::expire) when [`next_deadline`](Self::next_deadline)
/// passes without input, and act on the emitted [`FilterOutput`]s in order.
#[derive(Debug, Clone)]
pub(crate) struct ProbeReplyFilter {
    armed: bool,
    answered: [bool; 2],
    state: State,
}

impl ProbeReplyFilter {
    /// A filter expecting replies to both probes.
    pub(crate) fn armed() -> Self {
        Self {
            armed: true,
            answered: [false; 2],
            state: State::Idle { resume: None },
        }
    }

    /// A pure pass-through (no probe was sent).
    pub(crate) fn disarmed() -> Self {
        Self {
            armed: false,
            ..Self::armed()
        }
    }

    /// Whether replies are still expected. Becomes false once both slots are answered.
    pub(crate) fn is_armed(&self) -> bool {
        self.armed
    }

    /// When the current prefix hold must be resolved, iff a prefix is held.
    pub(crate) fn next_deadline(&self) -> Option<Instant> {
        match &self.state {
            State::Holding { started, .. } => Some(*started + PREFIX_BUDGET),
            _ => None,
        }
    }

    /// Releases a held prefix whose budget has run out (`now >= deadline`).
    pub(crate) fn expire(&mut self, now: Instant, out: &mut Vec<FilterOutput>) {
        let State::Holding { started, .. } = &self.state else {
            return;
        };
        if now < *started + PREFIX_BUDGET {
            return;
        }
        let State::Holding {
            pos, held, resumed, ..
        } = std::mem::replace(&mut self.state, State::Idle { resume: None })
        else {
            unreachable!();
        };
        out.extend(held.into_iter().map(FilterOutput::Deliver));
        // Resume is one-shot: a resumed candidate that runs out again does not chain.
        self.state = State::Idle {
            resume: (!resumed).then_some(pos),
        };
    }

    /// Feeds one input event read at `now`.
    pub(crate) fn push(&mut self, ev: Event, now: Instant, out: &mut Vec<FilterOutput>) {
        // The absolute budget is enforced before handling every event, so neither Passive
        // floods nor header chars can extend a hold.
        self.expire(now, out);
        if !self.armed {
            out.push(FilterOutput::Deliver(ev));
            return;
        }
        let tok = classify(&ev);
        if tok == Token::Passive {
            out.push(FilterOutput::Deliver(ev));
            return;
        }
        self.step(tok, ev, now, out);
    }

    fn commit(&mut self, slot: ProbeSlot) {
        self.state = State::Committed {
            slot,
            spec: String::new(),
            len: 0,
        };
    }

    fn finish(&mut self, slot: ProbeSlot, spec: &str, out: &mut Vec<FilterOutput>) {
        out.push(FilterOutput::Reply(slot, parse_xparse_color(spec)));
        self.answered[slot.index()] = true;
        self.state = State::Idle { resume: None };
        if self.answered.iter().all(|a| *a) {
            self.armed = false;
        }
    }

    fn step(&mut self, tok: Token, ev: Event, now: Instant, out: &mut Vec<FilterOutput>) {
        match std::mem::replace(&mut self.state, State::Idle { resume: None }) {
            State::Idle { resume } => {
                if let Some(pos) = resume {
                    match advance(&pos, tok) {
                        Advance::Pos(pos) => {
                            self.state = State::Holding {
                                pos,
                                held: vec![ev],
                                started: now,
                                resumed: true,
                            };
                            return;
                        }
                        Advance::Header(slot) => {
                            self.commit(slot);
                            return;
                        }
                        Advance::Mismatch => {}
                    }
                }
                let pos = match tok {
                    Token::StartAlt => Pos::Prefix(String::new()),
                    Token::Esc => Pos::EscStart,
                    _ => {
                        out.push(FilterOutput::Deliver(ev));
                        return;
                    }
                };
                self.state = State::Holding {
                    pos,
                    held: vec![ev],
                    started: now,
                    resumed: false,
                };
            }
            State::Holding {
                pos,
                mut held,
                started,
                resumed,
            } => match advance(&pos, tok) {
                Advance::Pos(pos) => {
                    held.push(ev);
                    self.state = State::Holding {
                        pos,
                        held,
                        started,
                        resumed,
                    };
                }
                Advance::Header(slot) => self.commit(slot),
                Advance::Mismatch => {
                    out.extend(held.into_iter().map(FilterOutput::Deliver));
                    self.step(tok, ev, now, out);
                }
            },
            State::Committed {
                slot,
                mut spec,
                len,
            } => match tok {
                Token::BodyChar(c) if len < MAX_BODY_CHARS => {
                    spec.push(c);
                    self.state = State::Committed {
                        slot,
                        spec,
                        len: len + 1,
                    };
                }
                // L-new bound: the 49th printable ends ownership and is delivered.
                Token::BodyChar(_) => self.step(tok, ev, now, out),
                Token::Bel | Token::StAlt => self.finish(slot, &spec, out),
                Token::Esc => {
                    self.state = State::StPending {
                        slot,
                        spec,
                        len,
                        esc: ev,
                    };
                }
                // Truncated reply followed by a new introducer: start a new candidate.
                Token::StartAlt => self.step(tok, ev, now, out),
                // A non-printable can't be a reply byte, so it doesn't end ownership.
                Token::Other | Token::Passive => {
                    out.push(FilterOutput::Deliver(ev));
                    self.state = State::Committed { slot, spec, len };
                }
            },
            State::StPending {
                slot,
                spec,
                len,
                esc,
            } => match tok {
                Token::BodyChar('\\') => self.finish(slot, &spec, out),
                // Truncated reply followed by `ESC ]`: a new candidate.
                Token::BodyChar(']') => {
                    self.state = State::Holding {
                        pos: Pos::Prefix(String::new()),
                        held: vec![esc, ev],
                        started: now,
                        resumed: false,
                    };
                }
                Token::Other | Token::Passive => {
                    out.push(FilterOutput::Deliver(ev));
                    self.state = State::StPending {
                        slot,
                        spec,
                        len,
                        esc,
                    };
                }
                // A conforming ST's ESC is always followed by `\`, so this Esc was the user's.
                _ => {
                    out.push(FilterOutput::Deliver(esc));
                    self.state = State::Committed { slot, spec, len };
                    self.step(tok, ev, now, out);
                }
            },
        }
    }
}

/// Test-only model of crossterm 0.28's unix input decoder, for the byte sequences the
/// probe tests use. Parser state is kept across reads; within a read, crossterm treats a
/// byte as having more input after it iff it is not the read's last byte or the read
/// filled the 1024-byte buffer.
#[cfg(test)]
pub(crate) mod test_support {
    use ratatui::crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};

    pub(crate) const BG_BEL: &[u8] = b"\x1b]11;rgb:1010/1010/1010\x07";
    pub(crate) const BG_ST: &[u8] = b"\x1b]11;rgb:1010/1010/1010\x1b\\";
    pub(crate) const CY_BEL: &[u8] = b"\x1b]4;6;rgb:1e1e/6464/c8c8\x07";
    pub(crate) const CY_ST: &[u8] = b"\x1b]4;6;rgb:1e1e/6464/c8c8\x1b\\";
    pub(crate) const CYAN: (u8, u8, u8) = (30, 100, 200);
    pub(crate) const BG: (u8, u8, u8) = (16, 16, 16);

    enum Parsed {
        Wait,
        Event(Event),
        Nothing,
        Error,
    }

    fn parse(buf: &[u8], more: bool) -> Parsed {
        match buf[0] {
            0x1b => {
                if buf.len() == 1 {
                    return if more {
                        Parsed::Wait
                    } else {
                        Parsed::Event(Event::Key(KeyCode::Esc.into()))
                    };
                }
                match buf[1] {
                    b'[' => parse_csi(buf),
                    0x1b => Parsed::Event(Event::Key(KeyCode::Esc.into())),
                    _ => match parse(&buf[1..], more) {
                        Parsed::Event(Event::Key(mut k)) => {
                            k.modifiers |= KeyModifiers::ALT;
                            Parsed::Event(Event::Key(k))
                        }
                        other => other,
                    },
                }
            }
            b'\r' => Parsed::Event(Event::Key(KeyCode::Enter.into())),
            b'\t' => Parsed::Event(Event::Key(KeyCode::Tab.into())),
            0x7f => Parsed::Event(Event::Key(KeyCode::Backspace.into())),
            c @ 0x01..=0x1a => Parsed::Event(Event::Key(KeyEvent::new(
                KeyCode::Char((c - 0x1 + b'a') as char),
                KeyModifiers::CONTROL,
            ))),
            c @ 0x20..=0x7e => {
                let c = c as char;
                let mods = if c.is_uppercase() {
                    KeyModifiers::SHIFT
                } else {
                    KeyModifiers::NONE
                };
                Parsed::Event(Event::Key(KeyEvent::new(KeyCode::Char(c), mods)))
            }
            _ => Parsed::Error,
        }
    }

    fn parse_csi(buf: &[u8]) -> Parsed {
        if buf.len() == 2 {
            return Parsed::Wait;
        }
        match buf[2] {
            b'?' => match buf[buf.len() - 1] {
                // Primary device attributes: an internal event, never surfaced by read().
                b'c' => Parsed::Nothing,
                _ => Parsed::Wait,
            },
            b'A' => Parsed::Event(Event::Key(KeyCode::Up.into())),
            b'B' => Parsed::Event(Event::Key(KeyCode::Down.into())),
            b'C' => Parsed::Event(Event::Key(KeyCode::Right.into())),
            b'D' => Parsed::Event(Event::Key(KeyCode::Left.into())),
            _ => Parsed::Error,
        }
    }

    /// Stateful decoder: feed reads one at a time.
    #[derive(Default)]
    pub(crate) struct Decoder {
        buf: Vec<u8>,
    }

    impl Decoder {
        pub(crate) fn read(&mut self, chunk: &[u8]) -> Vec<Event> {
            let mut out = Vec::new();
            for (idx, byte) in chunk.iter().enumerate() {
                let more = idx + 1 < chunk.len() || chunk.len() == 1024;
                self.buf.push(*byte);
                match parse(&self.buf, more) {
                    Parsed::Wait => {}
                    Parsed::Event(ev) => {
                        out.push(ev);
                        self.buf.clear();
                    }
                    Parsed::Nothing | Parsed::Error => self.buf.clear(),
                }
            }
            out
        }
    }

    /// Decodes a sequence of reads the way crossterm 0.28 would.
    pub(crate) fn decode_like_crossterm_0_28(reads: &[&[u8]]) -> Vec<Event> {
        let mut d = Decoder::default();
        reads.iter().flat_map(|r| d.read(r)).collect()
    }

    pub(crate) fn key(c: char) -> Event {
        decode_like_crossterm_0_28(&[c.to_string().as_bytes()])
            .pop()
            .expect("printable")
    }

    pub(crate) fn mods(code: KeyCode, m: KeyModifiers) -> Event {
        Event::Key(KeyEvent::new(code, m))
    }

    pub(crate) fn esc() -> Event {
        Event::Key(KeyCode::Esc.into())
    }

    pub(crate) fn alt(c: char) -> Event {
        mods(KeyCode::Char(c), KeyModifiers::ALT)
    }

    pub(crate) fn ctrl(c: char) -> Event {
        mods(KeyCode::Char(c), KeyModifiers::CONTROL)
    }

    pub(crate) fn enter() -> Event {
        Event::Key(KeyCode::Enter.into())
    }

    pub(crate) fn keys(s: &str) -> Vec<Event> {
        s.chars().map(key).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::*;
    use super::*;
    use ratatui::crossterm::event::{KeyEvent, KeyEventState, MouseEvent, MouseEventKind};

    use FilterOutput::{Deliver, Reply};

    struct Rig {
        f: ProbeReplyFilter,
        t0: Instant,
    }

    impl Rig {
        fn armed() -> Self {
            Self {
                f: ProbeReplyFilter::armed(),
                t0: Instant::now(),
            }
        }

        fn at(&self, ms: u64) -> Instant {
            self.t0 + Duration::from_millis(ms)
        }

        fn push_all(&mut self, evs: Vec<Event>, ms: u64) -> Vec<FilterOutput> {
            let now = self.at(ms);
            let mut out = Vec::new();
            for ev in evs {
                self.f.push(ev, now, &mut out);
            }
            out
        }

        fn bytes(&mut self, d: &mut Decoder, chunk: &[u8], ms: u64) -> Vec<FilterOutput> {
            let evs = d.read(chunk);
            self.push_all(evs, ms)
        }

        fn expire(&mut self, ms: u64) -> Vec<FilterOutput> {
            let mut out = Vec::new();
            self.f.expire(self.at(ms), &mut out);
            out
        }
    }

    fn delivered(out: &[FilterOutput]) -> Vec<Event> {
        out.iter()
            .filter_map(|o| match o {
                Deliver(ev) => Some(ev.clone()),
                Reply(..) => None,
            })
            .collect()
    }

    fn mouse() -> Event {
        Event::Mouse(MouseEvent {
            kind: MouseEventKind::Moved,
            column: 1,
            row: 1,
            modifiers: KeyModifiers::NONE,
        })
    }

    fn release(c: char) -> Event {
        Event::Key(KeyEvent {
            code: KeyCode::Char(c),
            modifiers: KeyModifiers::NONE,
            kind: KeyEventKind::Release,
            state: KeyEventState::NONE,
        })
    }

    // --- decoder model self-tests -------------------------------------------------------

    #[test]
    fn decoder_model_matches_crossterm_0_28_forms() {
        let joined = decode_like_crossterm_0_28(&[CY_BEL]);
        assert_eq!(joined[0], alt(']'));
        assert_eq!(&joined[1..5], &keys("4;6;")[..]);
        assert_eq!(*joined.last().unwrap(), ctrl('g'));
        assert_eq!(joined.len(), 1 + 4 + "rgb:1e1e/6464/c8c8".len() + 1);

        // A read ending in ESC decodes as a lone Esc, then a plain `]`.
        let split = decode_like_crossterm_0_28(&[b"\x1b", &CY_BEL[1..]]);
        assert_eq!(split[0], esc());
        assert_eq!(split[1], key(']'));

        // ST joined → Alt+\ ; split → Esc, `\`.
        let st = decode_like_crossterm_0_28(&[CY_ST]);
        assert_eq!(*st.last().unwrap(), alt('\\'));
        let st_split = decode_like_crossterm_0_28(&[&CY_ST[..CY_ST.len() - 1], b"\\"]);
        assert_eq!(&st_split[st_split.len() - 2..], &[esc(), key('\\')]);

        // ESC ESC → one Esc; uppercase → SHIFT; CR → Enter; DA1 → nothing.
        assert_eq!(decode_like_crossterm_0_28(&[b"\x1b\x1b"]), vec![esc()]);
        assert_eq!(
            decode_like_crossterm_0_28(&[b"A"]),
            vec![mods(KeyCode::Char('A'), KeyModifiers::SHIFT)]
        );
        assert_eq!(decode_like_crossterm_0_28(&[b"\r"]), vec![enter()]);
        assert_eq!(decode_like_crossterm_0_28(&[b"\x1b[?62;22c"]), vec![]);
        assert_eq!(
            decode_like_crossterm_0_28(&[b"\x1b[?62;", b"22c", b"x"]),
            vec![key('x')]
        );

        // A full 1024-byte read ending in ESC keeps waiting: the next read's `]` pairs to Alt+].
        let mut big = vec![b'x'; 1023];
        big.push(0x1b);
        let evs = decode_like_crossterm_0_28(&[&big, b"]"]);
        assert_eq!(evs.len(), 1024);
        assert_eq!(*evs.last().unwrap(), alt(']'));
        // …whereas a 1023-byte read ending in ESC yields Esc.
        let evs = decode_like_crossterm_0_28(&[&big[1..], b"]"]);
        assert_eq!(&evs[evs.len() - 2..], &[esc(), key(']')]);
    }

    // --- F1 basic replies -------------------------------------------------------------

    /// All four reply/terminator forms, joined and with every ESC split into its own read.
    fn decodings(bytes: &[u8]) -> Vec<Vec<Vec<u8>>> {
        let joined = vec![bytes.to_vec()];
        let mut split = Vec::new();
        let mut cur = Vec::new();
        for &b in bytes {
            if b == 0x1b {
                if !cur.is_empty() {
                    split.push(std::mem::take(&mut cur));
                }
                split.push(vec![0x1b]);
            } else {
                cur.push(b);
            }
        }
        if !cur.is_empty() {
            split.push(cur);
        }
        vec![joined, split]
    }

    #[test]
    fn f1_basic_replies_both_slots_both_terminators_both_decodings() {
        for (first, second) in [
            (CY_BEL, BG_BEL),
            (BG_BEL, CY_BEL),
            (CY_ST, BG_ST),
            (BG_ST, CY_BEL),
            (CY_BEL, BG_ST),
        ] {
            let both = [first, second].concat();
            for reads in decodings(&both) {
                let mut r = Rig::armed();
                let mut d = Decoder::default();
                let mut out = Vec::new();
                for read in &reads {
                    out.extend(r.bytes(&mut d, read, 0));
                }
                let mut replies: Vec<_> = out.clone();
                replies.sort_by_key(|o| format!("{o:?}"));
                assert_eq!(
                    replies,
                    vec![
                        Reply(ProbeSlot::Background, Some(BG)),
                        Reply(ProbeSlot::Cyan, Some(CYAN))
                    ],
                    "{reads:?}"
                );
                assert!(!r.f.is_armed(), "disarmed after both slots answered");
                assert_eq!(r.f.next_deadline(), None);
            }
        }
    }

    #[test]
    fn f1_duplicate_reply_before_disarm_is_consumed_and_disarm_follows_both() {
        let mut r = Rig::armed();
        let mut d = Decoder::default();
        let out = r.bytes(&mut d, &[BG_BEL, BG_ST, CY_BEL].concat(), 0);
        assert_eq!(
            out,
            vec![
                Reply(ProbeSlot::Background, Some(BG)),
                Reply(ProbeSlot::Background, Some(BG)),
                Reply(ProbeSlot::Cyan, Some(CYAN)),
            ]
        );
        assert!(!r.f.is_armed());
        // Disarmed: an Esc is delivered at once with no hold.
        assert_eq!(r.push_all(vec![esc()], 1), vec![Deliver(esc())]);
        assert_eq!(r.f.next_deadline(), None);
    }

    // --- F2 #956(a) guaranteed case ---------------------------------------------------

    #[test]
    fn f2_committed_body_survives_any_gap_and_split_st() {
        let mut r = Rig::armed();
        let mut d = Decoder::default();
        let mut out = r.bytes(&mut d, b"\x1b]4;6;rgb:1e", 0);
        out.extend(r.expire(900));
        out.extend(r.bytes(&mut d, b"1e/64", 900));
        out.extend(r.expire(2_400));
        out.extend(r.bytes(&mut d, b"64/c8", 2_400));
        out.extend(r.expire(602_400));
        out.extend(r.bytes(&mut d, b"c8\x1b", 602_400));
        assert_eq!(r.f.next_deadline(), None, "no timer while committed");
        out.extend(r.expire(605_400));
        out.extend(r.bytes(&mut d, b"\\", 605_400));
        assert_eq!(out, vec![Reply(ProbeSlot::Cyan, Some(CYAN))]);
    }

    #[test]
    fn f2_exact_976_second_gap_timeline() {
        let mut r = Rig::armed();
        let mut d = Decoder::default();
        let mut out = r.bytes(&mut d, b"\x1b]4;6;rgb:1e1e/", 0);
        out.extend(r.expire(1_000));
        out.extend(r.bytes(&mut d, b"64", 1_500));
        out.extend(r.expire(1_550));
        out.extend(r.bytes(&mut d, b"64/c8c8\x07", 1_700));
        assert_eq!(out, vec![Reply(ProbeSlot::Cyan, Some(CYAN))]);
    }

    // --- F3 #956(b) pinned residual ----------------------------------------------------

    #[test]
    fn f3_esc_gap_releases_then_resume_consumes_remainder() {
        let mut r = Rig::armed();
        let mut d = Decoder::default();
        assert_eq!(r.bytes(&mut d, b"\x1b", 0), vec![]);
        assert_eq!(r.expire(49), vec![]);
        assert_eq!(r.expire(50), vec![Deliver(esc())]);
        assert_eq!(
            r.bytes(&mut d, &CY_BEL[1..], 120),
            vec![Reply(ProbeSlot::Cyan, Some(CYAN))]
        );
    }

    #[test]
    fn f3_mid_header_gap_joined_and_split() {
        // Joined: `Alt+] 4 ;` | gap | `6;…BEL`.
        let mut r = Rig::armed();
        let mut d = Decoder::default();
        assert_eq!(r.bytes(&mut d, b"\x1b]4;", 0), vec![]);
        assert_eq!(
            r.expire(50),
            vec![Deliver(alt(']')), Deliver(key('4')), Deliver(key(';'))]
        );
        assert_eq!(
            r.bytes(&mut d, b"6;rgb:1e1e/6464/c8c8\x07", 200),
            vec![Reply(ProbeSlot::Cyan, Some(CYAN))]
        );

        // Split: `Esc ] 4 ;`.
        let mut r = Rig::armed();
        let mut d = Decoder::default();
        let mut out = r.bytes(&mut d, b"\x1b", 0);
        out.extend(r.bytes(&mut d, b"]4;", 0));
        assert_eq!(out, vec![]);
        assert_eq!(
            r.expire(50),
            vec![
                Deliver(esc()),
                Deliver(key(']')),
                Deliver(key('4')),
                Deliver(key(';'))
            ]
        );
        assert_eq!(
            r.bytes(&mut d, b"6;rgb:1e1e/6464/c8c8\x07", 200),
            vec![Reply(ProbeSlot::Cyan, Some(CYAN))]
        );
    }

    #[test]
    fn f3_no_chaining_of_resumes() {
        let mut r = Rig::armed();
        let mut d = Decoder::default();
        r.bytes(&mut d, b"\x1b", 0);
        assert_eq!(r.expire(50), vec![Deliver(esc())]);
        assert_eq!(r.bytes(&mut d, b"]", 100), vec![]);
        assert_eq!(r.expire(150), vec![Deliver(key(']'))]);
        let out = r.bytes(&mut d, b"4;6;rgb:1e\x07", 300);
        assert!(out.iter().all(|o| matches!(o, Deliver(_))), "{out:?}");
        assert_eq!(
            delivered(&out),
            decode_like_crossterm_0_28(&[b"4;6;rgb:1e\x07"])
        );
    }

    #[test]
    fn n1_boundary_adjacent_gaps_under_budget_do_not_complete_header() {
        // Every gap is 40ms but the header spans 160ms > the absolute 50ms first-hold
        // budget (+ one-shot resume): it must not complete and every byte is released.
        let mut r = Rig::armed();
        let mut out = r.push_all(vec![alt(']')], 0);
        out.extend(r.push_all(vec![key('4')], 40));
        out.extend(r.push_all(vec![key(';')], 80));
        out.extend(r.push_all(vec![key('6')], 120));
        out.extend(r.push_all(vec![key(';')], 160));
        out.extend(r.push_all(keys("rgb:1e"), 200));
        out.extend(r.expire(10_000));
        assert!(out.iter().all(|o| matches!(o, Deliver(_))), "{out:?}");
        let mut want = vec![alt(']')];
        want.extend(keys("4;6;rgb:1e"));
        assert_eq!(delivered(&out), want);
        assert_eq!(r.f.next_deadline(), None);
    }

    // --- F4 B2 absolute budget ---------------------------------------------------------

    #[test]
    fn f4_passive_events_never_extend_the_hold() {
        let mut r = Rig::armed();
        assert_eq!(r.push_all(vec![esc()], 0), vec![]);
        assert_eq!(
            r.push_all(vec![Event::Resize(80, 24)], 49),
            vec![Deliver(Event::Resize(80, 24))]
        );
        assert_eq!(
            r.push_all(vec![Event::Resize(81, 24)], 50),
            vec![Deliver(esc()), Deliver(Event::Resize(81, 24))]
        );
    }

    #[test]
    fn f4_header_chars_never_extend_the_hold() {
        let mut r = Rig::armed();
        let mut out = r.push_all(vec![alt(']')], 0);
        out.extend(r.push_all(vec![key('1')], 30));
        assert_eq!(out, vec![]);
        assert_eq!(r.f.next_deadline(), Some(r.at(50)));
        // The push at 60 releases `Alt+]`, `1` first; `1` then resumes (one-shot).
        assert_eq!(
            r.push_all(vec![key('1')], 60),
            vec![Deliver(alt(']')), Deliver(key('1'))]
        );
        assert_eq!(r.f.next_deadline(), Some(r.at(110)));
    }

    #[test]
    fn f4_holding_never_outlives_its_budget() {
        let mut r = Rig::armed();
        let script: Vec<(u64, Event)> = vec![
            (0, esc()),
            (10, key(']')),
            (20, key('1')),
            (55, key('1')),
            (70, Event::FocusGained),
            (130, key(';')),
            (140, alt(']')),
            (150, key('4')),
            (189, key(';')),
            (195, key('6')),
        ];
        for (ms, ev) in script {
            r.push_all(vec![ev], ms);
            if let Some(dl) = r.f.next_deadline() {
                assert!(dl > r.at(ms), "hold outlived budget at {ms}");
                assert!(dl <= r.at(ms) + PREFIX_BUDGET);
            }
            for probe in [ms + 1, ms + 25, ms + 50] {
                let mut scratch = r.f.clone();
                scratch.expire(r.at(probe), &mut Vec::new());
                if let Some(dl) = scratch.next_deadline() {
                    assert!(dl > r.at(probe), "hold outlived budget at {probe}");
                }
            }
        }
    }

    // --- F5 ownership after recognition -----------------------------------------------

    #[test]
    fn f5_truncated_body_owns_printables_but_not_non_printables() {
        let mut r = Rig::armed();
        let mut d = Decoder::default();
        assert_eq!(r.bytes(&mut d, b"\x1b]4;6;rgb:1e1e/64", 0), vec![]);
        assert_eq!(
            r.push_all(vec![key('c'), key('d'), enter()], 1_500),
            vec![Deliver(enter())]
        );
        assert_eq!(r.push_all(vec![key('x')], 3_000), vec![]);
        assert_eq!(r.push_all(vec![ctrl('c')], 3_001), vec![Deliver(ctrl('c'))]);
        assert_eq!(r.push_all(vec![mouse()], 3_002), vec![Deliver(mouse())]);
        assert_eq!(r.f.next_deadline(), None);
    }

    #[test]
    fn f5_user_esc_inside_body_is_delivered_at_next_printable() {
        let mut r = Rig::armed();
        let mut d = Decoder::default();
        r.bytes(&mut d, b"\x1b]4;6;rgb:1e", 0);
        assert_eq!(r.push_all(vec![esc()], 100), vec![]);
        assert_eq!(r.push_all(vec![enter()], 200), vec![Deliver(enter())]);
        // `x` proves the Esc was not ST; the Esc is delivered and `x` stays owned.
        assert_eq!(r.push_all(vec![key('x')], 300), vec![Deliver(esc())]);
        assert_eq!(r.push_all(vec![key('y')], 400), vec![]);
    }

    #[test]
    fn f5_49th_body_char_is_delivered() {
        let mut r = Rig::armed();
        let mut d = Decoder::default();
        r.bytes(&mut d, b"\x1b]11;", 0);
        let body: String = std::iter::repeat_n('a', MAX_BODY_CHARS).collect();
        assert_eq!(r.push_all(keys(&body), 10), vec![]);
        assert_eq!(
            r.push_all(keys("bc"), 20),
            vec![Deliver(key('b')), Deliver(key('c'))]
        );
        // Ownership ended: a later BEL is just Ctrl+g.
        assert_eq!(r.push_all(vec![ctrl('g')], 30), vec![Deliver(ctrl('g'))]);
        assert!(r.f.is_armed());
    }

    #[test]
    fn f5_committed_then_new_introducer_joined_and_split() {
        // Joined: Committed + Alt+].
        let mut r = Rig::armed();
        let mut d = Decoder::default();
        let mut out = r.bytes(&mut d, b"\x1b]4;6;rgb:1e1e/64", 0);
        out.extend(r.bytes(&mut d, BG_BEL, 1_000));
        assert_eq!(out, vec![Reply(ProbeSlot::Background, Some(BG))]);
        assert!(r.f.is_armed(), "Cyan still outstanding");

        // Split: Committed + Esc | `]…` (StPending + `]`).
        let mut r = Rig::armed();
        let mut d = Decoder::default();
        let mut out = r.bytes(&mut d, b"\x1b]4;6;rgb:1e1e/64", 0);
        out.extend(r.bytes(&mut d, b"\x1b", 1_000));
        out.extend(r.bytes(&mut d, &BG_BEL[1..], 1_000));
        assert_eq!(out, vec![Reply(ProbeSlot::Background, Some(BG))]);
        assert!(r.f.is_armed());
        // The outstanding Cyan reply is still recognised afterwards.
        assert_eq!(
            r.bytes(&mut d, CY_BEL, 2_000),
            vec![Reply(ProbeSlot::Cyan, Some(CYAN))]
        );
        assert!(!r.f.is_armed());
    }

    #[test]
    fn f5_committed_esc_then_printable_delivers_esc_and_owns_printable() {
        let mut r = Rig::armed();
        let mut d = Decoder::default();
        r.bytes(&mut d, b"\x1b]4;6;rgb:1e", 0);
        assert_eq!(r.push_all(vec![esc(), key('x')], 10), vec![Deliver(esc())]);
        // Still committed: the reply completes and the user's `x` spoiled the spec.
        assert_eq!(
            r.bytes(&mut d, b"1e/6464/c8c8\x07", 20),
            vec![Reply(ProbeSlot::Cyan, None)]
        );
    }

    // --- F6 prefix-phase user input ----------------------------------------------------

    #[test]
    fn f6_prefix_phase_user_input_is_released_in_order() {
        let mut r = Rig::armed();
        assert_eq!(
            r.push_all(vec![alt(']'), key('x')], 0),
            vec![Deliver(alt(']')), Deliver(key('x'))]
        );
        assert_eq!(
            r.push_all(vec![alt(']'), key('1'), key('x')], 100),
            vec![Deliver(alt(']')), Deliver(key('1')), Deliver(key('x'))]
        );
        // Esc Esc: the first is released at once, the second starts a new hold.
        assert_eq!(r.push_all(vec![esc(), esc()], 200), vec![Deliver(esc())]);
        assert_eq!(r.expire(250), vec![Deliver(esc())]);

        for other in [ctrl('c'), enter(), mouse(), Event::Paste("p".into())] {
            let mut r = Rig::armed();
            assert_eq!(
                r.push_all(vec![esc(), key(']'), other.clone()], 0),
                vec![Deliver(esc()), Deliver(key(']')), Deliver(other)]
            );
            assert_eq!(r.f.next_deadline(), None);
        }

        // Passive mid-hold: delivered, hold kept.
        let mut r = Rig::armed();
        assert_eq!(
            r.push_all(vec![alt(']'), Event::Resize(1, 1), release('x')], 0),
            vec![Deliver(Event::Resize(1, 1)), Deliver(release('x'))]
        );
        assert_eq!(r.f.next_deadline(), Some(r.at(50)));
        assert_eq!(
            r.push_all(keys("11;"), 10),
            vec![],
            "header still completes after passive events"
        );
    }

    // --- F7 #950(2) --------------------------------------------------------------------

    fn mixed_stream(n: usize) -> Vec<Event> {
        let pool = [
            esc(),
            alt(']'),
            key(']'),
            key('1'),
            key(';'),
            ctrl('g'),
            alt('\\'),
            enter(),
            mouse(),
            Event::Resize(2, 2),
            key('q'),
        ];
        (0..n)
            .map(|i| pool[(i * 7 + i / 3) % pool.len()].clone())
            .collect()
    }

    #[test]
    fn f7_disarmed_is_pure_passthrough() {
        let stream = mixed_stream(200);
        let mut f = ProbeReplyFilter::disarmed();
        let mut out = Vec::new();
        let t0 = Instant::now();
        for ev in stream.clone() {
            f.push(ev, t0, &mut out);
            assert_eq!(f.next_deadline(), None);
        }
        assert_eq!(out, stream.iter().cloned().map(Deliver).collect::<Vec<_>>());

        // Also after both replies have been answered.
        let mut r = Rig::armed();
        let mut d = Decoder::default();
        r.bytes(&mut d, &[BG_BEL, CY_BEL].concat(), 0);
        let mut out = Vec::new();
        for ev in stream.clone() {
            r.f.push(ev, r.t0, &mut out);
            assert_eq!(r.f.next_deadline(), None);
        }
        assert_eq!(out, stream.into_iter().map(Deliver).collect::<Vec<_>>());
    }

    #[test]
    fn f7_armed_never_answered_esc_waits_exactly_the_budget() {
        for base in [0u64, 600_000] {
            let mut r = Rig::armed();
            assert_eq!(r.push_all(vec![esc()], base), vec![]);
            assert_eq!(r.expire(base + 49), vec![]);
            assert_eq!(r.expire(base + 50), vec![Deliver(esc())]);
            assert_eq!(r.f.next_deadline(), None);
        }
        // Inclusive boundary at nanosecond resolution.
        let mut r = Rig::armed();
        r.push_all(vec![esc()], 0);
        let dl = r.f.next_deadline().unwrap();
        let mut out = Vec::new();
        r.f.expire(dl - Duration::from_nanos(1), &mut out);
        assert_eq!(out, vec![]);
        r.f.expire(dl, &mut out);
        assert_eq!(out, vec![Deliver(esc())]);
    }

    // --- F8 ------------------------------------------------------------------------------

    #[test]
    fn f8_late_reply_da1_and_malformed_spec() {
        let mut r = Rig::armed();
        let mut d = Decoder::default();
        assert_eq!(r.bytes(&mut d, b"\x1b[?62;22c", 0), vec![]);
        assert_eq!(r.f.next_deadline(), None);
        assert_eq!(
            r.bytes(&mut d, BG_ST, 600_000),
            vec![Reply(ProbeSlot::Background, Some(BG))]
        );
        assert_eq!(
            r.bytes(&mut d, b"\x1b]4;6;rgb:zz\x07", 600_001),
            vec![Reply(ProbeSlot::Cyan, None)]
        );
        assert!(!r.f.is_armed());
    }

    // --- T-57: paste / Ctrl+V routing per filter state ----------------------------------

    fn paste_like_events() -> Vec<Event> {
        vec![
            Event::Paste(String::new()),
            Event::Paste("/tmp/x.png".to_string()),
            ctrl('v'),
        ]
    }

    fn concat(parts: Vec<Vec<Event>>) -> Vec<Event> {
        parts.into_iter().flatten().collect()
    }

    #[test]
    fn paste_and_ctrl_v_route_per_filter_state() {
        for ev in paste_like_events() {
            // Holding: the held prefix is released in order, then the event; back to Idle.
            for held in [vec![esc()], vec![alt(']'), key('1')]] {
                let mut r = Rig::armed();
                assert!(r.push_all(held.clone(), 0).is_empty());
                assert!(matches!(r.f.state, State::Holding { .. }), "{ev:?}");
                let out = r.push_all(vec![ev.clone()], 10);
                let mut want = held.clone();
                want.push(ev.clone());
                assert_eq!(out, want.into_iter().map(Deliver).collect::<Vec<_>>());
                assert!(matches!(r.f.state, State::Idle { .. }), "{ev:?}");
                assert_eq!(r.f.next_deadline(), None);
                // The filter is still armed and recognises a full reply afterwards.
                let out = r.push_all(decode_like_crossterm_0_28(&[CY_BEL]), 20);
                assert_eq!(out, vec![Reply(ProbeSlot::Cyan, Some(CYAN))], "{ev:?}");
            }

            // Committed: delivered at once; ownership of the body continues.
            let mut r = Rig::armed();
            let head = concat(vec![vec![alt(']')], keys("4;6;rgb:1e1e/")]);
            assert!(r.push_all(head, 0).is_empty());
            assert!(matches!(r.f.state, State::Committed { .. }));
            assert_eq!(r.push_all(vec![ev.clone()], 10), vec![Deliver(ev.clone())]);
            assert!(matches!(r.f.state, State::Committed { len: 9, .. }));
            let out = r.push_all(concat(vec![keys("6464/c8c8"), vec![ctrl('g')]]), 20);
            assert_eq!(out, vec![Reply(ProbeSlot::Cyan, Some(CYAN))], "{ev:?}");

            // StPending: delivered at once; the held Esc stays held and becomes the ST.
            let mut r = Rig::armed();
            let body = concat(vec![
                vec![alt(']')],
                keys("4;6;rgb:1e1e/6464/c8c8"),
                vec![esc()],
            ]);
            assert!(r.push_all(body, 0).is_empty());
            assert!(matches!(r.f.state, State::StPending { .. }));
            assert_eq!(r.push_all(vec![ev.clone()], 10), vec![Deliver(ev.clone())]);
            assert!(matches!(r.f.state, State::StPending { .. }));
            let out = r.push_all(vec![key('\\')], 20);
            assert_eq!(out, vec![Reply(ProbeSlot::Cyan, Some(CYAN))], "{ev:?}");
        }
    }
}
