//! The watch engine: one conditional poll of the open listing, diffed against
//! the last committed projection (tickets.md §5.5).
//!
//! [`WatchEngine`] is pure: no threads and no sleeps. The server's worker
//! thread owns one engine per watch generation, calls
//! [`WatchEngine::poll_once`], writes the returned events and waits
//! [`PollOutcome::next_delay`].
//!
//! - **Transactional.** A poll builds a draft and touches the engine only in
//!   one commit at the end. A rate limit, fatal error or cancellation at any
//!   point discards the draft: the last projection, snapshot flag, active
//!   diagnostics and reopen memo stay exactly as they were.
//! - **Generation-private validators.** The ETag cache and the reopen-verdict
//!   memo are owned by value, so a stopped generation's late writes land in
//!   maps nobody else reads.
//! - **Rate limits.** Diagnostics are edge-detected from the client's
//!   (non-consuming) cooldown snapshot, never from the shared transition
//!   queue; the queue is drained and discarded every poll so it stays bounded.
//!   While any cooldown is active the poll sends nothing.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use ab_github::{EtagCache, GitHubClient};
use ab_ticket_protocol::{
    DiagnosticLevel, ERR_AUTH_OR_PERMISSION, ERR_INVALID_INPUT, ERR_RATE_LIMITED, EVENT_DIAGNOSTIC,
    EVENT_SNAPSHOT, EVENT_TICKET_REMOVED, EVENT_TICKET_UPSERTED, EventDiagnosticParams,
    EventSnapshotParams, EventTicketRemovedParams, EventTicketUpsertedParams, JsonRpcNotification,
    MAX_NDJSON_LINE_BYTES, ProtocolError, REMOVED_OUT_OF_SCOPE, WireTicket, encode_ndjson_line,
};

use crate::error::AdapterError;
use crate::github::{GitHubRepo, IssueDetail};
use crate::ids::{fmt_id, parse_id};
use crate::mapping::to_wire;
use crate::ops::{Ctx, Diag, Read, ReopenMemo, diag_code};
use crate::relations::RelCache;

/// Diagnostic codes only the watch emits.
pub mod watch_code {
    pub const POLL_FAILED: &str = "poll_failed";
    pub const RATE_LIMITED: &str = "rate_limited";
    pub const RATE_LIMIT_CLEARED: &str = "rate_limit_cleared";
    pub const SNAPSHOT_TOO_LARGE: &str = "snapshot_too_large";
}

/// One event for core.
#[derive(Clone, Debug, PartialEq)]
pub enum Emit {
    Snapshot(EventSnapshotParams),
    Upsert(Box<WireTicket>),
    Removed { id: String, reason: String },
    Diag(EventDiagnosticParams),
}

impl Emit {
    /// The NDJSON notification line (with its `\n`).
    pub fn to_line(&self) -> Result<String, ProtocolError> {
        let n = match self {
            Self::Snapshot(p) => JsonRpcNotification::new(EVENT_SNAPSHOT, p)?,
            Self::Upsert(t) => JsonRpcNotification::new(
                EVENT_TICKET_UPSERTED,
                &EventTicketUpsertedParams {
                    ticket: (**t).clone(),
                },
            )?,
            Self::Removed { id, reason } => JsonRpcNotification::new(
                EVENT_TICKET_REMOVED,
                &EventTicketRemovedParams {
                    id: id.clone(),
                    reason: Some(reason.clone()),
                },
            )?,
            Self::Diag(d) => JsonRpcNotification::new(EVENT_DIAGNOSTIC, d)?,
        };
        encode_ndjson_line(&n)
    }
}

/// The result of one [`WatchEngine::poll_once`].
#[derive(Clone, Debug, PartialEq)]
pub struct PollOutcome {
    pub events: Vec<Emit>,
    /// How long to wait before the next poll.
    pub next_delay: Duration,
    /// Whether the poll's draft was committed.
    pub committed: bool,
}

/// One generation's watch state.
#[derive(Debug)]
pub struct WatchEngine {
    /// The last committed projection, by issue number.
    last: BTreeMap<u64, WireTicket>,
    snapshot_sent: bool,
    /// `(code, message)` of diagnostics active in the last committed poll.
    active_diags: HashSet<(String, String)>,
    /// The last reported `poll_failed` diagnostic, until a poll commits.
    failing: Option<(String, String)>,
    etags: EtagCache,
    /// Issue → detail ETag of a `Fresh` reopen verdict.
    reopen_memo: HashMap<u64, String>,
    /// `until` of the cooldown seen at the last edge check.
    last_cooldown: Option<SystemTime>,
    max_line: usize,
}

