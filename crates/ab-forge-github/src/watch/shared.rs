//! `WatchShared`: session tokens, per-binding incarnations and the
//! publication fence (forge.md §6.2 "Fencing").
//!
//! **Lock order is always `state` → `out`.** `state` is never held across
//! HTTP. A publication re-checks its binding and writes its lines while
//! holding `state`, and `watch.set_tracked` / `watch.stop` / `watch.start`
//! write their responses under the same hold, so every event line either
//! precedes the response (it was valid when written) or is re-checked
//! against the new set.
//!
//! Backpressure: control handling never waits on HTTP, but it **can** wait on
//! stdout IO—a publish holds `state` → `out` across `write_all` + `flush`, so
//! if the host stops draining stdout, control handling blocks behind it. The
//! host drains adapter stdout continuously on a dedicated reader, so this is
//! a documented limitation, not a deadlock in practice.

use std::collections::BTreeMap;
use std::io;
use std::ops::Range;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use ab_forge_protocol::TrackedBuild;

use crate::server::Output;

pub type SessionId = u64;

/// An immutable session identity. `cancelled` only ever goes false → true,
/// and a new session always gets a new flag, so nothing shared can re-enable
/// an old token.
#[derive(Clone, Debug)]
pub struct SessionToken {
    pub id: SessionId,
    cancelled: Arc<AtomicBool>,
}

impl SessionToken {
    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }

    fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
    }
}

/// The tracked entry a poll started from, including its incarnation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Binding {
    pub build_id: String,
    pub inc: u64,
    pub branch: String,
    pub pr: Option<u64>,
}

impl Binding {
    pub fn of(entry: &TrackedBuild, inc: u64) -> Self {
        Self {
            build_id: entry.build_id.clone(),
            inc,
            branch: entry.branch.clone(),
            pr: entry.pr_number,
        }
    }
}

/// The last-acknowledged entry for one build plus its incarnation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Bound {
    pub entry: TrackedBuild,
    pub inc: u64,
}

/// Authoritative watch state (guarded by `WatchShared::state`).
#[derive(Debug, Default)]
pub struct WatchState {
    current: Option<SessionToken>,
    next_id: SessionId,
    pub tracked: BTreeMap<String, Bound>,
    /// Process-wide and monotonic: never reset or reused, across sessions.
    next_inc: u64,
    /// Bumped on every wake-worthy change (an addition, a new incarnation or
    /// a `None → Some` link), so a notify sent while the poller is inside
    /// HTTP is never lost.
    pub wake_seq: u64,
    pub writer_failed: bool,
}

impl WatchState {
    fn valid(&self, token: &SessionToken) -> bool {
        !token.is_cancelled() && self.current.as_ref().map(|t| t.id) == Some(token.id)
    }

    fn cancel_current(&mut self) {
        if let Some(t) = self.current.take() {
            t.cancel();
        }
    }

    /// Replaces the tracked set, assigning incarnations. An entry keeps its
    /// previous incarnation only when `branch` is unchanged and `pr` is
    /// unchanged or goes `None → Some`; anything else (added, re-added,
    /// branch change, `Some(a) → Some(b)`, `Some → None`, or `fresh`) mints a
    /// new one. Returns whether the poller should wake.
    pub fn assign(&mut self, tracked: Vec<TrackedBuild>, fresh: bool) -> bool {
        let mut next = BTreeMap::new();
        let mut wake = false;
        for entry in tracked {
            let old = if fresh {
                None
            } else {
                self.tracked.get(&entry.build_id)
            };
            let retained = old.filter(|o| {
                o.entry.branch == entry.branch
                    && (o.entry.pr_number == entry.pr_number
                        || (o.entry.pr_number.is_none() && entry.pr_number.is_some()))
            });
            let inc = match retained {
                Some(o) => {
                    if o.entry.pr_number.is_none() && entry.pr_number.is_some() {
                        wake = true;
                    }
                    o.inc
                }
                None => {
                    wake = true;
                    let inc = self.next_inc;
                    self.next_inc += 1;
                    inc
                }
            };
            next.insert(entry.build_id.clone(), Bound { entry, inc });
        }
        self.tracked = next;
        if wake {
            self.wake_seq += 1;
        }
        wake
    }

