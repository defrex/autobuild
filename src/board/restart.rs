//! Durable restart state in `board_settings` ([ADR 021] §4, board.md §2): the supervisor's
//! `supervisor_runtime` (running and on-disk versions) and the `restart_request` written by
//! `ab restart`, plus the two Board signals that trigger an immediate on-disk version probe.
//!
//! [ADR 021]: ../../docs/decisions/021-update-alerts-and-restart.md

use anyhow::Result;
use rusqlite::{OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};

use super::forge::Guarded;
use super::lifecycle::{SUPERVISOR_LEASE, lease_expired, supervisor_guard_tx};
use super::{Board, Lease, now_rfc3339};

/// `board_settings` key of the running supervisor's version record.
pub const SUPERVISOR_RUNTIME_KEY: &str = "supervisor_runtime";
/// `board_settings` key of a pending `ab restart` request.
pub const RESTART_REQUEST_KEY: &str = "restart_request";
/// Schema version of both JSON values.
pub const RESTART_SETTINGS_VERSION: u32 = 1;
/// Title prefix of the upgrade tickets ADR 021 §2 files (`… to <ver>`, `… skills to <ver>`).
pub const UPGRADE_TICKET_TITLE_PREFIX: &str = "Upgrade Autobuild ";

/// `supervisor_runtime`: written only by `ab up` under its supervisor ownership guard.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SupervisorRuntime {
    pub v: u32,
    pub holder: String,
    pub running_version: String,
    /// The newer version found on disk; `None` when nothing newer was seen.
    pub on_disk_version: Option<String>,
    /// When the recorded value last changed (RFC 3339).
    pub checked_at: String,
}

impl SupervisorRuntime {
    pub fn new(holder: &str, running_version: &str, on_disk_version: Option<String>) -> Self {
        Self {
            v: RESTART_SETTINGS_VERSION,
            holder: holder.to_string(),
            running_version: running_version.to_string(),
            on_disk_version,
            checked_at: now_rfc3339(),
        }
    }

    /// The on-disk version, only when it parses as semver and is strictly newer than the
    /// running one.
    pub fn restart_ready(&self) -> Option<&str> {
        let on_disk = self.on_disk_version.as_deref()?;
        let newer = semver::Version::parse(on_disk).ok()?;
        let running = semver::Version::parse(&self.running_version).ok()?;
        (newer > running).then_some(on_disk)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RestartMode {
    WhenIdle,
    Now,
}

impl RestartMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::WhenIdle => "when_idle",
            Self::Now => "now",
        }
    }
}

impl std::fmt::Display for RestartMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// `restart_request`: written by `ab restart`, cleared by `--cancel` or by the supervisor.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestartRequest {
    pub v: u32,
    /// The `supervisor` lease holder the request targets.
    pub incarnation: String,
    pub mode: RestartMode,
    pub requested_by: String,
    pub reason: String,
    pub requested_at: String,
}

/// The out-of-process view of both rows (#1613): each is present only while the `supervisor`
/// lease names its holder and that holder is live. See [`Board::live_restart_rows`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LiveRestartRows {
    pub supervisor_runtime: Option<SupervisorRuntime>,
    pub restart_request: Option<RestartRequest>,
}

fn parse_versioned<T: for<'de> Deserialize<'de>>(raw: &str) -> Option<T> {
    let value: serde_json::Value = serde_json::from_str(raw).ok()?;
    if value.get("v").and_then(|v| v.as_u64()) != Some(u64::from(RESTART_SETTINGS_VERSION)) {
        return None;
    }
    serde_json::from_value(value).ok()
}

fn upsert_tx(
    tx: &Transaction<'_>,
    key: &str,
    value: &str,
    source: &str,
    set_by: Option<&str>,
) -> Result<()> {
    tx.execute(
        "INSERT INTO board_settings (key, value, source, set_by, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT(key) DO UPDATE SET
             value = excluded.value,
             source = excluded.source,
             set_by = excluded.set_by,
             updated_at = excluded.updated_at",
        params![key, value, source, set_by, now_rfc3339()],
    )?;
    Ok(())
}

/// Deletes the `key` row when `names_ours` accepts its raw value. Returns whether a row went.
fn delete_owned_tx(
    tx: &Transaction<'_>,
    key: &str,
    names_ours: impl Fn(&str) -> bool,
) -> Result<bool> {
    let raw: Option<String> = tx
        .query_row(
            "SELECT value FROM board_settings WHERE key = ?1",
            params![key],
            |r| r.get(0),
        )
        .optional()?;
    let Some(raw) = raw else {
        return Ok(false);
    };
    if !names_ours(&raw) {
        return Ok(false);
    }
    tx.execute("DELETE FROM board_settings WHERE key = ?1", params![key])?;
    Ok(true)
}