impl Default for WatchEngine {
    fn default() -> Self {
        Self::new()
    }
}

/// A poll's uncommitted result.
struct Draft {
    next_last: BTreeMap<u64, WireTicket>,
    diff: Vec<Emit>,
    diags: Vec<Diag>,
    /// The listing had no transient omissions (a snapshot may be sent).
    complete: bool,
    listed: BTreeSet<u64>,
    memo_updates: HashMap<u64, Option<String>>,
}

fn epoch_secs(t: SystemTime) -> u64 {
    t.duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn diag(level: DiagnosticLevel, code: &str, message: String) -> Emit {
    Emit::Diag(EventDiagnosticParams {
        level,
        code: code.into(),
        message,
    })
}

fn id_number(t: &WireTicket) -> u64 {
    parse_id(&t.id).expect("adapter-produced ticket ids are `#<n>`")
}

impl WatchEngine {
    /// A fresh engine: empty projection, cache and memo.
    pub fn new() -> Self {
        Self {
            last: BTreeMap::new(),
            snapshot_sent: false,
            active_diags: HashSet::new(),
            failing: None,
            etags: EtagCache::new(),
            reopen_memo: HashMap::new(),
            last_cooldown: None,
            max_line: MAX_NDJSON_LINE_BYTES,
        }
    }

    /// Overrides the snapshot line cap (tests).
    pub fn with_max_line(mut self, max_line: usize) -> Self {
        self.max_line = max_line;
        self
    }

    /// The last committed projection.
    pub fn last(&self) -> &BTreeMap<u64, WireTicket> {
        &self.last
    }

    pub fn snapshot_sent(&self) -> bool {
        self.snapshot_sent
    }

    /// The committed reopen memo (issue → detail ETag of a Fresh verdict).
    pub fn reopen_memo(&self) -> &HashMap<u64, String> {
        &self.reopen_memo
    }

    /// The generation's ETag cache.
    pub fn etags(&self) -> &EtagCache {
        &self.etags
    }

    /// One poll. `cancelled` is consulted before every HTTP exchange; once it
    /// returns true the poll is abandoned and returns no events.
    pub fn poll_once(&mut self, ctx: &Ctx, cancelled: &dyn Fn() -> bool) -> PollOutcome {
        let client = ctx.client.as_ref().ok();
        let mut events = Vec::new();
        self.cooldown_edge(client, &mut events);
        let mut committed = false;
        if client.and_then(GitHubClient::rate_limit_cooldown).is_none() {
            match self.attempt(ctx, cancelled) {
                _ if cancelled() => return self.abandoned(ctx),
                Ok(draft) => {
                    self.commit(draft, &mut events);
                    committed = true;
                }
                Err(e) => self.report_failure(&e, &mut events),
            }
        }
        self.cooldown_edge(client, &mut events);
        PollOutcome {
            events,
            next_delay: self.next_delay(ctx),
            committed,
        }
    }

    fn abandoned(&self, ctx: &Ctx) -> PollOutcome {
        PollOutcome {
            events: Vec::new(),
            next_delay: ctx.poll_interval,
            committed: false,
        }
    }

    fn next_delay(&self, ctx: &Ctx) -> Duration {
        let cooldown = ctx
            .client
            .as_ref()
            .ok()
            .and_then(GitHubClient::rate_limit_cooldown);
        match cooldown {
            Some(cd) => cd.retry_after(ctx.clock.now()).max(ctx.poll_interval),
            None => ctx.poll_interval,
        }
    }

    /// Emits `rate_limited` when a cooldown opens or extends and
    /// `rate_limit_cleared` when none is active any more. Also drains the
    /// client's transition queue, which nothing here reads.
    fn cooldown_edge(&mut self, client: Option<&GitHubClient>, events: &mut Vec<Emit>) {
        let Some(client) = client else { return };
        drop(client.take_rate_limit_transitions());
        let current = client.rate_limit_cooldown();
        match (self.last_cooldown, &current) {
            (prev, Some(cd)) if prev.is_none_or(|p| cd.until > p) => events.push(diag(
                DiagnosticLevel::Warn,
                watch_code::RATE_LIMITED,
                format!(
                    "GitHub rate limit: {cd}; watch polling is paused until {} (epoch seconds) and resumes automatically",
                    epoch_secs(cd.until)
                ),
            )),
            (Some(prev), None) => events.push(diag(
                DiagnosticLevel::Info,
                watch_code::RATE_LIMIT_CLEARED,
                format!(
                    "GitHub rate limit cooldown until {} (epoch seconds) ended; watch polling resumed",
                    epoch_secs(prev)
                ),
            )),
            _ => {}
        }
        self.last_cooldown = current.map(|cd| cd.until);
    }

    fn report_failure(&mut self, e: &AdapterError, events: &mut Vec<Emit>) {
        // A rate limit is reported by the cooldown edge.
        if e.code == ERR_RATE_LIMITED {
            return;
        }
        let level = match e.code {
            ERR_AUTH_OR_PERMISSION | ERR_INVALID_INPUT => DiagnosticLevel::Error,
            _ => DiagnosticLevel::Warn,
        };
        let message = format!(
            "github watch poll failed: {}; the last synced state is kept and the poll retries",
            e.message
        );
        let key = (watch_code::POLL_FAILED.to_string(), message.clone());
        if self.failing.as_ref() != Some(&key) {
            events.push(diag(level, watch_code::POLL_FAILED, message));
            self.failing = Some(key);
        }
    }

    /// Runs the poll against a draft; never mutates `self`.
    fn attempt(&self, ctx: &Ctx, cancelled: &dyn Fn() -> bool) -> Result<Draft, AdapterError> {
        let proceed = || !cancelled();
        let gh = ctx.gate_with(Some(&self.etags), Some(&proceed))?;
        let issues = gh.list_issues("open", ctx.scope())?;
        let listed: BTreeSet<u64> = issues.iter().map(|i| i.number).collect();
        let mut memo = ReopenMemo::new(&self.reopen_memo);
        // REST listings carry no inline blockers: hydration reads them
        // (conditionally) per issue.
        let proj = ctx.project(
            &gh,
            issues,
            &|_, st| !st.is_closed(),
            true,
            Some(&mut memo),
            &HashMap::new(),
        )?;
        let mut draft = Draft {
            next_last: BTreeMap::new(),
            diff: Vec::new(),
            diags: proj.diags,
            complete: proj.transient.is_empty(),
            listed,
            memo_updates: memo.into_updates(),
        };
        for t in proj.tickets {
            let n = id_number(&t);
            if self.last.get(&n) != Some(&t) {
                draft.diff.push(Emit::Upsert(Box::new(t.clone())));
            }
            draft.next_last.insert(n, t);
        }
        // T-26: a transient omission keeps its last-known projection.
        for n in &proj.transient {
            if let Some(old) = self.last.get(n) {
                draft.next_last.insert(*n, old.clone());
            }
        }
        // Before the first snapshot, core has nothing to remove: the snapshot
        // itself replaces the mirror.
        if !self.snapshot_sent {
            return Ok(draft);
        }
        for (&n, old) in &self.last {
            if draft.next_last.contains_key(&n) {
                continue;
            }
            if proj.out_of_scope.contains(&n) {
                // Listed (a filter race) or re-read/healed without the label.
                draft.diff.push(Emit::Removed {
                    id: old.id.clone(),
                    reason: REMOVED_OUT_OF_SCOPE.into(),
                });
            } else if proj.quarantined.contains_key(&n) {
                draft.diff.push(Emit::Removed {
                    id: old.id.clone(),
                    reason: "quarantined".into(),
                });
            } else if proj.prs.contains(&n) {
                // Listed but not a ticket any more (a pull request).
                draft.diff.push(Emit::Removed {
                    id: old.id.clone(),
                    reason: "not an issue".into(),
                });
            } else {
                // Gone from the open listing, or listed open while its
                // authoritative detail (the reopen re-read) is closed.
                self.disappeared(ctx, &gh, n, old, &mut draft)?;
            }
        }
        Ok(draft)
    }

    /// An issue that left the open listing (or is listed open but its detail
    /// read closed): closed, deleted, transferred, out of scope (it lost the
    /// scope label, open or closed), or still open (listing lag).
    fn disappeared(
        &self,
        ctx: &Ctx,
        gh: &GitHubRepo<'_>,
        n: u64,
        old: &WireTicket,
        draft: &mut Draft,
    ) -> Result<(), AdapterError> {
        let carry = |draft: &mut Draft, why: Option<String>| {
            draft.next_last.insert(n, old.clone());
            if let Some(message) = why {
                draft.diags.push(Diag {
                    level: DiagnosticLevel::Warn,
                    code: diag_code::OMITTED,
                    message: format!(
                        "github {}: {message}; keeping its last-synced state",
                        fmt_id(n)
                    ),
                });
            }
        };
        let issue = match gh.get_issue_detail(n) {
            Ok(IssueDetail::Gone) => {
                draft.diff.push(Emit::Removed {
                    id: old.id.clone(),
                    reason: "deleted".into(),
                });
                return Ok(());
            }
            Ok(IssueDetail::Moved) => {
                draft.diff.push(Emit::Removed {
                    id: old.id.clone(),
                    reason: "transferred".into(),
                });
                return Ok(());
            }
            Ok(IssueDetail::Found(issue, _)) => issue,
            Err(e) if e.is_fatal_for_reads() => return Err(e),
            Err(e) => {
                carry(
                    draft,
                    Some(format!("could not read the issue: {}", e.message)),
                );
                return Ok(());
            }
        };
        let out_of_scope = |draft: &mut Draft| {
            draft.diff.push(Emit::Removed {
                id: old.id.clone(),
                reason: REMOVED_OUT_OF_SCOPE.into(),
            });
        };
        // Checked before the open/closed handling: an issue that lost the
        // label while closed is removed, not upserted as a terminal state.
        if !ctx.in_scope(&issue) {
            out_of_scope(draft);
            return Ok(());
        }
        if issue.is_open() {
            // Listing lag: the next listing settles it.
            carry(draft, None);
            return Ok(());
        }
        match ctx.read_one(gh, *issue, None)? {
            Read::Ticket(i, st, closed_diag) => {
                let mut cache = RelCache::from([(i.number, Some((*i).clone()))]);
                match ctx.hydrate(gh, &i, &mut cache, None) {
                    Ok(rel) => {
                        draft
                            .diff
                            .push(Emit::Upsert(Box::new(to_wire(&i, st, &rel, ctx.scope()))));
                        draft.diags.extend(closed_diag.map(|message| Diag {
                            level: DiagnosticLevel::Warn,
                            code: diag_code::CLOSED_STATE,
                            message,
                        }));
                    }
                    Err(e) if e.is_fatal_for_reads() => return Err(e),
                    Err(e) => carry(
                        draft,
                        Some(format!("could not read relations: {}", e.message)),
                    ),
                }
            }
            Read::OutOfScope => out_of_scope(draft),
            Read::Pr => draft.diff.push(Emit::Removed {
                id: old.id.clone(),
                reason: "not an issue".into(),
            }),
            Read::Failed(e) => carry(draft, Some(e.message)),
            // A closed issue is never conflicting or reopened.
            Read::Conflict(m) | Read::Undecidable(m) => carry(draft, Some(m)),
        }
        Ok(())
    }

    fn commit(&mut self, draft: Draft, events: &mut Vec<Emit>) {
        let Draft {
            next_last,
            diff,
            diags,
            complete,
            listed,
            memo_updates,
        } = draft;
        let mut seen = HashSet::new();
        let diags: Vec<Diag> = diags
            .into_iter()
            .filter(|d| seen.insert((d.code, d.message.clone())))
            .collect();
        let active: HashSet<(String, String)> = diags
            .iter()
            .map(|d| (d.code.to_string(), d.message.clone()))
            .collect();
        let fresh_diag = |d: &Diag| diag(d.level, d.code, d.message.clone());
        if !self.snapshot_sent && complete {
            let snapshot = Emit::Snapshot(EventSnapshotParams {
                tickets: next_last.values().cloned().collect(),
                diagnostics: diags.iter().map(|d| d.message.clone()).collect(),
            });
            let fits = snapshot
                .to_line()
                .is_ok_and(|line| line.len() <= self.max_line);
            if fits {
                events.push(snapshot);
            } else {
                events.push(diag(
                    DiagnosticLevel::Warn,
                    watch_code::SNAPSHOT_TOO_LARGE,
                    format!(
                        "github watch: the initial snapshot of {} tickets exceeds the {}-byte line cap; sent as individual upserts (rows missing upstream are not pruned)",
                        next_last.len(),
                        self.max_line
                    ),
                ));
                events.extend(diags.iter().map(fresh_diag));
                events.extend(
                    next_last
                        .values()
                        .cloned()
                        .map(|t| Emit::Upsert(Box::new(t))),
                );
            }
            self.snapshot_sent = true;
        } else {
            events.extend(
                diags
                    .iter()
                    .filter(|d| {
                        !self
                            .active_diags
                            .contains(&(d.code.to_string(), d.message.clone()))
                    })
                    .map(fresh_diag),
            );
            events.extend(diff);
        }
        self.last = next_last;
        self.active_diags = active;
        self.failing = None;
        for (n, update) in memo_updates {
            match update {
                Some(tag) => self.reopen_memo.insert(n, tag),
                None => self.reopen_memo.remove(&n),
            };
        }
        self.reopen_memo.retain(|n, _| listed.contains(n));
        self.etags.sweep_untouched();
    }
}
