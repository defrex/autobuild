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

#[derive(serde::Serialize, PartialEq)]
pub struct PendingStart {
    pub ticket_id: String,
    pub slug: String,
    pub attempt: String,
    pub phase: String,
    pub branch: Option<String>,
    pub worktree_path: Option<String>,
    #[serde(skip)]
    token: String,
    #[serde(skip)]
    pub(crate) owner: Option<String>,
}

impl PendingStart {
    pub fn dismissible_phase(&self) -> bool {
        failed_phase(&self.phase)
    }
}

fn failed_phase(phase: &str) -> bool {
    matches!(phase, "setup_running" | "rolling_back" | "cleanup_failed")
}

impl Board {
    pub(crate) fn pending_start(&self, slug: &str) -> Result<PendingStart> {
        self.conn()
            .query_row(
                "SELECT ticket_id, slug, attempt, phase, branch, worktree_path, token,
                        json_extract(request, '$.owner')
                 FROM start_intents WHERE slug=?",
                [slug],
                |r| {
                    Ok(PendingStart {
                        ticket_id: r.get(0)?,
                        slug: r.get(1)?,
                        attempt: r.get(2)?,
                        phase: r.get(3)?,
                        branch: r.get(4)?,
                        worktree_path: r.get(5)?,
                        token: r.get(6)?,
                        owner: r.get(7)?,
                    })
                },
            )
            .optional()?
            .ok_or_else(|| anyhow::anyhow!("no pending start for {slug}"))
    }

    pub(crate) fn dismiss_start(
        &self,
        expected: &PendingStart,
        authorize: impl FnOnce(&PendingStart) -> Result<()>,
    ) -> Result<()> {
        // Keep instance, turn and grant reads on this same connection under the write lock.
        let tx = rusqlite::Transaction::new_unchecked(
            self.conn(),
            rusqlite::TransactionBehavior::Immediate,
        )?;
        let p = self.pending_start(&expected.slug)?;
        authorize(&p)?;
        ensure!(&p == expected, "pending start changed, inspect again");
        ensure!(
            p.dismissible_phase(),
            "retry the original start request for {}",
            p.slug
        );
        let now = chrono::Utc::now().to_rfc3339();
        let taken = tx
            .prepare(
                "SELECT 1 FROM builds WHERE slug=?1 OR id=?1
             UNION ALL SELECT 1 FROM leases WHERE resource='attempt:'||?1
             AND (expires_at>?2 OR holder LIKE 'orphan-hold:%')",
            )?
            .exists(params![p.slug, now])?;
        ensure!(
            !taken && !ticket_busy(&tx, &p.ticket_id, &now)?,
            "pending start still leased or claimed"
        );
        let deleted = tx.execute(
            "DELETE FROM start_intents
             WHERE ticket_id=? AND slug=? AND attempt=? AND token=? AND phase=?",
            params![p.ticket_id, p.slug, p.attempt, p.token, p.phase],
        )?;
        ensure!(deleted == 1, "lost start intent");
        tx.execute(
            "DELETE FROM leases WHERE holder=? AND expires_at<=?
             AND resource IN ('ticket:'||?, 'attempt:'||?)",
            params![p.token, now, p.ticket_id, p.slug],
        )?;
        tx.commit()?;
        Ok(())
    }
}

fn ticket_busy(tx: &Connection, ticket: &str, now: &str) -> Result<bool> {
    let mut claims = tx.prepare(
        "SELECT 1 FROM builds b LEFT JOIN build_finalizations f ON f.build_id=b.id
         WHERE b.ticket_id=?1 AND (b.status NOT IN ('merged','aborted')
            OR f.ticket_state='pending' OR EXISTS(
                SELECT 1 FROM build_terminals t WHERE t.build_id=b.id AND t.completed_at IS NULL))
         UNION ALL SELECT 1 FROM leases WHERE resource IN ('ticket:'||?1,'reset:'||?1)
         AND (expires_at>?2 OR holder LIKE 'orphan-hold:%')",
    )?;
    Ok(claims.exists(params![ticket, now])?)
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
    named: bool,
    db: Board,
    token: String,
    pub slug: String,
    pub ticket: String,
    ttl: i64,
    pub(crate) phase: String,
    pub(crate) sha: Option<String>,
    pub(crate) pin: Option<super::assignments::Pin>,
    pub(crate) prior: String,
    pub(crate) attempt: String,
}
pub(crate) struct StartRequest<'a> {
    pub fingerprint: String,
    pub prior_status: &'a str,
    pub git: Option<(&'a std::path::Path, &'a std::path::Path)>,
}