fn read_request_tx(tx: &Transaction<'_>) -> Result<Option<RestartRequest>> {
    let raw: Option<String> = tx
        .query_row(
            "SELECT value FROM board_settings WHERE key = ?1",
            params![RESTART_REQUEST_KEY],
            |r| r.get(0),
        )
        .optional()?;
    Ok(raw.as_deref().and_then(parse_versioned))
}

impl Board {
    /// The recorded supervisor runtime. An unknown `v` or bad JSON reads as `None`.
    pub fn supervisor_runtime(&self) -> Result<Option<SupervisorRuntime>> {
        Ok(self
            .get_setting(SUPERVISOR_RUNTIME_KEY)?
            .and_then(|row| parse_versioned(&row.value)))
    }

    /// The pending restart request. An unknown `v` or bad JSON reads as `None`.
    pub fn restart_request(&self) -> Result<Option<RestartRequest>> {
        Ok(self
            .get_setting(RESTART_REQUEST_KEY)?
            .and_then(|row| parse_versioned(&row.value)))
    }

    /// Out-of-process view (#1613) for `ab status`, the `ab restart` echo and Mission Control:
    /// each row only while the `supervisor` lease names its holder and that holder is live (a
    /// fresh `ab up` would not take the lease over). The raw [`Self::supervisor_runtime`] /
    /// [`Self::restart_request`] stay for the supervisor itself.
    pub fn live_restart_rows(&self) -> Result<LiveRestartRows> {
        self.live_restart_rows_with(crate::supervisor::lifecycle::supervisor_lease_live)
    }

    /// [`Self::live_restart_rows`] with an injectable lease liveness rule (tests). `live` is
    /// called at most once, and not at all when neither row exists.
    pub fn live_restart_rows_with(&self, live: impl Fn(&Lease) -> bool) -> Result<LiveRestartRows> {
        let runtime = self.supervisor_runtime()?;
        let request = self.restart_request()?;
        if runtime.is_none() && request.is_none() {
            return Ok(LiveRestartRows::default());
        }
        let Some(lease) = self.observe_supervisor_lease()? else {
            return Ok(LiveRestartRows::default());
        };
        let names = |holder: &str| lease.holder == holder;
        let named_runtime = runtime.filter(|rt| names(&rt.holder));
        let named_request = request.filter(|req| names(&req.incarnation));
        if (named_runtime.is_none() && named_request.is_none()) || !live(&lease) {
            return Ok(LiveRestartRows::default());
        }
        Ok(LiveRestartRows {
            supervisor_runtime: named_runtime,
            restart_request: named_request,
        })
    }

    /// Clean exit (#1613): in one write transaction, and only while `ours` still holds the
    /// supervisor lease, deletes `supervisor_runtime` if its holder is `ours`, `restart_request`
    /// if its incarnation is `ours` (unparseable rows go too: nothing could ever act on them),
    /// then our lease row. A foreign lease deletes nothing. Returns whether the lease row went.
    pub fn release_supervisor_and_restart_rows(&mut self, ours: &str) -> Result<bool> {
        let tx = self.write_tx()?;
        if !supervisor_guard_tx(&tx, Some(ours))? {
            return Ok(false);
        }
        delete_owned_tx(&tx, SUPERVISOR_RUNTIME_KEY, |raw| {
            parse_versioned::<SupervisorRuntime>(raw).is_none_or(|rt| rt.holder == ours)
        })?;
        delete_owned_tx(&tx, RESTART_REQUEST_KEY, |raw| {
            parse_versioned::<RestartRequest>(raw).is_none_or(|req| req.incarnation == ours)
        })?;
        let changed = tx.execute(
            "DELETE FROM leases WHERE resource = ?1 AND holder = ?2",
            params![SUPERVISOR_LEASE, ours],
        )?;
        tx.commit()?;
        Ok(changed == 1)
    }

    /// Startup: records `rt` and deletes a `restart_request` aimed at another incarnation, in
    /// one guarded transaction. Returns the number of stale requests cleared.
    pub fn init_supervisor_runtime(
        &mut self,
        guard: &str,
        rt: &SupervisorRuntime,
    ) -> Result<Guarded<usize>> {
        let tx = self.write_tx()?;
        if !supervisor_guard_tx(&tx, Some(guard))? {
            return Ok(Guarded::Fenced);
        }
        upsert_tx(
            &tx,
            SUPERVISOR_RUNTIME_KEY,
            &serde_json::to_string(rt)?,
            "detected",
            None,
        )?;
        let stale = match tx
            .query_row(
                "SELECT value FROM board_settings WHERE key = ?1",
                params![RESTART_REQUEST_KEY],
                |r| r.get::<_, String>(0),
            )
            .optional()?
        {
            // Unparseable rows are stale too: nothing could ever act on them.
            Some(raw) => {
                parse_versioned::<RestartRequest>(&raw).is_none_or(|req| req.incarnation != guard)
            }
            None => false,
        };
        let cleared = if stale {
            tx.execute(
                "DELETE FROM board_settings WHERE key = ?1",
                params![RESTART_REQUEST_KEY],
            )?
        } else {
            0
        };
        tx.commit()?;
        Ok(Guarded::Done(cleared))
    }

