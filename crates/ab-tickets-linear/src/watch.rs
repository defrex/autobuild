//! The watch engine (tickets.md §6.6): hybrid full/delta polling, diffed
//! against the last committed projection.
//!
//! - **Full reconcile poll** on the first poll, every [`FULL_EVERY`]th poll,
//!   and on every poll until a clean snapshot was sent and the high-water
//!   mark is seeded. It lists open in-scope team issues and re-reads each
//!   departed ticket by UUID to classify it: deleted / trashed → `deleted`;
//!   archived open → `archived`; another team → `transferred`; lost the
//!   scope label → `out_of_scope`; completed / canceled → one terminal
//!   upsert; still open → carried forward (listing lag).
//! - **Delta polls** in between list issues updated since the high-water
//!   mark (minus [`OVERLAP_MS`]), including archived and out-of-scope ones,
//!   so label loss and archiving are seen. Projected tickets whose blockers
//!   or parent changed are re-read, so `blockers_resolved` flips within one
//!   delta poll. The mark is server time only (the `Date` header of a full
//!   poll's first request, then the newest `updatedAt` seen).
//! - **Transactional:** a poll builds a draft and commits it only at the
//!   end; a rate limit, auth failure or cancellation discards it.
//! - **Rate limits** pause polling until the client cooldown ends, with
//!   edge-triggered `rate_limited` / `rate_limit_cleared` diagnostics.
//! - **Backoff:** after `n` consecutive failed polls the next delay is
//!   `min(interval × 2^n, max(interval, 300 s))`; success resets it.
//!
//! [`WatchEngine`] is pure: no threads, no sleeps.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use ab_ticket_protocol::{
    DiagnosticLevel, ERR_AUTH_OR_PERMISSION, ERR_INVALID_INPUT, ERR_RATE_LIMITED, EVENT_DIAGNOSTIC,
    EVENT_SNAPSHOT, EVENT_TICKET_REMOVED, EVENT_TICKET_UPSERTED, EventDiagnosticParams,
    EventSnapshotParams, EventTicketRemovedParams, EventTicketUpsertedParams, JsonRpcNotification,
    MAX_NDJSON_LINE_BYTES, ProtocolError, REMOVED_OUT_OF_SCOPE, WireTicket, encode_ndjson_line,
};
use serde_json::json;

use crate::error::AdapterError;
use crate::ids::cmp_ids;
use crate::mapping::{classify, status_of, to_wire};
use crate::model::Issue;
use crate::ops::{Api, Ctx, Diag, diag_code, unassigned_ready_diagnostics};
use crate::queries;
use crate::team::Team;
use crate::time::{format_rfc3339_ms, parse_rfc3339_ms};

/// Every `FULL_EVERY`th poll is a full reconcile.
pub const FULL_EVERY: u32 = 10;
/// Delta polls re-read this much before the high-water mark.
pub const OVERLAP_MS: i64 = 5_000;
/// The backoff ceiling (unless the interval itself is longer).
pub const MAX_BACKOFF: Duration = Duration::from_secs(300);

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
    pub next_delay: Duration,
    /// Whether the poll's draft was committed.
    pub committed: bool,
    /// Whether the poll was (or tried to be) a full reconcile.
    pub full: bool,
}

/// One generation's watch state.
#[derive(Debug)]
pub struct WatchEngine {
    /// The last committed projection, by Linear issue UUID.
    last: BTreeMap<String, WireTicket>,
    snapshot_sent: bool,
    active_diags: HashSet<(String, String)>,
    failing: Option<(String, String)>,
    last_cooldown: Option<SystemTime>,
    /// Server-time high-water mark (epoch ms).
    hwm: Option<i64>,
    /// Committed delta polls since the last full reconcile.
    since_full: u32,
    /// Consecutive failed polls (rate limits excluded).
    failures: u32,
    max_line: usize,
}

impl Default for WatchEngine {
    fn default() -> Self {
        Self::new()
    }
}

struct Draft {
    next_last: BTreeMap<String, WireTicket>,
    diff: Vec<Emit>,
    diags: Vec<Diag>,
    /// No transient omissions (a snapshot may be sent).
    complete: bool,
    hwm: Option<i64>,
    full: bool,
}