    /// The admission predicate (forge.md §6.2): the session is current, the
    /// build is tracked under the **same incarnation** and branch, and its PR
    /// is the one the poll started from—or the host just linked the PR this
    /// poll discovered.
    pub fn admits(&self, token: &SessionToken, b: &Binding, polled_pr: Option<u64>) -> bool {
        if !self.valid(token) {
            return false;
        }
        let Some(cur) = self.tracked.get(&b.build_id) else {
            return false;
        };
        cur.inc == b.inc
            && cur.entry.branch == b.branch
            && (cur.entry.pr_number == b.pr || (b.pr.is_none() && cur.entry.pr_number == polled_pr))
    }

    pub fn snapshot(&self) -> Vec<(TrackedBuild, u64)> {
        self.tracked
            .values()
            .map(|b| (b.entry.clone(), b.inc))
            .collect()
    }
}

/// What the poller publishes through (the real [`WatchShared`], or a
/// recording wrapper in tests).
pub trait Publisher: Send + Sync {
    /// F1: checked before every adapter-level request for a build.
    fn admit(&self, token: &SessionToken, binding: &Binding, polled_pr: Option<u64>) -> bool;
    /// F2: re-admits under `state` and writes `lines` under the same hold.
    /// Engine state commits only when this returns true.
    fn publish(
        &self,
        token: &SessionToken,
        binding: &Binding,
        polled_pr: Option<u64>,
        lines: &[Vec<u8>],
    ) -> bool;
    /// Session-scoped lines (diagnostics): checks only the session.
    fn publish_session(&self, token: &SessionToken, lines: &[Vec<u8>]) -> bool;
    /// Whether the session is still current.
    fn active(&self, token: &SessionToken) -> bool;
}

/// A started session.
#[derive(Clone, Debug)]
pub struct StartInfo {
    pub token: SessionToken,
    /// Incarnations minted for the `watch.start` set (baseline candidates).
    pub initial: Range<u64>,
}

pub struct WatchShared {
    state: Mutex<WatchState>,
    wake: Condvar,
    out: Arc<Output>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

impl WatchShared {
    pub fn new(out: Arc<Output>) -> Self {
        Self {
            state: Mutex::new(WatchState::default()),
            wake: Condvar::new(),
            out,
        }
    }

    pub fn out(&self) -> &Arc<Output> {
        &self.out
    }

    /// Runs `f` under the `state` lock (tests and diagnostics).
    pub fn with_state<T>(&self, f: impl FnOnce(&WatchState) -> T) -> T {
        f(&lock(&self.state))
    }

    /// F4 `watch.start`: cancels any current session, mints a new token,
    /// assigns fresh incarnations to `tracked`, and writes `response` while
    /// still holding `state` (so no event can precede it).
    pub fn start(&self, tracked: Vec<TrackedBuild>, response: &[u8]) -> io::Result<StartInfo> {
        let mut st = lock(&self.state);
        st.cancel_current();
        let token = SessionToken {
            id: st.next_id,
            cancelled: Arc::new(AtomicBool::new(false)),
        };
        st.next_id += 1;
        st.current = Some(token.clone());
        let first = st.next_inc;
        st.assign(tracked, true);
        st.wake_seq += 1;
        let initial = first..st.next_inc;
        self.wake.notify_all();
        if let Err(e) = self.out.write_lines(&[response]) {
            st.writer_failed = true;
            st.cancel_current();
            return Err(e);
        }
        Ok(StartInfo { token, initial })
    }

    /// F3 `watch.set_tracked`: assigns incarnations, wakes the poller when
    /// needed, and writes the ack (built from the stored count) under the
    /// same hold. Accepted with no active session.
    pub fn set_tracked(
        &self,
        tracked: Vec<TrackedBuild>,
        response: impl FnOnce(usize) -> Vec<u8>,
    ) -> io::Result<()> {
        let mut st = lock(&self.state);
        if st.assign(tracked, false) {
            self.wake.notify_all();
        }
        let line = response(st.tracked.len());
        self.out.write_lines(&[&line])
    }

