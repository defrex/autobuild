//! Director health check (ADR 016 §2): the transaction-owned "enqueue if due" check, the
//! promotable ready-ticket queue, and per-build liveness signals for the `## Health Check`
//! prompt section. See `docs/design/runtime.md` §1.

use std::cmp::Ordering;

use anyhow::{Context, Result};
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use rusqlite::{Connection, OptionalExtension, Transaction, named_params, params};

use super::hooks::ExplicitEventSource;
use super::queries::{channel_for_build_conn, row_to_build, row_to_ticket, row_to_wake};
use super::{Board, Build, Ticket, Wake};

/// Wake reason of the periodic Director health check.
pub const HEALTH_CHECK_REASON: &str = "health_check";

/// SQL predicate (over `builds`, unaliased) selecting non-terminal builds: every status except
/// `merged` / `aborted` (`active|waiting|blocked|ready_to_merge`). These occupy build capacity and
/// count as work for the health check.
pub const NON_TERMINAL_BUILD_WHERE: &str = "status NOT IN ('merged', 'aborted')";

/// SQL predicate over `tickets t` selecting promotable ready tickets: `ready`, blockers resolved,
/// inside the configured source boundary (`:local_source` = 1 for `[tickets].source = "local"`),
/// and without a non-terminal build. Shared by the health-check trigger and the prompt queue so
/// the two cannot drift. No label, assignee or ticket-lease gate (ADR 016 §2).
pub const PROMOTABLE_READY_TICKET_WHERE: &str = "t.status = 'ready'
    AND t.blockers_resolved = 1 AND t.source_id IS NOT NULL AND (coalesce(:tracker,tracker_scope()) IS NULL OR coalesce(:tracker,tracker_scope())=t.source_id)
    AND ((:local_source = 1 AND t.source = 'local') OR (:local_source = 0 AND t.source <> 'local'))
    AND NOT EXISTS (
        SELECT 1 FROM builds b
        WHERE b.ticket_id = t.id AND b.status NOT IN ('merged', 'aborted')
    )";

/// Which ticket rows are in scope, from `[tickets].source`: `local` tickets for the built-in
/// local tracker, otherwise only mirrored (non-`local`) rows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TicketSourceScope {
    Tracker(crate::tickets::identity::SourceId),
    Local,
    External,
}

impl TicketSourceScope {
    pub fn from_source(source: &str) -> Self {
        if source == "local" {
            Self::Local
        } else {
            Self::External
        }
    }

    fn source_id(&self) -> Option<&str> {
        match self {
            Self::Tracker(source) => Some(&source.0),
            _ => None,
        }
    }
    fn local_flag(&self) -> i64 {
        match self {
            Self::Local => 1,
            Self::External => 0,
            Self::Tracker(id) => i64::from(id.0.starts_with("local:")),
        }
    }
}

/// Liveness signals for one build, read for the `## Health Check` prompt section.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BuildHealthSignals {
    /// Latest `#build-<slug>` post by any author: `(created_at, author)`.
    pub last_post: Option<(String, String)>,
    /// A turn (Lead or specialist) for this build that has not ended.
    pub running_turn: bool,
    /// A `pending` / `running` wake for `lead:<slug>`.
    pub pending_wake: bool,
    /// A `pending` timer targeting `lead:<slug>` or living in `#build-<slug>`.
    pub armed_timer: bool,
    /// A `queued` specialist job (informational; never suppresses the orphaned flag).
    pub queued_job: bool,
}

impl BuildHealthSignals {
    /// Orphaned: no running turn, no pending/running Lead wake and no armed timer. A queued
    /// specialist job does not count (nothing would wake the Lead when it finishes launching).
    pub fn is_orphaned(&self) -> bool {
        !self.running_turn && !self.pending_wake && !self.armed_timer
    }
}

/// Promotion rank of a ticket priority: `urgent` first, unknown values last.
pub fn priority_rank(priority: &str) -> u8 {
    match priority {
        "urgent" => 0,
        "high" => 1,
        "normal" => 2,
        "low" => 3,
        _ => 4,
    }
}

/// Promotion order: priority rank, then parsed `created_at` ascending (unparseable last), then id.
pub fn promotion_order(a: &Ticket, b: &Ticket) -> Ordering {
    let parse = |s: &str| DateTime::parse_from_rfc3339(s).ok();
    priority_rank(&a.priority)
        .cmp(&priority_rank(&b.priority))
        .then_with(|| match (parse(&a.created_at), parse(&b.created_at)) {
            (Some(x), Some(y)) => x.cmp(&y),
            (Some(_), None) => Ordering::Less,
            (None, Some(_)) => Ordering::Greater,
            (None, None) => Ordering::Equal,
        })
        .then_with(|| a.id.cmp(&b.id))
}

fn parse_instant(raw: &str, column: &str) -> Result<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(raw)
        .map(|d| d.with_timezone(&Utc))
        .with_context(|| format!("unparseable {column} timestamp `{raw}`"))
}

