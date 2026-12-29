//! A connection is bound once per adapter session. Transactions inherit that
//! scope, including dependent-ticket recomputations and intake delivery.
use super::Board;
use crate::{
    config::TicketsConfig,
    tickets::identity::{SourceId, TicketKey},
};
use anyhow::{Result, ensure};
use rusqlite::{Connection, OptionalExtension, functions::FunctionFlags, params};

pub(super) fn register(db: &Connection, binding: Option<(&TicketsConfig, bool)>) -> Result<()> {
    let source = binding.map(|(cfg, _)| cfg.source_id().0);
    let recipient = binding.and_then(|(cfg, _)| cfg.project_lead.clone());
    let profile = binding.is_some_and(|(_, p)| p);
    let flags = FunctionFlags::SQLITE_INNOCUOUS;
    db.create_scalar_function("tracker_scope", 0, flags, move |_| Ok(source.clone()))?;
    db.create_scalar_function(
        "tracker_recipient",
        0,
        flags,
        move |_| Ok(recipient.clone()),
    )?;
    db.create_scalar_function("tracker_profile", 0, flags, move |_| Ok(profile))?;
    Ok(())
}

pub(super) fn storage_id(db: &Connection, id: &str) -> Result<String> {
    let (source, profile): (Option<String>, bool) =
        db.query_row("SELECT tracker_scope(),tracker_profile()", [], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })?;
    let Some(source) = source else {
        return Ok(id.into());
    };
    if let Some(existing) = db
        .query_row(
            "SELECT id FROM tickets WHERE source_id=? AND canonical_id=?",
            params![source, id],
            |r| r.get(0),
        )
        .optional()?
    {
        return Ok(existing);
    }
    if !profile
        && (!source.starts_with("local:") || source == "local:board")
        && !id.starts_with("ab1.")
        && !db
            .prepare("SELECT 1 FROM tickets WHERE id=? AND source!='local'")?
            .exists([id])?
    {
        return Ok(id.into());
    }
    let key = TicketKey(SourceId(source), id.into()).link();
    ensure!(
        !db.prepare("SELECT 1 FROM tickets WHERE id=?")?
            .exists([&key])?,
        "ticket storage collision"
    );
    Ok(key)
}