impl Reservation {
    pub(crate) fn advance(&mut self, next: &str, error: Option<&str>) -> Result<()> {
        let tx = rusqlite::Transaction::new_unchecked(
            self.db.conn(),
            rusqlite::TransactionBehavior::Immediate,
        )?;
        self.check(&tx)?;
        let pin = self.pin.as_ref().map(serde_json::to_string).transpose()?;
        let sql = if self.named {
            "UPDATE change_intents SET phase=?,start_sha=?,worktree_pin=?,error=? WHERE token=? AND phase=?"
        } else {
            "UPDATE start_intents SET phase=?,start_sha=?,worktree_pin=?,error=? WHERE token=? AND phase=?"
        };
        ensure!(
            tx.execute(
                sql,
                params![next, self.sha, pin, error, self.token, self.phase]
            )? == 1,
            "lost provisioning intent for {}",
            self.slug
        );
        tx.commit()?;
        self.phase = next.into();
        Ok(())
    }
    pub(crate) fn rolled_back(&self) -> Result<()> {
        let tx = rusqlite::Transaction::new_unchecked(
            self.db.conn(),
            rusqlite::TransactionBehavior::Immediate,
        )?;
        self.check(&tx)?;
        ensure!(
            tx.execute(
                if self.named {
                    "DELETE FROM change_intents WHERE token=? AND phase='rolling_back'"
                } else {
                    "DELETE FROM start_intents WHERE token=? AND phase='rolling_back'"
                },
                [&self.token]
            )? == 1,
            "lost rollback intent"
        );
        tx.commit()?;
        Ok(())
    }