/// Latest instant among `column` values of the rows matched by `filter` (over `table`), compared
/// as parsed instants rather than text. SQLite's `julianday` only narrows the candidates to rows
/// within one second of its maximum (plus rows it cannot parse); chrono picks the exact maximum,
/// so distinct sub-millisecond instants never collapse. Any unparseable candidate is an error
/// (fail closed), never treated as "elapsed".
fn latest_instant_tx(
    tx: &Transaction<'_>,
    table: &str,
    column: &str,
    filter: &str,
    owner: &str,
) -> Result<Option<DateTime<Utc>>> {
    let sql = format!(
        "SELECT {column} FROM {table}
         WHERE {filter}
           AND (julianday({column}) IS NULL
                OR julianday({column}) >= (
                    SELECT MAX(julianday({column})) FROM {table} WHERE {filter}
                ) - (1.0 / 86400.0))"
    );
    let mut stmt = tx.prepare(&sql)?;
    let rows = stmt.query_map([owner], |r| r.get::<_, String>(0))?;
    let label = format!("{table}.{column}");
    let mut latest: Option<DateTime<Utc>> = None;
    for raw in rows {
        let instant = parse_instant(&raw?, &label)?;
        latest = Some(latest.map_or(instant, |cur| cur.max(instant)));
    }
    Ok(latest)
}

impl Board {
    /// Enqueues one `director` wake with reason `health_check` when it is due, all inside one
    /// `BEGIN IMMEDIATE` transaction (runtime.md §1):
    ///
    /// 1. work exists: a non-terminal build or a promotable ready ticket in `scope`;
    /// 2. no `director` wake is `pending`/`running` and no `director` turn is running;
    /// 3. `now - anchor >= interval`, where the anchor is the later of the latest Director turn
    ///    launch and the latest `health_check` wake, or `#general` creation when neither exists.
    ///
    /// `interval_secs == 0` disables the check. A future anchor (clock skew) is not due; a missing
    /// `#general` (with no history) or an unparseable timestamp never enqueues (the latter errors).
    pub fn enqueue_director_health_check_if_due(
        &mut self,
        now: DateTime<Utc>,
        interval_secs: u64,
        scope: TicketSourceScope,
    ) -> Result<Option<Wake>> {
        self.enqueue_owner_health(now, interval_secs, scope, "director", true)
    }
    pub fn enqueue_owner_health(
        &mut self,
        now: DateTime<Utc>,
        interval_secs: u64,
        scope: TicketSourceScope,
        owner: &str,
        intake: bool,
    ) -> Result<Option<Wake>> {
        if interval_secs == 0 {
            return Ok(None);
        }
        let secs = i64::try_from(interval_secs)
            .with_context(|| format!("health-check interval out of range: {interval_secs}"))?;
        let interval = ChronoDuration::try_seconds(secs)
            .with_context(|| format!("health-check interval out of range: {interval_secs}"))?;

        let tx = self.write_tx()?;
        let work_sql = format!(
            "SELECT EXISTS (SELECT 1 FROM builds WHERE ({NON_TERMINAL_BUILD_WHERE}) AND project_lead_instance_id=:owner)
                 OR EXISTS (SELECT 1 FROM tickets t WHERE :intake AND {PROMOTABLE_READY_TICKET_WHERE})"
        );
        let work: bool = tx.query_row(
            &work_sql,
            named_params! { ":tracker":scope.source_id(),":local_source": scope.local_flag(),":owner":owner,":intake":intake },
            |r| r.get(0),
        )?;
        if !work {
            return Ok(None);
        }

        let busy: bool = tx.query_row(
            "SELECT EXISTS (
                    SELECT 1 FROM wakes
                    WHERE target_instance_id = ?1 AND status IN ('pending', 'running'))
                 OR EXISTS (
                    SELECT 1 FROM turn_runs WHERE instance_id = ?1 AND ended_at IS NULL)",
            [owner],
            |r| r.get(0),
        )?;
        if busy {
            return Ok(None);
        }

        let last_launch =
            latest_instant_tx(&tx, "turn_runs", "started_at", "instance_id = ?1", owner)?;
        let last_hc = latest_instant_tx(
            &tx,
            "wakes",
            "created_at",
            "target_instance_id = ?1 AND reason = 'health_check'",
            owner,
        )?;
        let anchor = match (last_launch, last_hc) {
            (Some(a), Some(b)) => a.max(b),
            (Some(a), None) | (None, Some(a)) => a,
            (None, None) => {
                let general: Option<String> = tx
                    .query_row(
                        "SELECT created_at FROM channels WHERE id = 'general'",
                        [],
                        |r| r.get(0),
                    )
                    .optional()?;
                match general {
                    Some(raw) => parse_instant(&raw, "channels.created_at")?,
                    None => return Ok(None),
                }
            }
        };
        if now.signed_duration_since(anchor) < interval {
            return Ok(None);
        }