impl Board {
    pub fn bind_tracker(&mut self, cfg: &TicketsConfig, profile: bool) -> Result<()> {
        cfg.validate_identity(profile)?;
        if !profile
            && self
                .conn()
                .prepare("SELECT 1 FROM tickets WHERE source=? AND source_id IS NULL")?
                .exists([&cfg.source])?
        {
            self.conn().execute(
                "UPDATE tickets SET source_id=? WHERE source=? AND source_id IS NULL",
                params![cfg.source_id().0, cfg.source],
            )?;
        }
        register(self.conn(), Some((cfg, profile)))
    }
    /// Translate Board relationships before displaying or exporting local tickets.
    pub fn local_projection(&self, mut t: super::Ticket) -> Result<super::Ticket> {
        for id in std::iter::once(&mut t.id)
            .chain(t.parent_id.iter_mut())
            .chain(t.blocked_by.iter_mut())
            .chain(t.unresolved_blockers.iter_mut())
        {
            *id = self.conn().query_row(
                "SELECT canonical_id FROM tickets WHERE id=? AND source_id=tracker_scope()",
                [&*id],
                |r| r.get(0),
            )?;
        }
        Ok(t)
    }
    pub fn tracker_id(&self, id: &str) -> Result<String> {
        storage_id(self.conn(), id)
    }
    pub fn wire_id(&self, cfg: &TicketsConfig, id: &str) -> Result<String> {
        let (source, canonical): (Option<String>, String) = self.conn().query_row(
            "SELECT source_id,canonical_id FROM tickets WHERE id=?",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        ensure!(
            source.as_ref() == Some(&cfg.source_id().0),
            "ticket {id} belongs to a different or unresolved tracker"
        );
        Ok(canonical)
    }
}

/// Owns setup leases until the attempt transaction converts the ticket
/// lease to build ownership. Unwinding may release only this token.
pub struct Reservation {
    db: Board,
    token: String,
    pub slug: String,
    pub ticket: String,
}
impl Drop for Reservation {
    fn drop(&mut self) {
        let _ = self
            .db
            .conn()
            .execute("DELETE FROM leases WHERE holder=?", [&self.token]);
    }
}
impl Reservation {
    pub fn check(&self, db: &Connection) -> Result<()> {
        let count: i64 = db.query_row(
            "SELECT count(*) FROM leases WHERE holder=? AND expires_at>?
 AND resource IN ('ticket:'||?,'attempt:'||?)",
            params![self.token, super::now_rfc3339(), self.ticket, self.slug],
            |r| r.get(0),
        )?;
        ensure!(count == 2, "lost ticket reservation");
        Ok(())
    }
    pub(super) fn commit(
        &self,
        db: &Connection,
        slug: &str,
        ticket: Option<&str>,
        ignore: bool,
    ) -> Result<()> {
        ensure!(
            slug == self.slug && ticket == Some(&self.ticket),
            "wrong reservation"
        );
        self.check(db)?;
        ensure!(
            ignore
                || db
                    .prepare("SELECT 1 FROM tickets WHERE id=? AND blockers_resolved")?
                    .exists([&self.ticket])?,
            "ticket blockers changed"
        );
        db.execute(
            "UPDATE leases SET holder='build:'||? WHERE holder=? AND resource='ticket:'||?",
            params![slug, self.token, self.ticket],
        )?;
        db.execute("DELETE FROM leases WHERE holder=?", [&self.token])?;
        Ok(())
    }
}
impl Board {
    pub fn reserve_attempt(
        &mut self,
        ticket: &str,
        slugs: impl Iterator<Item = String>,
        ttl: i64,
    ) -> Result<Reservation> {
        ensure!(ttl > 0, "positive reservation TTL required");
        let db = Board::open(self.path())?;
        let tx = self.write_tx()?;
        let now = chrono::Utc::now();
        let expires = now
            .checked_add_signed(
                chrono::Duration::try_seconds(ttl)
                    .ok_or_else(|| anyhow::anyhow!("invalid lease ttl"))?,
            )
            .ok_or_else(|| anyhow::anyhow!("invalid lease expiry"))?
            .to_rfc3339();
        let now = now.to_rfc3339();
        let busy = tx
            .prepare(
                "SELECT 1 FROM builds b LEFT JOIN build_finalizations f ON f.build_id=b.id
 WHERE b.ticket_id=?1 AND (b.status NOT IN ('merged','aborted') OR f.ticket_state='pending')
 UNION ALL SELECT 1 FROM leases WHERE resource IN ('ticket:'||?1,'reset:'||?1)
 AND (expires_at>?2 OR holder LIKE 'orphan-hold:%')",
            )?
            .exists(params![ticket, now])?;
        ensure!(
            !busy,
            "ticket `{ticket}` is already claimed by another active build"
        );
        let mut selected = None;
        {
            let mut taken = tx.prepare(
                "SELECT 1 FROM builds WHERE slug=?1 OR id=?1
 UNION ALL SELECT 1 FROM channels WHERE id=?1
 UNION ALL SELECT 1 FROM leases WHERE resource='attempt:'||?1 AND expires_at>?2",
            )?;
            for slug in slugs {
                if !taken.exists(params![slug, now])? {
                    selected = Some(slug);
                    break;
                }
            }
        }
        let slug = selected.ok_or_else(|| anyhow::anyhow!("build slug is taken"))?;
        let token = format!("setup:{}", uuid::Uuid::new_v4());
        for key in [format!("ticket:{ticket}"), format!("attempt:{slug}")] {
            tx.execute(
                "DELETE FROM leases WHERE resource=? AND expires_at<=?",
                params![key, now],
            )?;
            tx.execute(
                "INSERT INTO leases(resource,holder,expires_at,acquired_at) VALUES(?,?,?,?)",
                params![key, token, expires, now],
            )?;
        }
        tx.commit()?;
        Ok(Reservation {
            db,
            token,
            slug,
            ticket: ticket.into(),
        })
    }
}

pub(crate) fn channel_id(db: &Connection, input: &str) -> Result<String> {
    let id = super::normalize_channel_id(input);
    let channel = db
        .query_row(
            "SELECT id FROM channels WHERE id=?1
 UNION ALL SELECT bc.channel_id FROM builds b JOIN build_channels bc ON bc.build_id=b.id
 WHERE b.slug=?1 LIMIT 1",
            [&id],
            |r| r.get(0),
        )
        .optional()?;
    Ok(channel.unwrap_or(id))
}

/// Hold retries while abort finishes Git cleanup and resets the upstream ticket.
pub(crate) struct ResetGuard {
    db: Board,
    key: String,
    token: String,
    released: bool,
}

impl Board {
    pub(crate) fn reserve_reset(&self, ticket: &str) -> Result<ResetGuard> {
        let mut db = Board::open(self.path())?;
        let token = format!("abort:{}", uuid::Uuid::new_v4());
        let key = format!("reset:{ticket}");
        ensure!(
            db.acquire_lease(&key, &token, 3600)?,
            "ticket reset already running"
        );
        Ok(ResetGuard {
            db,
            key,
            token,
            released: false,
        })
    }

    pub(crate) fn check_current_attempt(&self, ticket: &str, build: &str) -> Result<()> {
        ensure!(
            self.conn()
                .prepare(
                    "SELECT 1 FROM ticket_channels t JOIN channels c ON c.id=t.channel_id
             WHERE t.ticket_id=? AND c.build_id=?",
                )?
                .exists(params![ticket, build])?,
            "superseded ticket attempt"
        );
        Ok(())
    }
}

impl ResetGuard {
    pub(crate) fn check(&self, ticket: &str, build: &str) -> Result<()> {
        let tx = self.db.conn().unchecked_transaction()?;
        ensure!(
            tx.prepare(
                "SELECT 1 FROM leases WHERE resource='reset:'||? AND holder=? AND expires_at>?",
            )?
            .exists(params![ticket, self.token, super::now_rfc3339()])?,
            "lost ticket reset lease"
        );
        self.db.check_current_attempt(ticket, build)?;
        tx.commit()?;
        Ok(())
    }