    /// F4 `watch.stop` / `shutdown` / EOF: cancels the session and writes
    /// `response` (if any) under the same hold. No event can follow it.
    pub fn stop(&self, response: Option<&[u8]>) -> io::Result<()> {
        let mut st = lock(&self.state);
        st.cancel_current();
        self.wake.notify_all();
        match response {
            Some(line) => self.out.write_lines(&[line]),
            None => Ok(()),
        }
    }

    /// The tracked set and wake sequence, or `None` once the session ended.
    pub fn snapshot(&self, token: &SessionToken) -> Option<(Vec<(TrackedBuild, u64)>, u64)> {
        let st = lock(&self.state);
        st.valid(token).then(|| (st.snapshot(), st.wake_seq))
    }

    /// Waits between cycles. Returns early (but not before `min`) when the
    /// wake sequence moved past `seen_seq`; returns false once the session
    /// ended. The comparison and the wait share the `state` guard, so a
    /// wake-up can never be lost.
    pub fn wait(&self, token: &SessionToken, seen_seq: u64, min: Duration, max: Duration) -> bool {
        let start = Instant::now();
        let min_deadline = start + min.min(max);
        let max_deadline = start + max;
        let mut st = lock(&self.state);
        loop {
            if !st.valid(token) {
                return false;
            }
            let now = Instant::now();
            let woken = st.wake_seq != seen_seq;
            if now >= max_deadline || (woken && now >= min_deadline) {
                return true;
            }
            let until = if woken { min_deadline } else { max_deadline };
            st = self
                .wake
                .wait_timeout(st, until - now)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
    }

    fn write_or_fail(&self, st: &mut WatchState, lines: &[Vec<u8>]) -> bool {
        if lines.is_empty() {
            return true;
        }
        let refs: Vec<&[u8]> = lines.iter().map(Vec::as_slice).collect();
        match self.out.write_lines(&refs) {
            Ok(()) => true,
            Err(_) => {
                // Sticky writer failure: cancel the session so the poller
                // stops issuing requests.
                st.writer_failed = true;
                st.cancel_current();
                self.wake.notify_all();
                false
            }
        }
    }
}

impl Publisher for WatchShared {
    fn admit(&self, token: &SessionToken, binding: &Binding, polled_pr: Option<u64>) -> bool {
        lock(&self.state).admits(token, binding, polled_pr)
    }

    fn publish(
        &self,
        token: &SessionToken,
        binding: &Binding,
        polled_pr: Option<u64>,
        lines: &[Vec<u8>],
    ) -> bool {
        let mut st = lock(&self.state);
        if !st.admits(token, binding, polled_pr) {
            return false;
        }
        self.write_or_fail(&mut st, lines)
    }

    fn publish_session(&self, token: &SessionToken, lines: &[Vec<u8>]) -> bool {
        let mut st = lock(&self.state);
        if !st.valid(token) {
            return false;
        }
        self.write_or_fail(&mut st, lines)
    }