    // A separate connection renews the attempt leases while a synchronous adapter or setup runs.
    pub(crate) fn renew(&self) -> Result<std::sync::mpsc::Sender<()>> {
        let db = Board::open(self.db.path())?;
        let (stop, rx) = std::sync::mpsc::channel();
        let token = self.token.clone();
        let ttl = self.ttl;
        let expected = if self.named { 1 } else { 2 };
        std::thread::Builder::new()
            .name("start-lease".into())
            .spawn(move || {
                while let Err(std::sync::mpsc::RecvTimeoutError::Timeout) =
                    rx.recv_timeout(std::time::Duration::from_secs(ttl as u64) / 3)
                {
                    let now = chrono::Utc::now();
                    let until = (now + chrono::Duration::seconds(ttl)).to_rfc3339();
                    if !matches!(
                        db.conn().execute(
                            "UPDATE leases SET expires_at=? WHERE holder=? AND expires_at>?",
                            params![until, token, now.to_rfc3339()]
                        ),
                        Ok(n) if n==expected
                    ) {
                        break;
                    }
                }
            })?;
        Ok(stop)
    }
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
        if self.named {
            ensure!(db.prepare("SELECT 1 FROM change_intents i JOIN leases l ON l.resource='change:'||i.attempt AND l.holder=i.token WHERE i.attempt=? AND i.token=? AND l.expires_at>?")?.exists(params![self.attempt,self.token,super::now_rfc3339()])?,"lost change reservation");
            return Ok(());
        }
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
        if !self.attempt.is_empty() {
            ensure!(
                db.execute(
                    "DELETE FROM start_intents WHERE token=? AND phase='tracker_done'",
                    [&self.token]
                )? == 1,
                "incomplete start"
            );
        }
        let until =
            (chrono::Utc::now() + chrono::Duration::seconds(self.ttl.max(86400))).to_rfc3339();
        ensure!(db.execute(
            "UPDATE leases SET holder='build:'||?,expires_at=? WHERE holder=? AND resource='ticket:'||?",
            params![slug,until,self.token,self.ticket],
        )?==1,"lost ticket reservation");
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
        self.reserve_start(ticket, slugs, ttl, None)
    }
    pub(crate) fn reserve_start(
        &mut self,
        ticket: &str,
        slugs: impl Iterator<Item = String>,
        ttl: i64,
        request: Option<StartRequest<'_>>,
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
        let busy = ticket_busy(&tx, ticket, &now)?;
        ensure!(
            !busy,
            "ticket `{ticket}` is already claimed by another active build"
        );
        let mut selected = None;
        let mut attempt = String::new();
        let mut prior = String::new();
        let mut phase = "reserved".to_owned();
        let mut sha = None;
        let mut pin = None;
        let pending = tx
            .query_row(
                "SELECT slug,attempt,request,phase,prior_status,start_sha,worktree_pin
             FROM start_intents WHERE ticket_id=?",
                [ticket],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                        row.get(4)?,
                        row.get(5)?,
                        row.get::<_, Option<String>>(6)?,
                    ))
                },
            )
            .optional()?;
        if let Some((slug, original, saved, state, old_status, head, identity)) = pending {
            ensure!(
                !failed_phase(&state),
                "pending start {slug} ({state}): inspect with `ab build pending-start {slug}`, reconcile manually before `ab build dismiss-start {slug} --attempt {original}`"
            );
            ensure!(
                request.as_ref().is_some_and(|r| r.fingerprint == saved),
                "pending start {slug} ({state}): inspect with `ab build pending-start {slug}` and retry the original request"
            );
            selected = Some(slug);
            attempt = original;
            prior = old_status;
            phase = state;
            sha = head;
            pin = identity.as_deref().map(serde_json::from_str).transpose()?;
        } else {
            let mut taken = tx.prepare(
                "SELECT 1 FROM builds WHERE slug=?1 OR id=?1
 UNION ALL SELECT 1 FROM channels WHERE id=?1
 UNION ALL SELECT 1 FROM start_intents WHERE slug=?1
 UNION ALL SELECT 1 FROM leases WHERE resource='attempt:'||?1 AND (expires_at>?2 OR holder LIKE 'orphan-hold:%')",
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
        ensure!(!tx.prepare("SELECT 1 FROM leases WHERE resource='attempt:'||? AND (expires_at>? OR holder LIKE 'orphan-hold:%')")?.exists(params![slug,now])?,"attempt still leased");
        if let Some(req) = request {
            let repo = req
                .git
                .map(|(repo, _)| {
                    repo.to_str()
                        .ok_or_else(|| anyhow::anyhow!("invalid repository"))
                })
                .transpose()?;
            let branch = req.git.map(|_| format!("ab/{slug}"));
            let path = req
                .git
                .map(|(_, root)| root.join(&slug).display().to_string());
            if let (Some(repo), Some(branch), Some(path)) =
                (repo, branch.as_deref(), path.as_deref())
            {
                super::changes::free(&tx, repo, branch, path.as_ref())?;
                let target: Option<String> = tx.query_row(
                    "SELECT json_extract(?,'$.target')",
                    [&req.fingerprint],
                    |r| r.get(0),
                )?;
                if let Some(target) = target {
                    super::changes::check_target(&tx, repo, &target)?;
                }
            }
            ensure!(!tx.prepare("SELECT 1 FROM channels WHERE id=? UNION ALL SELECT 1 FROM builds WHERE slug=? OR id=?")?.exists(params![slug,slug,slug])?,"start resources already taken for {slug}");
            if attempt.is_empty() {
                attempt = uuid::Uuid::new_v4().to_string();
                prior = req.prior_status.into();
                tx.execute("INSERT INTO start_intents(ticket_id,attempt,token,slug,request,prior_status,repository_id,branch,worktree_path,phase) VALUES(?,?,?,?,?,?,?,?,?,?)", params![ticket,attempt,token,slug,req.fingerprint,prior,repo,branch,path,phase])?;
            } else {
                ensure!(tx.execute("UPDATE start_intents SET token=? WHERE attempt=? AND worktree_path IS ? AND repository_id IS ? AND branch IS ?",params![token,attempt,path,repo,branch])?==1,"conflicting recovery resources");
            }
        }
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
            named: false,
            db,
            token,
            slug,
            ticket: ticket.into(),
            ttl,
            attempt,
            prior,
            phase,
            sha,
            pin,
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
            db.acquire_lease(&key, &token, super::finalize::finalize_claim_ttl())?,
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
        let tx = rusqlite::Transaction::new_unchecked(
            self.db.conn(),
            rusqlite::TransactionBehavior::Immediate,
        )?;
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

#[derive(PartialEq, Clone)]
pub(crate) struct Pending {
    pub name: String,
    pub request: String,
    pub attempt: String,
    token: String,
    pub phase: String,
    pub sha: Option<String>,
    pin: Option<String>,
}
pub(crate) fn pending(db: &Connection, build: &str) -> Result<Vec<Pending>> {
    let mut stmt = db.prepare(
        "SELECT name,request,attempt,token,phase,start_sha,worktree_pin
         FROM change_intents WHERE build_id=? ORDER BY name",
    )?;
    Ok(stmt
        .query_map([build], |r| {
            Ok(Pending {
                name: r.get(0)?,
                request: r.get(1)?,
                attempt: r.get(2)?,
                token: r.get(3)?,
                phase: r.get(4)?,
                sha: r.get(5)?,
                pin: r.get(6)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?)
}
pub(crate) fn no_pending(db: &Connection, build: &str) -> Result<()> {
    ensure!(
        !db.prepare("SELECT 1 FROM change_intents WHERE build_id=?")?
            .exists([build])?,
        "pending worktree creation"
    );
    Ok(())
}
pub(crate) fn attempt_lock(board: &Board, id: &str) -> Result<crate::worktree_lock::WorktreeLock> {
    uuid::Uuid::parse_str(id)?;
    crate::worktree_lock::WorktreeLock::try_acquire_path(
        &board.path().with_file_name(format!("change-{id}.lock")),
    )?
    .ok_or_else(|| anyhow::anyhow!("worktree creation still running"))
}
impl Pending {
    pub(crate) fn inactive(&self, db: &Connection) -> Result<()> {
        ensure!(
            !db.prepare("SELECT 1 FROM leases WHERE resource='change:'||? AND expires_at>?")?
                .exists(params![self.attempt, super::now_rfc3339()])?,
            "worktree creation still leased"
        );
        Ok(())
    }
    pub(crate) fn dismiss(&self, db: &Connection, build: &str, actor: &str) -> Result<String> {
        self.inactive(db)?;
        ensure!(
            db.execute(
                "DELETE FROM change_intents WHERE attempt=? AND token=? AND build_id=? AND name=?",
                params![self.attempt, self.token, build, self.name]
            )? == 1,
            "worktree attempt changed"
        );
        db.execute(
            "DELETE FROM leases WHERE resource='change:'||? AND holder=?",
            params![self.attempt, self.token],
        )?;
        let req: serde_json::Value = serde_json::from_str(&self.request)?;
        let warning = format!(
            "Inspect abandoned change {} (attempt {}), path {} and branch {} manually. Git resources left untouched.",
            self.name, self.attempt, req["worktree_path"], req["branch"]
        );
        db.execute(
            "INSERT INTO change_history VALUES(?,?,'dismiss',?,?)",
            params![build, actor, warning, super::now_rfc3339()],
        )?;
        Ok(warning)
    }
}
impl Reservation {
    // Construct a candidate without claiming or rotating the durable token.
    pub(crate) fn candidate(
        board: &Board,
        slug: &str,
        ttl: i64,
        old: Option<&Pending>,
    ) -> Result<Self> {
        ensure!(ttl > 0, "invalid lease ttl");
        Ok(Self {
            db: Board::open(board.path())?,
            named: true,
            token: format!("change:{}", uuid::Uuid::new_v4()),
            slug: slug.into(),
            ticket: String::new(),
            ttl,
            prior: String::new(),
            attempt: old.map_or_else(|| uuid::Uuid::new_v4().to_string(), |p| p.attempt.clone()),
            phase: old.map_or_else(|| "reserved".into(), |p| p.phase.clone()),
            sha: old.and_then(|p| p.sha.clone()),
            pin: old
                .and_then(|p| p.pin.as_ref())
                .map(|s| serde_json::from_str(s))
                .transpose()?,
        })
    }
    pub(crate) fn claim(
        &self,
        tx: &rusqlite::Transaction<'_>,
        old: Option<&Pending>,
        build: &str,
        c: &super::NewChange<'_>,
        request: &str,
        physical: &std::path::Path,
    ) -> Result<()> {
        let repo = c
            .checkout
            .common_dir
            .to_str()
            .ok_or_else(|| anyhow::anyhow!("invalid repository"))?;
        if let Some(p) = old {
            p.inactive(tx)?;
            ensure!(tx.prepare("SELECT 1 FROM change_intents WHERE attempt=? AND repository_id=? AND branch=? AND physical_path=?")?
                .exists(params![p.attempt,repo,c.branch,physical.to_str()])?,"attempt resources changed");
            ensure!(
                pending(tx, build)?.contains(p) && p.request == request,
                "pending request changed"
            );
            ensure!(
                tx.execute(
                    "UPDATE change_intents SET token=? WHERE attempt=? AND token=?",
                    params![self.token, self.attempt, p.token]
                )? == 1,
                "attempt changed"
            );
        } else {
            super::changes::free(tx, repo, c.branch, physical)?;
            super::changes::check_start(tx, repo, c.branch, physical)?;
            ensure!(
                !tx.prepare("SELECT 1 FROM changes WHERE build_id=? AND name=?")?
                    .exists(params![build, c.name])?,
                "change name already taken"
            );
            tx.execute("INSERT INTO change_intents(attempt,token,build_id,name,repository_id,branch,physical_path,request,phase) VALUES(?,?,?,?,?,?,?,?,'reserved')",params![self.attempt,self.token,build,c.name,repo,c.branch,physical.to_str(),request])?;
        }
        ensure!(
            super::lifecycle::acquire_lease_tx(
                tx,
                &format!("change:{}", self.attempt),
                &self.token,
                self.ttl
            )?,
            "attempt busy"
        );
        Ok(())
    }
    pub(crate) fn consume(&self, db: &Connection) -> Result<()> {
        self.check(db)?;
        ensure!(
            db.execute(
                "DELETE FROM change_intents WHERE token=? AND phase='setup_done'",
                [&self.token]
            )? == 1,
            "incomplete worktree creation"
        );
        db.execute("DELETE FROM leases WHERE holder=?", [&self.token])?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::board::health::TicketSourceScope;
    #[test]
    fn start_recovery_fences_the_old_creator_and_preserves_held_attempts() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut b = Board::open_and_init(&dir.path().join("board.db"))?;
        let ticket = b.create_ticket("test", "", "ready", "main")?;
        let reserve = |b: &mut Board, request: &str| {
            b.reserve_start(
                &ticket.id,
                ["start".into(), "start-2".into()].into_iter(),
                3,
                Some(StartRequest {
                    fingerprint: request.into(),
                    prior_status: "ready",
                    git: None,
                }),
            )
        };
        let mut first = reserve(&mut b, "original")?;
        assert!(reserve(&mut b, "original").is_err());
        b.conn().execute(
            "UPDATE leases SET expires_at='2000' WHERE holder=?",
            [&first.token],
        )?;
        assert!(reserve(&mut b, "different").is_err());
        let mut next = reserve(&mut b, "original")?;
        assert_eq!(first.attempt, next.attempt);
        assert_ne!(first.token, next.token);
        assert!(first.advance("setup_done", None).is_err());
        drop(first);
        next.check(b.conn())?;
        next.advance("rolling_back", None)?;
        next.advance("cleanup_failed", Some("manual inspection"))?;
        drop(next);
        assert!(reserve(&mut b, "original").is_err());
        assert!(
            b.reserve_attempt(&ticket.id, ["new".into()].into_iter(), 30)
                .is_err()
        );
        assert!(
            b.create_build("start", None, "main", "ab/start", "/tmp/test", None, 5)
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn dismissal_fences_leases_and_stale_snapshots() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut board = Board::open_and_init(&dir.path().join("board.db"))?;
        let ticket = board.create_ticket("test", "", "ready", "main")?;
        let mut start = board.reserve_start(
            &ticket.id,
            ["start".into()].into_iter(),
            300,
            Some(StartRequest {
                fingerprint: "{}".into(),
                prior_status: "ready",
                git: None,
            }),
        )?;
        let dismiss = |p: &PendingStart| board.dismiss_start(p, |_| Ok(()));
        let reserved = board.pending_start("start")?;
        start.advance("rolling_back", None)?;
        let rolling = board.pending_start("start")?;
        assert!(dismiss(&rolling).is_err());
        board
            .conn()
            .execute("UPDATE leases SET expires_at='2000'", [])?;
        assert!(dismiss(&reserved).is_err());
        for resource in [
            format!("reset:{}", ticket.id),
            format!("ticket:{}", ticket.id),
            "attempt:start".into(),
        ] {
            board.conn().execute("INSERT OR REPLACE INTO leases(resource,holder,expires_at,acquired_at) VALUES(?,'orphan-hold:job','2000','1999')",[&resource])?;
            assert!(dismiss(&rolling).is_err());
            board.conn().execute(
                "UPDATE leases SET holder=? WHERE resource=?",
                params![start.token, resource],
            )?;
        }
        board
            .conn()
            .execute("UPDATE start_intents SET token='setup:new'", [])?;
        assert!(dismiss(&rolling).is_err());
        board.conn().execute(
            "UPDATE start_intents SET token=?,attempt=?",
            params![start.token, uuid::Uuid::new_v4().to_string()],
        )?;
        assert!(dismiss(&rolling).is_err());
        dismiss(&board.pending_start("start")?)?;
        assert_eq!(
            board
                .conn()
                .query_row("SELECT resource FROM leases", [], |r| r.get::<_, String>(0))?,
            format!("reset:{}", ticket.id)
        );
        Ok(())
    }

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