impl Draft {
    fn remove(&mut self, uuid: &str, old: &WireTicket, reason: &str) {
        self.next_last.remove(uuid);
        self.diff.push(Emit::Removed {
            id: old.id.clone(),
            reason: reason.to_string(),
        });
    }

    fn omit(&mut self, uuid: &str, old: Option<&WireTicket>, id: &str, why: &str) {
        if let Some(old) = old {
            self.next_last.insert(uuid.to_string(), old.clone());
        }
        self.complete = false;
        self.diags.push(Diag {
            level: DiagnosticLevel::Warn,
            code: diag_code::OMITTED,
            message: format!("linear {id}: {why}; keeping its last-synced state"),
        });
    }
}

/// Closed for the projection: a terminal state type (which the full
/// listing excludes server-side) or a state that reads as `done` / `closed`
/// under `state_map`, matching `ticket.list`.
fn closed(issue: &Issue, team: &Team) -> bool {
    issue.is_terminal() || status_of(issue, team).is_closed()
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

impl WatchEngine {
    pub fn new() -> Self {
        Self {
            last: BTreeMap::new(),
            snapshot_sent: false,
            active_diags: HashSet::new(),
            failing: None,
            last_cooldown: None,
            hwm: None,
            since_full: 0,
            failures: 0,
            max_line: MAX_NDJSON_LINE_BYTES,
        }
    }

    /// Overrides the snapshot line cap (tests).
    pub fn with_max_line(mut self, max_line: usize) -> Self {
        self.max_line = max_line;
        self
    }

    /// The last committed projection, by issue UUID.
    pub fn last(&self) -> &BTreeMap<String, WireTicket> {
        &self.last
    }

    pub fn snapshot_sent(&self) -> bool {
        self.snapshot_sent
    }

    /// The committed high-water mark (epoch ms, server time).
    pub fn hwm(&self) -> Option<i64> {
        self.hwm
    }

    /// Whether the next poll is a full reconcile.
    pub fn next_is_full(&self) -> bool {
        !self.snapshot_sent || self.hwm.is_none() || self.since_full + 1 >= FULL_EVERY
    }

    /// One poll. `cancelled` is consulted before every request; once it
    /// returns true the poll is abandoned and returns no events.
    pub fn poll_once(&mut self, ctx: &Ctx, cancelled: &dyn Fn() -> bool) -> PollOutcome {
        let mut events = Vec::new();
        self.cooldown_edge(ctx, &mut events);
        let full = self.next_is_full();
        let mut committed = false;
        let cooling = ctx
            .client
            .as_ref()
            .ok()
            .and_then(|c| c.cooldown())
            .is_some();
        if !cooling {
            match self.attempt(ctx, cancelled, full) {
                _ if cancelled() => {
                    return PollOutcome {
                        events: Vec::new(),
                        next_delay: ctx.poll_interval,
                        committed: false,
                        full,
                    };
                }
                Ok(draft) => {
                    self.commit(draft, &mut events);
                    self.failures = 0;
                    committed = true;
                }
                Err(e) => self.report_failure(&e, &mut events),
            }
        }
        self.cooldown_edge(ctx, &mut events);
        PollOutcome {
            events,
            next_delay: self.next_delay(ctx),
            committed,
            full,
        }
    }

    fn next_delay(&self, ctx: &Ctx) -> Duration {
        let interval = ctx.poll_interval;
        let cooldown = ctx.client.as_ref().ok().and_then(|c| c.cooldown());
        if let Some(until) = cooldown {
            let left = until
                .duration_since(ctx.clock.now())
                .unwrap_or(Duration::ZERO);
            return left.max(interval);
        }
        if self.failures == 0 {
            return interval;
        }
        let factor = 2u32.saturating_pow(self.failures.min(20));
        interval
            .saturating_mul(factor)
            .min(MAX_BACKOFF.max(interval))
    }

    fn cooldown_edge(&mut self, ctx: &Ctx, events: &mut Vec<Emit>) {
        let Ok(client) = ctx.client.as_ref() else {
            return;
        };
        let current = client.cooldown();
        match (self.last_cooldown, current) {
            (prev, Some(until)) if prev.is_none_or(|p| until > p) => events.push(diag(
                DiagnosticLevel::Warn,
                watch_code::RATE_LIMITED,
                format!(
                    "Linear API rate limit reached; watch polling is paused until {} (epoch seconds) and resumes automatically",
                    epoch_secs(until)
                ),
            )),
            (Some(prev), None) => events.push(diag(
                DiagnosticLevel::Info,
                watch_code::RATE_LIMIT_CLEARED,
                format!(
                    "Linear rate limit cooldown until {} (epoch seconds) ended; watch polling resumed",
                    epoch_secs(prev)
                ),
            )),
            _ => {}
        }
        self.last_cooldown = current;
    }

    fn report_failure(&mut self, e: &AdapterError, events: &mut Vec<Emit>) {
        if e.code == ERR_RATE_LIMITED {
            return;
        }
        self.failures = self.failures.saturating_add(1);
        let level = match e.code {
            ERR_AUTH_OR_PERMISSION | ERR_INVALID_INPUT => DiagnosticLevel::Error,
            _ => DiagnosticLevel::Warn,
        };
        let message = format!(
            "linear watch poll failed: {}; the last synced state is kept and the poll retries",
            e.message
        );
        let key = (watch_code::POLL_FAILED.to_string(), message.clone());
        if self.failing.as_ref() != Some(&key) {
            events.push(diag(level, watch_code::POLL_FAILED, message));
            self.failing = Some(key);
        }
    }

    fn attempt(
        &self,
        ctx: &Ctx,
        cancelled: &dyn Fn() -> bool,
        full: bool,
    ) -> Result<Draft, AdapterError> {
        let proceed = || !cancelled();
        let api = ctx.gate_with(Some(&proceed))?;
        let team = ctx.team(&api)?;
        let mut draft = if full {
            self.full_poll(ctx, &api, &team)?
        } else {
            self.delta_poll(ctx, &api, &team)?
        };
        if let Some(ra) = &ctx.cfg.ready_assignee {
            let refs: Vec<&WireTicket> = draft.next_last.values().collect();
            for message in
                unassigned_ready_diagnostics(ra, &ctx.cfg.ready_labels, ctx.scope(), &refs)
            {
                draft.diags.push(Diag {
                    level: DiagnosticLevel::Warn,
                    code: diag_code::READY_UNASSIGNED,
                    message,
                });
            }
        }
        Ok(draft)
    }

    /// Projects one live, open, in-scope issue of ours into the draft.
    fn project_live(
        &self,
        ctx: &Ctx,
        api: &Api<'_>,
        team: &Team,
        mut issue: Issue,
        draft: &mut Draft,
    ) -> Result<(), AdapterError> {
        let uuid = issue.id.clone();
        match ctx.complete(api, &mut issue) {
            Ok(()) => {}
            Err(e) if e.is_fatal_for_reads() => return Err(e),
            Err(e) => {
                draft.omit(
                    &uuid,
                    self.last.get(&uuid),
                    &issue.canonical_id(),
                    &format!("could not read relations: {}", e.message),
                );
                return Ok(());
            }
        }
        let t = to_wire(&issue, team, ctx.scope());
        if self.last.get(&uuid) != Some(&t) {
            draft.diff.push(Emit::Upsert(Box::new(t.clone())));
        }
        draft.next_last.insert(uuid, t);
        Ok(())
    }

    /// Applies a fresh read of a projected (or delta-listed) issue: the one
    /// classification order shared by departures and delta hits.
    fn apply(
        &self,
        ctx: &Ctx,
        api: &Api<'_>,
        team: &Team,
        mut issue: Issue,
        draft: &mut Draft,
        departed: bool,
    ) -> Result<(), AdapterError> {
        let uuid = issue.id.clone();
        let old = self.last.get(&uuid);
        if let Err(g) = classify(&issue) {
            if let Some(old) = old {
                draft.remove(&uuid, old, g.reason());
            }
            return Ok(());
        }
        if !issue.team.key.eq_ignore_ascii_case(&team.key) {
            if let Some(old) = old {
                draft.remove(&uuid, old, "transferred");
            }
            return Ok(());
        }
        match ctx.scoped(api, &mut issue) {
            Ok(true) => {}
            Ok(false) => {
                if let Some(old) = old {
                    draft.remove(&uuid, old, REMOVED_OUT_OF_SCOPE);
                }
                return Ok(());
            }
            Err(e) if e.is_fatal_for_reads() => return Err(e),
            Err(e) => {
                draft.omit(
                    &uuid,
                    old,
                    &issue.canonical_id(),
                    &format!("could not read labels: {}", e.message),
                );
                return Ok(());
            }
        }
        if closed(&issue, team) {
            if old.is_some() {
                let mut issue = issue;
                match ctx.complete(api, &mut issue) {
                    Ok(()) => {
                        draft.next_last.remove(&uuid);
                        draft
                            .diff
                            .push(Emit::Upsert(Box::new(to_wire(&issue, team, ctx.scope()))));
                    }
                    Err(e) if e.is_fatal_for_reads() => return Err(e),
                    Err(e) => draft.omit(
                        &uuid,
                        old,
                        &issue.canonical_id(),
                        &format!("could not read relations: {}", e.message),
                    ),
                }
            }
            return Ok(());
        }
        if departed {
            // Listing lag: the next full listing settles it.
            if let Some(old) = old {
                draft.next_last.insert(uuid, old.clone());
            }
            return Ok(());
        }
        self.project_live(ctx, api, team, issue, draft)
    }

    /// Re-reads a projected ticket by UUID and applies it.
    #[allow(clippy::too_many_arguments)]
    fn reread(
        &self,
        ctx: &Ctx,
        api: &Api<'_>,
        team: &Team,
        uuid: &str,
        old: &WireTicket,
        draft: &mut Draft,
        departed: bool,
    ) -> Result<(), AdapterError> {
        match ctx.read_issue(api, uuid) {
            Ok(None) => {
                draft.remove(uuid, old, "deleted");
                Ok(())
            }
            Ok(Some(issue)) => self.apply(ctx, api, team, issue, draft, departed),
            Err(e) if e.is_fatal_for_reads() => Err(e),
            Err(e) => {
                draft.omit(
                    uuid,
                    Some(old),
                    &old.id,
                    &format!("could not read the issue: {}", e.message),
                );
                Ok(())
            }
        }
    }

    fn full_poll(&self, ctx: &Ctx, api: &Api<'_>, team: &Team) -> Result<Draft, AdapterError> {
        let mut filter = ctx.base_filter(team);
        filter["state"] = json!({ "type": { "nin": ["completed", "canceled"] } });
        let (issues, date) = ctx.list_pages(
            api,
            "AbIssueList",
            queries::ISSUE_LIST,
            "issues",
            json!({ "filter": filter, "includeArchived": false }),
        )?;
        let mut draft = Draft {
            next_last: BTreeMap::new(),
            diff: Vec::new(),
            diags: Vec::new(),
            complete: true,
            hwm: match (self.hwm, date) {
                (Some(h), Some(d)) => Some(h.max(d)),
                (h, d) => d.or(h),
            },
            full: true,
        };
        let mut by_id: HashMap<String, Issue> = HashMap::new();
        for i in issues {
            by_id.insert(i.id.clone(), i);
        }
        let mut listed: Vec<Issue> = by_id.into_values().collect();
        listed.sort_by_key(Issue::number);
        let mut seen = HashSet::new();
        for mut issue in listed {
            if classify(&issue).is_err()
                || closed(&issue, team)
                || !issue.team.key.eq_ignore_ascii_case(&team.key)
            {
                continue;
            }
            match ctx.scoped(api, &mut issue) {
                Ok(true) => {}
                Ok(false) => continue,
                Err(e) if e.is_fatal_for_reads() => return Err(e),
                Err(e) => {
                    // Listed, so not a departure: keep its last state.
                    seen.insert(issue.id.clone());
                    draft.omit(
                        &issue.id,
                        self.last.get(&issue.id),
                        &issue.canonical_id(),
                        &format!("could not read labels: {}", e.message),
                    );
                    continue;
                }
            }
            seen.insert(issue.id.clone());
            self.project_live(ctx, api, team, issue, &mut draft)?;
        }
        // Before the first snapshot core has nothing to remove: the
        // snapshot itself replaces the mirror.
        if !self.snapshot_sent {
            return Ok(draft);
        }
        for (uuid, old) in &self.last {
            if seen.contains(uuid) {
                continue;
            }
            self.reread(ctx, api, team, uuid, old, &mut draft, true)?;
        }
        Ok(draft)
    }

    fn delta_poll(&self, ctx: &Ctx, api: &Api<'_>, team: &Team) -> Result<Draft, AdapterError> {
        let hwm = self.hwm.unwrap_or(0);
        let since = format_rfc3339_ms(hwm - OVERLAP_MS);
        let filter = json!({ "team": { "id": { "eq": team.id } }, "updatedAt": { "gte": since } });
        let (issues, _) = ctx.list_pages(
            api,
            "AbIssueDelta",
            queries::ISSUE_DELTA,
            "issues",
            json!({ "filter": filter }),
        )?;
        let mut draft = Draft {
            next_last: self.last.clone(),
            diff: Vec::new(),
            diags: Vec::new(),
            complete: true,
            hwm: Some(hwm),
            full: false,
        };
        let mut by_id: HashMap<String, Issue> = HashMap::new();
        for i in issues {
            by_id.insert(i.id.clone(), i);
        }
        let mut hits: Vec<Issue> = by_id.into_values().collect();
        hits.sort_by_key(Issue::number);
        let mut changed: HashSet<String> = HashSet::new();
        let mut hit_ids: HashSet<String> = HashSet::new();
        for issue in hits {
            if let Some(ms) = parse_rfc3339_ms(&issue.updated_at) {
                draft.hwm = Some(draft.hwm.map_or(ms, |h| h.max(ms)));
            }
            changed.insert(issue.canonical_id());
            if let Some(old) = self.last.get(&issue.id) {
                changed.insert(old.id.clone());
            }
            hit_ids.insert(issue.id.clone());
            self.apply(ctx, api, team, issue, &mut draft, false)?;
        }
        // Dependents of changed issues: blockers and parents resolve by the
        // related issue's state and labels.
        let dependents: Vec<(String, WireTicket)> = self
            .last
            .iter()
            .filter(|(uuid, _)| !hit_ids.contains(*uuid))
            .filter(|(_, t)| {
                t.blocked_by.iter().any(|b| changed.contains(b))
                    || t.parent_id.as_ref().is_some_and(|p| changed.contains(p))
            })
            .map(|(u, t)| (u.clone(), t.clone()))
            .collect();
        for (uuid, old) in dependents {
            self.reread(ctx, api, team, &uuid, &old, &mut draft, false)?;
        }
        Ok(draft)
    }

    fn commit(&mut self, draft: Draft, events: &mut Vec<Emit>) {
        let Draft {
            next_last,
            diff,
            diags,
            complete,
            hwm,
            full,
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
        let fresh = |d: &Diag| diag(d.level, d.code, d.message.clone());
        if !self.snapshot_sent && complete {
            let mut tickets: Vec<WireTicket> = next_last.values().cloned().collect();
            let key = tickets
                .first()
                .and_then(|t| crate::ids::split_identifier(&t.id))
                .map(|(k, _)| k)
                .unwrap_or_default();
            tickets.sort_by(|a, b| cmp_ids(&key, &a.id, &b.id));
            let snapshot = Emit::Snapshot(EventSnapshotParams {
                tickets: tickets.clone(),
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
                        "linear watch: the initial snapshot of {} tickets exceeds the {}-byte line cap; sent as individual upserts (rows missing upstream are not pruned)",
                        tickets.len(),
                        self.max_line
                    ),
                ));
                events.extend(diags.iter().map(fresh));
                events.extend(tickets.into_iter().map(|t| Emit::Upsert(Box::new(t))));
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
                    .map(fresh),
            );
            events.extend(diff);
        }
        self.last = next_last;
        self.active_diags = active;
        self.failing = None;
        self.hwm = hwm;
        if full {
            self.since_full = 0;
        } else {
            self.since_full = self.since_full.saturating_add(1);
        }
    }
}