    fn active(&self, token: &SessionToken) -> bool {
        lock(&self.state).valid(token)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tb(id: &str, branch: &str, pr: Option<u64>) -> TrackedBuild {
        TrackedBuild {
            build_id: id.into(),
            slug: id.into(),
            branch: branch.into(),
            target_branch: "main".into(),
            pr_number: pr,
            pr_url: None,
        }
    }

    fn inc(st: &WatchState, id: &str) -> u64 {
        st.tracked[id].inc
    }

    /// Test 12: the incarnation assignment table.
    #[test]
    fn inc_assignment_table() {
        let mut st = WatchState::default();
        assert!(st.assign(vec![tb("a", "ab/a", None)], true));
        let a0 = inc(&st, "a");

        // Target-only and pr_url-only edits keep the incarnation, no wake.
        let mut edited = tb("a", "ab/a", None);
        edited.target_branch = "dev".into();
        edited.pr_url = Some("u".into());
        edited.slug = "renamed".into();
        let seq = st.wake_seq;
        assert!(!st.assign(vec![edited], false));
        assert_eq!(inc(&st, "a"), a0);
        assert_eq!(st.wake_seq, seq);

        // None → Some keeps it, but wakes.
        assert!(st.assign(vec![tb("a", "ab/a", Some(7))], false));
        assert_eq!(inc(&st, "a"), a0);

        // Some(a) → Some(b) mints.
        st.assign(vec![tb("a", "ab/a", Some(8))], false);
        let a1 = inc(&st, "a");
        assert_ne!(a1, a0);
        // Some → None mints.
        st.assign(vec![tb("a", "ab/a", None)], false);
        let a2 = inc(&st, "a");
        assert!(a2 > a1);
        // Branch change mints.
        st.assign(vec![tb("a", "ab/b", None)], false);
        let a3 = inc(&st, "a");
        assert!(a3 > a2);
        // Remove + re-add mints.
        st.assign(vec![], false);
        assert!(st.tracked.is_empty());
        st.assign(vec![tb("a", "ab/b", None)], false);
        let a4 = inc(&st, "a");
        assert!(a4 > a3);
        // Never reused across stop/start: `fresh` always mints.
        st.assign(vec![tb("a", "ab/b", None)], true);
        assert!(inc(&st, "a") > a4);
    }

    #[test]
    fn admission_predicate() {
        let out = Arc::new(Output::new(Box::new(io::sink())));
        let shared = WatchShared::new(out);
        let info = shared.start(vec![tb("a", "ab/a", None)], b"{}\n").unwrap();
        let t = &info.token;
        let b = shared.with_state(|st| Binding::of(&st.tracked["a"].entry, st.tracked["a"].inc));
        assert!(shared.admit(t, &b, None));
        assert!(shared.admit(t, &b, Some(7)), "nothing linked yet");
        // The host links the PR we discovered: admitted.
        shared
            .set_tracked(vec![tb("a", "ab/a", Some(7))], |_| b"{}\n".to_vec())
            .unwrap();
        assert!(shared.admit(t, &b, Some(7)));
        // ...but not for a poll that discovered nothing or another PR.
        assert!(!shared.admit(t, &b, None));
        assert!(!shared.admit(t, &b, Some(8)));
        // A wrong incarnation never admits.
        let mut stale = b.clone();
        stale.inc += 100;
        assert!(!shared.admit(t, &stale, Some(7)));
        // Stop: nothing admits; a later start mints a new token.
        shared.stop(None).unwrap();
        assert!(!shared.admit(t, &b, Some(7)));
        assert!(t.is_cancelled());
        let info2 = shared
            .start(vec![tb("a", "ab/a", Some(7))], b"{}\n")
            .unwrap();
        assert_ne!(info2.token.id, t.id);
        assert!(!shared.active(t));
        assert!(shared.active(&info2.token));
        assert!(info2.initial.start >= info.initial.end);
    }

    #[test]
    fn wait_returns_early_on_wake_but_honours_min() {
        let out = Arc::new(Output::new(Box::new(io::sink())));
        let shared = Arc::new(WatchShared::new(out));
        let info = shared.start(vec![], b"{}\n").unwrap();
        let (_, seq) = shared.snapshot(&info.token).unwrap();
        // A wake that happened before the wait is not lost.
        shared
            .set_tracked(vec![tb("a", "ab/a", None)], |_| b"{}\n".to_vec())
            .unwrap();
        let t0 = Instant::now();
        assert!(shared.wait(
            &info.token,
            seq,
            Duration::from_millis(50),
            Duration::from_secs(30)
        ));
        let took = t0.elapsed();
        assert!(
            took >= Duration::from_millis(50) && took < Duration::from_secs(5),
            "{took:?}"
        );
        // Stop ends a long wait promptly, reporting the session ended.
        let (_, seq2) = shared.snapshot(&info.token).unwrap();
        let s2 = shared.clone();
        let tok = info.token.clone();
        let t1 = Instant::now();
        let h = std::thread::spawn(move || {
            s2.wait(&tok, seq2, Duration::ZERO, Duration::from_secs(30))
        });
        std::thread::sleep(Duration::from_millis(20));
        shared.stop(None).unwrap();
        assert!(!h.join().unwrap());
        assert!(t1.elapsed() < Duration::from_secs(5));
    }
}