    /// Replaces the supervisor runtime row (probe worker), guarded.
    pub fn put_supervisor_runtime(
        &mut self,
        guard: &str,
        rt: &SupervisorRuntime,
    ) -> Result<Guarded<()>> {
        let tx = self.write_tx()?;
        if !supervisor_guard_tx(&tx, Some(guard))? {
            return Ok(Guarded::Fenced);
        }
        upsert_tx(
            &tx,
            SUPERVISOR_RUNTIME_KEY,
            &serde_json::to_string(rt)?,
            "detected",
            None,
        )?;
        tx.commit()?;
        Ok(Guarded::Done(()))
    }

    /// Deletes the restart request only when it targets `guard`. Returns whether a row went.
    pub fn clear_restart_request_for(&mut self, guard: &str) -> Result<Guarded<bool>> {
        let tx = self.write_tx()?;
        if !supervisor_guard_tx(&tx, Some(guard))? {
            return Ok(Guarded::Fenced);
        }
        let ours = read_request_tx(&tx)?.is_some_and(|r| r.incarnation == guard);
        if ours {
            tx.execute(
                "DELETE FROM board_settings WHERE key = ?1",
                params![RESTART_REQUEST_KEY],
            )?;
        }
        tx.commit()?;
        Ok(Guarded::Done(ours))
    }

    /// `ab restart`: stamps the active supervisor lease holder as the incarnation and stores
    /// the request. `None` when no unexpired supervisor lease exists. Returns the new request
    /// and the one it replaced.
    pub fn request_restart(
        &mut self,
        mode: RestartMode,
        actor: &str,
        reason: &str,
    ) -> Result<Option<(RestartRequest, Option<RestartRequest>)>> {
        let tx = self.write_tx()?;
        let lease: Option<(String, String)> = tx
            .query_row(
                "SELECT holder, expires_at FROM leases WHERE resource = ?1",
                params![SUPERVISOR_LEASE],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((holder, expires_at)) = lease else {
            return Ok(None);
        };
        if lease_expired(&expires_at) {
            return Ok(None);
        }
        let previous = read_request_tx(&tx)?;
        let req = RestartRequest {
            v: RESTART_SETTINGS_VERSION,
            incarnation: holder,
            mode,
            requested_by: actor.to_string(),
            reason: reason.to_string(),
            requested_at: now_rfc3339(),
        };
        upsert_tx(
            &tx,
            RESTART_REQUEST_KEY,
            &serde_json::to_string(&req)?,
            "set",
            Some(actor),
        )?;
        tx.commit()?;
        Ok(Some((req, previous)))
    }

    /// `ab restart --cancel`: deletes any pending request and returns it.
    pub fn cancel_restart_request(&mut self) -> Result<Option<RestartRequest>> {
        let tx = self.write_tx()?;
        let raw: Option<String> = tx
            .query_row(
                "SELECT value FROM board_settings WHERE key = ?1",
                params![RESTART_REQUEST_KEY],
                |r| r.get(0),
            )
            .optional()?;
        if raw.is_some() {
            tx.execute(
                "DELETE FROM board_settings WHERE key = ?1",
                params![RESTART_REQUEST_KEY],
            )?;
        }
        tx.commit()?;
        Ok(raw.as_deref().and_then(parse_versioned))
    }

    /// Probe trigger: scans `board_events` after `cursor` in one primary-key range query.
    /// Returns the new cursor (`MAX(id)` scanned, or `cursor` itself for an empty range) and
    /// whether any build reached `merged` or `aborted` in that range.
    pub fn terminal_build_events_after(&self, cursor: i64) -> Result<(i64, bool)> {
        let (max_id, any): (Option<i64>, Option<i64>) = self.conn().query_row(
            "SELECT MAX(id),
                    MAX(CASE WHEN source = 'build_status'
                              AND json_extract(payload_json, '$.to') IN ('merged', 'aborted')
                         THEN 1 END)
             FROM board_events WHERE id > ?1",
            params![cursor],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        Ok((max_id.unwrap_or(cursor).max(cursor), any.is_some()))
    }

    /// Probe trigger: ordered ids of `done`/`closed` upgrade tickets. A change means an upgrade
    /// ticket completed (possibly without any build ending).
    pub fn closed_upgrade_tickets_fingerprint(&self) -> Result<String> {
        let pattern = format!("{UPGRADE_TICKET_TITLE_PREFIX}%");
        let mut stmt = self.conn().prepare(
            "SELECT id FROM tickets
             WHERE status IN ('done', 'closed') AND title LIKE ?1
             ORDER BY id ASC",
        )?;
        let ids = stmt
            .query_map(params![pattern], |r| r.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(ids.join(","))
    }
}

#[cfg(test)]
mod tests;
