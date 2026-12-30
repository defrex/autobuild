//! Board primitives for Director-driven runner overrides and launch capture (ADR 009).
//!
//! Every mutation runs in a single `BEGIN IMMEDIATE` transaction so human set/clear, expiry
//! pruning, launch capture (including activation of a pending Director failover row), and the
//! Director failure transitions serialize against each other.

use std::collections::BTreeSet;

use anyhow::{Context, Result, bail};
use chrono::{DateTime, Datelike, Duration as ChronoDuration, Utc};
use rusqlite::{Connection, OptionalExtension, Row, Transaction, params};

use super::{
    Board, Build, BuildRunnerOverride, Lease, Message, PostOptions, RunnerOverride, SpecialistJob,
    TurnRun,
};
use crate::config::ResolvedRoleRunner;
use crate::runner_overrides::{
    DEFAULT_SCOPE, DIRECTOR_FALLBACK_HOLD_LEASE, EffectiveRunner, FALLBACK_HOLD_LIFTED_WAKE_REASON,
    PartialRunnerOverride, RunnerTarget, SYSTEM_SET_BY, apply_override, apply_partial,
    describe_runner, scopes_for_role,
};

/// SQL predicate selecting overrides that are in effect at `?now` (bound by the caller as the
/// named parameter `:now`). Pending rows (`activated_at IS NULL`) are always active.
pub const ACTIVE_OVERRIDE_SQL: &str =
    "(activated_at IS NULL OR expires_at IS NULL OR expires_at > :now)";

/// SQL predicate selecting expired overrides eligible for pruning at `:now`. Pending rows are
/// never pruned.
pub const PRUNABLE_OVERRIDE_SQL: &str =
    "(activated_at IS NOT NULL AND expires_at IS NOT NULL AND expires_at <= :now)";

/// SQL predicate selecting per-build overrides in effect at `:now` (alias `o`).
pub const ACTIVE_BUILD_OVERRIDE_SQL: &str = "(o.expires_at IS NULL OR o.expires_at > :now)";

/// Per-build override rows joined with their build slug (alias `o`).
const BUILD_OVERRIDE_SELECT_SQL: &str = "SELECT o.*, b.slug AS build_slug
     FROM build_runner_overrides o JOIN builds b ON b.id = o.build_id";

/// The `#general` channel all override notices go to.
pub const OVERRIDE_NOTICE_CHANNEL: &str = "general";

/// Counter name holding the revision of an override scope.
pub fn runner_override_rev_counter(scope: &str) -> String {
    format!("runner_override_rev:{scope}")
}

/// Notice options: wake-suppressed for Director and mention-free (runner output, reasons, and
/// transcript text must never inject wakes).
pub fn override_notice_options() -> PostOptions<'static> {
    PostOptions {
        suppress_director_wake: true,
        suppress_mentions: true,
        ..PostOptions::default()
    }
}

/// Returns `base + secs` as RFC3339 with checked arithmetic and a 4-digit year guard.
pub fn rfc3339_plus_seconds(base: DateTime<Utc>, secs: i64) -> Result<String> {
    let delta = ChronoDuration::try_seconds(secs)
        .with_context(|| format!("duration out of range: {secs}s"))?;
    base.checked_add_signed(delta)
        .filter(|dt| dt.year() <= 9999)
        .map(|dt| dt.to_rfc3339())
        .with_context(|| format!("timestamp out of range for +{secs}s"))
}

pub(crate) fn row_to_runner_override(row: &Row<'_>) -> rusqlite::Result<RunnerOverride> {
    let args_json: Option<String> = row.get("args_json")?;
    let args = args_json
        .as_deref()
        .and_then(|j| serde_json::from_str(j).ok())
        .unwrap_or_default();
    let ttl: Option<i64> = row.get("pending_ttl_seconds")?;
    Ok(RunnerOverride {
        scope: row.get("scope")?,
        runner: row.get("runner")?,
        model: row.get("model")?,
        args,
        expires_at: row.get("expires_at")?,
        set_by: row.get("set_by")?,
        reason: row.get("reason")?,
        created_at: row.get("created_at")?,
        source_turn_id: row.get("source_turn_id")?,
        activated_at: row.get("activated_at")?,
        pending_ttl_seconds: ttl.and_then(|v| u64::try_from(v).ok()),
    })
}

pub(crate) fn row_to_build_runner_override(row: &Row<'_>) -> rusqlite::Result<BuildRunnerOverride> {
    let args_json: Option<String> = row.get("args_json")?;
    Ok(BuildRunnerOverride {
        build: row.get("build_slug")?,
        build_id: row.get("build_id")?,
        scope: row.get("scope")?,
        runner: row.get("runner")?,
        model: row.get("model")?,
        args: args_json
            .as_deref()
            .and_then(|j| serde_json::from_str(j).ok()),
        expires_at: row.get("expires_at")?,
        set_by: row.get("set_by")?,
        reason: row.get("reason")?,
        created_at: row.get("created_at")?,
    })
}

/// Input for `ab runner override --build <slug> <scope>` (ADR 009 amendment).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewBuildRunnerOverride {
    pub build_id: String,
    /// `default` or a non-Director role.
    pub scope: String,
    pub partial: PartialRunnerOverride,
    /// `None` = no expiry.
    pub ttl_seconds: Option<i64>,
    pub reason: String,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct SetBuildOverrideOutcome {
    #[serde(rename = "override")]
    pub override_row: BuildRunnerOverride,
    pub previous: Option<BuildRunnerOverride>,
    pub notice_id: i64,
}

/// An active specialist job with a per-spawn request, plus its build and (once launched) turn.
#[derive(Debug, Clone)]
pub struct ActiveSpawnOverride {
    pub job: SpecialistJob,
    pub build: Build,
    pub turn: Option<TurnRun>,
}

/// Human expiry for a per-build row.
pub fn describe_build_expiry(o: &BuildRunnerOverride) -> String {
    match &o.expires_at {
        Some(e) => format!("expires {e}"),
        None => "no expiry".to_string(),
    }
}

/// Input for a human/Director `ab runner override <scope>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewRunnerOverride {
    pub scope: String,
    pub runner: String,
    pub model: Option<String>,
    pub args: Vec<String>,
    /// Required, > 0: repo-wide Board overrides are always temporary (ADR 009 amendment
    /// 2026-12-21). Permanent role/model changes belong in config.
    pub ttl_seconds: i64,
    pub reason: String,
}