        tx.execute(
            "INSERT INTO wakes (target, reason, channel_id, message_id, status, created_at)
             VALUES (?3, ?1, NULL, NULL, 'pending', ?2)",
            params![HEALTH_CHECK_REASON, now.to_rfc3339(), owner],
        )?;
        let id = tx.last_insert_rowid();
        let wake = tx.query_row(
            "SELECT * FROM wakes WHERE id = ?1",
            params![id],
            row_to_wake,
        )?;
        Self::record_orphaned_build_events_tx(&tx, owner)?;
        tx.commit()?;
        Ok(Some(wake))
    }

    /// Promotable ready tickets (see [`PROMOTABLE_READY_TICKET_WHERE`]) in promotion order.
    pub fn list_promotable_ready_tickets(&self, scope: TicketSourceScope) -> Result<Vec<Ticket>> {
        let sql = format!("SELECT t.* FROM tickets t WHERE {PROMOTABLE_READY_TICKET_WHERE}");
        let mut stmt = self.conn().prepare(&sql)?;
        let rows = stmt.query_map(
            named_params! { ":tracker":scope.source_id(),":local_source": scope.local_flag() },
            row_to_ticket,
        )?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        out.sort_by(promotion_order);
        Ok(out)
    }

    /// Liveness signals of `build` for the health-check prompt.
    pub fn build_health_signals(&self, build: &Build) -> Result<BuildHealthSignals> {
        build_health_signals_conn(self.conn(), build)
    }

    /// One `build_orphaned` journal row per non-terminal build the shared signal rules call
    /// orphaned, inside the health-check enqueue transaction (command hooks).
    fn record_orphaned_build_events_tx(tx: &Transaction<'_>, owner: &str) -> Result<()> {
        let builds = {
            let mut stmt = tx.prepare(&format!(
                "SELECT * FROM build_compat WHERE ({NON_TERMINAL_BUILD_WHERE}) AND project_lead_instance_id=? ORDER BY slug"
            ))?;
            stmt.query_map([owner], row_to_build)?
                .collect::<rusqlite::Result<Vec<_>>>()?
        };
        for b in &builds {
            let signals = build_health_signals_conn(tx, b)?;
            if !signals.is_orphaned() {
                continue;
            }
            let ticket = match &b.ticket_id {
                Some(id) => {
                    tx.query_row("SELECT title,source_id,canonical_id FROM tickets WHERE id=?",[id],|r|Ok(serde_json::json!({"id":id,"title":r.get::<_,String>(0)?,"source_id":r.get::<_,Option<String>>(1)?,"canonical_id":r.get::<_,String>(2)?})))?
                }
                None => serde_json::Value::Null,
            };
            let (last_post_at, last_post_author) = match &signals.last_post {
                Some((at, author)) => (Some(at.as_str()), Some(author.as_str())),
                None => (None, None),
            };
            Self::record_event_tx(
                tx,
                ExplicitEventSource::BuildOrphaned,
                Some(&b.id),
                &serde_json::json!({
                    "build": {
                        "id": b.id,
                        "slug": b.slug,
                        "ticket_id": b.ticket_id,
                        "branch": b.branch,
                        "target_branch": b.target_branch,
                    },
                    "ticket": ticket,
                    "status": b.status,
                    "stage": b.stage,
                    "last_post_at": last_post_at,
                    "last_post_author": last_post_author,
                }),
            )?;
        }
        Ok(())
    }
}

/// [`Board::build_health_signals`] on any connection or transaction.
pub(crate) fn build_health_signals_conn(
    conn: &Connection,
    build: &Build,
) -> Result<BuildHealthSignals> {
    let lead: String = conn.query_row(
        "SELECT lead_instance_id FROM builds WHERE id=?",
        [&build.id],
        |r| r.get(0),
    )?;
    let channel = channel_for_build_conn(conn, &build.id)?;
    let last_post = match channel.as_deref() {
        Some(channel) => conn
            .query_row(
                "SELECT created_at, author FROM messages
                 WHERE channel_id = ?1 ORDER BY id DESC LIMIT 1",
                params![channel],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
            )
            .optional()?,
        None => None,
    };
    let exists = |sql: &str, p: &[&dyn rusqlite::ToSql]| -> Result<bool> {
        Ok(conn.query_row(&format!("SELECT EXISTS ({sql})"), p, |r| r.get(0))?)
    };
    Ok(BuildHealthSignals {
        last_post,
        running_turn: exists(
            "SELECT 1 FROM turn_runs WHERE build_id = ?1 AND ended_at IS NULL",
            &[&build.id],
        )?,
        pending_wake: exists(
            "SELECT 1 FROM wakes WHERE target_instance_id = ?1 AND status IN ('pending', 'running')",
            &[&lead],
        )?,
        armed_timer: exists(
            "SELECT 1 FROM timers
                 WHERE status = 'pending' AND (target_instance_id = ?1 OR (?2 IS NOT NULL AND channel_id = ?2))",
            &[&lead, &channel],
        )?,
        queued_job: exists(
            "SELECT 1 FROM specialist_jobs WHERE build_id = ?1 AND status = 'queued'",
            &[&build.id],
        )?,
    })
}

#[cfg(test)]
mod tests;