    pub(crate) fn release(&mut self) -> Result<()> {
        if !self.released {
            self.db.release_lease(&self.key, Some(&self.token))?;
            self.released = true;
        }
        Ok(())
    }
}
impl Drop for ResetGuard {
    fn drop(&mut self) {
        let _ = self.release();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::board::health::TicketSourceScope;
    #[test]
    fn reset_guard_cleans_up_on_early_return() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let board = Board::open_and_init(&dir.path().join("board.db"))?;
        let fail = || -> Result<()> {
            let _guard = board.reserve_reset("T-1")?;
            assert!(board.get_active_lease("reset:T-1")?.is_some());
            anyhow::bail!("abort failed")
        };
        assert_eq!(fail().unwrap_err().to_string(), "abort failed");
        assert!(board.get_active_lease("reset:T-1")?.is_none());
        Ok(())
    }

    #[test]
    fn migration_selects_active_then_latest_and_refuses_duplicate_claims() -> Result<()> {
        for active in [true, false] {
            let dir = tempfile::tempdir()?;
            let path = dir.path().join("board.db");
            let old = Connection::open(&path)?;
            old.execute_batch(include_str!(
                "../../tests/fixtures/board_schema_pre_hooks.sql"
            ))?;
            old.execute_batch("INSERT INTO builds VALUES('bld_later','later','T-1','main','ab/later','/tmp/wt2','active','coding','Later build',NULL,NULL,NULL,'none',NULL,0,75,NULL,NULL,NULL,'2026-12-03','2026-12-03',NULL,NULL,NULL,NULL,NULL);
 INSERT INTO channels VALUES('later','build','bld_later','saved','2026-12-03');
 INSERT INTO leases VALUES('ticket:T-1','build:seed','2099','2026');
 INSERT OR IGNORE INTO ticket_intake_announcements VALUES('T-1','2026');")?;
            assert!(
                Board::open_with_checkouts(&path, false, &[crate::board::changes::fixture()])
                    .is_err()
            );
            assert!(Board::table_columns(&old, "ticket_channels")?.is_empty());
            old.execute(
                "UPDATE builds SET status='aborted' WHERE slug='later' OR ?1",
                [!active],
            )?;
            for _ in 0..2 {
                let b =
                    Board::open_with_checkouts(&path, false, &[crate::board::changes::fixture()])?;
                let chosen: String = b.conn().query_row(
                    "SELECT channel_id FROM ticket_channels WHERE ticket_id='T-1'",
                    [],
                    |r| r.get(0),
                )?;
                assert_eq!(chosen, if active { "build-seed" } else { "later" });
                assert_eq!(
                    b.channel_for_build("bld_seed")?.as_deref(),
                    Some("build-seed")
                );
                assert_eq!(b.channel_for_build("bld_later")?.as_deref(), Some("later"));
                assert_eq!(b.latest_event_id()?, 0);
                assert!(b.get_active_lease("ticket:T-1")?.is_some());
                assert!(
                    b.conn()
                        .prepare("SELECT 1 FROM ticket_intake_announcements WHERE ticket_id='T-1'")?
                        .exists([])?
                );
                assert!(old.execute("DELETE FROM ticket_channels", []).is_err());
            }
        }
        Ok(())
    }
    #[test]
    fn two_local_namespaces_preserve_independent_relationships() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut board = Board::open_and_init(&dir.path().join("db"))?;
        for name in ["shop", "docs"] {
            let cfg = TicketsConfig {
                namespace: Some(name.into()),
                ..Default::default()
            };
            board.bind_tracker(&cfg, true)?;
            let parent = board.create_ticket_with_options(
                "node",
                "",
                "ready",
                "",
                &super::super::CreateTicketOptions {
                    kind: Some("node".into()),
                    ..Default::default()
                },
            )?;
            assert_eq!(board.wire_id(&cfg, &parent.id)?, "T-1");
            let child = board.create_ticket_with_options(
                "child",
                "",
                "ready",
                "",
                &super::super::CreateTicketOptions {
                    parent_id: Some(parent.id.clone()),
                    blocked_by: vec![parent.id.clone()],
                    ..Default::default()
                },
            )?;
            assert!(!child.blockers_resolved);
            assert_eq!(
                board.local_projection(child.clone())?.parent_id.as_deref(),
                Some("T-1")
            );
            assert_eq!(
                board
                    .list_promotable_ready_tickets(TicketSourceScope::Local)?
                    .len(),
                1
            );
            board.update_ticket_with_options(
                &parent.id,
                &super::super::UpdateTicketOptions {
                    status: Some("done".into()),
                    ..Default::default()
                },
            )?;
            assert!(board.get_ticket(&child.id)?.unwrap().blockers_resolved);
            board.update_ticket_with_options(
                &parent.id,
                &super::super::UpdateTicketOptions {
                    status: Some("ready".into()),
                    ..Default::default()
                },
            )?;
            assert!(!board.get_ticket(&child.id)?.unwrap().blockers_resolved);
        }
        Ok(())
    }
}