/// Fallback hold lifted early by a human/Director override change.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct HoldLift {
    pub cancelled_timer_id: Option<String>,
    pub wake_id: i64,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct SetOverrideOutcome {
    #[serde(rename = "override")]
    pub override_row: RunnerOverride,
    pub previous: Option<RunnerOverride>,
    pub superseded_pending: bool,
    pub hold_lifted: bool,
    pub hold_lift: Option<HoldLift>,
    pub notice_id: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClearOverrides {
    /// Repo-wide scopes.
    Scopes(Vec<String>),
    /// Every repo-wide row **and** every per-build row (one transaction).
    All,
    /// Per-build scopes of one build (never touches repo rows, revisions or the Director hold).
    BuildScopes {
        build_id: String,
        scopes: Vec<String>,
    },
    /// Every per-build row of one build (never touches repo rows, revisions or the hold).
    BuildAll { build_id: String },
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct ClearOverrideOutcome {
    pub cleared: Vec<RunnerOverride>,
    /// Per-build rows removed by this clear.
    pub cleared_build: Vec<BuildRunnerOverride>,
    pub superseded_pending: bool,
    pub hold_lifted: bool,
    pub hold_lift: Option<HoldLift>,
    pub notice_ids: Vec<i64>,
}

/// Inputs for [`Board::begin_turn_launch`].
#[derive(Debug, Clone)]
pub struct LaunchRequest<'a> {
    pub turn_id: &'a str,
    pub actor: &'a str,
    pub build_id: Option<&'a str>,
    /// Resolution target (role plus build / spawn layers) captured in the launch transaction.
    pub target: RunnerTarget<'a>,
    pub transcript_rel: &'a str,
    pub config_runner: &'a ResolvedRoleRunner,
}

/// Result of an atomic launch capture: the started `turn_runs` row plus full provenance.
#[derive(Debug, Clone)]
pub struct LaunchCapture {
    pub turn_run: TurnRun,
    pub effective: EffectiveRunner,
    /// True when this launch activated a pending Director failover override.
    pub activated: bool,
}

fn pending_supersede_phrase(o: &RunnerOverride) -> String {
    format!(
        "superseded pending Director fallback `{}` (auto-failover from turn `{}`, not yet launched)",
        o.runner,
        o.source_turn_id.as_deref().unwrap_or("?")
    )
}

fn hold_lift_phrase(lift: &HoldLift) -> String {
    match &lift.cancelled_timer_id {
        Some(t) => format!(
            "Director fallback hold lifted early (cooldown timer `{t}` cancelled); Director re-woken."
        ),
        None => "Director fallback hold lifted early; Director re-woken.".to_string(),
    }
}

/// Human-readable expiry for an override row.
pub fn describe_expiry(o: &RunnerOverride) -> String {
    if o.is_pending() {
        return format!(
            "pending (TTL {}s from first fallback launch)",
            o.pending_ttl_seconds.unwrap_or(0)
        );
    }
    match &o.expires_at {
        Some(e) => format!("expires {e}"),
        // Only pre-enforcement rows (ADR 009 amendment 2026-12-21) reach here.
        None => "no expiry (legacy)".to_string(),
    }
}

impl Board {
    // --- Revisions ---

    pub(crate) fn runner_override_rev_tx(conn: &Connection, scope: &str) -> Result<i64> {
        Ok(conn
            .query_row(
                "SELECT value FROM counters WHERE name = ?1",
                params![runner_override_rev_counter(scope)],
                |r| r.get(0),
            )
            .optional()?
            .unwrap_or(0))
    }

    pub(crate) fn bump_runner_override_rev_tx(tx: &Transaction<'_>, scope: &str) -> Result<i64> {
        let name = runner_override_rev_counter(scope);
        tx.execute(
            "INSERT INTO counters (name, value) VALUES (?1, 1)
             ON CONFLICT(name) DO UPDATE SET value = value + 1",
            params![name],
        )?;
        Self::runner_override_rev_tx(tx, scope)
    }

    /// Current revision of an override scope (bumped by every set/clear, never by expiry).
    pub fn runner_override_rev(&self, scope: &str) -> Result<i64> {
        Self::runner_override_rev_tx(
            self.conn(),
            &super::instances::canonical(self.conn(), scope)?,
        )
    }

    // --- Reads ---

    pub(crate) fn get_runner_override_tx(
        conn: &Connection,
        scope: &str,
    ) -> Result<Option<RunnerOverride>> {
        conn.query_row(
            "SELECT * FROM runner_overrides WHERE scope = ?1",
            params![scope],
            row_to_runner_override,
        )
        .optional()
        .map_err(Into::into)
    }

    pub(crate) fn active_runner_override_tx(
        conn: &Connection,
        scope: &str,
        now: &str,
    ) -> Result<Option<RunnerOverride>> {
        conn.query_row(
            &format!(
                "SELECT * FROM runner_overrides WHERE scope = :scope AND {ACTIVE_OVERRIDE_SQL}"
            ),
            rusqlite::named_params! {":scope": scope, ":now": now},
            row_to_runner_override,
        )
        .optional()
        .map_err(Into::into)
    }

    /// Returns the override row for `scope` regardless of expiry/pending state.
    pub fn get_runner_override(&self, scope: &str) -> Result<Option<RunnerOverride>> {
        Self::get_runner_override_tx(
            self.conn(),
            &super::instances::canonical(self.conn(), scope)?,
        )
    }

    /// Returns the override for `scope` if it is in effect now (pending rows count as active;
    /// expired rows are ignored even before the supervisor tick prunes them).
    pub fn active_runner_override(&self, scope: &str) -> Result<Option<RunnerOverride>> {
        Self::active_runner_override_tx(
            self.conn(),
            &super::instances::canonical(self.conn(), scope)?,
            &super::now_rfc3339(),
        )
    }

    /// Lists overrides ordered by scope; `include_expired = false` returns only active rows.
    pub fn list_runner_overrides(&self, include_expired: bool) -> Result<Vec<RunnerOverride>> {
        let now = super::now_rfc3339();
        let sql = if include_expired {
            "SELECT * FROM runner_overrides ORDER BY scope ASC".to_string()
        } else {
            format!("SELECT * FROM runner_overrides WHERE {ACTIVE_OVERRIDE_SQL} ORDER BY scope ASC")
        };
        let mut stmt = self.conn().prepare(&sql)?;
        let rows = if include_expired {
            stmt.query_map([], row_to_runner_override)?
                .collect::<rusqlite::Result<Vec<_>>>()?
        } else {
            stmt.query_map(
                rusqlite::named_params! {":now": now},
                row_to_runner_override,
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?
        };
        Ok(rows)
    }

    pub(crate) fn active_build_runner_override_tx(
        conn: &Connection,
        build_id: &str,
        scope: &str,
        now: &str,
    ) -> Result<Option<BuildRunnerOverride>> {
        conn.query_row(
            &format!(
                "{BUILD_OVERRIDE_SELECT_SQL}
                 WHERE o.build_id = :build AND o.scope = :scope AND {ACTIVE_BUILD_OVERRIDE_SQL}"
            ),
            rusqlite::named_params! {":build": build_id, ":scope": scope, ":now": now},
            row_to_build_runner_override,
        )
        .optional()
        .map_err(Into::into)
    }

    fn get_build_runner_override_tx(
        conn: &Connection,
        build_id: &str,
        scope: &str,
    ) -> Result<Option<BuildRunnerOverride>> {
        conn.query_row(
            &format!("{BUILD_OVERRIDE_SELECT_SQL} WHERE o.build_id = ?1 AND o.scope = ?2"),
            params![build_id, scope],
            row_to_build_runner_override,
        )
        .optional()
        .map_err(Into::into)
    }

    fn build_runner_overrides_tx(
        conn: &Connection,
        build_id: Option<&str>,
        active_at: Option<&str>,
    ) -> Result<Vec<BuildRunnerOverride>> {
        let mut sql =
            format!("{BUILD_OVERRIDE_SELECT_SQL} WHERE (:build IS NULL OR o.build_id = :build)");
        if active_at.is_some() {
            sql.push_str(&format!(" AND {ACTIVE_BUILD_OVERRIDE_SQL}"));
        }
        sql.push_str(" ORDER BY b.slug ASC, o.scope ASC");
        let mut stmt = conn.prepare(&sql)?;
        let rows = if let Some(now) = active_at {
            stmt.query_map(
                rusqlite::named_params! {":build": build_id, ":now": now},
                row_to_build_runner_override,
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?
        } else {
            stmt.query_map(
                rusqlite::named_params! {":build": build_id},
                row_to_build_runner_override,
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?
        };
        Ok(rows)
    }

    /// Lists per-build overrides (all builds when `build_id` is `None`) ordered by build slug then
    /// scope; `include_expired = false` returns only active rows.
    pub fn list_build_runner_overrides(
        &self,
        build_id: Option<&str>,
        include_expired: bool,
    ) -> Result<Vec<BuildRunnerOverride>> {
        let now = super::now_rfc3339();
        Self::build_runner_overrides_tx(
            self.conn(),
            build_id,
            (!include_expired).then_some(now.as_str()),
        )
    }

    /// Active (`queued` / `running`) specialist jobs carrying a per-spawn request, ordered by build
    /// slug then creation, each with its build and (for a launched job) its turn row.
    pub fn list_active_spawn_overrides(
        &self,
        build_id: Option<&str>,
    ) -> Result<Vec<ActiveSpawnOverride>> {
        let jobs = {
            let mut stmt = self.conn().prepare(
                "SELECT j.* FROM specialist_jobs j JOIN builds b ON b.id = j.build_id
                 WHERE j.status IN ('queued', 'running') AND j.spawn_override IS NOT NULL
                   AND (?1 IS NULL OR j.build_id = ?1)
                 ORDER BY b.slug ASC, j.created_at ASC, j.rowid ASC",
            )?;
            stmt.query_map(params![build_id], super::queries::row_to_specialist_job)?
                .collect::<rusqlite::Result<Vec<_>>>()?
        };
        let mut out = Vec::with_capacity(jobs.len());
        for job in jobs {
            if job.spawn_override.is_none() {
                continue;
            }
            let Some(build) = self.get_build_by_slug(&job.build_id)? else {
                continue;
            };
            let turn = match job.turn_id.as_deref() {
                Some(t) => Self::get_turn_run_tx(self.conn(), t)?,
                None => None,
            };
            out.push(ActiveSpawnOverride { job, build, turn });
        }
        Ok(out)
    }

    /// Returns the active Director fallback hold lease, if any.
    pub fn director_fallback_hold(&self) -> Result<Option<Lease>> {
        self.get_active_lease(DIRECTOR_FALLBACK_HOLD_LEASE)
    }

    // --- Tx helpers shared with the failure transitions ---

    pub(crate) fn put_lease_tx(
        tx: &Transaction<'_>,
        resource: &str,
        holder: &str,
        expires_at: &str,
        now: &str,
    ) -> Result<()> {
        tx.execute(
            "INSERT INTO leases (resource, holder, expires_at, acquired_at) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(resource) DO UPDATE SET holder = excluded.holder,
                 expires_at = excluded.expires_at, acquired_at = excluded.acquired_at",
            params![resource, holder, expires_at, now],
        )?;
        Ok(())
    }

    pub(crate) fn release_lease_tx(
        tx: &Transaction<'_>,
        resource: &str,
        holder: Option<&str>,
    ) -> Result<usize> {
        let resource = super::instances::lease_key(tx, resource)?;
        Ok(match holder {
            Some(h) => tx.execute(
                "DELETE FROM leases WHERE resource = ?1 AND holder = ?2",
                params![resource, h],
            )?,
            None => tx.execute("DELETE FROM leases WHERE resource = ?1", params![resource])?,
        })
    }

    pub(crate) fn set_timer_tx(
        tx: &Transaction<'_>,
        target: &str,
        channel_id: &str,
        note: &str,
        fire_at: &str,
        now: &str,
    ) -> Result<String> {
        let id = format!("tmr_{}", &uuid::Uuid::new_v4().simple().to_string()[..12]);
        tx.execute(
            "INSERT INTO timers (id, target, channel_id, note, fire_at, status, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, 'pending', ?6)",
            params![id, target, channel_id, note, fire_at, now],
        )?;
        Ok(id)
    }

    pub(crate) fn requeue_running_wakes_tx(tx: &Transaction<'_>, ids: &[i64]) -> Result<usize> {
        let mut n = 0;
        for id in ids {
            n += tx.execute(
                "UPDATE wakes SET status = 'pending', claimed_by_turn_id = NULL
                 WHERE id = ?1 AND status = 'running'",
                params![id],
            )?;
        }
        Ok(n)
    }

    pub(crate) fn complete_wakes_tx(tx: &Transaction<'_>, ids: &[i64], now: &str) -> Result<()> {
        for id in ids {
            tx.execute(
                "UPDATE wakes SET status = 'done', processed_at = ?2 WHERE id = ?1",
                params![id, now],
            )?;
        }
        Ok(())
    }

    pub(crate) fn insert_wake_tx(
        tx: &Transaction<'_>,
        target: &str,
        reason: &str,
        channel_id: Option<&str>,
        message_id: Option<i64>,
        now: &str,
    ) -> Result<i64> {
        tx.execute(
            "INSERT INTO wakes (target, reason, channel_id, message_id, status, created_at)
             VALUES (?1, ?2, ?3, ?4, 'pending', ?5)",
            params![target, reason, channel_id, message_id, now],
        )?;
        Ok(tx.last_insert_rowid())
    }

    /// Requeues claimed wakes (`running` -> `pending`) and releases a holder-checked lease in one
    /// transaction. Used when a dispatcher must back out of a claimed launch.
    pub fn requeue_wakes_and_release_lease(
        &mut self,
        wake_ids: &[i64],
        lease_key: &str,
        holder: &str,
    ) -> Result<usize> {
        let tx = self.write_tx()?;
        let n = Self::requeue_running_wakes_tx(&tx, wake_ids)?;
        Self::release_lease_tx(&tx, lease_key, Some(holder))?;
        tx.commit()?;
        Ok(n)
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn insert_turn_run_tx(
        tx: &Transaction<'_>,
        id: &str,
        actor: &str,
        build_id: Option<&str>,
        runner: &str,
        model: Option<&str>,
        started_at: &str,
        transcript_path: &str,
        override_scope: Option<&str>,
        runner_args: Option<&str>,
        override_layers: Option<&str>,
    ) -> Result<()> {
        tx.execute(
            "INSERT INTO turn_runs (id, actor, build_id, runner, model, started_at, transcript_path,
                                    override_scope, runner_args, override_layers)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![
                id,
                actor,
                build_id,
                runner,
                model,
                started_at,
                transcript_path,
                override_scope,
                runner_args,
                override_layers
            ],
        )?;
        Ok(())
    }

    pub(crate) fn get_turn_run_tx(conn: &Connection, id: &str) -> Result<Option<TurnRun>> {
        conn.query_row(
            "SELECT * FROM turn_runs WHERE id = ?1",
            params![id],
            super::queries::row_to_turn_run,
        )
        .optional()
        .map_err(Into::into)
    }

    /// Raw holder of the active (unexpired at `now`) Director fallback hold lease, if any. A hold
    /// placed by a GaveUp transition is held by `timer:<cooldown-timer-id>`; other holders are
    /// returned unchanged so callers can tell "no active hold" apart from "active, not a timer".
    #[cfg(test)]
    pub(crate) fn active_fallback_hold_holder(
        conn: &Connection,
        now: &str,
    ) -> Result<Option<String>> {
        conn.query_row(
            "SELECT holder FROM leases WHERE resource = ?1 AND expires_at > ?2",
            params![DIRECTOR_FALLBACK_HOLD_LEASE, now],
            |r| r.get(0),
        )
        .optional()
        .map_err(Into::into)
    }

    /// Lifts an active Director fallback hold inside `tx`: deletes the hold lease and cancels the
    /// cooldown timer named by its `timer:<id>` holder. Returns `None` when no hold is active,
    /// otherwise `Some(cancelled_timer_id)`. The caller enqueues the re-wake.
    fn lift_director_fallback_hold_tx(
        tx: &Transaction<'_>,
        now: &str,
        scope: &str,
    ) -> Result<Option<Option<String>>> {
        let key = format!("{scope}:fallback-hold");
        let Some(holder): Option<String> = tx
            .query_row(
                "SELECT holder FROM leases WHERE resource=? AND expires_at>?",
                params![key, now],
                |r| r.get(0),
            )
            .optional()?
        else {
            return Ok(None);
        };
        Self::release_lease_tx(tx, &key, None)?;
        let mut cancelled = None;
        if let Some(timer_id) = holder.strip_prefix("timer:") {
            let n = tx.execute(
                "UPDATE timers SET status = 'cancelled' WHERE id = ?1 AND status = 'pending'",
                params![timer_id],
            )?;
            if n > 0 {
                cancelled = Some(timer_id.to_string());
            }
        }
        Ok(Some(cancelled))
    }

    // --- Mutations ---

    /// Sets (upserts) a human/Director override in one IMMEDIATE transaction: replaces any prior
    /// row for the scope (including a pending system failover row), bumps the scope revision,
    /// lifts an active Director fallback hold when `scope == director`, and posts one
    /// wake-suppressed `#general` notice.
    pub fn set_runner_override(
        &mut self,
        new: &NewRunnerOverride,
        actor: &str,
    ) -> Result<SetOverrideOutcome> {
        let now_dt = Utc::now();
        let now = now_dt.to_rfc3339();
        if new.ttl_seconds <= 0 {
            bail!("override ttl must be > 0 seconds, got {}", new.ttl_seconds);
        }
        let expires_at = Some(rfc3339_plus_seconds(now_dt, new.ttl_seconds)?);
        let args_json = if new.args.is_empty() {
            None
        } else {
            Some(serde_json::to_string(&new.args)?)
        };

        let tx = self.write_tx()?;
        let mut new = new.clone();
        new.scope = super::instances::canonical(&tx, &new.scope)?;
        let previous = Self::get_runner_override_tx(&tx, &new.scope)?;
        tx.execute(
            "INSERT INTO runner_overrides
                 (scope, runner, model, args_json, expires_at, set_by, reason, created_at,
                  source_turn_id, activated_at, pending_ttl_seconds)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, NULL, ?8, NULL)
             ON CONFLICT(scope) DO UPDATE SET
                 runner = excluded.runner, model = excluded.model, args_json = excluded.args_json,
                 expires_at = excluded.expires_at, set_by = excluded.set_by,
                 reason = excluded.reason, created_at = excluded.created_at,
                 source_turn_id = NULL, activated_at = excluded.activated_at,
                 pending_ttl_seconds = NULL",
            params![
                new.scope, new.runner, new.model, args_json, expires_at, actor, new.reason, now
            ],
        )?;
        Self::bump_runner_override_rev_tx(&tx, &new.scope)?;
        let override_row = Self::get_runner_override_tx(&tx, &new.scope)?
            .context("override missing immediately after upsert")?;

        let hold_timer =
            if super::instances::lookup(&tx, &new.scope)?.is_some_and(|i| i.kind == "director") {
                Self::lift_director_fallback_hold_tx(&tx, &now, &new.scope)?
            } else {
                None
            };

        let superseded_pending = previous.as_ref().is_some_and(RunnerOverride::is_pending);
        let mut body = format!(
            "Runner override set by `{actor}`: `{}` → {}; {}.",
            new.scope,
            describe_runner(&new.runner, new.model.as_deref(), &new.args),
            describe_expiry(&override_row)
        );
        if !new.reason.is_empty() {
            body.push_str(&format!(" Reason: {}", new.reason));
        }
        if let Some(prev) = &previous {
            if prev.is_pending() {
                body.push_str(&format!(" Note: {}.", pending_supersede_phrase(prev)));
            } else {
                body.push_str(&format!(
                    " Replaced {} set by `{}`.",
                    describe_runner(&prev.runner, prev.model.as_deref(), &prev.args),
                    prev.set_by
                ));
            }
        }
        let hold_lift = Self::finish_hold_lift(hold_timer, &mut body);
        let notice = Self::post_override_notice_tx(&tx, &body, Some(&new.scope), None)?;
        let hold_lift =
            Self::attach_hold_lift_wake_tx(&tx, hold_lift, notice.id, &now, &new.scope)?;
        tx.commit()?;
        Ok(SetOverrideOutcome {
            override_row,
            previous,
            superseded_pending,
            hold_lifted: hold_lift.is_some(),
            hold_lift,
            notice_id: notice.id,
        })
    }

    /// Sets (upserts) a per-build partial override in one IMMEDIATE transaction. The build is
    /// re-read inside the transaction and a missing, `merged` or `aborted` build is refused, so a
    /// concurrent finish or prune cannot interleave. No revision counter is bumped (only the
    /// Director has a failover CAS; launch-time `RunnerChanged` covers races) and the Director
    /// fallback hold is never touched. Posts one wake-suppressed `#general` notice.
    pub fn set_build_runner_override(
        &mut self,
        new: &NewBuildRunnerOverride,
        actor: &str,
    ) -> Result<SetBuildOverrideOutcome> {
        self.set_build_runner_override_config(new, actor, &crate::config::Config::default())
    }

    pub fn set_build_runner_override_config(
        &mut self,
        new: &NewBuildRunnerOverride,
        actor: &str,
        config: &crate::config::Config,
    ) -> Result<SetBuildOverrideOutcome> {
        if config.custom_specialist(&new.scope).is_none() {
            crate::runner_overrides::validate_build_override_scope(&new.scope)?;
        }
        new.partial.validate()?;
        let now_dt = Utc::now();
        let now = now_dt.to_rfc3339();
        let expires_at = match new.ttl_seconds {
            Some(ttl) if ttl <= 0 => bail!("override ttl must be > 0 seconds, got {ttl}"),
            Some(ttl) => Some(rfc3339_plus_seconds(now_dt, ttl)?),
            None => None,
        };
        let args_json = new
            .partial
            .args
            .as_ref()
            .map(serde_json::to_string)
            .transpose()?;

        let tx = self.write_tx()?;
        let build: Option<(String, String)> = tx
            .query_row(
                "SELECT slug, status FROM builds WHERE id = ?1",
                params![new.build_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((slug, status)) = build else {
            bail!("build not found: {}", new.build_id);
        };
        if matches!(status.as_str(), "merged" | "aborted") {
            bail!("build `{slug}` is {status}; per-build runner overrides need an active build");
        }
        let previous = Self::get_build_runner_override_tx(&tx, &new.build_id, &new.scope)?;
        tx.execute(
            "INSERT INTO build_runner_overrides
                 (build_id, scope, runner, model, args_json, expires_at, set_by, reason, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
             ON CONFLICT(build_id, scope) DO UPDATE SET
                 runner = excluded.runner, model = excluded.model, args_json = excluded.args_json,
                 expires_at = excluded.expires_at, set_by = excluded.set_by,
                 reason = excluded.reason, created_at = excluded.created_at",
            params![
                new.build_id,
                new.scope,
                new.partial.runner,
                new.partial.model,
                args_json,
                expires_at,
                actor,
                new.reason,
                now
            ],
        )?;
        let override_row = Self::get_build_runner_override_tx(&tx, &new.build_id, &new.scope)?
            .context("build override missing immediately after upsert")?;
        let mut body = format!(
            "Runner override set by `{actor}` for build `{slug}`: `{}` → {}; {}.",
            new.scope,
            new.partial.describe(),
            describe_build_expiry(&override_row)
        );
        if !new.reason.is_empty() {
            body.push_str(&format!(" Reason: {}", new.reason));
        }
        if let Some(prev) = &previous {
            body.push_str(&format!(
                " Replaced {} set by `{}`.",
                prev.partial().describe(),
                prev.set_by
            ));
        }
        let notice = Self::post_override_notice_tx(&tx, &body, None, Some(&new.build_id))?;
        tx.commit()?;
        Ok(SetBuildOverrideOutcome {
            override_row,
            previous,
            notice_id: notice.id,
        })
    }

    /// Deletes `rows` from `build_runner_overrides` and posts one wake-free notice per row.
    fn clear_build_rows_tx(
        tx: &Transaction<'_>,
        rows: &[BuildRunnerOverride],
        actor: &str,
        notice_ids: &mut Vec<i64>,
    ) -> Result<()> {
        for r in rows {
            tx.execute(
                "DELETE FROM build_runner_overrides WHERE build_id = ?1 AND scope = ?2",
                params![r.build_id, r.scope],
            )?;
            let body = format!(
                "Runner override cleared by `{actor}` for build `{}`: `{}` (was {}, set by `{}`).",
                r.build,
                r.scope,
                r.partial().describe(),
                r.set_by
            );
            notice_ids.push(Self::post_override_notice_tx(tx, &body, None, Some(&r.build_id))?.id);
        }
        Ok(())
    }

    /// Clears overrides in one IMMEDIATE transaction: deletes the requested rows (pending rows
    /// included), bumps each explicitly cleared scope's revision exactly once even when it had no
    /// row (`All` bumps every row's scope plus `director`), lifts an active Director fallback hold when
    /// `director` is in scope (even if no `director` row exists), and posts one wake-suppressed
    /// `#general` notice per cleared scope (or one hold-lift notice when nothing was cleared).
    ///
    /// `All` also deletes every per-build row in the same transaction. `BuildScopes` / `BuildAll`
    /// delete only that build's rows: no revision bump, no hold lift, no wake.
    pub fn clear_runner_overrides(
        &mut self,
        target: &ClearOverrides,
        actor: &str,
    ) -> Result<ClearOverrideOutcome> {
        let now = Utc::now().to_rfc3339();
        let tx = self.write_tx()?;
        if let ClearOverrides::BuildScopes { build_id, .. }
        | ClearOverrides::BuildAll { build_id } = target
        {
            let rows = match target {
                ClearOverrides::BuildScopes { scopes, .. } => {
                    let mut rows = Vec::new();
                    for sc in scopes {
                        if let Some(r) = Self::get_build_runner_override_tx(&tx, build_id, sc)? {
                            rows.push(r);
                        }
                    }
                    rows
                }
                _ => Self::build_runner_overrides_tx(&tx, Some(build_id), None)?,
            };
            let mut notice_ids = Vec::new();
            Self::clear_build_rows_tx(&tx, &rows, actor, &mut notice_ids)?;
            tx.commit()?;
            return Ok(ClearOverrideOutcome {
                cleared: Vec::new(),
                cleared_build: rows,
                superseded_pending: false,
                hold_lifted: false,
                hold_lift: None,
                notice_ids,
            });
        }
        let canonical;
        let target = if let ClearOverrides::Scopes(scopes) = target {
            let mut ids = Vec::new();
            for scope in scopes {
                let id = super::instances::canonical(&tx, scope)?;
                if !ids.contains(&id) {
                    ids.push(id)
                }
            }
            canonical = ClearOverrides::Scopes(ids);
            &canonical
        } else {
            target
        };
        let rows = match target {
            ClearOverrides::All => {
                let mut stmt = tx.prepare("SELECT * FROM runner_overrides ORDER BY scope ASC")?;
                stmt.query_map([], row_to_runner_override)?
                    .collect::<rusqlite::Result<Vec<_>>>()?
            }
            ClearOverrides::Scopes(scopes) => {
                let mut rows = Vec::new();
                for sc in scopes {
                    if let Some(r) = Self::get_runner_override_tx(&tx, sc)? {
                        rows.push(r);
                    }
                }
                rows
            }
            ClearOverrides::BuildScopes { .. } | ClearOverrides::BuildAll { .. } => {
                unreachable!("per-build clears return above")
            }
        };
        for r in &rows {
            tx.execute(
                "DELETE FROM runner_overrides WHERE scope = ?1",
                params![r.scope],
            )?;
        }
        // Every explicitly cleared scope's revision is bumped exactly once, whether or not a row
        // existed: an explicit clear is a selection change, so a primary Director turn that fails
        // after `ab runner clear director` resolves to Superseded rather than failing over.
        // `--all` bumps every cleared row's scope plus `director`.
        let mut bump_scopes: BTreeSet<String> = rows.iter().map(|r| r.scope.clone()).collect();
        match target {
            ClearOverrides::All => {
                bump_scopes.extend(
                    tx.prepare("SELECT id FROM instances WHERE kind='director'")?
                        .query_map([], |r| r.get::<_, String>(0))?
                        .collect::<rusqlite::Result<Vec<_>>>()?,
                );
            }
            ClearOverrides::Scopes(scopes) => bump_scopes.extend(scopes.iter().cloned()),
            ClearOverrides::BuildScopes { .. } | ClearOverrides::BuildAll { .. } => {}
        }
        for scope in &bump_scopes {
            Self::bump_runner_override_rev_tx(&tx, scope)?;
        }
        let mut notice_ids = Vec::new();
        let mut hold_lift = None;
        let mut holds = std::collections::BTreeMap::new();
        for scope in &bump_scopes {
            if super::instances::lookup(&tx, scope)?.is_some_and(|i| i.kind == "director")
                && let Some(timer) = Self::lift_director_fallback_hold_tx(&tx, &now, scope)?
            {
                holds.insert(scope, timer);
            }
        }
        for r in &rows {
            let mut body = format!(
                "Runner override cleared by `{actor}`: `{}` (was {}, set by `{}`).",
                r.scope,
                describe_runner(&r.runner, r.model.as_deref(), &r.args),
                r.set_by
            );
            if r.is_pending() {
                body.push_str(&format!(" Note: {}.", pending_supersede_phrase(r)));
            }
            let lift_here = holds.remove(&r.scope);
            let lift = Self::finish_hold_lift(lift_here, &mut body);
            let notice = Self::post_override_notice_tx(&tx, &body, Some(&r.scope), None)?;
            notice_ids.push(notice.id);
            if let Some(l) = Self::attach_hold_lift_wake_tx(&tx, lift, notice.id, &now, &r.scope)? {
                hold_lift = Some(l);
            }
        }
        for (scope, timer) in holds {
            let mut body = format!("Director fallback hold cleared by `{actor}`.");
            let lift = Self::finish_hold_lift(Some(timer), &mut body);
            let notice = Self::post_override_notice_tx(&tx, &body, Some(scope), None)?;
            notice_ids.push(notice.id);
            hold_lift = Self::attach_hold_lift_wake_tx(&tx, lift, notice.id, &now, scope)?;
        }
        let cleared_build = if matches!(target, ClearOverrides::All) {
            let build_rows = Self::build_runner_overrides_tx(&tx, None, None)?;
            Self::clear_build_rows_tx(&tx, &build_rows, actor, &mut notice_ids)?;
            build_rows
        } else {
            Vec::new()
        };
        tx.commit()?;
        let superseded_pending = rows.iter().any(RunnerOverride::is_pending);
        Ok(ClearOverrideOutcome {
            cleared: rows,
            cleared_build,
            superseded_pending,
            hold_lifted: hold_lift.is_some(),
            hold_lift,
            notice_ids,
        })
    }

    /// Deletes every activated override whose `expires_at <= now` and posts one wake-suppressed
    /// expiry notice per row, in one transaction. Pending rows are never pruned and expiry never
    /// bumps a scope revision.
    pub fn prune_expired_runner_overrides(&mut self) -> Result<Vec<RunnerOverride>> {
        let now = super::now_rfc3339();
        let tx = self.write_tx()?;
        let rows = {
            let mut stmt = tx.prepare(&format!(
                "SELECT * FROM runner_overrides WHERE {PRUNABLE_OVERRIDE_SQL} ORDER BY scope ASC"
            ))?;
            stmt.query_map(
                rusqlite::named_params! {":now": now},
                row_to_runner_override,
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?
        };
        for r in &rows {
            tx.execute(
                "DELETE FROM runner_overrides WHERE scope = ?1",
                params![r.scope],
            )?;
            let mut body = format!(
                "Runner override expired: `{}` → {} (set by `{}`, expired at {}).",
                r.scope,
                describe_runner(&r.runner, r.model.as_deref(), &r.args),
                r.set_by,
                r.expires_at.as_deref().unwrap_or("?")
            );
            if !r.reason.is_empty() {
                body.push_str(&format!(" Reason was: {}", r.reason));
            }
            Self::post_override_notice_tx(&tx, &body, Some(&r.scope), None)?;
        }
        // Per-build rows: a finished build's rows are never consulted again, so they are removed
        // silently (the turn history keeps the provenance); expired rows get a notice.
        tx.execute(
            "DELETE FROM build_runner_overrides
             WHERE build_id IN (SELECT id FROM builds WHERE status IN ('merged', 'aborted'))",
            [],
        )?;
        let expired_build = {
            let mut stmt = tx.prepare(&format!(
                "{BUILD_OVERRIDE_SELECT_SQL}
                 WHERE o.expires_at IS NOT NULL AND o.expires_at <= :now
                 ORDER BY b.slug ASC, o.scope ASC"
            ))?;
            stmt.query_map(
                rusqlite::named_params! {":now": now},
                row_to_build_runner_override,
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?
        };
        for r in &expired_build {
            tx.execute(
                "DELETE FROM build_runner_overrides WHERE build_id = ?1 AND scope = ?2",
                params![r.build_id, r.scope],
            )?;
            let mut body = format!(
                "Runner override expired for build `{}`: `{}` → {} (set by `{}`, expired at {}).",
                r.build,
                r.scope,
                r.partial().describe(),
                r.set_by,
                r.expires_at.as_deref().unwrap_or("?")
            );
            if !r.reason.is_empty() {
                body.push_str(&format!(" Reason was: {}", r.reason));
            }
            Self::post_override_notice_tx(&tx, &body, None, Some(&r.build_id))?;
        }
        tx.commit()?;
        Ok(rows)
    }

    // --- Launch capture ---

    /// Resolves the effective runner for `role` at `launch` inside `tx`, activating a pending
    /// Director failover row (`activated_at = launch`, `expires_at = launch + pending_ttl`) under a
    /// revision CAS. Activation does not bump the revision.
    pub(crate) fn capture_effective_runner_tx(
        tx: &Transaction<'_>,
        target: &RunnerTarget<'_>,
        config_runner: &ResolvedRoleRunner,
        launch: DateTime<Utc>,
    ) -> Result<(EffectiveRunner, bool)> {
        Self::resolve_effective_runner(tx, target, config_runner, launch, true)
    }

    /// Read-only preview of the runner a launch of `role` would capture right now (a pending
    /// Director failover row is selected but not activated). Dispatch uses it to compose the
    /// launch (resume eligibility compares the *effective* runner); the launch transaction
    /// re-captures and refuses if the selection changed in between.
    pub fn preview_effective_runner(
        &self,
        target: &RunnerTarget<'_>,
        config_runner: &ResolvedRoleRunner,
    ) -> Result<EffectiveRunner> {
        Self::resolve_effective_runner(self.conn(), target, config_runner, Utc::now(), false)
            .map(|(effective, _)| effective)
    }

    /// Precedence fold (ADR 009 amendment): the repo-wide first match over
    /// [`scopes_for_role`] (applied wholesale), then the per-build `default` row, the per-build
    /// role row and the per-spawn request, each applied with [`apply_partial`]. The Director
    /// consults only the repo-wide `director` scope.
    fn resolve_effective_runner(
        tx: &Connection,
        target: &RunnerTarget<'_>,
        config_runner: &ResolvedRoleRunner,
        launch: DateTime<Utc>,
        activate: bool,
    ) -> Result<(EffectiveRunner, bool)> {
        let role = target.role;
        let launch_at = launch.to_rfc3339();
        let binding = super::instances::lookup(tx, role)?.filter(|i| i.kind == "director");
        let project = binding.is_some();
        let role = binding.as_ref().map_or(role, |i| i.id.as_str());
        let scopes = if project {
            vec![role.to_owned()]
        } else {
            scopes_for_role(role)
        };
        let scope_rev = Self::runner_override_rev_tx(tx, &scopes[0])?;
        let mut selected = None;
        for sc in &scopes {
            if let Some(o) = Self::active_runner_override_tx(tx, sc, &launch_at)? {
                selected = Some(o);
                break;
            }
        }
        let mut activated = false;
        if activate
            && project
            && let Some(o) = selected.as_mut()
            && o.is_pending()
        {
            let ttl = o
                .pending_ttl_seconds
                .context("pending director override is missing pending_ttl_seconds")?;
            let ttl = i64::try_from(ttl).context("pending_ttl_seconds out of range")?;
            let expires_at = rfc3339_plus_seconds(launch, ttl)?;
            let changed = tx.execute(
                "UPDATE runner_overrides
                    SET activated_at = ?1, expires_at = ?2
                  WHERE scope = ?6 AND activated_at IS NULL AND source_turn_id IS ?3
                    AND COALESCE((SELECT value FROM counters WHERE name = ?4), 0) = ?5",
                params![
                    launch_at,
                    expires_at,
                    o.source_turn_id,
                    runner_override_rev_counter(role),
                    scope_rev,
                    role
                ],
            )?;
            if changed != 1 {
                bail!(
                    "launch raced: pending director override changed before activation (rev {scope_rev})"
                );
            }
            o.activated_at = Some(launch_at.clone());
            o.expires_at = Some(expires_at);
            activated = true;
        }
        let (mut runner, source) = apply_override(config_runner, selected.as_ref());
        let mut build_overrides = Vec::new();
        let mut spawn_override = None;
        if !project {
            if let Some(build_id) = target.build_id {
                for scope in [DEFAULT_SCOPE, role] {
                    if let Some(row) =
                        Self::active_build_runner_override_tx(tx, build_id, scope, &launch_at)?
                    {
                        runner = apply_partial(&runner, &row.partial());
                        build_overrides.push(row);
                    }
                }
            }
            if let Some(spawn) = target.spawn.filter(|s| !s.is_empty()) {
                runner = apply_partial(&runner, spawn);
                spawn_override = Some(spawn.clone());
            }
        }
        Ok((
            EffectiveRunner {
                runner,
                source,
                selected_override: selected,
                scope_rev,
                build_overrides,
                spawn_override,
            },
            activated,
        ))
    }

    /// Atomically resolves the effective runner (override precedence + provenance), activates a
    /// pending Director failover row if it is the selection, and inserts the `turn_runs` row with
    /// `started_at = launch_at` — all in one IMMEDIATE transaction. Used by every headless
    /// dispatch site.
    pub fn begin_turn_launch(&mut self, req: &LaunchRequest<'_>) -> Result<LaunchCapture> {
        let tx = self.write_tx()?;
        let launch = Utc::now();
        let launch_at = launch.to_rfc3339();
        let (effective, activated) =
            Self::capture_effective_runner_tx(&tx, &req.target, req.config_runner, launch)?;
        let runner_args = runner_args_json(&effective.runner.args);
        let layers = effective.layers().map(|l| l.to_json());
        Self::insert_turn_run_tx(
            &tx,
            req.turn_id,
            req.actor,
            req.build_id,
            &effective.runner.runner,
            effective.runner.model.as_deref(),
            &launch_at,
            req.transcript_rel,
            effective.override_scope(),
            runner_args.as_deref(),
            layers.as_deref(),
        )?;
        let turn_run = Self::get_turn_run_tx(&tx, req.turn_id)?
            .context("turn_run missing immediately after insert")?;
        tx.commit()?;
        Ok(LaunchCapture {
            turn_run,
            effective,
            activated,
        })
    }

    /// Same capture as [`Board::begin_turn_launch`] for the interactive `ab director` session
    /// (no `turn_runs` row): honours the `director` override and activates a pending failover row
    /// (the "first Director launch"), but never fails over.
    ///
    /// `launch` runs inside the same write transaction with the captured runner; the
    /// activation commits only if it returns `Ok`. A `launch` error drops the transaction, which
    /// rolls back, so a pending row stays pending (no `activated_at`/`expires_at`, no revision
    /// bump) and its cooldown TTL does not start.
    ///
    /// Contract: if the commit itself fails, the transaction is disposed of (rusqlite attempts a
    /// rollback) before `T` is dropped, and `T` is dropped before this returns — so `T`'s `Drop`
    /// must undo the launch.
    pub fn capture_interactive_director_launch_with<T>(
        &mut self,
        config_runner: &ResolvedRoleRunner,
        launch: impl FnOnce(&EffectiveRunner) -> Result<T>,
    ) -> Result<(EffectiveRunner, bool, T)> {
        self.capture_interactive_director_launch_with_commit(config_runner, launch, |tx| {
            Ok(tx.commit()?)
        })
    }

    /// [`Board::capture_interactive_director_launch_with`] with an injectable commit step: a
    /// fault-injection seam for tests. Production always commits with `tx.commit()`.
    #[doc(hidden)]
    pub fn capture_interactive_director_launch_with_commit<T>(
        &mut self,
        config_runner: &ResolvedRoleRunner,
        launch: impl FnOnce(&EffectiveRunner) -> Result<T>,
        commit: impl FnOnce(Transaction<'_>) -> Result<()>,
    ) -> Result<(EffectiveRunner, bool, T)> {
        self.capture_project_launch("director", config_runner, launch, commit)
    }
    pub(crate) fn capture_project_launch<T>(
        &mut self,
        name: &str,
        config_runner: &ResolvedRoleRunner,
        launch: impl FnOnce(&EffectiveRunner) -> Result<T>,
        commit: impl FnOnce(Transaction<'_>) -> Result<()>,
    ) -> Result<(EffectiveRunner, bool, T)> {
        let tx = self.write_tx()?;
        let (effective, activated) = Self::capture_effective_runner_tx(
            &tx,
            &RunnerTarget::repo(name),
            config_runner,
            Utc::now(),
        )?;
        // On error `tx` is dropped here, rolling back the activation.
        let value = launch(&effective)?;
        if let Err(err) = commit(tx) {
            // `commit` consumed (and thereby disposed of) the transaction; only now undo the
            // launch.
            drop(value);
            return Err(err.context("failed to commit interactive director activation"));
        }
        Ok((effective, activated, value))
    }

    // --- Notice helpers ---

    pub(crate) fn post_override_notice_tx(
        tx: &Transaction<'_>,
        body: &str,
        scope: Option<&str>,
        build_id: Option<&str>,
    ) -> Result<Message> {
        let recipient = scope
            .map(|name| super::instances::lookup(tx, name))
            .transpose()?
            .flatten()
            .filter(|i| matches!(i.kind.as_str(), "director" | "reactive"));
        Self::insert_message_tx(
            tx,
            OVERRIDE_NOTICE_CHANNEL,
            None,
            "system",
            body,
            &[],
            PostOptions {
                recipient: recipient.as_ref().map(|i| i.id.as_str()),
                build_id,
                ..override_notice_options()
            },
        )
    }

    fn finish_hold_lift(lifted: Option<Option<String>>, body: &mut String) -> Option<HoldLift> {
        lifted.map(|timer| {
            let lift = HoldLift {
                cancelled_timer_id: timer,
                wake_id: 0,
            };
            body.push(' ');
            body.push_str(&hold_lift_phrase(&lift));
            lift
        })
    }

    fn attach_hold_lift_wake_tx(
        tx: &Transaction<'_>,
        lift: Option<HoldLift>,
        notice_id: i64,
        now: &str,
        scope: &str,
    ) -> Result<Option<HoldLift>> {
        let Some(mut lift) = lift else {
            return Ok(None);
        };
        lift.wake_id = Self::insert_wake_tx(
            tx,
            scope,
            FALLBACK_HOLD_LIFTED_WAKE_REASON,
            Some(OVERRIDE_NOTICE_CHANNEL),
            Some(notice_id),
            now,
        )?;
        Ok(Some(lift))
    }
}

/// `turn_runs.runner_args` value: the JSON array, or `None` for no args.
pub(crate) fn runner_args_json(args: &[String]) -> Option<String> {
    (!args.is_empty()).then(|| serde_json::to_string(args).expect("args serialize"))
}

/// True when `o` is the runtime's automatic Director failover override.
pub fn is_system_director_override(o: &RunnerOverride) -> bool {
    o.set_by == SYSTEM_SET_BY
}

#[cfg(test)]
mod tests {
    use rusqlite::Connection;
    use tempfile::TempDir;

    use super::*;
    use crate::board::Board;
    use crate::runner_overrides::RunnerTarget;

    fn temp_board() -> (TempDir, Board) {
        let dir = TempDir::new().expect("tempdir");
        let board = Board::open_and_init(&dir.path().join("board.db")).expect("open_and_init");
        (dir, board)
    }

    fn cfg_runner(runner: &str, model: Option<&str>) -> ResolvedRoleRunner {
        ResolvedRoleRunner {
            runner: runner.into(),
            model: model.map(str::to_string),
            args: vec!["--cfg".into()],
        }
    }

    fn new_override(scope: &str, runner: &str, ttl: i64) -> NewRunnerOverride {
        NewRunnerOverride {
            scope: scope.into(),
            runner: runner.into(),
            model: None,
            args: Vec::new(),
            ttl_seconds: ttl,
            reason: format!("reason-{scope}"),
        }
    }

    fn general_system_messages(board: &Board) -> Vec<String> {
        board
            .read_messages(Some("general"), None, None, 1000)
            .unwrap()
            .into_iter()
            .filter(|m| m.author == "system")
            .map(|m| m.body)
            .collect()
    }

    fn wakes_for(board: &Board, target: &str) -> Vec<(String, String)> {
        let mut stmt = board
            .conn()
            .prepare("SELECT reason, status FROM wakes WHERE target = ?1 ORDER BY id")
            .unwrap();
        stmt.query_map(params![target], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    }

    /// Inserts a pending system Director failover row plus a revision bump, as FailedOver does.
    fn insert_pending_director(board: &mut Board, runner: &str, ttl: u64, source_turn: &str) {
        let tx = board.write_tx().unwrap();
        tx.execute(
            "INSERT INTO runner_overrides (scope, runner, model, args_json, expires_at, set_by, reason,
                 created_at, source_turn_id, activated_at, pending_ttl_seconds)
             VALUES ('director', ?1, NULL, NULL, NULL, 'system', 'auto-failover', ?2, ?3, NULL, ?4)",
            params![runner, super::super::now_rfc3339(), source_turn, ttl as i64],
        )
        .unwrap();
        Board::bump_runner_override_rev_tx(&tx, "director").unwrap();
        tx.commit().unwrap();
    }

    fn insert_raw_override(board: &Board, scope: &str, set_by: &str, expires_at: &str) {
        board
            .conn()
            .execute(
                "INSERT INTO runner_overrides (scope, runner, set_by, created_at, activated_at, expires_at)
                 VALUES (?1, 'codex', ?2, '2020-01-01T00:00:00+00:00', '2020-01-01T00:00:00+00:00', ?3)",
                params![scope, set_by, expires_at],
            )
            .unwrap();
    }

    fn parse(ts: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(ts)
            .unwrap()
            .with_timezone(&Utc)
    }

    #[test]
    fn set_replaces_previous_bumps_revision_and_posts_one_wake_free_notice() {
        let (_d, mut board) = temp_board();
        assert_eq!(board.runner_override_rev("coder").unwrap(), 0);
        let first = board
            .set_runner_override(&new_override("coder", "codex", 600), "director")
            .unwrap();
        assert!(first.previous.is_none());
        assert!(!first.superseded_pending);
        assert_eq!(first.override_row.set_by, "director");
        assert_eq!(
            first.override_row.activated_at.as_deref(),
            Some(first.override_row.created_at.as_str())
        );
        let exp = parse(first.override_row.expires_at.as_deref().unwrap());
        let created = parse(&first.override_row.created_at);
        assert_eq!((exp - created).num_seconds(), 600);
        assert_eq!(board.runner_override_rev("coder").unwrap(), 1);

        let second = board
            .set_runner_override(
                &NewRunnerOverride {
                    model: Some("m2".into()),
                    args: vec!["-x".into()],
                    ..new_override("coder", "agy", 3600)
                },
                "user",
            )
            .unwrap();
        let prev = second.previous.unwrap();
        assert_eq!(prev.runner, "codex");
        assert_eq!(prev.set_by, "director");
        let active = board.active_runner_override("coder").unwrap().unwrap();
        assert_eq!(active.runner, "agy");
        assert_eq!(active.model.as_deref(), Some("m2"));
        assert_eq!(active.args, vec!["-x".to_string()]);
        let exp = parse(active.expires_at.as_deref().unwrap());
        assert_eq!((exp - parse(&active.created_at)).num_seconds(), 3600);
        assert_eq!(board.runner_override_rev("coder").unwrap(), 2);

        let notices = general_system_messages(&board);
        assert_eq!(notices.len(), 2, "{notices:?}");
        assert!(notices[1].contains("Replaced `codex`"), "{}", notices[1]);
        assert!(notices[1].contains("set by `director`"));
        assert!(wakes_for(&board, "director").is_empty());

        for ttl in [0, -1] {
            let err = board
                .set_runner_override(&new_override("coder", "codex", ttl), "user")
                .unwrap_err()
                .to_string();
            assert!(err.contains("ttl must be > 0"), "{err}");
        }
        assert_eq!(board.runner_override_rev("coder").unwrap(), 2);
    }

    #[test]
    fn describe_expiry_labels_activated_null_rows_legacy_but_not_pending_rows() {
        let (_d, mut board) = temp_board();
        board
            .conn()
            .execute(
                "INSERT INTO runner_overrides (scope, runner, set_by, created_at, activated_at)
                 VALUES ('lead', 'codex', 'user', '2020-01-01T00:00:00+00:00',
                         '2020-01-01T00:00:00+00:00')",
                [],
            )
            .unwrap();
        let legacy = board.active_runner_override("lead").unwrap().unwrap();
        assert_eq!(legacy.expires_at, None);
        assert_eq!(describe_expiry(&legacy), "no expiry (legacy)");

        insert_pending_director(&mut board, "codex", 1800, "turn_x");
        let pending = board.active_runner_override("director").unwrap().unwrap();
        assert!(pending.is_pending());
        assert_eq!(
            describe_expiry(&pending),
            "pending (TTL 1800s from first fallback launch)"
        );
    }

    #[test]
    fn notice_text_cannot_inject_mentions_or_wakes() {
        let (_d, mut board) = temp_board();
        let mut o = new_override("lead", "codex", 3600);
        o.reason = "@director @lead:foo please".into();
        board.set_runner_override(&o, "user").unwrap();
        assert!(wakes_for(&board, "director").is_empty());
        assert!(wakes_for(&board, "lead:foo").is_empty());
        let msgs = board
            .read_messages(Some("general"), None, None, 10)
            .unwrap();
        assert!(msgs.iter().all(|m| m.mentions.is_empty()));
    }

    #[test]
    fn expired_rows_are_invisible_and_pruned_with_one_notice_and_no_revision_bump() {
        let (_d, mut board) = temp_board();
        insert_raw_override(&board, "coder", "director", "2020-01-01T00:10:00+00:00");
        insert_raw_override(&board, "lead", "user", "2999-01-01T00:00:00+00:00");
        assert!(board.active_runner_override("coder").unwrap().is_none());
        assert!(board.get_runner_override("coder").unwrap().is_some());
        assert_eq!(board.list_runner_overrides(false).unwrap().len(), 1);
        assert_eq!(board.list_runner_overrides(true).unwrap().len(), 2);

        let pruned = board.prune_expired_runner_overrides().unwrap();
        assert_eq!(pruned.len(), 1);
        assert_eq!(pruned[0].scope, "coder");
        assert!(board.get_runner_override("coder").unwrap().is_none());
        assert!(board.get_runner_override("lead").unwrap().is_some());
        assert_eq!(board.runner_override_rev("coder").unwrap(), 0);
        let notices = general_system_messages(&board);
        assert_eq!(notices.len(), 1);
        assert!(notices[0].contains("Runner override expired: `coder`"));
        assert!(wakes_for(&board, "director").is_empty());
        assert!(board.prune_expired_runner_overrides().unwrap().is_empty());
    }

    #[test]
    fn pending_row_survives_prune_and_is_active_while_activated_system_rows_expire_normally() {
        let (_d, mut board) = temp_board();
        insert_pending_director(&mut board, "codex", 1, "trn_src");
        std::thread::sleep(std::time::Duration::from_millis(1100));
        assert!(board.prune_expired_runner_overrides().unwrap().is_empty());
        let row = board.active_runner_override("director").unwrap().unwrap();
        assert!(row.is_pending());
        assert_eq!(row.pending_ttl_seconds, Some(1));
        assert_eq!(row.expires_at, None);

        // An ACTIVATED system row with a past expiry is pruned and invisible (ordinary expiry).
        board
            .conn()
            .execute(
                "UPDATE runner_overrides SET activated_at = '2020-01-01T00:00:00+00:00',
                     expires_at = '2020-01-01T00:00:01+00:00' WHERE scope = 'director'",
                [],
            )
            .unwrap();
        assert!(board.active_runner_override("director").unwrap().is_none());
        let pruned = board.prune_expired_runner_overrides().unwrap();
        assert_eq!(pruned.len(), 1);
        assert_eq!(pruned[0].set_by, "system");
    }

    #[test]
    fn check_constraint_rejects_invalid_pending_rows() {
        let (_d, board) = temp_board();
        let bad_user = board.conn().execute(
            "INSERT INTO runner_overrides (scope, runner, set_by, created_at, pending_ttl_seconds)
             VALUES ('director', 'codex', 'user', '2026-01-01T00:00:00+00:00', 60)",
            [],
        );
        assert!(
            bad_user.is_err(),
            "pending row with set_by=user must be rejected"
        );
        let bad_expiry = board.conn().execute(
            "INSERT INTO runner_overrides (scope, runner, set_by, created_at, pending_ttl_seconds, expires_at)
             VALUES ('director', 'codex', 'system', '2026-01-01T00:00:00+00:00', 60, '2999-01-01T00:00:00+00:00')",
            [],
        );
        assert!(
            bad_expiry.is_err(),
            "pending row with expires_at must be rejected"
        );
        let bad_ttl = board.conn().execute(
            "INSERT INTO runner_overrides (scope, runner, set_by, created_at)
             VALUES ('director', 'codex', 'system', '2026-01-01T00:00:00+00:00')",
            [],
        );
        assert!(bad_ttl.is_err(), "pending row without ttl must be rejected");
    }

    #[test]
    fn set_or_clear_over_pending_row_supersedes_it_with_notice() {
        for clear in [false, true] {
            let (_d, mut board) = temp_board();
            insert_pending_director(&mut board, "codex", 1800, "trn_failed");
            let rev_before = board.runner_override_rev("director").unwrap();
            let (superseded, notice) = if clear {
                let out = board
                    .clear_runner_overrides(
                        &ClearOverrides::Scopes(vec!["director".into()]),
                        "user",
                    )
                    .unwrap();
                assert_eq!(out.cleared.len(), 1);
                assert!(board.get_runner_override("director").unwrap().is_none());
                (out.superseded_pending, general_system_messages(&board))
            } else {
                let out = board
                    .set_runner_override(&new_override("director", "sh:echo USER", 3600), "user")
                    .unwrap();
                let row = board.get_runner_override("director").unwrap().unwrap();
                assert_eq!(row.set_by, "user");
                assert!(!row.is_pending());
                assert_eq!(row.source_turn_id, None);
                assert_eq!(row.pending_ttl_seconds, None);
                (out.superseded_pending, general_system_messages(&board))
            };
            assert!(superseded);
            assert_eq!(
                board.runner_override_rev("director").unwrap(),
                rev_before + 1
            );
            assert_eq!(notice.len(), 1);
            assert!(notice[0].contains("superseded pending"), "{}", notice[0]);
            assert!(notice[0].contains("trn_failed"));
            assert!(wakes_for(&board, "director").is_empty());
        }
    }

    fn install_hold(board: &mut Board) -> String {
        let timer = board
            .set_timer("director", "general", "cooldown", 3600)
            .unwrap();
        board
            .conn()
            .execute(
                "INSERT INTO leases (resource, holder, expires_at, acquired_at)
                 VALUES (?1, ?2, ?3, ?4)",
                params![
                    DIRECTOR_FALLBACK_HOLD_LEASE,
                    format!("timer:{}", timer.id),
                    timer.fire_at,
                    timer.created_at
                ],
            )
            .unwrap();
        timer.id
    }

    fn assert_hold_lifted(board: &Board, timer_id: &str) {
        assert!(board.director_fallback_hold().unwrap().is_none());
        let t = board
            .list_timers(None)
            .unwrap()
            .into_iter()
            .find(|t| t.id == timer_id)
            .unwrap();
        assert_eq!(t.status, "cancelled");
        assert_eq!(
            wakes_for(board, "director"),
            vec![(
                FALLBACK_HOLD_LIFTED_WAKE_REASON.to_string(),
                "pending".to_string()
            )]
        );
        assert_eq!(general_system_messages(board).len(), 1);
    }

    #[test]
    fn director_set_clear_and_clear_all_lift_an_active_fallback_hold() {
        // set director
        let (_d, mut board) = temp_board();
        let timer = install_hold(&mut board);
        let out = board
            .set_runner_override(&new_override("director", "codex", 3600), "user")
            .unwrap();
        assert!(out.hold_lifted);
        assert_eq!(
            out.hold_lift
                .as_ref()
                .unwrap()
                .cancelled_timer_id
                .as_deref(),
            Some(timer.as_str())
        );
        assert_hold_lifted(&board, &timer);

        // clear director with NO override row still lifts the hold
        let (_d, mut board) = temp_board();
        let timer = install_hold(&mut board);
        let out = board
            .clear_runner_overrides(&ClearOverrides::Scopes(vec!["director".into()]), "user")
            .unwrap();
        assert!(out.cleared.is_empty());
        assert!(out.hold_lifted);
        assert_hold_lifted(&board, &timer);

        // clear --all with a non-director row lifts the hold too (one notice per row incl. hold)
        let (_d, mut board) = temp_board();
        let timer = install_hold(&mut board);
        board
            .conn()
            .execute(
                "INSERT INTO runner_overrides (scope, runner, set_by, created_at, activated_at)
                 VALUES ('director', 'codex', 'system', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00')",
                [],
            )
            .unwrap();
        let out = board
            .clear_runner_overrides(&ClearOverrides::All, "user")
            .unwrap();
        assert_eq!(out.cleared.len(), 1);
        assert!(out.hold_lifted);
        assert_hold_lifted(&board, &timer);

        // A non-director scope never touches the hold.
        let (_d, mut board) = temp_board();
        install_hold(&mut board);
        let out = board
            .set_runner_override(&new_override("coder", "codex", 3600), "user")
            .unwrap();
        assert!(!out.hold_lifted);
        assert!(board.director_fallback_hold().unwrap().is_some());
        assert!(wakes_for(&board, "director").is_empty());
    }

    #[test]
    fn clear_without_rows_or_hold_only_bumps_the_cleared_scope_revision() {
        let (_d, mut board) = temp_board();
        let out = board
            .clear_runner_overrides(&ClearOverrides::Scopes(vec!["coder".into()]), "user")
            .unwrap();
        assert!(out.cleared.is_empty() && !out.hold_lifted && out.notice_ids.is_empty());
        assert!(general_system_messages(&board).is_empty());
        assert!(wakes_for(&board, "director").is_empty());
        // An explicit clear is a selection change even with nothing to delete.
        assert_eq!(board.runner_override_rev("coder").unwrap(), 1);
        assert_eq!(board.runner_override_rev("director").unwrap(), 0);

        // `clear director` with no row and no hold bumps `director` exactly once.
        let out = board
            .clear_runner_overrides(&ClearOverrides::Scopes(vec!["director".into()]), "user")
            .unwrap();
        assert!(out.cleared.is_empty() && !out.hold_lifted);
        assert_eq!(board.runner_override_rev("director").unwrap(), 1);

        // `--all` with nothing set still bumps `director` exactly once.
        board
            .clear_runner_overrides(&ClearOverrides::All, "user")
            .unwrap();
        assert_eq!(board.runner_override_rev("director").unwrap(), 2);
        assert_eq!(board.runner_override_rev("coder").unwrap(), 1);
        assert!(general_system_messages(&board).is_empty());
    }

    #[test]
    fn clear_bumps_each_scope_exactly_once_with_rows_and_hold() {
        // director row + active hold: one bump, not two.
        let (_d, mut board) = temp_board();
        install_hold(&mut board);
        board
            .set_runner_override(&new_override("director", "codex", 3600), "user")
            .unwrap();
        // The set lifted that hold; reinstall one so the clear lifts a hold too.
        install_hold(&mut board);
        let rev = board.runner_override_rev("director").unwrap();
        board
            .clear_runner_overrides(&ClearOverrides::Scopes(vec!["director".into()]), "user")
            .unwrap();
        assert_eq!(board.runner_override_rev("director").unwrap(), rev + 1);

        // --all with a coder row and a hold but no director row: coder +1, director +1.
        let (_d, mut board) = temp_board();
        board
            .set_runner_override(&new_override("coder", "codex", 3600), "user")
            .unwrap();
        install_hold(&mut board);
        let out = board
            .clear_runner_overrides(&ClearOverrides::All, "user")
            .unwrap();
        assert!(out.hold_lifted);
        assert_eq!(board.runner_override_rev("coder").unwrap(), 2);
        assert_eq!(board.runner_override_rev("director").unwrap(), 1);
        assert_eq!(board.runner_override_rev("lead").unwrap(), 0);

        // Clearing a scope whose override was already pruned still bumps it.
        let (_d, mut board) = temp_board();
        insert_raw_override(&board, "director", "user", "2020-01-01T00:10:00+00:00");
        assert_eq!(board.prune_expired_runner_overrides().unwrap().len(), 1);
        assert_eq!(board.runner_override_rev("director").unwrap(), 0);
        let out = board
            .clear_runner_overrides(&ClearOverrides::Scopes(vec!["director".into()]), "user")
            .unwrap();
        assert!(out.cleared.is_empty());
        assert_eq!(board.runner_override_rev("director").unwrap(), 1);
    }

    #[test]
    fn change_snapshot_overrides_digest_tracks_set_and_clear() {
        let (_d, mut board) = temp_board();
        let d0 = board.change_snapshot("user").unwrap().overrides_digest;
        board
            .set_runner_override(&new_override("coder", "codex", 3600), "user")
            .unwrap();
        let d1 = board.change_snapshot("user").unwrap().overrides_digest;
        assert_ne!(d0, d1);
        board
            .clear_runner_overrides(&ClearOverrides::All, "user")
            .unwrap();
        let d2 = board.change_snapshot("user").unwrap().overrides_digest;
        assert_ne!(d1, d2);
        assert_eq!(d0, d2);
    }

    fn launch<'a>(
        board: &mut Board,
        turn_id: &'a str,
        role: &'a str,
        cfg: &'a ResolvedRoleRunner,
    ) -> Result<LaunchCapture> {
        board.begin_turn_launch(&LaunchRequest {
            turn_id,
            actor: role,
            build_id: None,
            target: RunnerTarget::repo(role),
            transcript_rel: "runs/x.log",
            config_runner: cfg,
        })
    }

    #[test]
    fn launch_capture_precedence_matrix_and_wholesale_replacement() {
        let (_d, mut board) = temp_board();
        let cfg = cfg_runner("claude", Some("m1"));

        // No overrides -> config.
        let cap = launch(&mut board, "t1", "coder", &cfg).unwrap();
        assert_eq!(cap.effective.runner, cfg);
        assert_eq!(cap.turn_run.override_scope, None);
        assert_eq!(cap.turn_run.model.as_deref(), Some("m1"));

        board
            .set_runner_override(&new_override("default", "sh:echo DEF", 3600), "user")
            .unwrap();
        board
            .set_runner_override(&new_override("coder", "codex", 3600), "director")
            .unwrap();
        board
            .set_runner_override(&new_override("director", "agy", 3600), "user")
            .unwrap();

        let coder = launch(&mut board, "t2", "coder", &cfg).unwrap();
        assert_eq!(coder.effective.runner.runner, "codex");
        assert_eq!(
            coder.effective.runner.model, None,
            "wholesale: no model inherited"
        );
        assert!(
            coder.effective.runner.args.is_empty(),
            "wholesale: no args inherited"
        );
        assert_eq!(coder.turn_run.override_scope.as_deref(), Some("coder"));
        assert_eq!(coder.turn_run.runner, "codex");
        assert_eq!(coder.turn_run.model, None);

        let lead = launch(&mut board, "t3", "lead", &cfg).unwrap();
        assert_eq!(lead.effective.runner.runner, "sh:echo DEF");
        assert_eq!(lead.turn_run.override_scope.as_deref(), Some("default"));

        // `default` never applies to Director; only `director` does.
        let dir = launch(&mut board, "t4", "director", &cfg).unwrap();
        assert_eq!(dir.effective.runner.runner, "agy");
        assert_eq!(dir.turn_run.override_scope.as_deref(), Some("director"));
        board
            .clear_runner_overrides(&ClearOverrides::Scopes(vec!["director".into()]), "user")
            .unwrap();
        let dir = launch(&mut board, "t5", "director", &cfg).unwrap();
        assert_eq!(dir.effective.runner, cfg);
        assert_eq!(dir.turn_run.override_scope, None);

        // Expired role override falls through to `default`.
        board
            .conn()
            .execute(
                "UPDATE runner_overrides SET expires_at = '2020-01-01T00:00:00+00:00' WHERE scope = 'coder'",
                [],
            )
            .unwrap();
        let coder = launch(&mut board, "t6", "coder", &cfg).unwrap();
        assert_eq!(coder.turn_run.override_scope.as_deref(), Some("default"));
    }

    #[test]
    fn launch_activates_pending_director_row_atomically_without_bumping_revision() {
        let (_d, mut board) = temp_board();
        let cfg = cfg_runner("claude", None);
        insert_pending_director(&mut board, "codex", 1800, "trn_primary");
        let rev = board.runner_override_rev("director").unwrap();

        let cap = launch(&mut board, "t_fb", "director", &cfg).unwrap();
        assert!(cap.activated);
        assert!(cap.effective.is_director_fallback());
        assert_eq!(cap.effective.scope_rev, rev);
        let row = board.get_runner_override("director").unwrap().unwrap();
        assert_eq!(
            row.activated_at.as_deref(),
            Some(cap.turn_run.started_at.as_str())
        );
        assert_eq!(
            (parse(row.expires_at.as_deref().unwrap()) - parse(&cap.turn_run.started_at))
                .num_seconds(),
            1800
        );
        assert_eq!(row.pending_ttl_seconds, Some(1800));
        assert_eq!(cap.effective.selected_override.as_ref(), Some(&row));
        assert_eq!(board.runner_override_rev("director").unwrap(), rev);
        assert_eq!(cap.turn_run.runner, "codex");

        // A second launch does not re-activate (expiry anchored at the first fallback launch).
        let cap2 = launch(&mut board, "t_fb2", "director", &cfg).unwrap();
        assert!(!cap2.activated);
        let row2 = board.get_runner_override("director").unwrap().unwrap();
        assert_eq!(row2.activated_at, row.activated_at);
        assert_eq!(row2.expires_at, row.expires_at);

        // Pending rows only activate for Director launches.
        let (_d, mut board) = temp_board();
        insert_pending_director(&mut board, "codex", 60, "trn_p");
        let cap = launch(&mut board, "t_lead", "lead", &cfg).unwrap();
        assert!(!cap.activated);
        assert!(
            board
                .get_runner_override("director")
                .unwrap()
                .unwrap()
                .is_pending()
        );
    }

    #[test]
    fn launch_insert_fault_rolls_back_activation() {
        let (_d, mut board) = temp_board();
        let cfg = cfg_runner("claude", None);
        insert_pending_director(&mut board, "codex", 60, "trn_primary");
        let rev = board.runner_override_rev("director").unwrap();
        board
            .conn()
            .execute_batch(
                "CREATE TEMP TRIGGER fail_turn_insert BEFORE INSERT ON turn_runs
                 BEGIN SELECT RAISE(ABORT, 'injected turn_runs fault'); END;",
            )
            .unwrap();
        let err = launch(&mut board, "t_fb", "director", &cfg).unwrap_err();
        assert!(format!("{err:#}").contains("injected"), "{err:#}");
        let row = board.get_runner_override("director").unwrap().unwrap();
        assert!(row.is_pending());
        assert_eq!(row.activated_at, None);
        assert_eq!(row.expires_at, None);
        assert_eq!(board.runner_override_rev("director").unwrap(), rev);
        assert!(board.get_turn_run("t_fb").unwrap().is_none());
    }

    #[test]
    fn interactive_capture_activates_pending_row_without_turn_run() {
        let (_d, mut board) = temp_board();
        insert_pending_director(&mut board, "codex", 120, "trn_primary");
        let (eff, activated, launched) = board
            .capture_interactive_director_launch_with(&cfg_runner("claude", None), |eff| {
                Ok(eff.runner.runner.clone())
            })
            .unwrap();
        assert!(activated);
        assert_eq!(eff.runner.runner, "codex");
        assert_eq!(launched, "codex");
        let row = board.get_runner_override("director").unwrap().unwrap();
        let act = parse(row.activated_at.as_deref().unwrap());
        assert_eq!(
            (parse(row.expires_at.as_deref().unwrap()) - act).num_seconds(),
            120
        );
        assert!(board.list_turn_runs(None, 10).unwrap().is_empty());
    }

    fn assert_still_pending(board: &Board, rev: i64) {
        let row = board.get_runner_override("director").unwrap().unwrap();
        assert!(row.is_pending());
        assert_eq!(row.activated_at, None);
        assert_eq!(row.expires_at, None);
        assert_eq!(board.runner_override_rev("director").unwrap(), rev);
    }

    #[test]
    fn interactive_launch_failure_leaves_pending_row_pending() {
        let (_d, mut board) = temp_board();
        let cfg = cfg_runner("claude", None);
        insert_pending_director(&mut board, "sh:echo hi", 60, "trn_primary");
        let rev = board.runner_override_rev("director").unwrap();
        for _ in 0..2 {
            let err = board
                .capture_interactive_director_launch_with(&cfg, |eff| -> Result<()> {
                    bail!("cannot launch `{}`", eff.runner.runner)
                })
                .unwrap_err();
            assert!(format!("{err:#}").contains("cannot launch `sh:echo hi`"));
            assert_still_pending(&board, rev);
        }

        // The next good launch activates it with the full TTL.
        let before = Utc::now();
        let (_, activated, ()) = board
            .capture_interactive_director_launch_with(&cfg, |_| Ok(()))
            .unwrap();
        assert!(activated);
        let row = board.get_runner_override("director").unwrap().unwrap();
        let act = parse(row.activated_at.as_deref().unwrap());
        assert!(act >= before - ChronoDuration::seconds(1));
        assert_eq!(
            (parse(row.expires_at.as_deref().unwrap()) - act).num_seconds(),
            60
        );
    }

    /// Records when it is dropped (relative to the transaction's disposal).
    #[derive(Debug)]
    struct DropProbe(std::rc::Rc<std::cell::RefCell<Vec<&'static str>>>);
    impl Drop for DropProbe {
        fn drop(&mut self) {
            self.0.borrow_mut().push("launch dropped");
        }
    }

    /// The injected fault disposes of the transaction and errors without a real SQLite COMMIT:
    /// it proves the rollback-before-cleanup ordering and that the launch value is dropped, not
    /// how SQLite behaves when a real COMMIT fails.
    #[test]
    fn interactive_commit_fault_drops_launch_after_rollback() {
        let (_d, mut board) = temp_board();
        let cfg = cfg_runner("claude", None);
        insert_pending_director(&mut board, "codex", 60, "trn_primary");
        let rev = board.runner_override_rev("director").unwrap();
        let log = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let err = board
            .capture_interactive_director_launch_with_commit(
                &cfg,
                |_| Ok(DropProbe(log.clone())),
                |tx| {
                    drop(tx);
                    log.borrow_mut().push("tx disposed");
                    bail!("injected commit fault")
                },
            )
            .unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("injected commit fault"), "{msg}");
        assert!(msg.contains("failed to commit interactive director activation"));
        assert_eq!(*log.borrow(), vec!["tx disposed", "launch dropped"]);
        assert_still_pending(&board, rev);

        let (_, activated, _probe) = board
            .capture_interactive_director_launch_with(&cfg, |_| Ok(DropProbe(log.clone())))
            .unwrap();
        assert!(activated);
        let row = board.get_runner_override("director").unwrap().unwrap();
        let act = parse(row.activated_at.as_deref().unwrap());
        assert_eq!(
            (parse(row.expires_at.as_deref().unwrap()) - act).num_seconds(),
            60
        );
    }

    const PRE_OVERRIDES_TURN_RUNS: &str = r#"
        CREATE TABLE turn_runs (
            id TEXT PRIMARY KEY, actor TEXT NOT NULL, build_id TEXT, runner TEXT NOT NULL,
            model TEXT, started_at TEXT NOT NULL, ended_at TEXT, exit_code INTEGER,
            duration_ms INTEGER, transcript_path TEXT, input_tokens INTEGER,
            output_tokens INTEGER, cached_tokens INTEGER, total_tokens INTEGER
        );
    "#;

    #[test]
    fn pre_change_db_gains_runner_overrides_table_and_override_scope_column() {
        let dir = TempDir::new().unwrap();
        let db = dir.path().join("old.db");
        {
            let conn = Connection::open(&db).unwrap();
            conn.execute_batch(PRE_OVERRIDES_TURN_RUNS).unwrap();
            conn.execute(
                "INSERT INTO turn_runs (id, actor, runner, started_at) VALUES ('trn_old', 'director', 'claude', '2026-01-01T00:00:00Z')",
                [],
            )
            .unwrap();
        }
        let board = Board::open_and_init(&db).unwrap();
        assert!(Board::schema_is_current(board.conn()).unwrap());
        assert_eq!(
            board
                .get_turn_run("trn_old")
                .unwrap()
                .unwrap()
                .override_scope,
            None
        );
        assert!(board.list_runner_overrides(true).unwrap().is_empty());
    }

    #[test]
    fn intermediate_runner_overrides_table_is_rebuilt_with_check_and_reopens_idempotently() {
        let dir = TempDir::new().unwrap();
        let db = dir.path().join("dev.db");
        {
            // A fully current DB, then downgrade `runner_overrides` to the intermediate shape.
            let board = Board::open_and_init(&db).unwrap();
            board
                .conn()
                .execute_batch(
                    "DROP TABLE runner_overrides;
                     CREATE TABLE runner_overrides (
                         scope TEXT PRIMARY KEY, runner TEXT NOT NULL, model TEXT, args_json TEXT,
                         expires_at TEXT, set_by TEXT NOT NULL, reason TEXT NOT NULL DEFAULT '',
                         created_at TEXT NOT NULL, source_turn_id TEXT);
                     INSERT INTO runner_overrides (scope, runner, set_by, reason, created_at, source_turn_id)
                         VALUES ('director', 'codex', 'system', 'old failover', '2026-02-02T00:00:00+00:00', 'trn_x');
                     INSERT INTO runner_overrides (scope, runner, set_by, created_at, expires_at, args_json)
                         VALUES ('coder', 'agy', 'user', '2026-02-03T00:00:00+00:00', '2999-01-01T00:00:00+00:00', '[\"-q\"]');",
                )
                .unwrap();
            assert!(!Board::schema_is_current(board.conn()).unwrap());
        }
        for _ in 0..2 {
            let board = Board::open_and_init(&db).unwrap();
            assert!(Board::schema_is_current(board.conn()).unwrap());
            let d = board.get_runner_override("director").unwrap().unwrap();
            assert_eq!(d.activated_at.as_deref(), Some("2026-02-02T00:00:00+00:00"));
            assert_eq!(d.source_turn_id.as_deref(), Some("trn_x"));
            assert_eq!(d.pending_ttl_seconds, None);
            let c = board.get_runner_override("coder").unwrap().unwrap();
            assert_eq!(c.args, vec!["-q".to_string()]);
            assert_eq!(c.activated_at.as_deref(), Some("2026-02-03T00:00:00+00:00"));
            let bad = board.conn().execute(
                "INSERT INTO runner_overrides (scope, runner, set_by, created_at, pending_ttl_seconds)
                 VALUES ('lead', 'codex', 'user', '2026-01-01T00:00:00+00:00', 5)",
                [],
            );
            assert!(
                bad.is_err(),
                "migrated table must enforce the pending CHECK"
            );
        }

        // A genuine pending row on a current table is never backfilled by a later reopen.
        {
            let mut board = Board::open_and_init(&db).unwrap();
            board
                .conn()
                .execute("DELETE FROM runner_overrides WHERE scope = 'director'", [])
                .unwrap();
            insert_pending_director(&mut board, "codex", 30, "trn_pending");
        }
        let board = Board::open_and_init(&db).unwrap();
        assert!(
            board
                .get_runner_override("director")
                .unwrap()
                .unwrap()
                .is_pending()
        );
    }

    // --- ADR 009 amendment: per-build and per-spawn overrides --------------------------------

    fn mk_build(board: &mut Board, slug: &str) -> String {
        board
            .create_build(
                slug,
                None,
                "main",
                &format!("ab/{slug}"),
                &format!("/tmp/{slug}"),
                None,
                10,
            )
            .unwrap()
            .id
    }

    fn partial(
        runner: Option<&str>,
        model: Option<&str>,
        args: Option<&[&str]>,
    ) -> PartialRunnerOverride {
        PartialRunnerOverride {
            runner: runner.map(str::to_string),
            model: model.map(str::to_string),
            args: args.map(|a| a.iter().map(|s| s.to_string()).collect()),
        }
    }

    fn set_build(board: &mut Board, build_id: &str, scope: &str, p: PartialRunnerOverride) {
        board
            .set_build_runner_override(
                &NewBuildRunnerOverride {
                    build_id: build_id.into(),
                    scope: scope.into(),
                    partial: p,
                    ttl_seconds: None,
                    reason: String::new(),
                },
                "director",
            )
            .unwrap();
    }

    fn resolve(
        board: &Board,
        role: &str,
        build_id: Option<&str>,
        spawn: Option<&PartialRunnerOverride>,
    ) -> EffectiveRunner {
        board
            .preview_effective_runner(
                &RunnerTarget {
                    role,
                    build_id,
                    spawn,
                },
                &cfg_runner("claude", Some("m1")),
            )
            .unwrap()
    }

    #[test]
    fn folded_precedence_spawn_then_build_role_then_build_default_then_repo_then_config() {
        let (_d, mut board) = temp_board();
        let a = mk_build(&mut board, "a");
        let b = mk_build(&mut board, "b");

        // Config only.
        let e = resolve(&board, "coder", Some(&a), None);
        assert_eq!(e.runner, cfg_runner("claude", Some("m1")));
        assert!(e.layers().is_none() && e.label().is_none());

        // Repo default (wholesale) < repo role (wholesale).
        board
            .set_runner_override(&new_override("default", "agy", 3600), "user")
            .unwrap();
        assert_eq!(
            resolve(&board, "coder", Some(&a), None).runner.runner,
            "agy"
        );
        board
            .set_runner_override(
                &NewRunnerOverride {
                    model: Some("repo-m".into()),
                    args: vec!["--repo".into()],
                    ..new_override("coder", "codex", 3600)
                },
                "user",
            )
            .unwrap();
        let e = resolve(&board, "coder", Some(&a), None);
        assert_eq!(e.runner.runner, "codex");
        assert_eq!(e.override_scope(), Some("coder"));

        // Per-build default: model-only keeps the repo-role runner and args.
        set_build(&mut board, &a, "default", partial(None, Some("bd-m"), None));
        let e = resolve(&board, "coder", Some(&a), None);
        assert_eq!(e.runner.runner, "codex");
        assert_eq!(e.runner.model.as_deref(), Some("bd-m"));
        assert_eq!(e.runner.args, vec!["--repo".to_string()]);

        // Per-build role: a different runner drops everything inherited.
        set_build(
            &mut board,
            &a,
            "coder",
            partial(Some("sh:echo BR"), None, Some(&["-x"])),
        );
        let e = resolve(&board, "coder", Some(&a), None);
        assert_eq!(e.runner.runner, "sh:echo BR");
        assert_eq!(e.runner.model, None);
        assert_eq!(e.runner.args, vec!["-x".to_string()]);
        assert_eq!(
            e.layers().unwrap().build,
            vec!["default".to_string(), "coder".to_string()]
        );

        // Per-spawn: model-only keeps the per-build runner and args.
        let spawn = partial(None, Some("sp-m"), None);
        let e = resolve(&board, "coder", Some(&a), Some(&spawn));
        assert_eq!(e.runner.runner, "sh:echo BR");
        assert_eq!(e.runner.model.as_deref(), Some("sp-m"));
        assert_eq!(e.runner.args, vec!["-x".to_string()]);
        assert_eq!(
            e.label().as_deref(),
            Some("spawn ← build coder ← build default ← repo coder")
        );

        // Sibling isolation: build `b` sees only repo-wide layers.
        let e = resolve(&board, "coder", Some(&b), None);
        assert_eq!(e.runner.runner, "codex");
        assert_eq!(e.runner.model.as_deref(), Some("repo-m"));
        assert!(e.build_overrides.is_empty());

        // Other roles on `a` get only the per-build `default` layer.
        let e = resolve(&board, "lead", Some(&a), None);
        assert_eq!(e.runner.runner, "agy");
        assert_eq!(e.runner.model.as_deref(), Some("bd-m"));
        assert_eq!(e.layers().unwrap().build, vec!["default".to_string()]);

        // Expired per-build rows are ignored.
        board
            .conn()
            .execute(
                "UPDATE build_runner_overrides SET expires_at = '2020-01-01T00:00:00+00:00'
                 WHERE scope = 'coder'",
                [],
            )
            .unwrap();
        let e = resolve(&board, "coder", Some(&a), None);
        assert_eq!(e.runner.runner, "codex");
        assert_eq!(e.runner.model.as_deref(), Some("bd-m"));

        // The Director ignores per-build rows and spawn requests entirely.
        let e = resolve(&board, "director", Some(&a), Some(&spawn));
        assert_eq!(e.runner, cfg_runner("claude", Some("m1")));
        assert!(e.layers().is_none());
    }

    #[test]
    fn build_role_model_only_folds_over_build_default_runner() {
        let (_d, mut board) = temp_board();
        let a = mk_build(&mut board, "a");
        set_build(
            &mut board,
            &a,
            "default",
            partial(Some("codex"), None, None),
        );
        set_build(&mut board, &a, "lead", partial(None, Some("m-lead"), None));
        let e = resolve(&board, "lead", Some(&a), None);
        assert_eq!(e.runner.runner, "codex");
        assert_eq!(e.runner.model.as_deref(), Some("m-lead"));
        assert!(
            e.runner.args.is_empty(),
            "the default row's runner change dropped config args"
        );
    }

    #[test]
    fn begin_turn_launch_records_args_and_layers_from_the_capture() {
        let (_d, mut board) = temp_board();
        let a = mk_build(&mut board, "a");
        set_build(&mut board, &a, "coder", partial(None, Some("m2"), None));
        let spawn = partial(None, None, Some(&["--sp"]));
        let cfg = cfg_runner("claude", Some("m1"));
        let cap = board
            .begin_turn_launch(&LaunchRequest {
                turn_id: "t1",
                actor: "coder:a",
                build_id: Some(&a),
                target: RunnerTarget::build("coder", &a, Some(&spawn)),
                transcript_rel: "runs/t1.log",
                config_runner: &cfg,
            })
            .unwrap();
        assert_eq!(cap.turn_run.model.as_deref(), Some("m2"));
        assert_eq!(cap.turn_run.runner_args, vec!["--sp".to_string()]);
        assert_eq!(cap.turn_run.override_scope, None);
        let layers = cap.turn_run.override_layers.clone().unwrap();
        assert_eq!(layers.build, vec!["coder".to_string()]);
        assert_eq!(layers.spawn, Some(spawn));
        assert_eq!(
            cap.turn_run.override_label().as_deref(),
            Some("spawn ← build coder")
        );
        // A config launch records the config args and no layers.
        let cap = launch(&mut board, "t2", "coder", &cfg).unwrap();
        assert_eq!(cap.turn_run.runner_args, vec!["--cfg".to_string()]);
        assert_eq!(cap.turn_run.override_layers, None);
    }

    #[test]
    fn interactive_director_capture_ignores_build_rows() {
        let (_d, mut board) = temp_board();
        let a = mk_build(&mut board, "a");
        set_build(
            &mut board,
            &a,
            "default",
            partial(Some("codex"), Some("x"), None),
        );
        let cfg = cfg_runner("claude", None);
        let (eff, _, ()) = board
            .capture_interactive_director_launch_with(&cfg, |_| Ok(()))
            .unwrap();
        assert_eq!(eff.runner, cfg);
        assert!(eff.build_overrides.is_empty() && eff.spawn_override.is_none());
    }

    #[test]
    fn build_override_set_list_notice_validation_and_digest() {
        let (_d, mut board) = temp_board();
        let a = mk_build(&mut board, "a");
        let d0 = board.change_snapshot("user").unwrap().overrides_digest;
        let out = board
            .set_build_runner_override(
                &NewBuildRunnerOverride {
                    build_id: a.clone(),
                    scope: "coder".into(),
                    partial: partial(None, Some("m2"), None),
                    ttl_seconds: Some(7200),
                    reason: "@director cheaper".into(),
                },
                "director",
            )
            .unwrap();
        assert!(out.previous.is_none());
        assert_eq!(out.override_row.build, "a");
        assert_eq!(out.override_row.runner, None);
        assert_eq!(out.override_row.model.as_deref(), Some("m2"));
        assert!(out.override_row.expires_at.is_some());
        let d1 = board.change_snapshot("user").unwrap().overrides_digest;
        assert_ne!(d0, d1, "per-build rows drive the overrides digest");

        let notices = general_system_messages(&board);
        assert_eq!(notices.len(), 1);
        assert!(
            notices[0].starts_with(
                "Runner override set by `director` for build `a`: `coder` → model `m2`; expires "
            ),
            "{}",
            notices[0]
        );
        assert!(
            wakes_for(&board, "director").is_empty(),
            "notices never wake"
        );
        assert!(
            board
                .read_messages(Some("general"), None, None, 10)
                .unwrap()
                .iter()
                .all(|m| m.mentions.is_empty())
        );

        // Replacing reports the previous row; the list is active rows only.
        let out = board
            .set_build_runner_override(
                &NewBuildRunnerOverride {
                    build_id: a.clone(),
                    scope: "coder".into(),
                    partial: partial(Some("codex"), None, Some(&["-q"])),
                    ttl_seconds: None,
                    reason: String::new(),
                },
                "user",
            )
            .unwrap();
        assert_eq!(out.previous.unwrap().model.as_deref(), Some("m2"));
        let rows = board.list_build_runner_overrides(Some(&a), false).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].args, Some(vec!["-q".to_string()]));
        assert_eq!(rows[0].set_by, "user");
        assert!(
            board
                .list_build_runner_overrides(Some("bld_other"), false)
                .unwrap()
                .is_empty()
        );

        // Validation: director scope, empty request, bad runner spec, blank model.
        for (scope, p) in [
            ("director", partial(None, Some("m"), None)),
            ("coder", PartialRunnerOverride::default()),
            ("coder", partial(Some("sh:"), None, None)),
            ("coder", partial(None, Some("  "), None)),
            ("bogus", partial(None, Some("m"), None)),
        ] {
            let res = board.set_build_runner_override(
                &NewBuildRunnerOverride {
                    build_id: a.clone(),
                    scope: scope.into(),
                    partial: p,
                    ttl_seconds: None,
                    reason: String::new(),
                },
                "user",
            );
            assert!(res.is_err(), "{scope}");
        }

        // The table CHECK rejects an all-NULL row.
        let bad = board.conn().execute(
            "INSERT INTO build_runner_overrides (build_id, scope, set_by, created_at)
             VALUES (?1, 'tester', 'user', '2026-01-01T00:00:00+00:00')",
            params![a],
        );
        assert!(bad.is_err());
    }

    /// R9: the upsert re-reads the build inside its own transaction, so a build that finished
    /// after the service-level check is still refused.
    #[test]
    fn build_override_set_refuses_a_build_finished_before_the_transaction() {
        let (_d, mut board) = temp_board();
        let a = mk_build(&mut board, "a");
        for status in ["merged", "aborted"] {
            board
                .conn()
                .execute(
                    "UPDATE builds SET status = ?2 WHERE id = ?1",
                    params![a, status],
                )
                .unwrap();
            let err = board
                .set_build_runner_override(
                    &NewBuildRunnerOverride {
                        build_id: a.clone(),
                        scope: "coder".into(),
                        partial: partial(None, Some("m"), None),
                        ttl_seconds: None,
                        reason: String::new(),
                    },
                    "user",
                )
                .unwrap_err();
            assert!(format!("{err:#}").contains(status), "{err:#}");
        }
        assert!(
            board
                .list_build_runner_overrides(None, true)
                .unwrap()
                .is_empty()
        );
        assert!(general_system_messages(&board).is_empty());
        assert!(
            board
                .set_build_runner_override(
                    &NewBuildRunnerOverride {
                        build_id: "bld_missing".into(),
                        scope: "coder".into(),
                        partial: partial(None, Some("m"), None),
                        ttl_seconds: None,
                        reason: String::new(),
                    },
                    "user",
                )
                .is_err()
        );
    }

    #[test]
    fn clear_all_removes_both_tables_lifts_the_hold_once_in_one_transaction() {
        let (_d, mut board) = temp_board();
        let a = mk_build(&mut board, "a");
        let b = mk_build(&mut board, "b");
        board
            .set_runner_override(&new_override("coder", "codex", 3600), "user")
            .unwrap();
        set_build(&mut board, &a, "lead", partial(None, Some("m"), None));
        set_build(&mut board, &b, "default", partial(Some("agy"), None, None));
        let timer = install_hold(&mut board);
        let rev = board.runner_override_rev("director").unwrap();
        let before = general_system_messages(&board).len();

        let out = board
            .clear_runner_overrides(&ClearOverrides::All, "user")
            .unwrap();
        assert_eq!(out.cleared.len(), 1);
        assert_eq!(out.cleared_build.len(), 2);
        assert!(board.list_runner_overrides(true).unwrap().is_empty());
        assert!(
            board
                .list_build_runner_overrides(None, true)
                .unwrap()
                .is_empty()
        );
        assert_eq!(board.runner_override_rev("director").unwrap(), rev + 1);
        assert!(out.hold_lifted);
        assert!(board.director_fallback_hold().unwrap().is_none());
        let t = board
            .list_timers(None)
            .unwrap()
            .into_iter()
            .find(|t| t.id == timer)
            .unwrap();
        assert_eq!(t.status, "cancelled");
        assert_eq!(
            wakes_for(&board, "director"),
            vec![(
                FALLBACK_HOLD_LIFTED_WAKE_REASON.to_string(),
                "pending".to_string()
            )],
            "exactly one hold-lift wake"
        );
        let notices = general_system_messages(&board);
        let new: Vec<_> = notices[before..].to_vec();
        // The repo row, the hold lift, then one per build row.
        assert_eq!(new.len(), 4, "{new:?}");
        assert!(new[1].starts_with("Director fallback hold cleared"));
        assert!(new[2].contains("for build `a`: `lead`"));
        assert!(new[3].contains("for build `b`: `default`"));
        assert_eq!(out.notice_ids.len(), 4);
    }

    #[test]
    fn clear_all_rolls_back_repo_rows_when_the_build_row_delete_fails() {
        let (_d, mut board) = temp_board();
        let a = mk_build(&mut board, "a");
        board
            .set_runner_override(&new_override("coder", "codex", 3600), "user")
            .unwrap();
        set_build(&mut board, &a, "lead", partial(None, Some("m"), None));
        install_hold(&mut board);
        let rev = board.runner_override_rev("coder").unwrap();
        let notices = general_system_messages(&board).len();
        board
            .conn()
            .execute_batch(
                "CREATE TEMP TRIGGER fail_build_override_delete BEFORE DELETE ON build_runner_overrides
                 BEGIN SELECT RAISE(ABORT, 'injected build override fault'); END;",
            )
            .unwrap();
        let err = board
            .clear_runner_overrides(&ClearOverrides::All, "user")
            .unwrap_err();
        assert!(format!("{err:#}").contains("injected"), "{err:#}");
        assert_eq!(
            board.list_runner_overrides(true).unwrap().len(),
            1,
            "repo row kept"
        );
        assert_eq!(
            board.list_build_runner_overrides(None, true).unwrap().len(),
            1
        );
        assert_eq!(board.runner_override_rev("coder").unwrap(), rev);
        assert!(
            board.director_fallback_hold().unwrap().is_some(),
            "hold kept"
        );
        assert!(wakes_for(&board, "director").is_empty());
        assert_eq!(general_system_messages(&board).len(), notices);
    }

    #[test]
    fn build_scoped_clears_never_touch_repo_rows_revisions_or_the_hold() {
        let (_d, mut board) = temp_board();
        let a = mk_build(&mut board, "a");
        let b = mk_build(&mut board, "b");
        board
            .set_runner_override(&new_override("lead", "codex", 3600), "user")
            .unwrap();
        set_build(&mut board, &a, "lead", partial(None, Some("m"), None));
        set_build(&mut board, &a, "coder", partial(None, Some("m"), None));
        set_build(&mut board, &b, "lead", partial(None, Some("m"), None));
        let timer = install_hold(&mut board);
        let revs = |board: &Board| {
            (
                board.runner_override_rev("director").unwrap(),
                board.runner_override_rev("lead").unwrap(),
                board.runner_override_rev("coder").unwrap(),
            )
        };
        let before = revs(&board);

        let out = board
            .clear_runner_overrides(
                &ClearOverrides::BuildScopes {
                    build_id: a.clone(),
                    scopes: vec!["lead".into(), "tester".into()],
                },
                "user",
            )
            .unwrap();
        assert_eq!(out.cleared_build.len(), 1);
        assert!(out.cleared.is_empty() && !out.hold_lifted);
        assert_eq!(
            board
                .list_build_runner_overrides(Some(&a), true)
                .unwrap()
                .len(),
            1
        );

        let out = board
            .clear_runner_overrides(
                &ClearOverrides::BuildAll {
                    build_id: a.clone(),
                },
                "user",
            )
            .unwrap();
        assert_eq!(out.cleared_build.len(), 1);
        assert!(!out.hold_lifted);
        // Even with no rows left, a build-scoped clear bumps nothing and lifts nothing.
        let out = board
            .clear_runner_overrides(
                &ClearOverrides::BuildAll {
                    build_id: a.clone(),
                },
                "user",
            )
            .unwrap();
        assert!(out.cleared_build.is_empty() && out.notice_ids.is_empty());

        assert_eq!(revs(&board), before);
        assert_eq!(board.list_runner_overrides(true).unwrap().len(), 1);
        assert_eq!(
            board
                .list_build_runner_overrides(Some(&b), true)
                .unwrap()
                .len(),
            1
        );
        let hold = board.director_fallback_hold().unwrap().unwrap();
        assert_eq!(hold.holder, format!("timer:{timer}"));
        assert!(
            board
                .list_timers(None)
                .unwrap()
                .iter()
                .any(|t| t.id == timer && t.status == "pending")
        );
        assert!(wakes_for(&board, "director").is_empty());
    }

    #[test]
    fn prune_expires_build_rows_with_notice_and_drops_finished_builds_silently() {
        let (_d, mut board) = temp_board();
        let a = mk_build(&mut board, "a");
        let done = mk_build(&mut board, "done");
        set_build(&mut board, &a, "coder", partial(None, Some("m"), None));
        set_build(&mut board, &a, "lead", partial(None, Some("m"), None));
        set_build(&mut board, &done, "lead", partial(None, Some("m"), None));
        board
            .conn()
            .execute(
                "UPDATE build_runner_overrides SET expires_at = '2020-01-01T00:00:00+00:00'
                 WHERE build_id = ?1 AND scope = 'coder'",
                params![a],
            )
            .unwrap();
        board
            .conn()
            .execute(
                "UPDATE build_runner_overrides SET expires_at = '2020-01-01T00:00:00+00:00'
                 WHERE build_id = ?1",
                params![done],
            )
            .unwrap();
        board
            .conn()
            .execute(
                "UPDATE builds SET status = 'merged' WHERE id = ?1",
                params![done],
            )
            .unwrap();
        assert_eq!(
            board
                .list_build_runner_overrides(None, false)
                .unwrap()
                .len(),
            1
        );
        let before = general_system_messages(&board).len();
        board.prune_expired_runner_overrides().unwrap();
        let rows = board.list_build_runner_overrides(None, true).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(
            (rows[0].build.as_str(), rows[0].scope.as_str()),
            ("a", "lead")
        );
        let new = general_system_messages(&board)[before..].to_vec();
        assert_eq!(
            new.len(),
            1,
            "finished-build rows are dropped silently: {new:?}"
        );
        assert!(new[0].starts_with("Runner override expired for build `a`: `coder`"));
    }

    #[test]
    fn active_spawn_overrides_lists_queued_and_running_jobs_with_their_turns() {
        let (_d, mut board) = temp_board();
        let a = mk_build(&mut board, "a");
        let b = mk_build(&mut board, "b");
        let req = partial(None, Some("m2"), None);
        let queued = board
            .enqueue_specialist_job_with_lineage(
                &a,
                "coder",
                None,
                "p",
                true,
                false,
                None,
                false,
                Some(&req),
            )
            .unwrap();
        let plain = board
            .enqueue_specialist_job(&a, "tester", None, "p", false, false)
            .unwrap();
        let other = board
            .enqueue_specialist_job_with_lineage(
                &b,
                "coder",
                None,
                "p",
                true,
                false,
                None,
                false,
                Some(&req),
            )
            .unwrap();
        assert_eq!(queued.spawn_override.as_ref(), Some(&req));
        assert_eq!(plain.spawn_override, None);
        // `other` is running with a launched turn.
        let cfg = cfg_runner("claude", None);
        board
            .begin_turn_launch(&LaunchRequest {
                turn_id: "t_other",
                actor: "coder:b",
                build_id: Some(&b),
                target: RunnerTarget::build("coder", &b, Some(&req)),
                transcript_rel: "runs/t.log",
                config_runner: &cfg,
            })
            .unwrap();
        board
            .conn()
            .execute(
                "UPDATE specialist_jobs SET status = 'running', turn_id = 't_other' WHERE id = ?1",
                params![other.id],
            )
            .unwrap();

        let all = board.list_active_spawn_overrides(None).unwrap();
        assert_eq!(
            all.iter().map(|x| x.job.id.as_str()).collect::<Vec<_>>(),
            vec![queued.id.as_str(), other.id.as_str()]
        );
        assert!(all[0].turn.is_none());
        let running = all[1].turn.as_ref().unwrap();
        assert_eq!(running.model.as_deref(), Some("m2"));
        assert_eq!(running.runner_args, vec!["--cfg".to_string()]);
        let only_a = board.list_active_spawn_overrides(Some(&a)).unwrap();
        assert_eq!(only_a.len(), 1);
        assert_eq!(only_a[0].build.slug, "a");

        board
            .conn()
            .execute(
                "UPDATE specialist_jobs SET status = 'completed' WHERE id = ?1",
                params![queued.id],
            )
            .unwrap();
        assert!(
            board
                .list_active_spawn_overrides(Some(&a))
                .unwrap()
                .is_empty()
        );
    }

    /// The pre-change shape of `specialist_jobs` / `turn_runs` (no `spawn_override`, no
    /// `runner_args` / `override_layers`) and no `build_runner_overrides` table.
    #[test]
    fn pre_change_db_gains_build_overrides_table_and_columns_idempotently() {
        let dir = TempDir::new().unwrap();
        let db = dir.path().join("pre.db");
        {
            let mut board = Board::open_and_init(&db).unwrap();
            let a = mk_build(&mut board, "a");
            board
                .enqueue_specialist_job(&a, "coder", None, "keep me", true, false)
                .unwrap();
            board
                .start_turn_run(Some("t_old"), "coder:a", Some(&a), "claude", None, None)
                .unwrap();
            board
                .conn()
                .execute_batch(
                    "DROP TABLE build_runner_overrides;
                     ALTER TABLE specialist_jobs DROP COLUMN spawn_override;
                     ALTER TABLE turn_runs DROP COLUMN runner_args;
                     ALTER TABLE turn_runs DROP COLUMN override_layers;",
                )
                .unwrap();
            assert!(!Board::schema_is_current(board.conn()).unwrap());
        }
        for _ in 0..2 {
            let board = Board::open_and_init(&db).unwrap();
            assert!(Board::schema_is_current(board.conn()).unwrap());
            let jobs = board.list_specialist_jobs(None, None).unwrap();
            assert_eq!(jobs.len(), 1);
            assert_eq!(jobs[0].prompt, "keep me");
            assert_eq!(jobs[0].spawn_override, None);
            let t = board.get_turn_run("t_old").unwrap().unwrap();
            assert!(t.runner_args.is_empty() && t.override_layers.is_none());
            assert!(
                board
                    .list_build_runner_overrides(None, true)
                    .unwrap()
                    .is_empty()
            );
        }
        // Each missing piece on its own makes the schema stale.
        for ddl in [
            "DROP TABLE build_runner_overrides",
            "ALTER TABLE specialist_jobs DROP COLUMN spawn_override",
            "ALTER TABLE turn_runs DROP COLUMN override_layers",
        ] {
            let board = Board::open_and_init(&db).unwrap();
            board.conn().execute_batch(ddl).unwrap();
            assert!(!Board::schema_is_current(board.conn()).unwrap(), "{ddl}");
            drop(board);
            assert!(Board::schema_is_current(Board::open_and_init(&db).unwrap().conn()).unwrap());
        }
    }

    /// R8 older-reader smoke test: frozen, test-local copies of the **pre-change** reader
    /// projections must still read a DB this binary migrated and wrote (named-column reads
    /// ignore the new columns, and nothing the old readers select was renamed or dropped).
    #[test]
    fn pre_change_readers_tolerate_the_new_table_and_columns() {
        fn old_row_to_specialist_job(row: &Row<'_>) -> rusqlite::Result<SpecialistJob> {
            let write_access: i64 = row.get("write_access")?;
            Ok(SpecialistJob {
                instance_id: String::new(),
                change_id: None,
                id: row.get("id")?,
                build_id: row.get("build_id")?,
                role: row.get("role")?,
                thread_id: row.get("thread_id")?,
                prompt: row.get("prompt")?,
                write_access: write_access != 0,
                status: row.get("status")?,
                exit_code: row.get("exit_code")?,
                transcript_path: row.get("transcript_path")?,
                result_summary: row.get("result_summary")?,
                created_at: row.get("created_at")?,
                started_at: row.get("started_at")?,
                ended_at: row.get("ended_at")?,
                turn_id: row.get("turn_id")?,
                retry_of_job_id: row.get("retry_of_job_id")?,
                retry_mode: row.get("retry_mode")?,
                resume_of_job_id: row.get("resume_of_job_id")?,
                assignment_updated: row.get::<_, i64>("assignment_updated")? != 0,
                ..SpecialistJob::default()
            })
        }
        fn old_row_to_turn_run(row: &Row<'_>) -> rusqlite::Result<TurnRun> {
            Ok(TurnRun {
                id: row.get("id")?,
                actor: row.get("actor")?,
                build_id: row.get("build_id")?,
                runner: row.get("runner")?,
                model: row.get("model")?,
                started_at: row.get("started_at")?,
                ended_at: row.get("ended_at")?,
                exit_code: row.get("exit_code")?,
                duration_ms: row.get("duration_ms")?,
                transcript_path: row.get("transcript_path")?,
                input_tokens: row.get("input_tokens")?,
                output_tokens: row.get("output_tokens")?,
                cached_tokens: row.get("cached_tokens")?,
                total_tokens: row.get("total_tokens")?,
                override_scope: row.get("override_scope")?,
                director_launch: row.get("director_launch")?,
                outcome: row.get("outcome")?,
                outcome_cause: row.get("outcome_cause")?,
                runner_session_id: row.get("runner_session_id")?,
                session_source: row.get("session_source")?,
                resumed_from_turn_id: row.get("resumed_from_turn_id")?,
                prompt_delivery: row.get("prompt_delivery")?,
                supervisor_holder: row.get("supervisor_holder")?,
                lease_holder: row.get("lease_holder")?,
                proc_pgid: row.get("proc_pgid")?,
                proc_starttime: row.get("proc_starttime")?,
                proc_boot_id: row.get("proc_boot_id")?,
                reconcile_hold: row.get("reconcile_hold")?,
                reconcile_note: row.get("reconcile_note")?,
                ..TurnRun::default()
            })
        }

        let dir = TempDir::new().unwrap();
        let db = dir.path().join("new.db");
        let (job_id, a) = {
            let mut board = Board::open_and_init(&db).unwrap();
            let a = mk_build(&mut board, "a");
            set_build(&mut board, &a, "coder", partial(None, Some("m2"), None));
            board
                .set_runner_override(&new_override("lead", "codex", 3600), "user")
                .unwrap();
            let req = partial(Some("codex"), None, Some(&["-q"]));
            let job = board
                .enqueue_specialist_job_with_lineage(
                    &a,
                    "coder",
                    None,
                    "p",
                    true,
                    false,
                    None,
                    false,
                    Some(&req),
                )
                .unwrap();
            let cfg = cfg_runner("claude", None);
            board
                .begin_turn_launch(&LaunchRequest {
                    turn_id: "t_new",
                    actor: "coder:a",
                    build_id: Some(&a),
                    target: RunnerTarget::build("coder", &a, Some(&req)),
                    transcript_rel: "runs/t.log",
                    config_runner: &cfg,
                })
                .unwrap();
            (job.id, a)
        };
        // An older binary opens without this binary's migration.
        let old = Board::open(&db).unwrap();
        let job = old
            .conn()
            .query_row(
                "SELECT * FROM specialist_jobs WHERE id = ?1",
                params![job_id],
                old_row_to_specialist_job,
            )
            .unwrap();
        assert_eq!(
            (job.role.as_str(), job.build_id.as_str()),
            ("coder", a.as_str())
        );
        let turn = old
            .conn()
            .query_row(
                "SELECT * FROM turn_runs WHERE id = 't_new'",
                [],
                old_row_to_turn_run,
            )
            .unwrap();
        assert_eq!(turn.runner, "codex");
        assert_eq!(turn.override_scope, None);
        let repo_rows: Vec<RunnerOverride> = {
            let mut stmt = old
                .conn()
                .prepare("SELECT * FROM runner_overrides ORDER BY scope ASC")
                .unwrap();
            stmt.query_map([], row_to_runner_override)
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap()
        };
        assert_eq!(
            repo_rows.len(),
            1,
            "per-build rows never appear in runner_overrides"
        );
    }
}
